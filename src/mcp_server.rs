//! MCP-shaped JSON-RPC transport over stdio.
//!
//! A thin line-delimited JSON-RPC 2.0 server that exposes engine tools from
//! [`crate::tools`]. Full `rmcp` integration is deferred; the wire shape matches
//! common MCP harness expectations (`initialize`, `tools/list`, `tools/call`).
//! See `docs/mcp.md`.

use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::auth::Token;
use crate::comms::{PrivateMessage, PublicEvent};
use crate::error::ToolError;
use crate::game::{
    ChoiceSchema, GameId, HostDecision, MayorRedirectChoice, NightActionPayload, RegistrationMode,
    RoleAssignment, SeatId, StChoiceMode, StartOpts, Winner,
};
use crate::roles::Character;
use crate::store::GameStore;
use crate::tools::{self, DayActionPayload};

/// Shared process-local game registry.
pub type SharedStore = Arc<Mutex<GameStore>>;

/// Create an empty shared store for the server process.
pub fn new_shared_store() -> SharedStore {
    Arc::new(Mutex::new(GameStore::new()))
}

/// Run the stdio JSON-RPC loop until stdin EOF.
pub fn run_stdio(store: SharedStore) -> io::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let lines = stdin.lock().lines();
    for line in lines {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let response = handle_line(&store, line);
        // Notifications (no id) get no response body.
        if let Some(resp) = response {
            writeln!(stdout, "{resp}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Handle one JSON-RPC request line. Returns `None` for notifications.
pub fn handle_line(store: &SharedStore, line: &str) -> Option<String> {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(
                json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                })
                .to_string(),
            );
        }
    };

    // JSON-RPC notification: no id → no response.
    let id = req.get("id").cloned()?;

    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    let result = dispatch_method(store, method, params);
    Some(match result {
        Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }).to_string(),
        Err(RpcError {
            code,
            message,
            data,
        }) => {
            let mut err = json!({ "code": code, "message": message });
            if let Some(d) = data {
                err["data"] = d;
            }
            json!({ "jsonrpc": "2.0", "id": id, "error": err }).to_string()
        }
    })
}

struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

fn dispatch_method(store: &SharedStore, method: &str, params: Value) -> Result<Value, RpcError> {
    match method {
        // Echo the client's requested protocol version (see botc-agent-mcp): a fixed
        // old version makes newer MCP clients (Claude Code) reject the server.
        "initialize" => Ok(json!({
            "protocolVersion": params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "botc-mcp", "version": env!("CARGO_PKG_VERSION") }
        })),
        "notifications/initialized" | "initialized" => Ok(Value::Null),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_descriptors() })),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|n| n.as_str())
                .ok_or_else(|| RpcError {
                    code: -32602,
                    message: "tools/call requires params.name".into(),
                    data: None,
                })?;
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            call_tool(store, name, arguments)
        }
        // Allow direct tool name as method (convenience / simple harnesses).
        other if is_known_tool(other) => call_tool(store, other, params),
        other => Err(RpcError {
            code: -32601,
            message: format!("method not found: {other}"),
            data: None,
        }),
    }
}

/// Whether `name` is a real botc tool (used by stdio server + agent proxy bare-dispatch).
pub fn is_known_tool(name: &str) -> bool {
    TOOL_NAMES.contains(&name)
}

const TOOL_NAMES: &[&str] = &[
    "create_game",
    "start_game",
    "get_public_state",
    "get_public_log",
    "get_private_state",
    "get_character_rules",
    "list_characters",
    "list_rules_topics",
    "get_rules_topic",
    "get_host_state",
    "say",
    "st_announce",
    "night_action",
    "day_action",
    "nominate",
    "vote",
    "pass_vote",
    "open_nominations",
    "close_vote",
    "end_nominations",
    "skip_night_action",
    "host_decide",
    "host_queue_lie",
    "submit_role_guesses",
    "update_role_guesses",
    "await_turn",
];

fn tool_descriptors() -> Vec<Value> {
    TOOL_NAMES
        .iter()
        .map(|name| {
            json!({
                "name": name,
                "description": tool_description(name),
                "inputSchema": tool_schema(name)
            })
        })
        .collect()
}

