//! OpenRouter's public chat catalog and authenticated text completions.

use serde_json::{json, Value};
use std::time::Duration;
use ureq::Agent;

const API: &str = "https://openrouter.ai/api/v1";

fn client(timeout_secs: u64) -> Agent {
    Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .max_redirects(0)
        .build()
        .into()
}

// Provider bodies can echo private messages. Only return local diagnostics.
fn response(res: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Value, String> {
    let mut res = res.map_err(|err| match err {
        ureq::Error::StatusCode(code) => status_error(code),
        ureq::Error::Timeout(_) => "OpenRouter request timed out".into(),
        _ => "OpenRouter connection failed".into(),
    })?;
    if !res.status().is_success() {
        return Err(status_error(res.status().as_u16()));
    }
    let body: Value = res
        .body_mut()
        .read_json()
        .map_err(|_| "Invalid OpenRouter response")?;
    if !body["error"].is_null() || !body["choices"][0]["error"].is_null() {
        return Err(body["error"]["code"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .map(status_error)
            .unwrap_or_else(|| "OpenRouter provider error".into()));
    }
    Ok(body)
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
    let body = response(client(15).get(format!("{API}/models")).call())?;
    catalog(&body)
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

pub fn chat(model: &str, api_key: &str, messages: &[Value]) -> Result<Value, String> {
    complete(&client(110), API, model, api_key, messages)
}

fn complete(
    agent: &Agent,
    base: &str,
    model: &str,
    api_key: &str,
    messages: &[Value],
) -> Result<Value, String> {
    if api_key.trim().is_empty() {
        return Err("Set OPENROUTER_API_KEY to use OpenRouter".into());
    }
    if model.trim().is_empty() {
        return Err("Select an OpenRouter model".into());
    }
    // Plain chat also works on endpoints without native function calling.
    response(
        agent
            .post(format!("{base}/chat/completions"))
            .header("Authorization", format!("Bearer {}", api_key.trim()))
            .send_json(json!({"model": model, "messages": messages})),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[test]
    fn model_ids_preserve_variants_and_ignore_invalid_entries() {
        let body = json!({"data":[{"id":"lab/model:free"},{"id":"b/a"},{"id":"lab/model:free"},
            {"id":""},{"id":"bad\nvalue"},{}]});
        assert_eq!(catalog(&body).unwrap(), ["b/a", "lab/model:free"]);
        assert!(catalog(&json!({"data":[]})).is_err());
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
            let expected = json!({"model":"lab/future-model:free","messages":[{"role":"user","content":"test"}]});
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
