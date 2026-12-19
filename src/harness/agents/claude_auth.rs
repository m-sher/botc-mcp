//! The harness refreshes stored Claude Code logins and passes the access token to seats.

use serde::Deserialize;
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const LOGIN: &str = "Claude sign-in required. Run claude auth login --claudeai, then retry.";
const ACCESS: &str = "CLAUDE_CODE_OAUTH_TOKEN";
const REFRESH: &str = "CLAUDE_CODE_OAUTH_REFRESH_TOKEN";
const SCOPES: &str = "CLAUDE_CODE_OAUTH_SCOPES";

pub(super) fn config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".claude")))
}

#[derive(Deserialize)]
struct Stored {
    #[serde(rename = "claudeAiOauth")]
    login: Login,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Login {
    access_token: String,
    expires_at: u64,
    refresh_token: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, LOGIN)
}

fn read(dir: &Path) -> io::Result<Login> {
    let bytes = fs::read(dir.join(".credentials.json")).map_err(|_| denied())?;
    let stored: Stored = serde_json::from_slice(&bytes).map_err(|_| denied())?;
    Ok(stored.login)
}

fn fresh(login: &Login) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    !login.access_token.trim().is_empty() && u128::from(login.expires_at) > now + 300_000
}

fn exchange(bin: &Path, dir: &Path, login: &Login) -> io::Result<()> {
    let token = login
        .refresh_token
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(denied)?;
    if login.scopes.is_empty() {
        return Err(denied());
    }
    // Delegate exchange and credential storage to Claude Code.
    let mut child = Command::new(bin)
        .args(["auth", "login", "--claudeai"])
        .current_dir(dir)
        .env("CLAUDE_CONFIG_DIR", dir)
        .env(REFRESH, token)
        .env(SCOPES, login.scopes.join(" "))
        .env_remove(ACCESS)
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("ANTHROPIC_BASE_URL")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| io::Error::other("Cannot start Claude Code to refresh sign-in"))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err(denied()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Claude sign-in refresh timed out. Check the connection and retry.",
                ));
            }
        }
    }
}

pub(super) fn clear_oauth(cmd: &mut Command) {
    cmd.env_remove(ACCESS)
        .env_remove(REFRESH)
        .env_remove(SCOPES);
}

#[derive(Default)]
pub(super) struct Auth {
    dir: Option<PathBuf>,
    retry_after: Option<Instant>,
}

impl Auth {
    pub(super) fn prepare(bin: &Path) -> io::Result<Self> {
        if ["ANTHROPIC_API_KEY", ACCESS]
            .iter()
            .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
        {
            return Ok(Self::default());
        }
        let dir = config_dir()
            .and_then(|d| d.canonicalize().ok())
            .ok_or_else(denied)?;
        let mut auth = Self {
            dir: Some(dir),
            retry_after: None,
        };
        auth.access(bin)?;
        Ok(auth)
    }
    fn access(&mut self, bin: &Path) -> io::Result<Option<String>> {
        let Some(dir) = &self.dir else {
            return Ok(None);
        };
        let login = read(dir)?;
        if fresh(&login) {
            self.retry_after = None;
            return Ok(Some(login.access_token));
        }
        if self
            .retry_after
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            return Err(denied());
        }
        // Lock the directory because the login command can replace the credential file.
        let guard = fs::File::open(dir)?;
        guard.try_lock().map_err(|_| {
            io::Error::other("Another harness is refreshing Claude. Retry shortly.")
        })?;
        let mut login = read(dir)?;
        if !fresh(&login) {
            self.retry_after = Some(Instant::now() + Duration::from_secs(30));
            exchange(bin, dir, &login)?;
            login = read(dir)?;
            if !fresh(&login) {
                return Err(denied());
            }
        }
        self.retry_after = None;
        Ok(Some(login.access_token))
    }
    pub(super) fn apply(&mut self, bin: &Path, command: &mut Command) -> io::Result<()> {
        command.env_remove(REFRESH).env_remove(SCOPES);
        if let Some(access) = self.access(bin)? {
            command.env(ACCESS, access);
        }
        Ok(())
    }
}
