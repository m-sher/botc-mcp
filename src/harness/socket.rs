//! Unix-socket JSON-line RPC so many MCP proxies share one engine process.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Actor;
use crate::game::GameId;
use crate::harness::action_log::ActionLog;
use crate::harness::wake::{TurnCheck, WakeActor, WakeCoordinator, AWAIT_SERVER_BUDGET_SECS};
use crate::mcp_server::{self, SharedStore};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub id: u64,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_wake: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Identity of the socket file we bound, so cleanup never unlinks a rebound peer's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SockId {
    dev: u64,
    ino: u64,
}

fn sock_id_of(path: &Path) -> Option<SockId> {
    let m = std::fs::metadata(path).ok()?;
    Some(SockId {
        dev: m.dev(),
        ino: m.ino(),
    })
}

fn remove_if_ours(path: &Path, id: SockId) {
    if sock_id_of(path) == Some(id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Background accept-loop serving tool RPCs on a Unix domain socket.
pub struct SocketServer {
    path: PathBuf,
    /// Bound socket inode; only remove path if it still matches.
    sock_id: SockId,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl SocketServer {
    /// Start with a throwaway action log (tests / callers that don't monitor).
    pub fn start(store: SharedStore, path: impl Into<PathBuf>) -> std::io::Result<Self> {
        Self::start_with_log(
            store,
            Arc::new(WakeCoordinator::new()),
            Arc::new(ActionLog::default()),
            path,
        )
    }

    /// Start serving, recording every dispatched tool RPC into `action_log`.
    pub fn start_with_log(
        store: SharedStore,
        wake: Arc<WakeCoordinator>,
        action_log: Arc<ActionLog>,
        path: impl Into<PathBuf>,
    ) -> std::io::Result<Self> {
        let path = path.into();
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(&path)?;
        let sock_id = sock_id_of(&path)
            .ok_or_else(|| std::io::Error::other("socket metadata missing after bind"))?;
        // Non-blocking accept so stop()/Drop never deadlocks if the socket file
        // is unlinked or rebound. We poll with a short sleep + stop flag.
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let path_c = path.clone();
        let join = thread::spawn(move || {
            while !stop_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let store = Arc::clone(&store);
                        let wake = Arc::clone(&wake);
                        let action_log = Arc::clone(&action_log);
                        thread::spawn(move || {
                            if let Err(e) = handle_client(store, wake, action_log, stream) {
                                eprintln!("botc harness client error: {e}");
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                        continue;
                    }
                    Err(e) => {
                        if stop_c.load(Ordering::SeqCst) {
                            break;
                        }
                        eprintln!("botc harness accept error: {e}");
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            // Only unlink if this path is still *our* socket inode.
            remove_if_ours(&path_c, sock_id);
        });
        Ok(Self {
            path,
            sock_id,
            stop,
            join: Some(join),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.path);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        // Accept thread already tried remove_if_ours; Drop path needs it too if join raced.
        remove_if_ours(&self.path, self.sock_id);
    }
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.path);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        remove_if_ours(&self.path, self.sock_id);
    }
}

fn handle_client(
    store: SharedStore,
    wake: Arc<WakeCoordinator>,
    action_log: Arc<ActionLog>,
    stream: UnixStream,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let req: RpcRequest = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                let resp = RpcResponse {
                    id: 0,
                    ok: false,
                    result: None,
                    error: Some(format!("bad request: {e}")),
                };
                writeln!(writer, "{}", serde_json::to_string(&resp).unwrap())?;
                writer.flush()?;
                continue;
            }
        };
        let resp = dispatch(&store, &wake, &action_log, req);
        writeln!(writer, "{}", serde_json::to_string(&resp).unwrap())?;
        writer.flush()?;
    }
    Ok(())
}

fn dispatch(
    store: &SharedStore,
    wake: &WakeCoordinator,
    action_log: &ActionLog,
    req: RpcRequest,
) -> RpcResponse {
    match req.op.as_str() {
        "ping" => RpcResponse {
            id: req.id,
            ok: true,
            result: Some(json!({"pong": true})),
            error: None,
        },
        "trajectory" => {
            let accepted = (|| {
                let token = mcp_server::credential(&req.arguments).ok()??;
                let lane = super::trajectory::actor(token)?;
                Some(lane.chat(
                    req.arguments["game_id"].as_u64()?,
                    req.expected_wake.as_deref()?,
                    req.arguments["record"].clone(),
                ))
            })()
            .unwrap_or(false);
            RpcResponse {
                id: req.id,
                ok: accepted,
                result: Some(json!(accepted)),
                error: (!accepted).then(|| "trajectory rejected".into()),
            }
        }
        "wake_current" => {
            let current = (|| {
                let expected = req.expected_wake.as_deref()?;
                let id = GameId(req.arguments["game_id"].as_u64()?);
                let token = mcp_server::credential(&req.arguments).ok()??;
                let st = store.lock().ok()?;
                let game = st.get(id)?;
                let actor = game
                    .tokens
                    .resolve(&crate::auth::Token::from_shared(token))?;
                Some(wake.is_current(game, id, WakeActor::from_auth(actor), expected))
            })()
            .unwrap_or(false);
            RpcResponse {
                id: req.id,
                ok: true,
                result: Some(json!(current)),
                error: None,
            }
        }
        "tool" => {
            let name = match req.name.as_deref() {
                Some(n) => n,
                None => {
                    return RpcResponse {
                        id: req.id,
                        ok: false,
                        result: None,
                        error: Some("tool requires name".into()),
                    };
                }
            };
            let token = mcp_server::credential(&req.arguments);
            let lane = token
                .as_ref()
                .ok()
                .copied()
                .flatten()
                .and_then(super::trajectory::actor);
            let outcome = match &token {
                Err(e) => Err(e.clone()),
                Ok(_) if name == "await_turn" => invoke_await_turn(store, wake, &req.arguments),
                Ok(token) => invoke_game_tool(
                    store,
                    wake,
                    name,
                    &req.arguments,
                    *token,
                    req.expected_wake.as_deref(),
                ),
            };
            let (ok, err, result_preview) = match &outcome {
                Ok(v) if mcp_result_is_error(v) => {
                    (false, Some(mcp_error_message(v)), Some(v.to_string()))
                }
                Ok(v) => (true, None, Some(v.to_string())),
                Err(e) => (false, Some(e.clone()), None),
            };
            if let Some(lane) = lane {
                lane.event(json!({"event":"tool","id":req.id,"wake_id":req.expected_wake,"name":name,"arguments":req.arguments,"ok":ok,"result":outcome.as_ref().ok(),"error":err}));
            }
            action_log.record_rpc(
                token.ok().flatten(),
                name,
                &req.arguments,
                ok,
                err,
                result_preview,
            );
            match outcome {
                Ok(result) => RpcResponse {
                    id: req.id,
                    ok: true,
                    result: Some(result),
                    error: None,
                },
                Err(e) => RpcResponse {
                    id: req.id,
                    ok: false,
                    result: None,
                    error: Some(e),
                },
            }
        }
        other => RpcResponse {
            id: req.id,
            ok: false,
            result: None,
            error: Some(format!("unknown op: {other}")),
        },
    }
}

/// Run the host's scheduled transition through the same atomic gate as a model host.
pub fn engine_turn(
    store: &SharedStore,
    wake: &WakeCoordinator,
    log: &ActionLog,
    token: &str,
    game_id: u64,
) -> Result<Option<&'static str>, String> {
    let task = wake.await_turn(store, WakeActor::Host, "Engine", std::time::Duration::ZERO);
    let Some(name) = task["required_host_tool"].as_str() else {
        return Ok(None);
    };
    let args = json!({"game_id":game_id,"host_token":token});
    let result = invoke_game_tool(
        store,
        wake,
        name,
        &args,
        Some(token),
        task["wake_id"].as_str(),
    );
    if let Some(lane) = super::trajectory::actor(token) {
        lane.event(json!({"event":"engine_tool","task":task,"name":name,"arguments":args,"result":result.as_ref().ok(),"error":result.as_ref().err()}));
    }
    let result = result?;
    if mcp_result_is_error(&result) {
        return Err(mcp_error_message(&result));
    }
    log.record_rpc(Some(token), name, &args, true, None, None);
    Ok(match task["kind"].as_str() {
        Some("host_skip_stuck") => Some("night default"),
        Some("host_close_vote") => Some("forced vote"),
        _ => None,
    })
}

fn invoke_game_tool(
    store: &SharedStore,
    wake: &WakeCoordinator,
    name: &str,
    args: &Value,
    token: Option<&str>,
    expected_wake: Option<&str>,
) -> Result<Value, String> {
    // Resolve auth, authorize the specific wake, execute and consume the
    // completed wake within one store lock acquisition.
    let mut st = store
        .lock()
        .map_err(|_| "store lock poisoned".to_string())?;
    let game_id = args.get("game_id").and_then(Value::as_u64).map(GameId);
    let actor = game_id
        .and_then(|id| st.get(id))
        .zip(token)
        .and_then(|(game, token)| game.tokens.resolve(&crate::auth::Token::from_shared(token)))
        .map(WakeActor::from_auth);
    if matches!(name, "submit_role_guesses" | "update_role_guesses") {
        let (game, actor) = game_id
            .and_then(|id| st.get(id))
            .zip(actor)
            .ok_or("Invalid player credentials")?;
        return if name == "update_role_guesses" {
            wake.update_guesses(game, actor, expected_wake, args)
        } else {
            wake.submit_guesses(game, actor, expected_wake, args)
        }
        .map(harness_response);
    }
    let check = TurnCheck {
        expected: expected_wake,
        gated: matches!(
            name,
            "open_nominations"
                | "end_nominations"
                | "close_vote"
                | "host_decide"
                | "skip_night_action"
        ),
    };
    wake.run_tool(&mut st, game_id, actor, name, check, |st| {
        mcp_server::invoke_named_tool_locked(st, name, args.clone())
    })
}

fn invoke_await_turn(
    store: &SharedStore,
    wake: &WakeCoordinator,
    args: &Value,
) -> Result<Value, String> {
    use crate::auth::Token;
    let game_id = args
        .get("game_id")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "await_turn requires game_id".to_string())?;
    let token =
        mcp_server::credential(args)?.ok_or_else(|| "await_turn requires token".to_string())?;
    let budget_secs = args
        .get("budget_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(AWAIT_SERVER_BUDGET_SECS)
        .min(AWAIT_SERVER_BUDGET_SECS);

    let (wake_actor, display_name) = {
        let st = store
            .lock()
            .map_err(|_| "store lock poisoned".to_string())?;
        let game = st
            .get(GameId(game_id))
            .ok_or_else(|| format!("unknown game_id {game_id}"))?;
        let actor = game
            .tokens
            .resolve(&Token::from_shared(token))
            .ok_or_else(|| "unauthorized".to_string())?;
        let wa = WakeActor::from_auth(actor);
        let name = match actor {
            Actor::Host => "Host".to_string(),
            Actor::Player { seat } => game
                .seats
                .iter()
                .find(|s| s.id == seat)
                .map(|s| s.display_name.clone())
                .unwrap_or_else(|| format!("P{}", seat.0)),
        };
        (wa, name)
    };

    wake.bind_game_id(game_id)?;
    wake.note_activity(wake_actor);

    let structured = wake.await_turn(
        store,
        wake_actor,
        &display_name,
        Duration::from_secs(budget_secs.max(1)),
    );
    Ok(harness_response(structured))
}

fn harness_response(structured: Value) -> Value {
    let text = structured.to_string();
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
        "isError": false
    })
}