/// Full JSON Schema for one tool's arguments, matching the dispatch parsing
/// exactly. Every schema names and types every accepted field so model agents
/// can see what each tool takes without guessing arg names or reading the source.
fn tool_schema(name: &str) -> Value {
    // Shared fragments. `token` is optional on the wire: the harness proxy
    // injects the caller's token automatically; direct MCP connections pass it.
    let game_id = json!({ "type": "integer", "description": "Game id (from create_game; the harness proxy can inject it)" });
    let token = json!({ "type": "string", "description": "Auth token — omit when connected via the harness proxy (it injects yours); required for direct connections" });
    let seat = |what: &str| json!({ "type": "integer", "minimum": 0, "description": format!("Seat number of {what} (players are P0, P1, … = 0, 1, …)") });
    match name {
        "create_game" => json!({
            "type": "object",
            "properties": {
                "names": { "type": "array", "items": { "type": "string" }, "minItems": 5, "maxItems": 15, "description": "Display names, one per seat (5–15 players)" },
                "seed": { "type": "integer", "description": "Optional RNG seed (omit for CSPRNG)" },
                "secret_salt": { "type": "integer", "description": "Optional RNG salt for deterministic replay (omit for CSPRNG)" },
            },
            "required": ["names"],
        }),
        "start_game" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "assignments": { "type": "array", "description": "Optional fixed role assignments (omit for a random bag)", "items": { "type": "object", "properties": {
                    "seat": seat("the player"),
                    "character": { "type": "string", "description": "True character name, e.g. Imp, Empath, Drunk" },
                    "believed": { "type": "string", "description": "Required when character=Drunk: the Townsfolk face they believe they are" },
                }, "required": ["seat", "character"] } },
                "registration_mode": { "type": "string", "enum": ["random", "always_true", "always_misreg"], "description": "Spy/Recluse registration policy for engine-random draws (default random)" },
                "drunk_faces": { "type": "array", "description": "Optional Drunk face overrides", "items": { "type": "object", "properties": { "seat": seat("the Drunk"), "face": { "type": "string" } }, "required": ["seat", "face"] } },
                "red_herring": { "type": "integer", "description": "Optional Fortune Teller red-herring seat" },
                "demon_bluffs": { "type": "array", "items": { "type": "string" }, "description": "Optional three not-in-play good characters shown to the demon" },
                "st_choice_mode": { "type": "string", "enum": ["host_first", "random"], "description": "Storyteller decisions pause for the host (default) or resolve randomly" },
            },
            "required": ["game_id"],
        }),
        "get_public_state" | "get_host_state" | "open_nominations" | "close_vote"
        | "end_nominations" | "skip_night_action" | "pass_vote" => json!({
            "type": "object",
            "properties": { "game_id": game_id, "token": token },
            "required": ["game_id"],
        }),
        "update_role_guesses" => json!({
            "type":"object",
            "properties":{
                "game_id":game_id, "token":token,
                "updates":{
                    "type":"array","minItems":1,
                    "description":"One entry per changed seat, including the current role guess when only confidence changes.",
                    "items":{"type":"object","properties":{
                        "seat":{"type":"integer","minimum":0},
                        "role":{"type":"string"},
                        "confidence":{"type":"string","enum":["low","medium","high"]}
                    },"required":["seat","role","confidence"]}
                }
            },
            "required":["game_id","updates"]
        }),
        "submit_role_guesses" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "day": { "type": "integer", "description": "Day number in your morning wake." },
                "confidence": {
                    "type":"array",
                    "description":"One confidence level per seat in the same order as roles. Defaults to medium.",
                    "items":{"type":"string","enum":["low","medium","high"]}
                },
                "roles": {
                    "type": "array",
                    "description": "One guessed character name per seat, starting at P0 and including dead players.",
                    "items": { "type": "string" }
                }
            },
            "required": ["game_id", "day", "roles"]
        }),
        "await_turn" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "budget_secs": { "type": "integer", "description": "Server long-poll budget seconds (capped; default 300). On idle/timeout, call await_turn again. Redelivery uses the durable mailbox (same wake_id), not a client cursor." },
            },
            "required": ["game_id"],
        }),
        "get_public_log" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "cursor": { "type": "integer", "description": "Return events after this event id (0 = from the start)" },
            },
            "required": ["game_id"],
        }),
        "get_private_state" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "cursor": { "type": "integer", "description": "Return private messages after this id (0 = all)" },
            },
            "required": ["game_id"],
        }),
        "get_character_rules" => json!({
            "type": "object",
            "properties": {
                "character": { "type": "string", "description": "Character name, e.g. Empath, Imp, Fortune Teller" },
            },
            "required": ["character"],
        }),
        "list_characters" | "list_rules_topics" => json!({
            "type": "object",
            "properties": {},
            "description": "No arguments",
        }),
        "get_rules_topic" => json!({
            "type": "object",
            "properties": {
                "topic": { "type": "string", "description": "Topic id from list_rules_topics, e.g. gameplay_loop, voting, night_order" },
            },
            "required": ["topic"],
        }),
        "say" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "text": { "type": "string", "description": "The message text (always public to the whole table)" },
                "to": seat("optional: publicly address this seat; immediately wakes them during discussion (still fully public; max 6 directed sends/receives per player per discussion day)"),
            },
            "required": ["game_id", "text"],
        }),
        "st_announce" | "host_queue_lie" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "text": { "type": "string", "description": "The message text" },
            },
            "required": ["game_id", "text"],
        }),
        "night_action" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "payload": { "type": "object", "description": "Your night choice; shape follows the wake prompt", "properties": {
                    "target": seat("your single target (PickOne abilities: Poisoner, Imp, Monk, Butler, Ravenkeeper…)"),
                    "a": seat("first target (PickTwo abilities: Fortune Teller)"),
                    "b": seat("second target (PickTwo abilities)"),
                    "ack": { "type": "boolean", "description": "true to acknowledge an info-only wake with no choice" },
                    "character": { "type": "string", "description": "Character name guess (Ravenkeeper-style prompts that ask for a character)" },
                } },
            },
            "required": ["game_id", "payload"],
        }),
        "day_action" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "payload": { "type": "object", "description": "The day ability to use", "properties": {
                    "action": { "type": "string", "enum": ["slay"], "description": "Day ability: Slayer's public shot" },
                    "target": seat("the player you claim to slay"),
                }, "required": ["action", "target"] },
            },
            "required": ["game_id", "payload"],
        }),
        "nominate" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "target": seat("the player you nominate for execution"),
            },
            "required": ["game_id", "target"],
        }),
        "vote" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "nominee": seat("the currently nominated player"),
                "support": { "type": "boolean", "description": "true = vote to execute, false = vote against" },
            },
            "required": ["game_id", "nominee", "support"],
        }),
        "host_decide" => json!({
            "type": "object",
            "properties": {
                "game_id": game_id,
                "token": token,
                "type": { "type": "string", "enum": ["night_info", "mayor_redirect", "starpass_pick"], "description": "Which pending Storyteller decision you are resolving (must match pending_host)" },
                "text": { "type": "string", "description": "night_info: the private info text the player learns" },
                "choice": { "type": "string", "enum": ["kill_mayor", "kill_other", "nobody"], "description": "mayor_redirect: outcome choice" },
                "target": { "type": "integer", "description": "mayor_redirect kill_other: seat to redirect onto; starpass_pick: the minion seat that becomes the Imp" },
            },
            "required": ["game_id", "type"],
        }),
        // Unknown tool (kept in sync with TOOL_NAMES by the schema test below).
        _ => json!({ "type": "object", "properties": {} }),
    }
}

