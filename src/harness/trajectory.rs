use super::{
    agents::{agent_label, AgentConfig, Backend},
    results_log,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};

static ACTIVE: Mutex<Weak<Run>> = Mutex::new(Weak::new());

struct Writer {
    files: HashMap<String, File>,
    seq: u64,
}

pub(super) struct Run {
    id: String,
    game_id: u64,
    actors: HashMap<String, String>,
    secrets: Vec<String>,
    writer: Mutex<Writer>,
    pub inbox_cursor: Mutex<u64>,
    failed: AtomicBool,
}

#[derive(Clone)]
pub(super) struct Lane(Arc<Run>, String);

pub(super) fn root() -> Option<std::path::PathBuf> {
    (std::env::var("BOTC_TRAJECTORIES").as_deref() != Ok("0"))
        .then(|| results_log::log_path().with_added_extension("trajectories"))
}

pub(super) fn start(
    id: &str,
    game_id: u64,
    host: &str,
    agents: &[AgentConfig],
) -> io::Result<Option<Arc<Run>>> {
    let Some(root) = root() else { return Ok(None) };
    let run = Run::create(&root, id, game_id, host, agents)?;
    *ACTIVE.lock().unwrap() = Arc::downgrade(&run);
    Ok(Some(run))
}

pub(super) fn for_run(id: &str) -> Option<Arc<Run>> {
    ACTIVE.lock().unwrap().upgrade().filter(|r| r.id == id)
}

pub(super) fn actor(token: &str) -> Option<Lane> {
    let run = ACTIVE.lock().unwrap().upgrade()?;
    let label = run.actors.get(token)?.clone();
    Some(Lane(run, label))
}

fn sanitize(v: &mut Value, secrets: &[String]) {
    match v {
        Value::Object(obj) => {
            obj.retain(|k, _| {
                !secrets.iter().any(|key| k.contains(key))
                    && !matches!(
                        k.to_ascii_lowercase().as_str(),
                        "token"
                            | "host_token"
                            | "player_token"
                            | "authorization"
                            | "api_key"
                            | "access_token"
                            | "refresh_token"
                            | "accesstoken"
                            | "refreshtoken"
                            | "signature"
                            | "encrypted_content"
                    )
            });
            for val in obj.values_mut() {
                sanitize(val, secrets)
            }
        }
        Value::Array(arr) => {
            for val in arr {
                sanitize(val, secrets)
            }
        }
        Value::String(s) => {
            for key in secrets {
                if s.contains(key) {
                    *s = s.replace(key, "[redacted]")
                }
            }
        }
        _ => {}
    }
}

impl Run {
    fn create(
        root: &Path,
        id: &str,
        game_id: u64,
        host: &str,
        agents: &[AgentConfig],
    ) -> io::Result<Arc<Self>> {
        DirBuilder::new().recursive(true).mode(0o700).create(root)?;
        let dir = root.join(id);
        DirBuilder::new().mode(0o700).create(&dir)?;
        let mut actors = HashMap::from([(host.to_owned(), "Host".to_string())]);
        for a in agents {
            actors.insert(a.token.clone(), agent_label(&a.role));
        }
        let mut files = HashMap::new();
        for name in actors.values().map(String::as_str).chain(["game"]) {
            files.insert(
                name.to_owned(),
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(dir.join(format!("{name}.jsonl")))?,
            );
        }
        let secrets = actors
            .keys()
            .cloned()
            .chain(
                [
                    "OPENROUTER_API_KEY",
                    "ANTHROPIC_API_KEY",
                    "CLAUDE_CODE_OAUTH_TOKEN",
                    "XAI_API_KEY",
                    "ANTHROPIC_AUTH_TOKEN",
                ]
                .into_iter()
                .filter_map(|k| std::env::var(k).ok()),
            )
            .filter(|s| !s.is_empty())
            .collect();
        Ok(Arc::new(Self {
            id: id.into(),
            game_id,
            actors,
            secrets,
            writer: Mutex::new(Writer { files, seq: 0 }),
            inbox_cursor: Mutex::new(0),
            failed: AtomicBool::new(false),
        }))
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    pub fn write(&self, actor: &str, mut record: Value) {
        if self.failed() {
            return;
        }
        sanitize(&mut record, &self.secrets);
        let mut writer = self.writer.lock().unwrap();
        writer.seq += 1;
        record["seq"] = json!(writer.seq);
        record["ts_unix_ms"] = json!(results_log::now_unix_ms());
        record["run_id"] = json!(self.id);
        record["game_id"] = json!(self.game_id);
        record["actor"] = json!(actor);
        record["v"] = json!(1);
        let mut line = record.to_string();
        line.push('\n');
        if writer
            .files
            .get_mut(actor)
            .is_none_or(|f| f.write_all(line.as_bytes()).is_err())
        {
            self.failed.store(true, Ordering::Relaxed);
            crate::dlog!("Trajectory write failed for {}", self.id);
        }
    }
}

impl Lane {
    pub fn event(&self, record: Value) {
        self.0.write(&self.1, record)
    }

