//! A benchmark table shares one offline model worker across its player proxies.
use super::{
    agents::{Backend, LiveAgent},
    openrouter::OnDelta,
    pacing,
    wake::STALE_WAKE,
};
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

fn command() -> Command {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut cmd = Command::new(root.join(".sft/env/bin/python"));
    cmd.current_dir(root)
        .args(["-B", "scripts/play_sft.py"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/lib/wsl/lib")
        .env("HF_HUB_OFFLINE", "1")
        .env("PYTORCH_CUDA_ALLOC_CONF", "expandable_segments:True");
    cmd
}

pub fn catalog() -> Vec<String> {
    command()
        .arg("--catalog")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice(&o.stdout).ok())
        .unwrap_or_default()
}

pub(super) struct Worker(Child);
impl Worker {
    pub fn start(socket: &Path, agents: &[LiveAgent]) -> io::Result<Option<Self>> {
        let ids: Vec<_> = agents
            .iter()
            .filter(|a| a.config.backend == Backend::Nemotron)
            .map(|a| &a.config.model)
            .collect();
        if ids.is_empty() {
            return Ok(None);
        }
        if agents.iter().any(|a| a.config.backend == Backend::Ollama) {
            return Err(io::Error::other(
                "Choose Nemotron or Ollama per game. They share GPU memory.",
            ));
        }
        let path = socket.with_file_name("nano.sock");
        let mut worker = Self(
            command()
                .arg(&path)
                .args(ids)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| {
                    io::Error::other("Local Nemotron environment missing. See docs/sft.md.")
                })?,
        );
        let start = Instant::now();
        loop {
            if worker.0.try_wait()?.is_some() {
                let output = worker.0.stdout.take().unwrap();
                let message = BufReader::new(output)
                    .lines()
                    .next()
                    .transpose()?
                    .unwrap_or_else(|| {
                        "Nemotron failed to load. Check .sft dependencies and GPU memory.".into()
                    });
                return Err(io::Error::other(message));
            }
            if path.exists() {
                return Ok(Some(worker));
            }
            if start.elapsed() > Duration::from_secs(75) {
                return Err(io::Error::other("Nemotron startup timed out"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Turn {
    reader: BufReader<UnixStream>,
    slot: pacing::Slot,
    pub request: Value,
}

fn read(
    reader: &mut BufReader<UnixStream>,
    current: &mut impl FnMut() -> Result<bool, String>,
) -> Result<Value, String> {
    let mut line = Vec::new();
    let start = Instant::now();
    loop {
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return Err("Nemotron worker disconnected".into()),
            Ok(_) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if !current()? {
                    return Err(STALE_WAKE.into());
                }
                if start.elapsed() > Duration::from_secs(110) {
                    return Err("Nemotron timed out".into());
                }
            }
            Err(_) => return Err("Nemotron worker read failed".into()),
        }
    }
    let v: Value = serde_json::from_slice(&line).map_err(|_| "Malformed Nemotron response")?;
    if let Some(error) = v["error"].as_str() {
        return Err(error.into());
    }
    Ok(v)
}

impl Turn {
    pub fn begin(
        socket: &Path,
        model: &str,
        wake: &Value,
        state: &Value,
        current: &mut impl FnMut() -> Result<bool, String>,
        delta: &mut OnDelta<'_>,
    ) -> Result<Self, String> {
        let slot = pacing::Slot::reserve(current, delta)?;
        let mut stream = UnixStream::connect(socket.with_file_name("nano.sock"))
            .map_err(|_| "Nemotron worker offline")?;
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .map_err(|e| e.to_string())?;
        let roles: Vec<_> = crate::tools::list_character_pool()
            .into_iter()
            .map(|c| c.name)
            .collect();
        writeln!(
            stream,
            "{}",
            json!({"model":model,"wake":wake,"state":state,"roles":roles})
        )
        .map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let request = read(&mut reader, current)?;
        Ok(Self {
            reader,
            slot,
            request,
        })
    }
    pub fn complete(
        mut self,
        mut current: impl FnMut() -> Result<bool, String>,
        delta: &mut OnDelta<'_>,
    ) -> Result<Value, String> {
        let result = read(&mut self.reader, &mut current);
        self.slot.finish()?;
        let response = result?;
        if !current()? {
            return Err(STALE_WAKE.into());
        }
        delta(
            "delta",
            response["choices"][0]["message"]["content"]
                .as_str()
                .ok_or("Missing Nemotron action")?,
        )?;
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::SeatId;
    use crate::harness::agents::{AgentConfig, AgentPool, AgentRole, HarnessConfig};

    #[test]
    #[ignore = "loads the local GPU checkpoint and adapter"]
    fn alternating_local_models() {
        let root = std::env::temp_dir().join(format!("botc-nano-{}", uuid::Uuid::new_v4()));
        let cfg = HarnessConfig {
            work_root: root.clone(),
            socket_path: root.join("engine.sock"),
            ..Default::default()
        };
        let ids = catalog();
        assert_eq!(ids.len(), 2);
        let configs = ids
            .iter()
            .enumerate()
            .map(|(i, id)| AgentConfig {
                token: uuid::Uuid::new_v4().to_string(),
                role: AgentRole::Player {
                    seat: SeatId(i as u8),
                },
                display_name: format!("P{i}"),
                backend: Backend::Nemotron,
                model: id.clone(),
                game_id: 1,
            })
            .collect();
        let pool = AgentPool::prepare(&cfg, configs).unwrap();
        let state = json!({"character_label":"Empath","team_label":"Good","seat":0,"alive":true,"private_messages_since":[]});
        let mut first = None;
        for (i, kind) in ["vote", "vote", "vote", "morning_guesses", "discuss"]
            .iter()
            .enumerate()
        {
            let id = &ids[i % 2];
            let wake = json!({"kind":kind,"prompt":"P0, take your turn. The current nominee is P2.","player_count":5,"day":1,"nominee":2,"can_pass":false,"nomination_targets":[]});
            let turn = Turn::begin(
                &cfg.socket_path,
                id,
                &wake,
                &state,
                &mut || Ok(true),
                &mut |_, _| Ok(()),
            )
            .unwrap();
            assert_eq!(turn.request["model"], *id);
            let response = turn.complete(|| Ok(true), &mut |_, _| Ok(())).unwrap();
            assert_eq!(response["model"], *id);
            let result: Value = serde_json::from_str(
                response["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            match *kind {
                "vote" => {
                    assert_eq!(result["arguments"]["nominee"], 2);
                    if i == 0 {
                        first = Some(result.clone())
                    }
                    if i == 2 {
                        assert_eq!(Some(result), first)
                    }
                }
                "morning_guesses" => {
                    assert_eq!(result["arguments"]["roles"].as_array().unwrap().len(), 5)
                }
                _ => assert_eq!(result["tool"], "say"),
            }
        }
        drop(pool);
        assert!(!root.exists());
    }
}
