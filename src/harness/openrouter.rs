//! OpenRouter's public chat catalog and authenticated text completions.

use super::wake::STALE_WAKE;
use clap::ValueEnum;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;
use ureq::Agent;

const API: &str = "https://openrouter.ai/api/v1";

fn client(timeout_secs: u64) -> Agent {
    Agent::config_builder()
        .timeout_resolve(Some(Duration::from_secs(5)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .max_redirects(0)
        .build()
        .into()
}

type Reply = ureq::http::Response<ureq::Body>;

fn checked(res: Result<Reply, ureq::Error>) -> Result<Reply, String> {
    let res = res.map_err(|err| match err {
        ureq::Error::StatusCode(code) => status_error(code),
        ureq::Error::Timeout(_) => "OpenRouter request timed out".into(),
        _ => "OpenRouter connection failed".into(),
    })?;
    if !res.status().is_success() {
        return Err(status_error(res.status().as_u16()));
    }
    Ok(res)
}

fn response(mut res: Reply) -> Result<Value, String> {
    let body: Value = res
        .body_mut()
        .read_json()
        .map_err(|_| "Invalid OpenRouter response")?;
    validate(&body)?;
    Ok(body)
}

// Provider errors can echo private messages. Only return local diagnostics.
fn validate(body: &Value) -> Result<(), String> {
    if !body["error"].is_null()
        || !body["choices"][0]["error"].is_null()
        || body["choices"][0]["finish_reason"] == "error"
    {
        return Err(body["error"]["code"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .map(status_error)
            .unwrap_or_else(|| "OpenRouter provider error".into()));
    }
    Ok(())
}

fn status_error(code: u16) -> String {
    let reason = match code {
        400 => "invalid request or context limit exceeded",
        401 => "check OPENROUTER_API_KEY",
        402 => "insufficient credits",
        403 => "access denied",
        404 => "no matching endpoint for this model",
        429 => "rate limit reached",
        _ => "request failed",
    };
    format!("OpenRouter {code}: {reason}")
}

pub fn list_models() -> Result<Vec<String>, String> {
    let body = response(checked(client(15).get(format!("{API}/models")).call())?)?;
    let ids = catalog(&body)?;
    if let Some(path) = super::benchmark::cache_file("prices.json") {
        let prices: std::collections::HashMap<_, _> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| {
                let price = |k: &str| {
                    m["pricing"][k]
                        .as_str()?
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && *v >= 0.)
                };
                Some((
                    format!("openrouter:{}", m["id"].as_str()?),
                    [
                        price("request").unwrap_or(0.),
                        price("prompt")?,
                        price("completion")?,
                    ],
                ))
            })
            .collect();
        let _ = std::fs::write(path, json!(prices).to_string());
    }
    Ok(ids)
}

fn catalog(body: &Value) -> Result<Vec<String>, String> {
    let mut ids: Vec<_> = body["data"]
        .as_array()
        .ok_or("Missing OpenRouter model list")?
        .iter()
        .filter_map(|m| m["id"].as_str())
        .filter(|id| !id.is_empty() && !id.chars().any(|c| c.is_control() || c.is_whitespace()))
        .map(str::to_owned)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Err("Empty OpenRouter model list".into());
    }
    Ok(ids)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Reasoning {
    #[default]
    Auto,
    Low,
    Medium,
    High,
    #[value(name = "1024")]
    Tokens1024,
    #[value(name = "2048")]
    Tokens2048,
    #[value(name = "4096")]
    Tokens4096,
    Off,
}

impl Reasoning {
    pub fn label(self) -> String {
        self.to_possible_value().unwrap().get_name().to_owned()
    }

    pub fn next_choice(self) -> Self {
        let choices = Self::value_variants();
        let index = choices.iter().position(|v| *v == self).unwrap();
        choices[(index + 1) % choices.len()]
    }

    fn parameters(self) -> Value {
        let mut params = json!({"exclude":false});
        match self {
            Self::Auto => {}
            Self::Off => params["enabled"] = json!(false),
            Self::Low | Self::Medium | Self::High => params["effort"] = json!(self.label()),
            Self::Tokens1024 => params["max_tokens"] = json!(1024),
            Self::Tokens2048 => params["max_tokens"] = json!(2048),
            Self::Tokens4096 => params["max_tokens"] = json!(4096),
        }
        params
    }
}

pub type OnDelta<'a> = dyn FnMut(&str, &str) -> Result<(), String> + 'a;

pub fn request_body(model: &str, messages: &[Value], reasoning: Reasoning) -> Value {
    json!({"model": model, "messages": messages, "stream": true, "reasoning": reasoning.parameters()})
}

pub fn chat(
    model: &str,
    api_key: &str,
    messages: &[Value],
    reasoning: Reasoning,
    on_delta: &mut OnDelta<'_>,
    is_current: impl FnMut() -> Result<bool, String> + Send,
) -> Result<Value, String> {
    let agent = client(110);
    while_current(&agent, is_current, || {
        complete(&agent, API, model, api_key, messages, reasoning, on_delta)
    })
}

// Each completion owns its HTTP agent. Shutdown interrupts even a silent response.
pub(super) fn while_current(
    agent: &Agent,
    mut is_current: impl FnMut() -> Result<bool, String> + Send,
    request: impl FnOnce() -> Result<Value, String>,
) -> Result<Value, String> {
    use std::sync::mpsc::{self, RecvTimeoutError};
    if !is_current()? {
        return Err(STALE_WAKE.into());
    }
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel();
        let cancel = agent.clone();
        let watcher = scope.spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = wait.recv_timeout(Duration::from_millis(500))
            {
                match is_current() {
                    Ok(true) => continue,
                    result => {
                        cancel.shutdown();
                        return result;
                    }
                }
            }
            Ok(true)
        });
        let response = request();
        let _ = done.send(());
        if !watcher.join().map_err(|_| "Turn watcher stopped")?? {
            return Err(STALE_WAKE.into());
        }
        response
    })
}

