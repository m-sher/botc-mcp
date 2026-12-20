use super::*;
use botc_mcp::game::{Game, RoleAssignment, SeatId, StartOpts, Winner};
use botc_mcp::harness::{
    action_log::ActionLog, prompts, socket::SocketServer, wake::WakeCoordinator,
};
use botc_mcp::roles::Character;
use std::cell::RefCell;
use std::sync::{mpsc, Arc};

#[test]
fn scripted_openrouter_table_plays_through_the_socket_to_a_win() {
    play(false);
}

#[test]
fn scripted_benchmark_plays_without_a_model_host() {
    play(true);
}

fn play(engine: bool) {
    use Character::*;
    let names = (0..5).map(|i| format!("P{i}")).collect();
    let lobby = Game::create_with_salt(names, 123, 0).unwrap();
    let mut game = lobby.game;
    let assignments = vec![
        RoleAssignment::drunk(SeatId(0), FortuneTeller).unwrap(),
        RoleAssignment::normal(SeatId(1), Imp),
        RoleAssignment::normal(SeatId(2), Baron),
        RoleAssignment::normal(SeatId(3), Soldier),
        RoleAssignment::normal(SeatId(4), Virgin),
    ];
    game.start_game(
        &lobby.host_token,
        StartOpts {
            assignments: Some(assignments),
            st_choice_mode: if engine {
                botc_mcp::game::StChoiceMode::Random
            } else {
                Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let store = mcp_server::new_shared_store();
    let id = store.lock().unwrap().insert(game);
    let wake = Arc::new(WakeCoordinator::with_morning_guesses());
    wake.set_game_id(id.0);
    let path = std::env::temp_dir().join(format!("botc-or-{}.sock", uuid::Uuid::new_v4()));
    let server = SocketServer::start_with_log(
        store.clone(),
        wake.clone(),
        Arc::new(ActionLog::default()),
        &path,
    )
    .unwrap();
    let (send, recv) = mpsc::channel();
    let mut workers = vec![];
    for (i, token) in lobby
        .player_tokens
        .into_iter()
        .chain((!engine).then_some(lobby.host_token.clone()))
        .enumerate()
    {
        let mut client = SocketClient::connect(&path).unwrap();
        let mut probe = SocketClient::connect(&path).unwrap();
        let send = send.clone();
        workers.push(thread::spawn(move || {
            let host = i == 5;
            let kickoff = if host {
                prompts::host_kickoff(id.0, 5, "host_first")
            } else {
                prompts::player_kickoff(&format!("P{i}"), SeatId(i as u8), id.0, 5)
            };
            let kind = RefCell::new(String::new());
            let mut call = |name: &str, args: Value| {
                let value = proxy_call(&mut client, token.as_str(), Some(id.0), host, name, args)?;
                if name == "await_turn" {
                    *kind.borrow_mut() = value["kind"].as_str().unwrap_or_default().to_owned();
                }
                Ok(value)
            };
            let mut turns = 0;
            let mut nominated = false;
            let mut opened = false;
            let mut revised = false;
            let mut complete = |wake: &Value, _: &Value, messages: &[Value], out: &mut dyn Write| {
        let wake_id = wake["wake_id"].as_str().ok_or("missing wake id")?;
                assert!(probe.wake_current(token.as_str(), id.0, wake_id).unwrap());
                assert!(!probe.wake_current("invalid", id.0, wake_id).unwrap());
                assert!(!probe.wake_current(token.as_str(), id.0, "old-wake").unwrap());
                turns += 1;
                assert!(turns <= 12);
                let context = json!(messages).to_string();
                assert!(!context.contains(token.as_str()));
                if !host {
                    assert!(!context.contains("secret_salt"));
                    assert!(!context.contains("get_host_state"));
                }
                if i != 0 {
                    assert!(!context.contains("P3=Recluse (high)"));
                }
                let (tool, args) = match kind.borrow().as_str() {
                    "night_action" => {
                        assert_eq!(i, 0);
                        assert!(context.contains("Fortune Teller"));
                        assert!(!context.contains("true_character"));
                        ("night_action", json!({"payload": {"a": 1, "b": 2}}))
                    }
                    "host_decide" => {
                        assert!(host);
                        assert!(context.contains("target seats 1 and 2"));
                        ("skip_night_action", json!({}))
                    }
                    "host_end_day" if !opened => {
                        opened = true;
                        ("open_nominations", json!({}))
                    }
                    "host_end_day" => ("end_nominations", json!({})),
                    "morning_guesses" => {
                        assert!(!host);
                        writeln!(out, "PRIVATE_SUBMISSION").unwrap();
                        ("submit_role_guesses", json!({"day":1,"roles":["Mayor","Imp","Monk","Soldier","Virgin"]}))
                    },
                    "discuss" if i == 0 && !revised => {
                        revised = true;
                        ("update_role_guesses",json!({"updates":[{"seat":3,"role":"Recluse","confidence":"high"}]}))
                    }
                    "nominate" if i == 0 && !nominated => {
                        assert!(context.contains("P3=Recluse (high)"));
                        nominated = true;
                        ("nominate", json!({"target":1}))
                    }
                    "discuss" => ("say", json!({"text":"Pass."})),
                    "nominate" => ("say", json!({"text":"Pass."})),
                    "vote" => ("vote", json!({"nominee":1,"support":true})),
                    other => panic!("unexpected wake {other}"),
                };
                let action = json!({"tool":tool,"arguments":args});
                Ok(json!({"choices":[{"message":{"content":action.to_string()}}],"usage":{"total_tokens":42}}))
            };
            let mut output = Vec::new();
            let result = game_loop(host, &kickoff, &mut call, &mut complete, &mut output);
            send.send(result).unwrap();
            assert!(turns > 0);
            assert!(!String::from_utf8_lossy(&output).contains("PRIVATE_SUBMISSION"));
            assert_eq!(String::from_utf8(output).unwrap().matches("\"type\":\"usage\"").count(), turns);
        }));
    }
    drop(send);
    if engine {
        let log = ActionLog::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while store.lock().unwrap().get(id).unwrap().winner.is_none() {
            assert!(std::time::Instant::now() < deadline);
            assert_eq!(
                botc_mcp::harness::socket::engine_turn(
                    &store,
                    &wake,
                    &log,
                    lobby.host_token.as_str(),
                    id.0
                )
                .unwrap(),
                None
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    let completed = (0..workers.len()).try_for_each(|_| {
        recv.recv_timeout(Duration::from_secs(30))
            .map_err(|e| e.to_string())?
    });
    wake.stop();
    server.stop();
    for worker in workers {
        worker.join().unwrap();
    }
    completed.unwrap();
    assert_eq!(
        store.lock().unwrap().get(id).unwrap().winner,
        Some(Winner::Good)
    );
}