fn mcp_result_is_error(v: &Value) -> bool {
    v.get("isError").and_then(|b| b.as_bool()).unwrap_or(false)
}

fn mcp_error_message(v: &Value) -> String {
    v.get("content")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|item| item.get("text"))
        .and_then(|t| t.as_str())
        .unwrap_or("tool error")
        .to_string()
}

/// Client used by `botc-agent-mcp` to call the harness.
pub struct SocketClient {
    stream: UnixStream,
    next_id: u64,
    expected_wake: Option<String>,
}

impl SocketClient {
    pub fn connect(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(120)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        Ok(Self {
            stream,
            next_id: 1,
            expected_wake: None,
        })
    }

    pub fn bind_wake(&mut self, id: Option<&str>) {
        self.expected_wake = id.map(str::to_owned);
    }

    pub fn wake_current(
        &mut self,
        token: &str,
        game_id: u64,
        wake_id: &str,
    ) -> Result<bool, String> {
        self.request(
            "wake_current",
            None,
            json!({"token":token,"game_id":game_id}),
            Some(wake_id.into()),
        )
        .map(|v| v == true)
    }

    pub fn trace_chat(
        &mut self,
        token: &str,
        game_id: u64,
        wake_id: &str,
        record: Value,
    ) -> Result<(), String> {
        self.request(
            "trajectory",
            None,
            json!({"token":token,"game_id":game_id,"record":record}),
            Some(wake_id.into()),
        )
        .map(|_| ())
    }

    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        if name == "await_turn" {
            self.bind_wake(None);
        }
        self.request("tool", Some(name), arguments, self.expected_wake.clone())
    }

    fn request(
        &mut self,
        op: &str,
        name: Option<&str>,
        arguments: Value,
        expected_wake: Option<String>,
    ) -> Result<Value, String> {
        let read_timeout = if op == "wake_current" {
            Duration::from_secs(3)
        } else if name == Some("await_turn") {
            // Server budget + skew so soft `idle` returns before the socket times out.
            Duration::from_secs(AWAIT_SERVER_BUDGET_SECS + 60)
        } else {
            Duration::from_secs(120)
        };
        self.stream
            .set_read_timeout(Some(read_timeout))
            .map_err(|e| e.to_string())?;
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let req = RpcRequest {
            id,
            op: op.into(),
            expected_wake,
            name: name.map(str::to_owned),
            arguments,
        };
        let mut stream = &self.stream;
        writeln!(
            stream,
            "{}",
            serde_json::to_string(&req).map_err(|e| e.to_string())?
        )
        .map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        let _ = self.stream.set_read_timeout(Some(Duration::from_secs(120)));
        let resp: RpcResponse =
            serde_json::from_str(line.trim()).map_err(|e| format!("bad response: {e}"))?;
        if resp.id != id {
            return Err(format!("id mismatch: expected {id}, got {}", resp.id));
        }
        if resp.ok {
            Ok(resp.result.unwrap_or(Value::Null))
        } else {
            Err(resp.error.unwrap_or_else(|| "unknown error".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_server;
    use serde_json::json;
    use std::time::Instant;

    #[test]
    fn is_error_payload_is_not_a_successful_tool_call() {
        let ok = json!({"content": [], "isError": false});
        let err = json!({
            "content": [{ "type": "text", "text": "not your wake" }],
            "isError": true
        });
        assert!(!mcp_result_is_error(&ok));
        assert!(mcp_result_is_error(&err));
        assert_eq!(mcp_error_message(&err), "not your wake");
    }

    #[test]
    fn conflicting_credentials_rejected_by_socket_and_engine() {
        let store = mcp_server::new_shared_store();
        let game =
            crate::game::Game::create((0..5).map(|i| format!("P{i}")).collect(), 42).unwrap();
        let host = game.host_token;
        let player = &game.player_tokens[0];
        let id = store.lock().unwrap().insert(game.game);
        let wake = WakeCoordinator::new();
        wake.set_game_id(id.0);
        let log = ActionLog::default();
        let args = json!({
            "game_id": id.0,
            "token": "invalid",
            "host_token": host.as_str(),
            "player_token": player.as_str(),
        });
        for tool in ["start_game", "get_public_state", "await_turn"] {
            let response = dispatch(
                &store,
                &wake,
                &log,
                RpcRequest {
                    id: 1,
                    op: "tool".into(),
                    expected_wake: None,
                    name: Some(tool.into()),
                    arguments: args.clone(),
                },
            );
            assert!(!response.ok, "{tool}");
            assert!(response.error.unwrap().contains("conflicting"));
            assert!(mcp_server::invoke_named_tool(&store, tool, args.clone())
                .unwrap_err()
                .contains("conflicting"));
        }
        assert!(matches!(
            store.lock().unwrap().get(id).unwrap().phase,
            crate::game::Phase::Lobby
        ));
        // The proxy supplies two aliases with identical values; those remain valid.
        let valid = json!({
            "game_id": id.0, "token": host.as_str(), "host_token": host.as_str()
        });
        assert!(mcp_server::invoke_named_tool(&store, "get_public_state", valid).is_ok());
    }

    #[test]
    fn stop_after_socket_unlinked_does_not_deadlock() {
        let store = mcp_server::new_shared_store();
        let path =
            std::env::temp_dir().join(format!("botc-sock-unlink-{}.sock", uuid::Uuid::new_v4()));
        let server = SocketServer::start(store, &path).expect("bind");
        assert!(path.exists());
        std::fs::remove_file(&path).expect("unlink");
        let start = Instant::now();
        server.stop();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stop() hung after socket unlink"
        );
    }

    /// Dropping an older server must not unlink a rebound peer's live socket.
    #[test]
    fn drop_old_server_does_not_unlink_rebound_socket() {
        let store_a = mcp_server::new_shared_store();
        let store_b = mcp_server::new_shared_store();
        let path =
            std::env::temp_dir().join(format!("botc-sock-rebind-{}.sock", uuid::Uuid::new_v4()));
        let a = SocketServer::start(store_a, &path).expect("bind a");
        let b = SocketServer::start(store_b, &path).expect("bind b (rebind)");
        assert!(path.exists());
        // Drop A: must not remove B's live socket path.
        drop(a);
        assert!(
            path.exists(),
            "rebound socket path was unlinked by old server Drop (#55)"
        );
        let client = SocketClient::connect(&path);
        assert!(
            client.is_ok(),
            "connect to rebound socket failed after drop(A): {:?}",
            client.err()
        );
        drop(b);
    }
}