fn complete(
    agent: &Agent,
    base: &str,
    model: &str,
    api_key: &str,
    messages: &[Value],
    reasoning: Reasoning,
    on_delta: &mut OnDelta<'_>,
) -> Result<Value, String> {
    if api_key.trim().is_empty() {
        return Err("Set OPENROUTER_API_KEY to use OpenRouter".into());
    }
    if model.trim().is_empty() {
        return Err("Select an OpenRouter model".into());
    }
    // Plain chat also works on endpoints without native function calling.
    let mut res = checked(
        agent
            .post(format!("{base}/chat/completions"))
            .header("Authorization", format!("Bearer {}", api_key.trim()))
            .send_json(request_body(model, messages, reasoning)),
    )?;
    if res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.starts_with("text/event-stream"))
    {
        return read_stream(res.body_mut().as_reader(), on_delta);
    }
    let body = response(res)?;
    display(&body["choices"][0]["message"], on_delta)?;
    Ok(body)
}

fn display(message: &Value, on_delta: &mut OnDelta<'_>) -> Result<(), String> {
    if let Some(text) = message["reasoning"].as_str().filter(|s| !s.is_empty()) {
        on_delta("thought", text)?;
    } else if let Some(details) = message["reasoning_details"].as_array() {
        for detail in details {
            let field = match detail["type"].as_str() {
                Some("reasoning.text") => "text",
                Some("reasoning.summary") => "summary",
                _ => continue,
            };
            if let Some(text) = detail[field].as_str().filter(|s| !s.is_empty()) {
                on_delta("thought", text)?;
            }
        }
    }
    if let Some(text) = message["content"].as_str().filter(|s| !s.is_empty()) {
        on_delta("delta", text)?;
    }
    Ok(())
}

