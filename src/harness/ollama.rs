//! Local-only inference for the token-bound chat runner.

use super::pacing;

use super::openrouter::{while_current, OnDelta};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::time::Duration;
use ureq::Agent;

const API: &str = "http://127.0.0.1:11434/api";
const OFFLINE: &str = "Cannot reach local Ollama. Start ollama serve on 127.0.0.1:11434.";

fn client(seconds: u64) -> Agent {
    Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(seconds)))
        .build()
        .into()
}

fn local(entry: &Value) -> bool {
    entry["remote_model"].is_null() && entry["remote_host"].is_null()
}

pub fn list_models() -> Result<Vec<String>, String> {
    let body: Value = client(2)
        .get(format!("{API}/tags"))
        .call()
        .map_err(|_| OFFLINE)?
        .body_mut()
        .read_json()
        .map_err(|_| "Invalid Ollama catalog")?;
    let mut names: Vec<String> = body["models"]
        .as_array()
        .ok_or("Missing Ollama catalog")?
        .iter()
        .filter(|m| local(m))
        .filter_map(|m| m["name"].as_str())
        .filter(|name| !name.is_empty() && !name.ends_with(":cloud") && !name.ends_with("-cloud"))
        .map(String::from)
        .collect();
    names.sort();
    Ok(names)
}

pub fn require_local(model: &str) -> Result<(), String> {
    if !list_models()?.iter().any(|name| name == model) {
        return Err(format!(
            "Ollama model {model} is not installed locally. Check ollama list."
        ));
    }
    let info: Value = client(5)
        .post(format!("{API}/show"))
        .send_json(json!({"model":model}))
        .map_err(|_| "Cannot inspect Ollama model")?
        .body_mut()
        .read_json()
        .map_err(|_| "Invalid Ollama model details")?;
    if !local(&info)
        || !info["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|v| v == "completion"))
    {
        return Err("Select a local Ollama text generation model.".into());
    }
    Ok(())
}

fn output_format(wake: &Value) -> Value {
    if let Some(tool) = wake["required_host_tool"].as_str() {
        return json!({"type":"object","required":["tool","arguments"],
            "properties":{"tool":{"const":tool},"arguments":{"const":{}}}});
    }
    if wake["kind"] != "morning_guesses" {
        return json!("json");
    }
    let count = &wake["player_count"];
    let names: Vec<_> = crate::tools::list_character_pool()
        .into_iter()
        .map(|c| c.name)
        .collect();
    json!({
        "type":"object", "required":["tool","arguments"],
        "properties":{
            "tool":{"const":"submit_role_guesses"},
            "arguments":{"type":"object","required":["day","roles","confidence"],
                "properties":{
                    "day":{"const":wake["day"]},
                    "roles":{"type":"array","minItems":count,"maxItems":count,
                        "items":{"type":"string","enum":names}},
                    "confidence":{"type":"array","minItems":count,"maxItems":count,
                        "items":{"type":"string","enum":["low","medium","high"]}}
                }
            }
        }
    })
}

pub fn request_body(model: &str, wake: &Value, messages: &[Value]) -> Value {
    json!({
        "model":model,"messages":messages,"stream":true,"think":false,"format":output_format(wake),
        "keep_alive":"30s",
        "options":{"num_ctx":24576, "num_batch":128, "num_predict":512}
    })
}

pub fn chat(
    model: &str,
    wake: &Value,
    messages: &[Value],
    on_delta: &mut OnDelta<'_>,
    mut is_current: impl FnMut() -> Result<bool, String> + Send,
) -> Result<Value, String> {
    let slot = pacing::Slot::reserve(&mut is_current, on_delta)?;
    let agent = client(110);
    let result = while_current(&agent, is_current, || {
        let mut response = agent
            .post(format!("{API}/chat"))
            .send_json(request_body(model, wake, messages))
            .map_err(|e| match e {
                ureq::Error::StatusCode(code) => format!(
                    "Ollama chat failed (HTTP {code}). Check the model and available memory."
                ),
                _ => OFFLINE.into(),
            })?;
        read_stream(BufReader::new(response.body_mut().as_reader()), on_delta)
    });
    slot.finish()?;
    result
}

fn read_stream(reader: impl BufRead, on_delta: &mut OnDelta<'_>) -> Result<Value, String> {
    let mut content = String::new();
    for line in reader.lines() {
        let line = line.map_err(|_| "Ollama stream interrupted")?;
        let part: Value = serde_json::from_str(&line).map_err(|_| "Invalid Ollama stream")?;
        if part.get("error").is_some() {
            return Err("Ollama generation failed".into());
        }
        if let Some(text) = part["message"]["content"]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            on_delta("delta", text)?;
            content.push_str(text);
        }
        if part["done"] == true {
            if part["done_reason"] == "length" || content.trim().is_empty() {
                return Err("Incomplete Ollama action".into());
            }
            return Ok(json!({"choices":[{"message":{"content":content}}],
                "usage":{"prompt_tokens":part["prompt_eval_count"],"completion_tokens":part["eval_count"]}}));
        }
    }
    Err("Ollama stream ended before completion".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_transitions_have_one_legal_action() {
        for tool in [
            "open_nominations",
            "end_nominations",
            "skip_night_action",
            "close_vote",
        ] {
            let format = output_format(&json!({"required_host_tool":tool}));
            assert_eq!(format["properties"]["tool"]["const"], tool);
            assert_eq!(format["properties"]["arguments"]["const"], json!({}));
        }
    }

    #[test]
    fn morning_schema_uses_public_pool_and_table_size() {
        let schema = output_format(&json!({"kind":"morning_guesses","player_count":8,"day":2}));
        let fields = &schema["properties"]["arguments"]["properties"];
        assert_eq!(fields["day"]["const"], 2);
        for key in ["roles", "confidence"] {
            assert_eq!(fields[key]["minItems"], 8);
            assert_eq!(fields[key]["maxItems"], 8);
        }
        assert!(fields["roles"]["items"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("Baron")));
        assert_eq!(output_format(&json!({"kind":"discuss"})), "json");
    }

    #[test]
    fn only_complete_actions_reach_the_runner() {
        let data = br#"{"message":{"content":"{"},"done":false}
{"message":{"content":"}"},"done":true,"prompt_eval_count":124,"eval_count":2}
"#;
        let mut shown = String::new();
        let result = read_stream(&data[..], &mut |kind, text| {
            assert_eq!(kind, "delta");
            shown.push_str(text);
            Ok(())
        })
        .unwrap();
        assert_eq!(shown, "{}");
        assert_eq!(result["choices"][0]["message"]["content"], shown);
        assert_eq!(result["usage"]["completion_tokens"], 2);
        for invalid in [
            r#"{"message":{"content":"{}"}}"#,
            r#"{"done":true,"done_reason":"length","message":{"content":"{}"}}"#,
            r#"{"error":"private"}"#,
        ] {
            assert!(!read_stream(invalid.as_bytes(), &mut |_, _| Ok(()))
                .unwrap_err()
                .contains("private"));
        }
    }
}
