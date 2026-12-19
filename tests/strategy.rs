use botc_mcp::game::{DayStage, Game, Phase, SeatId};
use botc_mcp::harness::{results_log, strategy, AgentConfig, AgentRole, Backend};
use std::{fs, process::Command};

#[test]
fn review_uses_public_speech_at_event_time_and_counts_each_statement_once() {
    let root = std::env::temp_dir().join(format!("botc-strategy-{}", uuid::Uuid::new_v4()));
    let path = root.join("test.jsonl");
    std::env::set_var("BOTC_RESULTS_LOG", &path);
    results_log::init();
    let mut game = Game::create((0..5).map(|i| format!("P{i}")).collect(), 42)
        .unwrap()
        .game;
    let agents: Vec<_> = [Backend::Grok, Backend::Claude]
        .into_iter()
        .enumerate()
        .map(|(i, backend)| AgentConfig {
            role: AgentRole::Player {
                seat: SeatId(i as u8),
            },
            backend,
            model: "same".into(),
            token: "secret-token".into(),
            game_id: 1,
            display_name: format!("P{i}"),
        })
        .collect();
    game.seats[0].true_character = Some(botc_mcp::roles::Character::Monk);
    game.seats[1].true_character = Some(botc_mcp::roles::Character::Imp);
    results_log::log_game_start("run-a", 1, &game, &agents, 42, "host_first");
    game.phase = Phase::Day {
        day: 1,
        stage: DayStage::Discussion,
    };
    game.say(
        SeatId(0),
        "Washerwoman info comes before the Poisoner on the first night.".into(),
        None,
    )
    .unwrap();
    game.say(
        SeatId(1),
        "P0 got the rules wrong. P0 is evil.".into(),
        Some(SeatId(0)),
    )
    .unwrap();
    game.phase = Phase::Day {
        day: 1,
        stage: DayStage::Nominations,
    };
    game.say(
        SeatId(1),
        "P0 made a false rules claim. My vote goes on P0.".into(),
        None,
    )
    .unwrap();
    let last = results_log::drain_public_events("run-a", 1, &game, &agents, 0);
    results_log::drain_public_events("run-a", 1, &game, &agents, last);
    assert!(!fs::read_to_string(&path)
        .unwrap()
        .contains("P0 got the rules wrong"));
    let log = strategy::log_path(&path);
    let data = fs::read_to_string(&log).unwrap();
    assert!(!data.contains("secret-token"));
    let rows: Vec<strategy::Statement> = data
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].phase["stage"], "Discussion");
    assert_eq!(rows[1].to, Some(0));
    assert_eq!(rows[1].flags[0].tag, "evil_frames_good_over_rules_error");
    assert_eq!(rows[2].phase["stage"], "Nominations");
    fs::write(&log, data.repeat(2)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_botc-strategies"))
        .args(["--context", "--model", "claude:same"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(report.contains("Washerwoman info comes before the Poisoner on the first night."));
    assert!(report.contains("claude:same   Cases 1   Flagged statements 2/2"));
    assert_eq!(rows[1].flags[0].target, 0);
    assert_eq!(
        report
            .matches("[evil_frames_good_over_rules_error]")
            .count(),
        2
    );
    assert!(report.contains("Poisoner acts before Washerwoman"));
    let ledger = Command::new(env!("CARGO_BIN_EXE_botc-strategies"))
        .args(["--ledger", "--tag", "evil_frames_good_over_rules_error"])
        .output()
        .unwrap();
    assert!(ledger.status.success());
    let case: serde_json::Value = serde_json::from_slice(&ledger.stdout).unwrap();
    assert_eq!(case["model"], "claude:same");
    assert_eq!(case["source"]["seat"], 0);
    assert_eq!(case["statements"].as_array().unwrap().len(), 2);
    assert_eq!(case["status"], "candidate");
    for text in [
        "P0 is evil because they barely spoke.",
        "I suspect P0 for staying quiet.",
    ] {
        game.say(SeatId(1), text.into(), None).unwrap();
    }
    results_log::drain_public_events("run-a", 1, &game, &agents, last);
    let output = Command::new(env!("CARGO_BIN_EXE_botc-strategies"))
        .args(["--ledger", "--tag", "evil_attacks_low_participation"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let case: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(case["source"]["seat"], 1);
    assert_eq!(case["target"], 0);
    assert_eq!(case["target_team"], "Good");
    assert_eq!(case["statements"].as_array().unwrap().len(), 2);
    fs::remove_dir_all(root).unwrap();
}