fn tool_description(name: &str) -> &'static str {
    match name {
        "create_game" => "Create a Trouble Brewing lobby (5–15 players); optional seed/secret_salt (omit = CSPRNG); returns game_id, host_token, player tokens",
        "start_game" => "Host: lock lobby, assign bag (or fixed assignments), enter first night",
        "get_public_state" => "Public phase/seats/winner snapshot (no roles, no pending night seat)",
        "get_public_log" => "Public event log since cursor",
        "get_private_state" => "Player private view: face identity, inbox, awaiting action",
        "get_character_rules" => "Public character sheet markdown for one TB character",
        "list_characters" => "Public TB character pool (names, types, teams, rules paths)",
        "list_rules_topics" => "Public list of gameplay rules topics players may read",
        "get_rules_topic" => "Load one public rules doc by topic id (e.g. gameplay_loop, voting)",
        "get_host_state" => "Host-only grimoire (true roles, markers, pending wake, seed, secret_salt)",
        "say" => "Player public table talk; optional `to` seat publicly addresses them and wakes them (not a whisper; directed cap 6/player/discussion)",
        "st_announce" => "Host public storyteller announcement",
        "night_action" => "Player night choice for current pending wake",
        "day_action" => "Player day ability (Slayer slay)",
        "nominate" => "Player nominate a living seat. Engine house rule: usually records an automatic yes for the nominator (Butler may still need a later vote if master has not yesed)",
        "vote" => "Player cast yes/no on the open nomination (once per seat). Trust the live tally — nominator may or may not already have a yes (e.g. Butler). Second vote on the same nomination is rejected",
        "pass_vote" => "Dead player: abstain without spending ghost vote (once per open nomination)",
        "open_nominations" => "Host: Discussion → Nominations",
        "close_vote" => "Host: close current vote window (may auto-end day when no noms remain)",
        "end_nominations" => "Host: execute vote leader (if any), begin next night",
        "skip_night_action" => "Host: default pending wake OR pending host decision (random/default fallback)",
        "host_decide" => "Host: resolve ST decision (mayor_redirect, starpass_pick, night_info)",
        "host_queue_lie" => "Host: enqueue free-text false info for next disabled info result",
        "update_role_guesses" => "Optionally revise private hypotheses during your current turn before acting. This does not complete or extend the turn.",
        "submit_role_guesses" => "Privately submit one character per seat in order from P0 during your morning wake.",
        "await_turn" => "Long-poll until it is your turn; returns wake prompt, soft idle (re-call), or game_over. On tool timeout, call again — wakes are durable.",
        _ => "botc-mcp tool",
    }
}

/// Invoke a named tool; wraps success as MCP `content` + structured `structuredContent`.
/// Public tool invocation for the multi-agent harness (shared store over a socket).
pub fn invoke_named_tool(store: &SharedStore, name: &str, args: Value) -> Result<Value, String> {
    call_tool(store, name, args).map_err(|e| e.message)
}

/// Tool descriptors for MCP `tools/list` (shared with agent proxy).
pub fn list_tool_descriptors() -> Vec<Value> {
    tool_descriptors()
}

fn call_tool(store: &SharedStore, name: &str, args: Value) -> Result<Value, RpcError> {
    let mut guard = store.lock().map_err(|_| RpcError {
        code: -32000,
        message: "store lock poisoned".into(),
        data: None,
    })?;
    call_tool_locked(&mut guard, name, args)
}

/// Invoke a tool while the caller holds the shared store lock. The harness
/// checks the scheduled wake and completes it under this same lock.
pub(crate) fn invoke_named_tool_locked(
    store: &mut GameStore,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    call_tool_locked(store, name, args).map_err(|e| e.message)
}

fn call_tool_locked(store: &mut GameStore, name: &str, args: Value) -> Result<Value, RpcError> {
    credential(&args).map_err(invalid_params)?;
    match invoke_tool(store, name, args) {
        Ok(structured) => {
            let text = structured.to_string();
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": structured,
                "isError": false
            }))
        }
        Err(e) => {
            // Tool-level errors are returned as successful RPC with isError (MCP style),
            // except protocol/arg parse failures which stay as RPC errors.
            if e.code == -32602 {
                return Err(e);
            }
            Ok(json!({
                "content": [{ "type": "text", "text": e.message }],
                "isError": true
            }))
        }
    }
}

fn invoke_tool(store: &mut GameStore, name: &str, args: Value) -> Result<Value, RpcError> {
    match name {
        "create_game" => tool_create_game(store, args),
        "start_game" => tool_start_game(store, args),
        "get_public_state" => tool_get_public_state(store, args),
        "get_public_log" => tool_get_public_log(store, args),
        "get_private_state" => tool_get_private_state(store, args),
        "get_character_rules" => tool_get_character_rules(args),
        "list_characters" => tool_list_characters(),
        "list_rules_topics" => tool_list_rules_topics(),
        "get_rules_topic" => tool_get_rules_topic(args),
        "get_host_state" => tool_get_host_state(store, args),
        "say" => tool_say(store, args),
        "st_announce" => tool_st_announce(store, args),
        "night_action" => tool_night_action(store, args),
        "day_action" => tool_day_action(store, args),
        "nominate" => tool_nominate(store, args),
        "vote" => tool_vote(store, args),
        "pass_vote" => tool_pass_vote(store, args),
        "open_nominations" => tool_open_nominations(store, args),
        "close_vote" => tool_close_vote(store, args),
        "end_nominations" => tool_end_nominations(store, args),
        "skip_night_action" => tool_skip_night_action(store, args),
        "host_decide" => tool_host_decide(store, args),
        "host_queue_lie" => tool_host_queue_lie(store, args),
        "submit_role_guesses" | "update_role_guesses" => {
            Err(invalid_params("Role guesses require a harness wake."))
        }
        // Harness socket intercepts await_turn for real long-poll; stdio MCP has no
        // wake coordinator, so return a soft error the model can understand.
        "await_turn" => Ok(json!({
            "status": "error",
            "retry": false,
            "hint": "await_turn long-poll is only supported under botc-tui (harness socket). Standalone botc-mcp has no wake coordinator.",
        })),
        other => Err(RpcError {
            code: -32601,
            message: format!("unknown tool: {other}"),
            data: None,
        }),
    }
}