    pub fn chat(&self, game_id: u64, wake: &str, mut record: Value) -> bool {
        if game_id != self.0.game_id
            || !matches!(
                record["event"].as_str(),
                Some("chat_request" | "chat_response")
            )
        {
            return false;
        }
        record["wake_id"] = json!(wake);
        self.event(record);
        true
    }

    pub fn stream(&self, backend: Backend, line: &str) {
        let Ok(mut v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let kind = &v["type"];
        let payload = match (backend, kind.as_str()) {
            (Backend::Claude, Some("assistant" | "user")) => {
                if let Some(blocks) = v["message"]["content"].as_array_mut() {
                    blocks.retain(|b| b["type"] != "redacted_thinking");
                }
                v["message"].take()
            }
            (Backend::Claude, Some("result")) => {
                json!({"result":v["result"],"usage":v["usage"],"is_error":v["is_error"],"subtype":v["subtype"]})
            }
            (
                Backend::Grok,
                Some("text" | "thought" | "tool_use" | "tool_result" | "end" | "max_turns_reached"),
            ) => json!({"data":v["data"],"name":v["name"],"usage":v["usage"]}),
            _ => return,
        };
        self.event(json!({"event":"cli_stream","type":v["type"],"payload":payload}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        game::{Game, RoleAssignment, SeatId, StartOpts},
        harness::{
            agents::AgentRole,
            socket::{SocketClient, SocketServer},
        },
        mcp_server,
        roles::Character,
    };
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn private_turns_survive_shutdown_without_observer_data() {
        let id = uuid::Uuid::new_v4().to_string();
        let root = std::env::temp_dir().join(format!("botc-trace-{id}"));
        let dir = root.join(&id);
        let mut lobby = Game::create((0..6).map(|i| format!("P{i}")).collect(), 42).unwrap();
        lobby
            .game
            .start_game(
                &lobby.host_token,
                StartOpts {
                    assignments: Some(vec![
                        RoleAssignment::drunk(SeatId(0), Character::Empath).unwrap(),
                        RoleAssignment::normal(SeatId(1), Character::Soldier),
                        RoleAssignment::normal(SeatId(2), Character::Chef),
                        RoleAssignment::normal(SeatId(3), Character::Poisoner),
                        RoleAssignment::normal(SeatId(4), Character::Imp),
                        RoleAssignment::normal(SeatId(5), Character::Monk),
                    ]),
                    ..Default::default()
                },
            )
            .unwrap();
        let store = mcp_server::new_shared_store();
        let gid = store.lock().unwrap().insert(lobby.game);
        let agents: Vec<_> = lobby
            .player_tokens
            .iter()
            .enumerate()
            .map(|(i, t)| AgentConfig {
                role: AgentRole::Player {
                    seat: SeatId(i as u8),
                },
                display_name: format!("P{i}"),
                token: t.as_str().to_owned(),
                game_id: gid.0,
                backend: Backend::OpenRouter,
                model: "test".into(),
            })
            .collect();
        let host = lobby.host_token.as_str();
        let token = &agents[0].token;
        let run = Run::create(&root, &id, gid.0, host, &agents).unwrap();
        *ACTIVE.lock().unwrap() = Arc::downgrade(&run);
        {
            let st = store.lock().unwrap();
            let g = st.get(gid).unwrap();
            results_log::log_game_start(&id, gid.0, g, &agents, 42, "random");
            let cursor = results_log::drain_public_events(&id, gid.0, g, &agents, 0);
            results_log::drain_public_events(&id, gid.0, g, &agents, cursor);
        }
        let server = SocketServer::start(store.clone(), root.join("test.sock")).unwrap();
        let mut client = SocketClient::connect(server.path()).unwrap();
        let state = client
            .call_tool(
                "get_private_state",
                json!({"game_id":gid.0,"player_token":token}),
            )
            .unwrap();
        assert_eq!(state["structuredContent"]["character_label"], "Empath");
        let request = json!({"event":"chat_request","id":"one","request":{"messages":[{"content":"x".repeat(50000)}]}});
        assert!(client
            .trace_chat("bogus", gid.0, "wake", request.clone())
            .is_err());
        assert!(client
            .trace_chat(token, gid.0 + 1, "wake", request.clone())
            .is_err());
        client.trace_chat(token, gid.0, "wake", request).unwrap();
        client
            .trace_chat(
                token,
                gid.0,
                "wake",
                json!({
                    "event":"chat_response","id":"one",
                    "response":{"content":"private_guess"},"reasoning":format!("secret {host}")
                }),
            )
            .unwrap();
        actor(&agents[1].token).unwrap().stream(
            Backend::Claude,
            &json!({
                "type":"assistant","message":{"content":[
                    {"type":"thinking","thinking":"seat_one","signature":"sealed"},
                    {"type":"redacted_thinking","data":"ciphertext"}
                ]}
            })
            .to_string(),
        );
        let mut grok = agents[2].clone();
        grok.backend = Backend::Grok;
        let bin = root.join("mock-grok");
        fs::write(
            &bin,
            r#"#!/bin/sh
echo '{"type":"text","data":"synthetic_move"}'
echo '{"type":"end"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let cfg = crate::harness::agents::HarnessConfig {
            work_root: root.join("work"),
            grok_bin: bin,
            ..Default::default()
        };
        let mut pool = crate::harness::agents::AgentPool::prepare(&cfg, vec![grok]).unwrap();
        pool.kickoff_all(6).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while *pool.agents[0].running.lock().unwrap() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        pool.stop_all();
        assert!(!cfg.work_root.exists());
        results_log::log_game_abort(
            &id,
            gid.0,
            store.lock().unwrap().get(gid),
            &agents,
            "test",
            &[],
        );
        drop(client);
        server.stop();
        assert!(!run.failed());
        drop(run);
        assert!(actor(token).is_none());
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let mut seq = Vec::new();
        for file in fs::read_dir(&dir).unwrap() {
            let path = file.unwrap().path();
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let raw = fs::read_to_string(&path).unwrap();
            assert!(
                !raw.contains(host)
                    && !raw.contains(token)
                    && !raw.contains("sealed")
                    && !raw.contains("ciphertext")
            );
            let rows: Vec<Value> = raw
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            seq.extend(rows.iter().map(|r| r["seq"].as_u64().unwrap()));
            let actor = path.file_stem().unwrap().to_str().unwrap();
            assert_eq!(raw.contains("private_guess"), actor == "P0");
            assert_eq!(raw.contains("seat_one"), actor == "P1");
            assert_eq!(raw.contains("synthetic_move"), actor == "P2");
            if actor == "P2" {
                assert!(raw.contains("session_start") && raw.contains("session_end"));
                assert!(raw.contains("get_private_state") && !raw.contains("get_host_state"));
            }
            assert_eq!(raw.contains("true_character"), actor == "game");
            if actor == "game" {
                assert!(
                    raw.contains("game_start")
                        && raw.contains("game_abort")
                        && raw.contains("Drunk")
                );
            }
            if actor == "P0" {
                assert_eq!(
                    rows.iter()
                        .filter(|r| r["data"]["type"] == "you_are")
                        .count(),
                    1
                );
                assert!(rows.iter().any(|r| r["result"] == state));
                assert_eq!(rows.iter().filter(|r| r["wake_id"] == "wake").count(), 2);
                assert!(raw.contains(&"x".repeat(50000)));
            }
        }
        seq.sort();
        assert_eq!(seq, (1..=seq.len() as u64).collect::<Vec<_>>());
        fs::remove_dir_all(root).unwrap();
    }
}
