use super::*;
use botc_mcp::harness::prompts;
use std::cell::RefCell;

fn completion(content: &str) -> Value {
    json!({"choices":[{"message":{"content":content}}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}})
}

fn wake(id: &str, kind: &str) -> Value {
    json!({"status":"wake","wake_id":id,"kind":kind,"prompt":"Make your scheduled action."})
}

#[test]
fn schema_filters_credentials_and_player_denials() {
    let tools = tool_descriptors(false);
    assert!(!tools.iter().any(|t| t["name"] == "get_host_state"));
    assert!(!tools.iter().any(|t| t["name"] == "await_turn"));
    let say = tools.iter().find(|t| t["name"] == "say").unwrap();
    assert_eq!(say["inputSchema"]["required"], json!(["text"]));
    for field in BOUND_FIELDS {
        assert!(say["inputSchema"]["properties"].get(*field).is_none());
    }
    assert!(tool_descriptors(true)
        .iter()
        .any(|t| t["name"] == "host_decide"));
}

#[test]
fn kickoff_keeps_strategy_and_removes_cli_directions() {
    let kickoff = prompts::player_kickoff("P0", botc_mcp::game::SeatId(0), 42, 5);
    let text = system_prompt(false, &kickoff, &tool_descriptors(false));
    assert!(text.contains("Anyone may lie"));
    assert!(!text.contains("ToolSearch"));
    assert!(!text.contains("Never write the call out"));
    assert!(!kickoff_context(&prompts::reconnect_await_loop("P0", 42)).contains("await_turn"));
}