// ── helpers ──────────────────────────────────────────────────────────────────

fn tool_err(e: ToolError) -> RpcError {
    let code = match &e {
        ToolError::Unauthorized => -32001,
        ToolError::BadRequest(_) => -32002,
        ToolError::Game(_) => -32003,
    };
    RpcError {
        code,
        message: e.to_string(),
        data: None,
    }
}

fn invalid_params(msg: impl Into<String>) -> RpcError {
    RpcError {
        code: -32602,
        message: msg.into(),
        data: None,
    }
}

fn require_game_id(args: &Value) -> Result<GameId, RpcError> {
    let id = args
        .get("game_id")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| invalid_params("missing game_id (u64)"))?;
    Ok(GameId(id))
}

/// Accept legacy aliases, but require every supplied credential to be a
/// string identifying the same token, so routing and execution agree.
pub(crate) fn credential(args: &Value) -> Result<Option<&str>, String> {
    let mut token = None;
    for key in ["token", "host_token", "player_token"] {
        if let Some(value) = args.get(key) {
            let value = value
                .as_str()
                .ok_or_else(|| format!("{key} must be a string"))?;
            if token.is_some_and(|previous| previous != value) {
                return Err("conflicting token, host_token or player_token credentials".into());
            }
            token = Some(value);
        }
    }
    Ok(token)
}

fn any_token(args: &Value) -> Result<Token, RpcError> {
    credential(args)
        .map_err(invalid_params)?
        .map(Token::from_shared)
        .ok_or_else(|| invalid_params("missing token (or host_token / player_token)"))
}

fn seat_id(v: &Value) -> Result<SeatId, RpcError> {
    let n = v
        .as_u64()
        .ok_or_else(|| invalid_params("seat id must be number"))?;
    if n > u8::MAX as u64 {
        return Err(invalid_params("seat id out of range"));
    }
    Ok(SeatId(n as u8))
}

fn parse_character(name: &str) -> Result<Character, RpcError> {
    let norm = name
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '_', '-'], "");
    use Character::*;
    let c = match norm.as_str() {
        "washerwoman" => Washerwoman,
        "librarian" => Librarian,
        "investigator" => Investigator,
        "chef" => Chef,
        "empath" => Empath,
        "fortuneteller" => FortuneTeller,
        "undertaker" => Undertaker,
        "monk" => Monk,
        "ravenkeeper" => Ravenkeeper,
        "virgin" => Virgin,
        "slayer" => Slayer,
        "soldier" => Soldier,
        "mayor" => Mayor,
        "butler" => Butler,
        "drunk" => Drunk,
        "recluse" => Recluse,
        "saint" => Saint,
        "poisoner" => Poisoner,
        "spy" => Spy,
        "scarletwoman" => ScarletWoman,
        "baron" => Baron,
        "imp" => Imp,
        _ => {
            return Err(invalid_params(format!("unknown character: {name}")));
        }
    };
    Ok(c)
}

// ── tool handlers ────────────────────────────────────────────────────────────

fn tool_create_game(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let names: Vec<String> = args
        .get("names")
        .and_then(|v| v.as_array())
        .ok_or_else(|| invalid_params("create_game requires names: string[]"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(|s| s.to_string())
                .ok_or_else(|| invalid_params("names entries must be strings"))
        })
        .collect::<Result<_, _>>()?;
    // Never default to seed 0: omit → CSPRNG secret so bag/draws are not offline-reproducible.
    let seed = args
        .get("seed")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(rand::random);
    // Optional salt: omit → CSPRNG (production); provide with seed for full deterministic replay.
    let secret_salt = args.get("secret_salt").and_then(|v| v.as_u64());

    let resp = tools::create_game(store, names, seed, secret_salt).map_err(tool_err)?;
    Ok(json!({
        "game_id": resp.game_id.0,
        "host_token": resp.host_token.as_str(),
        "players": resp.players.iter().map(|p| json!({
            "seat_id": p.seat_id.0,
            "name": p.name,
            "player_token": p.player_token.as_str(),
        })).collect::<Vec<_>>()
    }))
}

