#![cfg(unix)]

use botc_mcp::{
    game::SeatId,
    harness::agents::{AgentConfig, AgentPool, AgentRole, Backend, HarnessConfig},
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::Command,
    time::{Duration, Instant},
};

#[test]
fn subscription_refresh_is_shared() {
    if let Some(root) = std::env::var_os("BOTC_TEST_FAKE_CLAUDE") {
        return fake_claude_pool(std::path::Path::new(&root));
    }
    let root = std::env::temp_dir().join(format!("botc-claude-test-{}", uuid::Uuid::new_v4()));
    let profile = root.join("custom-profile");
    fs::create_dir_all(&profile).unwrap();
    let result = Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &root)
        .env("CLAUDE_CONFIG_DIR", &profile)
        .env("BOTC_TEST_FAKE_CLAUDE", &root)
        .args(["--exact", "subscription_refresh_is_shared", "--nocapture"])
        .output()
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn fake_claude_pool(root: &std::path::Path) {
    let profile = root.join("custom-profile");
    assert_eq!(std::env::var_os("CLAUDE_CONFIG_DIR").unwrap(), profile);
    let credentials = profile.join(".credentials.json");
    let expired = r#"{"claudeAiOauth":{"accessToken":"old","refreshToken":"rotate-once","expiresAt":1,"scopes":["user:profile","user:inference"]}}"#;
    let bin = root.join("claude");
    fs::write(
        &bin,
        r#"#!/bin/sh
set -eu
if [ "$1" = auth ]; then
    echo refresh >> calls
    test "$*" = "auth login --claudeai"
    test "$CLAUDE_CODE_OAUTH_REFRESH_TOKEN" = rotate-once
    test "$CLAUDE_CODE_OAUTH_SCOPES" = "user:profile user:inference"
    if [ -e reject ]; then echo rotate-once >&2; exit 1; fi
    if [ -e unchanged ]; then exit 0; fi
    echo '{"claudeAiOauth":{"accessToken":"current","expiresAt":4102444800000}}' > .credentials.json
    exit 0
fi
cat >/dev/null
test "$CLAUDE_CODE_OAUTH_TOKEN" = current
test -z "${CLAUDE_CODE_OAUTH_REFRESH_TOKEN+x}"
test -z "${CLAUDE_CODE_OAUTH_SCOPES+x}"
test "$CLAUDE_CONFIG_DIR" = "$PWD/.claude"
test ! -e "$CLAUDE_CONFIG_DIR/.credentials.json"
case "$*" in *current*|*rotate-once*) exit 1;; esac
echo seat >> runs
"#,
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = HarnessConfig {
        claude_bin: bin,
        work_root: root.join("game"),
        ..Default::default()
    };
    let prepare = || {
        AgentPool::prepare(
            &cfg,
            (0..4)
                .map(|i| AgentConfig {
                    backend: Backend::Claude,
                    role: AgentRole::Player { seat: SeatId(i) },
                    display_name: format!("P{i}"),
                    model: "test".into(),
                    token: "seat-token".into(),
                    game_id: 1,
                })
                .collect(),
        )
    };
    let calls = || {
        fs::read_to_string(profile.join("calls"))
            .unwrap()
            .lines()
            .count()
    };
    assert!(prepare().is_err());
    fs::write(&credentials, expired).unwrap();
    for marker in ["reject", "unchanged"] {
        fs::write(profile.join(marker), "").unwrap();
        let error = prepare().err().unwrap().to_string();
        assert!(error.contains("claude auth login") && !error.contains("rotate-once"));
        assert!(!cfg.work_root.exists());
        fs::remove_file(profile.join(marker)).unwrap();
    }
    let guard = fs::File::open(&profile).unwrap();
    guard.lock().unwrap();
    assert!(prepare()
        .err()
        .unwrap()
        .to_string()
        .contains("Another harness"));
    drop(guard);
    let mut pool = prepare().unwrap();
    assert_eq!(calls(), 3);
    let verify = |pool: &AgentPool, n: usize| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while pool.agents.iter().any(|a| *a.running.lock().unwrap()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        for a in &pool.agents {
            assert_eq!(
                fs::read_to_string(a.workdir.join("runs"))
                    .unwrap()
                    .lines()
                    .count(),
                n
            );
        }
    };
    assert_eq!(pool.kickoff_all(4).unwrap(), 4);
    verify(&pool, 1);
    assert_eq!(calls(), 3);
    fs::write(&credentials, expired).unwrap();
    assert_eq!(pool.ensure_alive().respawned, 4);
    verify(&pool, 2);
    assert_eq!(calls(), 4);
    fs::write(&credentials, expired).unwrap();
    fs::write(profile.join("reject"), "").unwrap();
    assert_eq!(pool.ensure_alive().errors.len(), 4);
    assert_eq!(calls(), 5);
}