#[test]
fn awake_actions_use_only_allowed_tools_and_retain_private_context() {
    let calls = RefCell::new(Vec::new());
    let mut wakes = VecDeque::from([
        json!({"status":"idle"}),
        wake("first", "night_action"),
        json!({"status":"idle"}),
        wake("second", "discuss"),
        json!({"status":"game_over"}),
    ]);
    let mut call = |name: &str, arguments: Value| {
        calls.borrow_mut().push((name.to_owned(), arguments));
        match name {
            "await_turn" => Ok(wakes.pop_front().unwrap()),
            "get_private_state" => {
                Ok(json!({"character_label":"Empath","private_messages_since":["1 evil neighbor"]}))
            }
            "get_character_rules" => Ok(json!({"text":"Empath role sheet"})),
            "get_public_log" => Ok(json!({"events":["earlier public claim"]})),
            "night_action" | "say" | "update_role_guesses" => Ok(json!({"ok":true})),
            _ => panic!("unexpected tool {name}"),
        }
    };
    let mut count = 0;
    let mut complete = |_: &Value, _: &Value, messages: &[Value], _: &mut dyn Write| {
        let user = messages[1]["content"].as_str().unwrap();
        assert!(user.contains("1 evil neighbor"));
        assert!(user.contains("Empath role sheet"));
        let response = match count {
            0 => {
                assert!(user.contains("earlier public claim"));
                completion("not json")
            }
            1 => {
                assert!(user.contains("Return one JSON object"));
                completion(r#"{"tool":"get_host_state","arguments":{}}"#)
            }
            2 => {
                assert!(user.contains("Tool unavailable"));
                completion(
                    r#"{"tool":"night_action","arguments":{"payload":{"ack":true},"token":"bogus","game_id":99},"guess_updates":[{"seat":2,"role":"Monk","confidence":"low"}],"notes":"hold role claim"}"#,
                )
            }
            3 => {
                assert!(user.contains("hold role claim"));
                completion(r#"{"tool":"say","arguments":{"text":"Let's talk."}}"#)
            }
            _ => panic!("unexpected inference"),
        };
        count += 1;
        Ok(response)
    };
    let mut output = Vec::new();
    game_loop(false, "", &mut call, &mut complete, &mut output).unwrap();
    assert_eq!(count, 4);
    let calls = calls.into_inner();
    assert!(calls.windows(2).any(|pair| pair[0]
        == (
            "update_role_guesses".into(),
            json!({"updates":[{"seat":2,"role":"Monk","confidence":"low"}]})
        )
        && pair[1].0 == "night_action"));
    assert!(calls.contains(&("night_action".into(), json!({"payload":{"ack":true}}))));
    assert_eq!(
        calls
            .iter()
            .filter(|(name, _)| name == "get_character_rules")
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|(name, _)| name == "get_private_state")
            .count(),
        4
    );
    assert!(!calls.iter().any(|(name, _)| name == "get_host_state"));
    let events: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let usage: Vec<_> = events.iter().filter(|e| e["type"] == "usage").collect();
    assert_eq!(usage.len(), 4);
    assert_eq!(usage[0]["usage"]["total_tokens"], 15);
    assert_eq!(events[0]["text"], "Waiting for turn");
    assert!(events.iter().any(|e| e["text"] == "Invalid action format"));
    assert!(events.iter().any(|e| e["text"] == "Tool call rejected"));
    assert_eq!(events.last().unwrap()["type"], "text");
}

#[test]
fn fatal_api_error_stops_without_retry() {
    let mut call = |name: &str, _: Value| {
        if name == "await_turn" {
            Ok(wake("first", "discuss"))
        } else {
            Ok(json!({}))
        }
    };
    let mut complete =
        |_: &Value, _: &Value, _: &[Value], _: &mut dyn Write| Err("API failure".into());
    let mut output = Vec::new();
    assert_eq!(
        game_loop(false, "", &mut call, &mut complete, &mut output),
        Err("API failure".into())
    );
    let output = String::from_utf8(output).unwrap();
    assert_eq!(output.matches("Requesting action").count(), 1);
    assert!(!output.contains("usage"));
}

#[test]
fn repeated_invalid_responses_are_bounded() {
    let mut call = |name: &str, _: Value| {
        if name == "await_turn" {
            Ok(wake("same", "discuss"))
        } else {
            Ok(json!({}))
        }
    };
    let mut count = 0;
    let mut complete = |_: &Value, _: &Value, _: &[Value], _: &mut dyn Write| {
        count += 1;
        Ok(completion("invalid"))
    };
    let mut output = Vec::new();
    assert!(game_loop(false, "", &mut call, &mut complete, &mut output).is_err());
    assert_eq!(count, 3 * MAX_INVALID);
}

#[test]
fn expired_nomination_returns_to_waiting_without_retrying_or_exiting() {
    for timing in ["before_retry", "during_request", "at_dispatch"] {
        let mut wakes = VecDeque::from([
            wake("old", "nominate"),
            wake("new", "night_action"),
            json!({"status":"game_over"}),
        ]);
        let mut reads = 0;
        let mut actions = Vec::new();
        let mut call = |name: &str, _: Value| match name {
            "await_turn" => Ok(wakes.pop_front().unwrap()),
            "get_public_log" => Ok(json!({})),
            "get_private_state" => {
                reads += 1;
                if timing == "before_retry" && reads == 2 {
                    return Err(STALE_WAKE.into());
                }
                Ok(json!({"snapshot":reads}))
            }
            "nominate" if timing == "at_dispatch" => Err(STALE_WAKE.into()),
            "night_action" => {
                actions.push(name.to_owned());
                Ok(json!({}))
            }
            other => panic!("stale action {other}"),
        };
        let mut requests = Vec::new();
        let mut complete = |wake: &Value, _: &Value, messages: &[Value], _: &mut dyn Write| {
            let id = wake["wake_id"].as_str().unwrap();
            requests.push(id.to_owned());
            if id == "new" {
                let prompt = messages[1]["content"].as_str().unwrap();
                assert!(!prompt.contains("stale notes"));
                assert!(!prompt.contains(STALE_WAKE));
                return Ok(completion(r#"{"tool":"night_action","arguments":{}}"#));
            }
            match timing {
                "before_retry" => Ok(completion("invalid")),
                "during_request" => Err(STALE_WAKE.into()),
                _ => Ok(completion(
                    r#"{"tool":"nominate","arguments":{"target":1},"notes":"stale notes"}"#,
                )),
            }
        };
        let mut output = vec![];
        game_loop(false, "", &mut call, &mut complete, &mut output).unwrap();
        assert_eq!(requests, ["old", "new"]);
        assert_eq!(actions, ["night_action"]);
        assert_eq!(
            String::from_utf8(output)
                .unwrap()
                .matches("Turn expired")
                .count(),
            1
        );
    }
}