fn tool_start_game(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let host = any_token(&args)?;
    let assignments = if let Some(arr) = args.get("assignments").and_then(|v| v.as_array()) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let seat = seat_id(
                item.get("seat")
                    .or_else(|| item.get("seat_id"))
                    .ok_or_else(|| invalid_params("assignment.seat required"))?,
            )?;
            let ch_name = item
                .get("character")
                .or_else(|| item.get("true_character"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid_params("assignment.character required"))?;
            let true_c = parse_character(ch_name)?;
            let believed = item
                .get("believed")
                .or_else(|| item.get("believed_character"))
                .and_then(|v| v.as_str())
                .map(parse_character)
                .transpose()?;
            let ra = if true_c == Character::Drunk {
                let face = believed.ok_or_else(|| {
                    invalid_params(
                        "Drunk assignment requires believed/believed_character Townsfolk face",
                    )
                })?;
                RoleAssignment::drunk(seat, face).map_err(|e| tool_err(ToolError::from(e)))?
            } else {
                RoleAssignment::normal(seat, true_c)
            };
            out.push(ra);
        }
        Some(out)
    } else {
        None
    };
    let registration_mode = match args
        .get("registration_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("random")
        .to_ascii_lowercase()
        .as_str()
    {
        "random" | "" => RegistrationMode::Random,
        "alwaystrue" | "always_true" | "true" => RegistrationMode::AlwaysTrue,
        "alwaysmisreg" | "always_misreg" | "misreg" => RegistrationMode::AlwaysMisreg,
        other => {
            return Err(invalid_params(format!(
                "unknown registration_mode: {other}"
            )))
        }
    };

    let drunk_faces = if let Some(arr) = args.get("drunk_faces").and_then(|v| v.as_array()) {
        let mut out = Vec::new();
        for item in arr {
            let seat = seat_id(
                item.get("seat")
                    .or_else(|| item.get("seat_id"))
                    .ok_or_else(|| invalid_params("drunk_faces.seat required"))?,
            )?;
            let face_name = item
                .get("face")
                .or_else(|| item.get("character"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid_params("drunk_faces.face required"))?;
            out.push((seat, parse_character(face_name)?));
        }
        Some(out)
    } else {
        None
    };

    let red_herring = args.get("red_herring").map(seat_id).transpose()?;

    let demon_bluffs = if let Some(arr) = args.get("demon_bluffs").and_then(|v| v.as_array()) {
        let mut out = Vec::new();
        for item in arr {
            let name = item
                .as_str()
                .ok_or_else(|| invalid_params("demon_bluffs entries must be character names"))?;
            out.push(parse_character(name)?);
        }
        Some(out)
    } else {
        None
    };

    let st_choice_mode = match args
        .get("st_choice_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("host_first")
        .to_ascii_lowercase()
        .as_str()
    {
        "host_first" | "host" | "hostfirst" | "" => StChoiceMode::HostFirst,
        "random" => StChoiceMode::Random,
        other => {
            return Err(invalid_params(format!(
                "unknown st_choice_mode: {other} (host_first|random)"
            )))
        }
    };

    let opts = StartOpts {
        assignments,
        drunk_faces,
        red_herring,
        demon_bluffs,
        registration_mode,
        st_choice_mode,
    };

    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    tools::start_game(game, &host, opts).map_err(tool_err)?;
    Ok(json!({ "ok": true, "phase": format!("{:?}", game.phase) }))
}

fn tool_get_public_state(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let game = store
        .get(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    let view = tools::get_public_state(game, &token).map_err(tool_err)?;
    Ok(json!({
        "phase": view.phase,
        "seats": view.seats.iter().map(|s| json!({
            "id": s.id.0,
            "name": s.name,
            "alive": s.alive,
            "ghost_vote_available": s.ghost_vote_available,
        })).collect::<Vec<_>>(),
        "winner": view.winner.map(winner_json),
        "directed_say": {
            "cap": view.directed_say_cap,
            "sent": view.directed_say_sent,
            "received": view.directed_say_received,
            "note": "Optional say.to publicly addresses a seat and wakes them during discussion. Each seat may send or receive at most `cap` directed says per discussion day. Check counts before directing.",
        },
    }))
}

fn tool_get_public_log(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let cursor = args.get("cursor").and_then(|v| v.as_u64()).unwrap_or(0);
    let game = store
        .get(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    let log = tools::get_public_log(game, &token, cursor).map_err(tool_err)?;
    let events: Vec<Value> = log
        .iter()
        .map(|(id, e)| json!({ "id": id, "event": public_event_json(e) }))
        .collect();
    Ok(json!({ "events": events }))
}

fn tool_get_private_state(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let cursor = args
        .get("private_cursor")
        .or_else(|| args.get("cursor"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let game = store
        .get(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    let view = tools::get_private_state(game, &token, cursor).map_err(tool_err)?;
    Ok(json!({
        "seat": view.seat.0,
        "name": view.name,
        "alive": view.alive,
        "character_label": view.character_label,
        "team_label": view.team_label,
        "rules_path": view.rules_path,
        "private_messages_since": view.private_messages_since.iter().map(|(id, m)| {
            json!({ "id": id, "message": private_message_json(m) })
        }).collect::<Vec<_>>(),
        "awaiting_action": view.awaiting_action,
        "awaiting": view.awaiting.as_ref().map(|a| json!({
            "action": a.action,
            "prompt": a.prompt,
            "schema": choice_schema_json(&a.schema),
        })),
    }))
}

fn tool_get_character_rules(args: Value) -> Result<Value, RpcError> {
    let name = args
        .get("character")
        .or_else(|| args.get("name"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid_params("get_character_rules requires character name"))?;
    let c = parse_character(name)?;
    let view = tools::get_character_rules(c).map_err(tool_err)?;
    Ok(json!({
        "name": view.name,
        "path": view.path,
        "team": view.team,
        "character_type": view.character_type,
        "text": view.text,
    }))
}

fn tool_list_characters() -> Result<Value, RpcError> {
    let list = tools::get_character_list();
    Ok(json!({
        "characters": list.iter().map(|c| json!({
            "name": c.name,
            "character_type": c.character_type,
            "team": c.team,
            "rules_path": c.rules_path,
        })).collect::<Vec<_>>()
    }))
}

fn tool_list_rules_topics() -> Result<Value, RpcError> {
    let topics = tools::get_rules_topics();
    Ok(json!({
        "topics": topics.iter().map(|t| json!({
            "id": t.id,
            "title": t.title,
            "description": t.description,
            "path": t.path,
        })).collect::<Vec<_>>()
    }))
}

fn tool_get_rules_topic(args: Value) -> Result<Value, RpcError> {
    let id = args
        .get("topic")
        .or_else(|| args.get("id"))
        .or_else(|| args.get("name"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid_params("get_rules_topic requires topic id"))?;
    let (topic, text) = tools::get_rules_topic(id).map_err(tool_err)?;
    Ok(json!({
        "id": topic.id,
        "title": topic.title,
        "description": topic.description,
        "path": topic.path,
        "text": text,
    }))
}

fn tool_get_host_state(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let game = store
        .get(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    let view = tools::get_host_state(game, &token).map_err(tool_err)?;
    Ok(json!({
        "seed": view.seed,
        "secret_salt": view.secret_salt,
        "phase": view.phase,
        "seats": view.seats.iter().map(|s| json!({
            "seat_id": s.seat_id.0,
            "name": s.name,
            "alive": s.alive,
            "ghost_vote_available": s.ghost_vote_available,
            "true_character": s.true_character,
            "believed_character": s.believed_character,
            "poisoned": s.poisoned,
            "is_drunk_outsider": s.is_drunk_outsider,
            "monk_protected_tonight": s.monk_protected_tonight,
            "slayer_used": s.slayer_used,
            "virgin_ability_used": s.virgin_ability_used,
            "butler_master": s.butler_master.map(|x| x.0),
        })).collect::<Vec<_>>(),
        "pending": view.pending.as_ref().map(|p| json!({
            "seat_id": p.seat_id.0,
            "prompt": p.prompt,
            "schema": choice_schema_json(&p.schema),
            "step_debug": p.step_debug,
        })),
        "pending_host": view.pending_host.as_ref().map(|p| json!({
            "kind": p.kind,
            "detail": p.detail,
            "seats": p.seats.iter().map(|s| s.0).collect::<Vec<_>>(),
        })),
        "registration_mode": view.registration_mode,
        "st_choice_mode": view.st_choice_mode,
        "host_lie_queue_len": view.host_lie_queue_len,
        "red_herring": view.red_herring.map(|s| s.0),
        "demon_bluffs": view.demon_bluffs,
        "winner": view.winner.map(winner_json),
    }))
}

fn tool_say(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let text = args
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid_params("say requires text"))?
        .to_string();
    let to = match args.get("to") {
        None | Some(Value::Null) => None,
        Some(v) => Some(seat_id(v)?),
    };
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    let event_id = tools::say(game, &token, text, to).map_err(tool_err)?;
    Ok(json!({ "event_id": event_id }))
}

fn tool_st_announce(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let host = any_token(&args)?;
    let text = args
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid_params("st_announce requires text"))?
        .to_string();
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    let event_id = tools::st_announce(game, &host, text).map_err(tool_err)?;
    Ok(json!({ "event_id": event_id }))
}

fn tool_night_action(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let payload = parse_night_payload(&args)?;
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    tools::night_action(game, &token, payload).map_err(tool_err)?;
    Ok(json!({ "ok": true }))
}

fn parse_night_payload(args: &Value) -> Result<NightActionPayload, RpcError> {
    // Nested `payload` object or flat fields.
    let p = args.get("payload").unwrap_or(args);
    if let Some(kind) = p
        .get("kind")
        .or_else(|| p.get("type"))
        .and_then(|v| v.as_str())
    {
        return match kind {
            "ack" | "Ack" => Ok(NightActionPayload::Ack),
            "pick_one" | "PickOne" => {
                let t = p
                    .get("target")
                    .ok_or_else(|| invalid_params("PickOne needs target"))?;
                Ok(NightActionPayload::PickOne {
                    target: seat_id(t)?,
                })
            }
            "pick_two" | "PickTwo" => {
                let a = p
                    .get("a")
                    .or_else(|| p.get("target_a"))
                    .ok_or_else(|| invalid_params("PickTwo needs a"))?;
                let b = p
                    .get("b")
                    .or_else(|| p.get("target_b"))
                    .ok_or_else(|| invalid_params("PickTwo needs b"))?;
                Ok(NightActionPayload::PickTwo {
                    a: seat_id(a)?,
                    b: seat_id(b)?,
                })
            }
            "pick_character" | "PickCharacter" => {
                let name = p
                    .get("name")
                    .or_else(|| p.get("character"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| invalid_params("PickCharacter needs name"))?;
                Ok(NightActionPayload::PickCharacter {
                    name: name.to_string(),
                })
            }
            other => Err(invalid_params(format!(
                "unknown night payload kind: {other}"
            ))),
        };
    }
    if p.get("ack").and_then(|v| v.as_bool()) == Some(true)
        || p.get("action").and_then(|v| v.as_str()) == Some("ack")
    {
        return Ok(NightActionPayload::Ack);
    }
    if let Some(t) = p.get("target") {
        return Ok(NightActionPayload::PickOne {
            target: seat_id(t)?,
        });
    }
    if let (Some(a), Some(b)) = (p.get("a").or_else(|| p.get("targets")), p.get("b")) {
        // targets: [a,b] handled below
        let _ = a;
        let _ = b;
    }
    if let Some(arr) = p.get("targets").and_then(|v| v.as_array()) {
        if arr.len() == 2 {
            return Ok(NightActionPayload::PickTwo {
                a: seat_id(&arr[0])?,
                b: seat_id(&arr[1])?,
            });
        }
    }
    if let (Some(a), Some(b)) = (p.get("a"), p.get("b")) {
        return Ok(NightActionPayload::PickTwo {
            a: seat_id(a)?,
            b: seat_id(b)?,
        });
    }
    if let Some(name) = p
        .get("character")
        .or_else(|| p.get("character_guess"))
        .and_then(|v| v.as_str())
    {
        return Ok(NightActionPayload::PickCharacter {
            name: name.to_string(),
        });
    }
    // Default: ack (info-only wakes)
    Ok(NightActionPayload::Ack)
}

fn tool_day_action(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let payload = {
        let p = args.get("payload").unwrap_or(&args);
        let action = p
            .get("action")
            .or_else(|| p.get("kind"))
            .and_then(|v| v.as_str())
            .unwrap_or("slay");
        match action {
            "slay" | "Slay" | "slayer" => {
                let t = p
                    .get("target")
                    .ok_or_else(|| invalid_params("day_action slay needs target"))?;
                DayActionPayload::Slay {
                    target: seat_id(t)?,
                }
            }
            other => {
                return Err(invalid_params(format!("unknown day action: {other}")));
            }
        }
    };
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    tools::day_action(game, &token, payload).map_err(tool_err)?;
    Ok(json!({ "ok": true }))
}

fn tool_nominate(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let target = seat_id(
        args.get("target")
            .ok_or_else(|| invalid_params("nominate requires target"))?,
    )?;
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    tools::nominate(game, &token, target).map_err(tool_err)?;
    Ok(json!({ "ok": true }))
}

fn tool_vote(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let nominee = seat_id(
        args.get("nominee")
            .or_else(|| args.get("target"))
            .ok_or_else(|| invalid_params("vote requires nominee"))?,
    )?;
    let support = args
        .get("support")
        .or_else(|| args.get("yes"))
        .and_then(|v| v.as_bool())
        .ok_or_else(|| invalid_params("vote requires support (bool)"))?;
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    tools::vote(game, &token, nominee, support).map_err(tool_err)?;
    Ok(json!({ "ok": true }))
}

fn tool_pass_vote(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let token = any_token(&args)?;
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    tools::pass_vote(game, &token).map_err(tool_err)?;
    Ok(json!({ "ok": true }))
}

fn tool_open_nominations(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    host_phase_tool(store, args, tools::open_nominations)
}

fn tool_close_vote(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    host_phase_tool(store, args, tools::close_vote)
}

fn tool_end_nominations(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    host_phase_tool(store, args, tools::end_nominations)
}

fn tool_skip_night_action(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    host_phase_tool(store, args, tools::skip_night_action)
}

fn tool_host_queue_lie(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let host = any_token(&args)?;
    let text = args
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid_params("host_queue_lie requires text"))?
        .to_string();
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    tools::host_queue_lie(game, &host, text).map_err(tool_err)?;
    Ok(json!({
        "ok": true,
        "host_lie_queue_len": game.host_lie_queue.len()
    }))
}

fn tool_host_decide(store: &mut GameStore, args: Value) -> Result<Value, RpcError> {
    let game_id = require_game_id(&args)?;
    let host = any_token(&args)?;
    let ty = args
        .get("type")
        .or_else(|| args.get("decision"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| invalid_params("host_decide requires type"))?;
    let decision = match ty {
        "mayor_redirect" => {
            let choice_s = args
                .get("choice")
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid_params("mayor_redirect requires choice"))?;
            let choice = match choice_s {
                "kill_mayor" => MayorRedirectChoice::KillMayor,
                "nobody" => MayorRedirectChoice::Nobody,
                "kill_other" => {
                    let target = args
                        .get("target")
                        .ok_or_else(|| invalid_params("kill_other requires target seat"))?;
                    // Allow string "nobody" as alias.
                    if target.as_str() == Some("nobody") {
                        MayorRedirectChoice::Nobody
                    } else {
                        MayorRedirectChoice::KillOther {
                            target: seat_id(target)?,
                        }
                    }
                }
                other => return Err(invalid_params(format!("unknown mayor choice: {other}"))),
            };
            HostDecision::MayorRedirect { choice }
        }
        "starpass_pick" => {
            let minion = args
                .get("target")
                .or_else(|| args.get("minion"))
                .or_else(|| args.get("seat"))
                .ok_or_else(|| invalid_params("starpass_pick requires target/minion seat"))?;
            HostDecision::StarpassPick {
                minion: seat_id(minion)?,
            }
        }
        "night_info" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| invalid_params("night_info requires text"))?
                .to_string();
            HostDecision::NightInfo { text }
        }
        other => return Err(invalid_params(format!("unknown host_decide type: {other}"))),
    };
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    tools::host_decide(game, &host, decision).map_err(tool_err)?;
    Ok(json!({ "ok": true, "phase": format!("{:?}", game.phase) }))
}

fn host_phase_tool<F>(store: &mut GameStore, args: Value, f: F) -> Result<Value, RpcError>
where
    F: FnOnce(&mut crate::game::Game, &Token) -> Result<(), ToolError>,
{
    let game_id = require_game_id(&args)?;
    let host = any_token(&args)?;
    let game = store
        .get_mut(game_id)
        .ok_or_else(|| tool_err(ToolError::BadRequest("unknown game_id")))?;
    f(game, &host).map_err(tool_err)?;
    Ok(json!({ "ok": true, "phase": format!("{:?}", game.phase) }))
}

// ── JSON serializers for domain types ────────────────────────────────────────

fn winner_json(w: Winner) -> Value {
    match w {
        Winner::Good => json!("Good"),
        Winner::Evil => json!("Evil"),
    }
}

fn choice_schema_json(s: &ChoiceSchema) -> Value {
    match s {
        ChoiceSchema::Ack => json!({ "kind": "ack" }),
        ChoiceSchema::PickOne {
            any_seat,
            living_only,
            exclude_self,
        } => json!({
            "kind": "pick_one",
            "any_seat": any_seat,
            "living_only": living_only,
            "exclude_self": exclude_self,
        }),
        ChoiceSchema::PickTwo { any_seat } => json!({
            "kind": "pick_two",
            "any_seat": any_seat,
        }),
    }
}

pub(crate) fn public_event_json(e: &PublicEvent) -> Value {
    match e {
        PublicEvent::Chat {
            seat,
            name,
            text,
            to,
        } => {
            let mut o = json!({
                "type": "chat", "seat": seat.0, "name": name, "text": text
            });
            if let Some(t) = to {
                o.as_object_mut().unwrap().insert("to".into(), json!(t.0));
            }
            o
        }
        PublicEvent::StorytellerAnnounce { text } => {
            json!({ "type": "storyteller_announce", "text": text })
        }
        PublicEvent::Nominated { by, target } => {
            json!({ "type": "nominated", "by": by.0, "target": target.0 })
        }
        PublicEvent::VoteCast {
            seat,
            nominee,
            support,
        } => json!({
            "type": "vote_cast", "seat": seat.0, "nominee": nominee.0, "support": support
        }),
        PublicEvent::Executed { seat } => json!({ "type": "executed", "seat": seat.0 }),
        PublicEvent::NoExecution => json!({ "type": "no_execution" }),
        PublicEvent::DiedInNight { seats } => json!({
            "type": "died_in_night",
            "seats": seats.iter().map(|s| s.0).collect::<Vec<_>>()
        }),
        PublicEvent::PlayerDied { seat } => json!({ "type": "player_died", "seat": seat.0 }),
        PublicEvent::SlayerMiss { slayer, target } => json!({
            "type": "slayer_miss", "slayer": slayer.0, "target": target.0
        }),
        PublicEvent::PhaseChanged { summary } => {
            json!({ "type": "phase_changed", "summary": summary })
        }
        PublicEvent::GameEnded { winner } => json!({
            "type": "game_ended",
            "winner": format!("{winner:?}")
        }),
    }
}

pub(crate) fn private_message_json(m: &PrivateMessage) -> Value {
    match m {
        PrivateMessage::YouAre {
            character_label,
            team,
            rules_path,
            note,
        } => json!({
            "type": "you_are",
            "character_label": character_label,
            "team": format!("{team:?}"),
            "rules_path": rules_path,
            "note": note,
        }),
        PrivateMessage::NightPrompt { text } => json!({ "type": "night_prompt", "text": text }),
        PrivateMessage::NightResult { text } => json!({ "type": "night_result", "text": text }),
        PrivateMessage::EvilBriefing { text } => json!({ "type": "evil_briefing", "text": text }),
        PrivateMessage::System { text } => json!({ "type": "system", "text": text }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(store: &SharedStore, name: &str, args: Value) -> Value {
        let line = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        })
        .to_string();
        let resp = handle_line(store, &line).expect("response");
        serde_json::from_str(&resp).expect("json")
    }

    #[test]
    fn create_game_via_tools_call() {
        let store = new_shared_store();
        let resp = call(
            &store,
            "create_game",
            json!({
                "names": ["A", "B", "C", "D", "E"],
                "seed": 42
            }),
        );
        assert!(resp.get("error").is_none(), "{resp}");
        let sc = &resp["result"]["structuredContent"];
        assert_eq!(sc["game_id"], 1);
        assert!(sc["host_token"].as_str().unwrap().len() == 36);
        assert_eq!(sc["players"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn create_game_omitted_seed_is_not_zero() {
        let store = new_shared_store();
        let resp = call(
            &store,
            "create_game",
            json!({
                "names": ["A", "B", "C", "D", "E"]
            }),
        );
        assert!(resp.get("error").is_none(), "{resp}");
        let sc = &resp["result"]["structuredContent"];
        let host = sc["host_token"].as_str().unwrap();
        let game_id = sc["game_id"].as_u64().unwrap();
        let host_resp = call(
            &store,
            "get_host_state",
            json!({ "game_id": game_id, "host_token": host }),
        );
        assert!(host_resp.get("error").is_none(), "{host_resp}");
        let seed = host_resp["result"]["structuredContent"]["seed"]
            .as_u64()
            .expect("seed");
        let salt = host_resp["result"]["structuredContent"]["secret_salt"]
            .as_u64()
            .expect("secret_salt");
        // CSPRNG seed: must not silently default to 0.
        assert_ne!(seed, 0, "omitted seed must not default to 0");
        // secret_salt is present for host (player views never get it).
        let _ = salt;
    }

    #[test]
    fn tools_list_includes_create_game() {
        let store = new_shared_store();
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let resp: Value = serde_json::from_str(&handle_line(&store, line).unwrap()).unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "create_game"));
    }

    #[test]
    fn initialize_ok() {
        let store = new_shared_store();
        let line = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#;
        let resp: Value = serde_json::from_str(&handle_line(&store, line).unwrap()).unwrap();
        assert_eq!(resp["result"]["serverInfo"]["name"], "botc-mcp");
    }

    /// Every tool must publish a real schema so model agents can see its arguments
    /// instead of guessing field names or reading the source.
    #[test]
    fn every_tool_publishes_a_real_input_schema() {
        // The only tools that genuinely take no arguments.
        const NO_ARG_TOOLS: &[&str] = &["list_characters", "list_rules_topics"];
        for t in tool_descriptors() {
            let name = t["name"].as_str().unwrap();
            let schema = &t["inputSchema"];
            assert_eq!(schema["type"], "object", "{name}: schema must be an object");
            let props = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{name}: schema has no properties key"));
            if NO_ARG_TOOLS.contains(&name) {
                continue;
            }
            assert!(
                !props.is_empty(),
                "{name}: empty properties — agents can't see its arguments"
            );
            // Every property must carry a type and a description.
            for (field, spec) in props {
                assert!(spec.get("type").is_some(), "{name}.{field}: missing type");
                assert!(
                    spec.get("description").is_some(),
                    "{name}.{field}: missing description"
                );
            }
        }
    }

    /// Spot-check that published schemas match what the dispatcher actually parses.
    #[test]
    fn schemas_match_dispatch_parsing() {
        let by_name = |n: &str| {
            tool_descriptors()
                .into_iter()
                .find(|t| t["name"] == n)
                .unwrap()["inputSchema"]
                .clone()
        };
        let req = |s: &Value| -> Vec<String> {
            s["required"]
                .as_array()
                .map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect())
                .unwrap_or_default()
        };
        let say = by_name("say");
        assert!(req(&say).contains(&"text".to_string()), "say parses `text`");
        let vote = by_name("vote");
        assert!(req(&vote).contains(&"nominee".to_string()));
        assert!(req(&vote).contains(&"support".to_string()));
        let nominate = by_name("nominate");
        assert!(req(&nominate).contains(&"target".to_string()));
        let na = by_name("night_action");
        assert!(na["properties"]["payload"]["properties"]["target"].is_object());
        let hd = by_name("host_decide");
        let types: Vec<&str> = hd["properties"]["type"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["night_info", "mayor_redirect", "starpass_pick"]);
    }
}