fn read_stream(reader: impl Read, on_delta: &mut OnDelta<'_>) -> Result<Value, String> {
    let mut content = String::new();
    let mut usage = Value::Null;
    let mut model = Value::Null;
    for line in BufReader::new(reader.take(10 * 1024 * 1024)).lines() {
        let line = line.map_err(|_| "OpenRouter stream interrupted")?;
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data == "[DONE]" {
            return Ok(
                json!({"choices":[{"message":{"content":content}}], "usage":usage,"model":model}),
            );
        }
        let chunk: Value =
            serde_json::from_str(data).map_err(|_| "Invalid OpenRouter stream event")?;
        validate(&chunk)?;
        if chunk["model"].is_string() {
            model = chunk["model"].clone();
        }
        let delta = &chunk["choices"][0]["delta"];
        display(delta, on_delta)?;
        if let Some(text) = delta["content"].as_str() {
            content.push_str(text);
        }
        if chunk["usage"].is_object() {
            usage = chunk["usage"].clone();
        }
    }
    Err("Incomplete OpenRouter stream".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[test]
    fn expiry_interrupts_silent_http_before_headers_and_mid_stream() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        for streaming in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let started = Arc::new(AtomicBool::new(false));
            let flag = started.clone();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(4)))
                    .unwrap();
                let mut headers = BufReader::new(&socket);
                let mut size = 0;
                for line in headers.by_ref().lines() {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                        size = n.parse().unwrap();
                    }
                }
                headers.read_exact(&mut vec![0; size]).unwrap();
                if streaming {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n").unwrap();
                }
                flag.store(true, Ordering::SeqCst);
                assert_eq!(socket.read(&mut [0]).unwrap(), 0);
            });
            let agent = Agent::config_builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(6)))
                .build()
                .into();
            let mut partial = String::new();
            let result = while_current(
                &agent,
                || Ok(!started.load(Ordering::SeqCst)),
                || {
                    complete(
                        &agent,
                        &url,
                        "provider/model",
                        "test-key",
                        &[],
                        Reasoning::Auto,
                        &mut |_, text| {
                            partial.push_str(text);
                            Ok(())
                        },
                    )
                },
            );
            server.join().unwrap();
            assert_eq!(result.unwrap_err(), STALE_WAKE);
            assert_eq!(partial, if streaming { "partial" } else { "" });
        }
    }

    #[test]
    fn reasoning_presets_round_trip_and_use_one_control() {
        let mut preset = Reasoning::default();
        for value in Reasoning::value_variants() {
            assert_eq!(*value, preset);
            assert_eq!(Reasoning::from_str(&preset.label(), false).unwrap(), preset);
            let params = preset.parameters();
            assert_eq!(params["exclude"], false);
            match preset {
                Reasoning::Auto => assert_eq!(params, json!({"exclude":false})),
                Reasoning::Off => assert_eq!(params["enabled"], false),
                _ => {
                    assert_ne!(
                        params["max_tokens"].is_number(),
                        params["effort"].is_string()
                    );
                    assert_eq!(
                        params["max_tokens"]
                            .as_u64()
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| params["effort"].as_str().unwrap().into()),
                        preset.label()
                    );
                }
            }
            preset = preset.next_choice();
        }
        assert_eq!(preset, Reasoning::Auto);
    }

    #[test]
    fn readable_details_are_displayed_once_and_ciphertext_is_ignored() {
        let mut msg = json!({"reasoning_details":[
            {"type":"reasoning.text","text":"note"},
            {"type":"reasoning.encrypted","data":"ciphertext"},
            {"type":"reasoning.summary","summary":"summary"}
        ]});
        let mut seen = vec![];
        let mut emit = |kind: &str, text: &str| {
            seen.push(json!([kind, text]));
            Ok(())
        };
        display(&msg, &mut emit).unwrap();
        msg["reasoning"] = json!("combined");
        display(&msg, &mut emit).unwrap();
        assert_eq!(
            json!(seen),
            json!([
                ["thought", "note"],
                ["thought", "summary"],
                ["thought", "combined"]
            ])
        );
    }

    #[test]
    fn model_ids_preserve_variants_and_ignore_invalid_entries() {
        let body = json!({"data":[{"id":"lab/model:free"},{"id":"b/a"},{"id":"lab/model:free"},
            {"id":""},{"id":"bad\nvalue"},{}]});
        assert_eq!(catalog(&body).unwrap(), ["b/a", "lab/model:free"]);
        assert!(catalog(&json!({"data":[]})).is_err());
    }

    #[test]
    fn stream_displays_deltas_before_completion_and_keeps_usage() {
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            writer
                .write_all(
                    br#": keepalive

data: {"model":"provider/revision","choices":[{"delta":{"reasoning":"consider"}}]}

data: {"choices":[{"delta":{"content":"hel"}}]}

"#,
                )
                .unwrap();
            rx.recv_timeout(Duration::from_secs(3)).unwrap();
            writer
                .write_all(
                    br#"data: {"choices":[{"delta":{"content":"lo"}}]}

data: {"choices":[],"usage":{"total_tokens":21}}

data: [DONE]

"#,
                )
                .unwrap();
        });
        let mut events = Vec::new();
        let result = read_stream(reader, &mut |kind, text| {
            events.push((kind.to_owned(), text.to_owned()));
            if text == "hel" {
                tx.send(()).unwrap();
            }
            Ok(())
        })
        .unwrap();
        server.join().unwrap();
        assert_eq!(
            json!(events),
            json!([["thought", "consider"], ["delta", "hel"], ["delta", "lo"]])
        );
        assert_eq!(result["choices"][0]["message"]["content"], "hello");
        assert_eq!(result["usage"]["total_tokens"], 21);
        assert_eq!(result["model"], "provider/revision");
    }

    #[test]
    fn incomplete_or_failed_streams_never_return_an_action() {
        for end in [
            "",
            "data: invalid\n",
            "data: {\"error\":{\"message\":\"private\"}}\n\ndata: [DONE]\n",
        ] {
            let stream = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"partial\"}}}}]}}\n\n{end}"
            );
            let error = read_stream(stream.as_bytes(), &mut |_, _| Ok(())).unwrap_err();
            assert!(!error.contains("private"));
        }
    }

    fn mock_reply(status: u16, body: Value) -> Result<Value, String> {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = socket.accept().unwrap();
            let mut request = BufReader::new(&stream);
            let headers: Vec<_> = request
                .by_ref()
                .lines()
                .map(Result::unwrap)
                .take_while(|line| !line.is_empty())
                .collect();
            assert_eq!(headers[0], "POST /chat/completions HTTP/1.1");
            assert!(headers
                .iter()
                .any(|line| line.eq_ignore_ascii_case("Authorization: Bearer test-key")));
            let size = headers
                .iter()
                .find_map(|line| {
                    line.to_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse::<usize>()
                        .ok()
                })
                .unwrap();
            let mut data = vec![0; size];
            request.read_exact(&mut data).unwrap();
            let expected = json!({"stream":true,"reasoning":{"exclude":false},"model":"lab/future-model:free","messages":[{"role":"user","content":"test"}]});
            assert_eq!(serde_json::from_slice::<Value>(&data).unwrap(), expected);
            let body = body.to_string();
            write!(stream, "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let agent = Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        let result = complete(
            &agent,
            &url,
            "lab/future-model:free",
            "test-key",
            &[json!({"role":"user","content":"test"})],
            Reasoning::Auto,
            &mut |_, _| Ok(()),
        );
        server.join().unwrap();
        result
    }

    #[test]
    fn chat_forwards_exact_id_and_keeps_credentials_out_of_payload() {
        let reply =
            json!({"choices":[{"message":{"content":"answer"}}],"usage":{"total_tokens":21}});
        assert_eq!(mock_reply(200, reply.clone()).unwrap(), reply);
    }

    #[test]
    fn provider_failures_never_echo_private_data() {
        for status in [200, 401, 429] {
            let err = mock_reply(
                status,
                json!({"error":{"code":401,"message":"private-data"}}),
            )
            .unwrap_err();
            assert!(!err.contains("private-data"));
            assert!(!err.contains("test-key"));
            assert!(err.contains(if status == 429 { "429" } else { "401" }));
        }
    }
}
