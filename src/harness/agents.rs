//! Spawn headless agent sessions with per-agent MCP access.

mod claude_auth;
mod claude_models;
pub(crate) use claude_models::valid_claude_id;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::game::SeatId;
use crate::harness::prompts;
use crate::harness::scheduler::SchedTarget;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRole {
    Host,
    Player { seat: SeatId },
}

/// Which backend runs a seat's turns. A game can mix backends per seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    #[default]
    Grok,
    Claude,
    OpenRouter,
    Ollama,
    Nemotron,
}

impl Backend {
    /// Stable lowercase tag used in the results corpus and the setup UI.
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Grok => "grok",
            Backend::Claude => "claude",
            Backend::OpenRouter => "openrouter",
            Backend::Ollama => "ollama",
            Backend::Nemotron => "nemotron",
        }
    }

    /// Cycle to another backend by `delta` steps (setup picker; wraps both ways).
    pub fn cycle(self, delta: i32) -> Self {
        const N: i32 = 4;
        match (self as i32 + delta).rem_euclid(N) {
            0 => Backend::Grok,
            1 => Backend::Claude,
            2 => Backend::OpenRouter,
            _ => Backend::Ollama,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub role: AgentRole,
    pub display_name: String,
    pub token: String,
    pub game_id: u64,
    /// Model this agent's sessions run on (picked per seat in setup).
    pub model: String,
    /// Which backend runs this seat's turns.
    pub backend: Backend,
}

#[derive(Debug, Clone)]
pub struct HarnessConfig {
    /// Number of player seats (5–15). Host is +1 session.
    pub player_count: usize,
    /// Default Grok model for seats assigned to that backend.
    pub model: String,
    /// Grok model IDs discovered at TUI startup.
    pub available_models: Vec<String>,
    pub grok_bin: PathBuf,
    /// Path to the `claude` (Claude Code) binary for claude-backed seats.
    pub claude_bin: PathBuf,
    pub claude_models: Vec<String>,
    pub claude_catalog_cached: bool,
    pub claude_model: String,
    pub ollama_models: Vec<String>,
    pub nemotron_models: Vec<String>,
    pub openrouter_models: Vec<String>,
    pub openrouter_model: String,
    pub openrouter_reasoning: super::openrouter::Reasoning,
    pub reasoning_log: Option<Arc<Mutex<fs::File>>>,
    pub agent_mcp_bin: PathBuf,
    pub work_root: PathBuf,
    pub socket_path: PathBuf,
    pub max_turns_per_tick: u32,
    pub seed: Option<u64>,
    pub st_choice_mode: String,
    /// Built-in grok tools to REMOVE from each agent (`--disallowed-tools`). The game
    /// is played only through the `botc` MCP server (reached via search_tool/use_tool),
    /// so agents don't need shell/file tools — removing them stops them exploring the
    /// filesystem for source / other seats' tokens. NEVER remove search_tool/use_tool.
    pub disallowed_tools: Vec<String>,
    /// grok `--sandbox` profile confining filesystem/network (defense in depth).
    pub grok_sandbox: Option<String>,
    /// Pass `--no-memory` so agents don't inherit the user's global coding context.
    pub no_memory: bool,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            player_count: 5,
            // Placeholder until `load_models_from_grok` (or the caller) fills it.
            model: "grok-build".into(),
            available_models: Vec::new(),
            grok_bin: PathBuf::from("grok"),
            // Kept PURE — App::new discovers the real binary / model list at TUI start
            // (mirrors grok's available_models staying empty here).
            claude_bin: PathBuf::from("claude"),
            claude_models: Vec::new(),
            claude_catalog_cached: false,
            claude_model: claude_models::FALLBACK[0].into(),
            ollama_models: Vec::new(),
            nemotron_models: Vec::new(),
            openrouter_models: Vec::new(),
            openrouter_model: "openrouter/auto".into(),
            openrouter_reasoning: Default::default(),
            reasoning_log: None,
            agent_mcp_bin: PathBuf::from("botc-agent-mcp"),
            work_root: PathBuf::from("/tmp/botc-harness"),
            socket_path: PathBuf::from("/tmp/botc-harness/engine.sock"),
            // Continuous await_turn sessions need many tool rounds per process life
            // (each wake + idle re-poll is a turn). Not a per-game-action cap.
            max_turns_per_tick: 500,
            seed: Some(42),
            st_choice_mode: "host_first".into(),
            // grok-build is a software-engineering agent; with a shell it hunts for
            // source/tokens instead of playing. Strip every file/shell/edit/search
            // built-in, keeping only the MCP dispatch tools (search_tool/use_tool)
            // and todo_write. NOTE: removals must be self-consistent — search_replace
            // (edit) requires read_file, so both go together, or grok won't start.
            disallowed_tools: [
                "run_terminal_command",
                "read_file",
                "list_dir",
                "search_replace",
                "grep",
                "get_command_or_subagent_output",
                "kill_command_or_subagent",
                "image_edit",
                "web_search",
                "x_keyword_search",
                "x_semantic_search",
                "x_thread_fetch",
                "x_user_search",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            grok_sandbox: Some("workspace".into()),
            no_memory: true,
        }
    }
}

impl HarnessConfig {
    /// Models offered in the setup picker for `backend`.
    pub fn models_for(&self, backend: Backend) -> &[String] {
        match backend {
            Backend::Grok => &self.available_models,
            Backend::Claude => &self.claude_models,
            Backend::OpenRouter => &self.openrouter_models,
            Backend::Ollama => &self.ollama_models,
            Backend::Nemotron => &self.nemotron_models,
        }
    }

    /// Default model for `backend` — the pick a seat snaps to when its backend changes.
    pub fn default_model(&self, backend: Backend) -> String {
        match backend {
            Backend::Grok => self.model.clone(),
            Backend::Claude => self.claude_model.clone(),
            Backend::OpenRouter => self.openrouter_model.clone(),
            Backend::Nemotron => self.nemotron_models.first().cloned().unwrap_or_default(),
            Backend::Ollama => self
                .ollama_models
                .first()
                .cloned()
                .unwrap_or_else(|| "qwen3.5:9b".into()),
        }
    }
}

/// Locate the `claude` (Claude Code) binary: `$PATH`, then `~/.local/bin/claude`,
/// else the bare name (spawn will surface a clear error if truly absent).
pub fn find_claude() -> PathBuf {
    if let Ok(p) = which("claude") {
        return p;
    }
    if let Some(home) = std::env::var_os("HOME") {
        let p = Path::new(&home).join(".local/bin/claude");
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("claude")
}

pub fn load_claude_models() -> Vec<String> {
    claude_models::catalog().0
}

impl HarnessConfig {
    pub(crate) fn load_claude_models(&mut self) {
        (self.claude_models, self.claude_catalog_cached) = claude_models::catalog();
        self.claude_model = self
            .claude_models
            .iter()
            .find(|id| id.starts_with("claude-opus-"))
            .unwrap_or(&self.claude_models[0])
            .clone();
    }
}

/// Parse the human-readable output of `grok models`.
///
/// Expected shape (from the CLI today):
/// ```text
/// Default model: grok-code-fast-1
///
/// Available models:
///   - v9-stickynote
///   * grok-code-fast-1 (default)
/// ```
///
/// Returns `(models, default_id)`. Models keep the order from the CLI. The default
/// is taken from the `Default model:` line when present, else from a `* … (default)`
/// bullet.
pub fn parse_grok_models_output(stdout: &str) -> (Vec<String>, Option<String>) {
    let mut models = Vec::new();
    let mut default: Option<String> = None;
    for line in stdout.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Default model:") {
            let id = rest.trim();
            if !id.is_empty() {
                default = Some(id.to_string());
            }
            continue;
        }
        let rest = if let Some(r) = t.strip_prefix("* ") {
            r
        } else if let Some(r) = t.strip_prefix("- ") {
            r
        } else {
            continue;
        };
        // First token is the model id; ignore a trailing "(default)" label.
        let id = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() {
            continue;
        }
        if !models.iter().any(|m| m == &id) {
            models.push(id);
        }
    }
    (models, default)
}

/// Run `grok models` and return the available model ids plus the CLI default.
///
/// On failure (binary missing, non-zero exit, empty parse) returns an empty list
/// and `None` — the caller should keep whatever `model` it already has.
pub fn discover_models(grok_bin: &Path) -> (Vec<String>, Option<String>) {
    let mut cmd = Command::new(grok_bin);
    claude_auth::clear_oauth(&mut cmd);
    let output = match cmd
        .arg("models")
        .env_remove("OPENROUTER_API_KEY")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            crate::dlog!("models: failed to run `{} models`: {e}", grok_bin.display());
            return (Vec::new(), None);
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        crate::dlog!(
            "models: `{} models` exit={:?} stderr={}",
            grok_bin.display(),
            output.status.code(),
            clip_for_log(&stderr, 200)
        );
        // Some builds still print the list on stdout even with a weird exit — try parse.
    }
    let (models, default) = parse_grok_models_output(&stdout);
    if models.is_empty() {
        // Fallback: sometimes the list is on stderr (or mixed).
        let (m2, d2) = parse_grok_models_output(&stderr);
        if !m2.is_empty() {
            return (m2, d2.or(default));
        }
        crate::dlog!(
            "models: no models parsed from `{} models` (stdout={})",
            grok_bin.display(),
            clip_for_log(&stdout, 200)
        );
    }
    (models, default)
}

fn clip_for_log(s: &str, max: usize) -> String {
    let s = s.replace('\n', "\\n");
    if s.chars().count() <= max {
        s
    } else {
        let cut: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

impl HarnessConfig {
    /// Fill [`Self::available_models`] (and optionally [`Self::model`]) from
    /// `grok models`. Returns a short status note for the setup screen.
    pub fn load_models_from_grok(&mut self) -> String {
        let (models, default) = discover_models(&self.grok_bin);
        if models.is_empty() {
            // Keep a one-entry picker so ←/→ is not a no-op, using the current model.
            if self.available_models.is_empty() {
                self.available_models = vec![self.model.clone()];
            }
            return format!(
                "model list: could not read `{} models` — using {}",
                self.grok_bin.display(),
                self.model
            );
        }
        self.available_models = models;
        if let Some(d) = default {
            if self.available_models.iter().any(|m| m == &d) {
                self.model = d;
            } else {
                self.model = self.available_models[0].clone();
            }
        } else if !self.available_models.iter().any(|m| m == &self.model) {
            self.model = self.available_models[0].clone();
        }
        format!(
            "models: {} from `{} models` · selected {}",
            self.available_models.len(),
            self.grok_bin.display(),
            self.model
        )
    }

    /// Index of `self.model` in [`Self::available_models`], or `None` if custom.
    pub fn model_index(&self) -> Option<usize> {
        self.available_models.iter().position(|m| m == &self.model)
    }

    /// Cycle the model picker by `delta` steps (±1 for next/prev).
    ///
    /// If the current model is not in the list, `delta > 0` jumps to the first
    /// entry and `delta < 0` to the last.
    pub fn cycle_model(&mut self, delta: i32) {
        self.model = cycle_in_list(&self.model, &self.available_models, delta);
    }
}

/// Step `current` through `list` by `delta` (wrapping). An unknown `current`
/// lands on the first entry going forward, the last going backward. Used by the
/// per-seat model pickers in setup.
pub fn cycle_in_list(current: &str, list: &[String], delta: i32) -> String {
    if list.is_empty() || delta == 0 {
        return current.to_string();
    }
    let n = list.len() as i32;
    let idx = match list.iter().position(|m| m == current) {
        Some(i) => {
            let next = ((i as i32 + delta) % n + n) % n;
            next as usize
        }
        None if delta > 0 => 0,
        None => list.len() - 1,
    };
    list[idx].clone()
}

/// Per-agent child process coordination.
///
/// Critical: **never** hold the slot mutex across a blocking `Child::wait()`.
/// The waiter uses `try_wait` + short sleeps; `take_and_kill` must be able to
/// acquire the lock while a child is still running and deliver SIGKILL.
#[derive(Debug, Default)]
enum ChildState {
    #[default]
    Empty,
    Running(Child),
    /// Reaped by kill or natural exit; waiter may still consume the status.
    Exited(std::process::ExitStatus),
}

#[derive(Debug, Default)]
struct ChildSlot {
    inner: Mutex<ChildState>,
}

impl ChildSlot {
    fn store(&self, child: Child) {
        *self.inner.lock().unwrap() = ChildState::Running(child);
    }

    /// Kill + reap if still running. Must not block on a waiter-held lock.
    fn take_and_kill(&self) {
        let mut g = self.inner.lock().unwrap();
        if let ChildState::Running(mut c) = std::mem::replace(&mut *g, ChildState::Empty) {
            let _ = c.kill();
            match c.wait() {
                Ok(st) => *g = ChildState::Exited(st),
                Err(_) => *g = ChildState::Empty,
            }
        }
    }

    /// Block until the child exits (or is killed/reaped). Only holds the mutex
    /// briefly around `try_wait` / state reads — never across a blocking wait.
    fn wait_exit(&self) -> Option<std::process::ExitStatus> {
        loop {
            let mut g = self.inner.lock().unwrap();
            match &mut *g {
                ChildState::Empty => return None,
                ChildState::Exited(st) => {
                    let st = *st;
                    *g = ChildState::Empty;
                    return Some(st);
                }
                ChildState::Running(c) => match c.try_wait() {
                    Ok(Some(st)) => {
                        *g = ChildState::Empty;
                        return Some(st);
                    }
                    Ok(None) => {
                        drop(g);
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => {
                        *g = ChildState::Empty;
                        return None;
                    }
                },
            }
        }
    }
}

/// Token spend from one reported usage event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickUsage {
    pub input_tokens: u64,
    pub cache_read_input_tokens: u64,
    /// Cache-write prompt tokens reported by Claude or OpenRouter.
    pub cache_creation_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    /// Full prompt and output token count including cache.
    pub total_tokens: u64,
    pub num_turns: Option<u32>,
}

impl TickUsage {
    pub fn accumulate(&mut self, other: &TickUsage) {
        self.input_tokens += other.input_tokens;
        self.cache_read_input_tokens += other.cache_read_input_tokens;
        self.cache_creation_input_tokens += other.cache_creation_input_tokens;
        self.output_tokens += other.output_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
        self.total_tokens += other.total_tokens;
        // num_turns: sum tool-loop rounds across ticks.
        self.num_turns = match (self.num_turns, other.num_turns) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
    }
}

/// Context window fill (grok: session `signals.json`; claude: result `modelUsage`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextWindow {
    pub tokens_used: u64,
    pub window_tokens: u64,
    /// Integer percent, 0–100.
    pub usage_pct: u32,
    /// How this reading was derived, so consumers don't average unlike quantities:
    /// `"grok_signals"` (cumulative fill) vs `"claude_modelusage"` (per-request est.).
    pub source: &'static str,
}

impl ContextWindow {
    pub fn short(&self) -> String {
        if self.window_tokens > 0 {
            format!(
                "ctx {}% ({} / {})",
                self.usage_pct,
                format_token_count(self.tokens_used),
                format_token_count(self.window_tokens)
            )
        } else {
            format!("ctx {}%", self.usage_pct)
        }
    }
}

/// Per-agent cumulative spend + latest context window for UI / ranking.
#[derive(Debug, Clone, Default)]
pub struct AgentUsage {
    pub last_tick: Option<TickUsage>,
    /// Sum of per-tick totals over the whole game.
    pub game_total: TickUsage,
    pub ticks_with_usage: u32,
    pub context: Option<ContextWindow>,
}

impl AgentUsage {
    pub fn record_tick(&mut self, tick: TickUsage) {
        self.game_total.accumulate(&tick);
        self.ticks_with_usage = self.ticks_with_usage.saturating_add(1);
        self.last_tick = Some(tick);
    }

    /// Compact board line: `Σ48k · last 12k · ctx 7% (36k/512k)`.
    pub fn board_short(&self) -> String {
        let mut parts = Vec::new();
        if self.game_total.total_tokens > 0 {
            parts.push(format!(
                "Σ{}",
                format_token_count(self.game_total.total_tokens)
            ));
        }
        if let Some(t) = &self.last_tick {
            if t.total_tokens > 0 {
                parts.push(format!("last {}", format_token_count(t.total_tokens)));
            }
        }
        if let Some(c) = &self.context {
            parts.push(c.short());
        }
        if parts.is_empty() {
            "—".into()
        } else {
            parts.join(" · ")
        }
    }
}

/// Human token count: `940`, `12k`, `1.2M`.
pub fn format_token_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{}k", (n + 500) / 1_000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Parse `usage` (+ optional `num_turns`) from a streaming-json `end` / result object.
pub fn parse_tick_usage(v: &Value) -> Option<TickUsage> {
    let usage = v.get("usage")?;
    let u64_field = |key: &str| -> u64 {
        usage
            .get(key)
            .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f as u64)))
            .unwrap_or(0)
    };
    let total = u64_field("total_tokens");
    let input = u64_field("input_tokens");
    let cache = u64_field("cache_read_input_tokens");
    let output = u64_field("output_tokens");
    let reasoning = u64_field("reasoning_tokens");
    // Some payloads omit total_tokens — reconstruct.
    let total = if total > 0 {
        total
    } else {
        input.saturating_add(cache).saturating_add(output)
    };
    if total == 0 && input == 0 && output == 0 {
        return None;
    }
    let num_turns = v
        .get("num_turns")
        .and_then(|x| x.as_u64())
        .map(|n| n as u32);
    Some(TickUsage {
        input_tokens: input,
        cache_read_input_tokens: cache,
        // Grok folds cache writes into total_tokens already; no separate field.
        cache_creation_input_tokens: 0,
        output_tokens: output,
        reasoning_tokens: reasoning,
        total_tokens: total,
        num_turns,
    })
}

/// Parse usage from one streaming-json stdout line (`type: end` preferred).
pub fn parse_stream_line_usage(line: &str) -> Option<TickUsage> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    // `end` is the documented spend carrier; also accept a bare result-shaped line.
    if matches!(ty, "end" | "max_turns_reached" | "result" | "") {
        return parse_tick_usage(&v);
    }
    // Nested usage under some wrappers.
    if let Some(inner) = v.get("result") {
        return parse_tick_usage(inner);
    }
    None
}

/// Read context-window fill from Grok's session `signals.json` for this workdir + id.
pub fn read_session_context(workdir: &Path, session_id: &str) -> Option<ContextWindow> {
    let path = grok_session_signals_path(workdir, session_id)?;
    let text = fs::read_to_string(&path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let tokens_used = v
        .get("contextTokensUsed")
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let window_tokens = v
        .get("contextWindowTokens")
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let usage_pct = v
        .get("contextWindowUsage")
        .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f as u64)))
        .unwrap_or(0) as u32;
    if tokens_used == 0 && window_tokens == 0 && usage_pct == 0 {
        return None;
    }
    Some(ContextWindow {
        tokens_used,
        window_tokens,
        usage_pct,
        source: "grok_signals",
    })
}

/// `<workdir>/.grok/sessions/{url-encoded-abs-cwd}/{session_id}/signals.json`
///
/// Grok sessions are stored under the isolated workdir.
fn grok_session_signals_path(workdir: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty() {
        return None;
    }
    let abs = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    let encoded = abs.to_string_lossy().replace('/', "%2F");
    Some(
        abs.join(".grok/sessions")
            .join(encoded)
            .join(session_id)
            .join("signals.json"),
    )
}

#[derive(Debug)]
pub struct LiveAgent {
    pub config: AgentConfig,
    /// Mutable so a failed first run can mint a fresh UUID.
    pub session_id: Arc<Mutex<String>>,
    pub workdir: PathBuf,
    /// Live stream buffer (kinded lines for coloured, un-chunked display).
    pub log: Arc<Mutex<Vec<LogLine>>>,
    /// True while a headless child for this agent is alive.
    pub running: Arc<Mutex<bool>>,
    /// True after a child exits with stream evidence of a session.
    pub session_started: Arc<Mutex<bool>>,
    /// Token spend + context window (updated each tick).
    pub usage: Arc<Mutex<AgentUsage>>,
    /// Reconnect attempts since the start of play or the last explicit budget reset.
    pub reconnects: u32,
    child: Arc<ChildSlot>,
}

pub struct AgentPool {
    inference: Option<super::nemotron::Worker>,
    auth: claude_auth::Auth,
    pub agents: Vec<LiveAgent>,
    pub cfg: HarnessConfig,
}

const MAX_RECONNECTS: u32 = 8;

/// Result of attempting to tick one agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    Spawned,
    SkippedStillRunning,
}

impl AgentPool {
    pub fn prepare(cfg: &HarnessConfig, agents: Vec<AgentConfig>) -> std::io::Result<Self> {
        let auth = if agents.iter().any(|a| a.backend == Backend::Claude) {
            claude_auth::Auth::prepare(&cfg.claude_bin)?
        } else {
            claude_auth::Auth::default()
        };
        fs::create_dir_all(&cfg.work_root)?;
        let mut live = Vec::new();
        for a in agents {
            let label = match a.role {
                AgentRole::Host => "host".to_string(),
                AgentRole::Player { seat } => format!("seat{}", seat.0),
            };
            let workdir = cfg.work_root.join(&label);
            match a.backend {
                Backend::Grok => {
                    fs::create_dir_all(workdir.join(".grok"))?;
                    write_agent_mcp_config(&workdir, cfg, &a.token, a.game_id, a.role)?;
                }
                Backend::Claude => {
                    fs::create_dir_all(workdir.join(".claude"))?;
                    write_claude_mcp_config(&workdir, cfg, &a.token, a.game_id, a.role)?;
                }
                Backend::OpenRouter | Backend::Ollama | Backend::Nemotron => {
                    fs::create_dir_all(&workdir)?;
                    write_agent_token(&workdir, &a.token)?;
                }
            }
            let session_id = uuid::Uuid::new_v4().to_string();
            live.push(LiveAgent {
                config: a,
                session_id: Arc::new(Mutex::new(session_id)),
                workdir,
                log: Arc::new(Mutex::new(Vec::new())),
                running: Arc::new(Mutex::new(false)),
                session_started: Arc::new(Mutex::new(false)),
                usage: Arc::new(Mutex::new(AgentUsage::default())),
                reconnects: 0,
                child: Arc::new(ChildSlot::default()),
            });
        }
        let inference = super::nemotron::Worker::start(&cfg.socket_path, &live)?;
        Ok(Self {
            inference,
            auth,
            agents: live,
            cfg: cfg.clone(),
        })
    }

    /// Kick off every agent. One spawn failure does not abort the rest.
    pub fn kickoff_all(&mut self, n_players: usize) -> std::io::Result<usize> {
        let mut n = 0;
        let mut last_err: Option<std::io::Error> = None;
        for agent in &mut self.agents {
            let prompt = match agent.config.role {
                AgentRole::Host => {
                    prompts::host_kickoff(agent.config.game_id, n_players, &self.cfg.st_choice_mode)
                }
                AgentRole::Player { seat } => prompts::player_kickoff(
                    &agent.config.display_name,
                    seat,
                    agent.config.game_id,
                    n_players,
                ),
            };
            match spawn_tick(&self.cfg, &mut self.auth, agent, &prompt) {
                Ok(TickOutcome::Spawned) => n += 1,
                Ok(TickOutcome::SkippedStillRunning) => {}
                Err(e) => last_err = Some(e),
            }
        }
        if n == 0 {
            if let Some(e) = last_err {
                return Err(e);
            }
        }
        Ok(n)
    }

    /// One more multi-turn tick for every agent.
    pub fn tick_all(&mut self, public_summary: &str, host_hint: &str) -> std::io::Result<usize> {
        let mut n = 0;
        let mut last_err: Option<std::io::Error> = None;
        for agent in &mut self.agents {
            let prompt = match agent.config.role {
                AgentRole::Host => {
                    prompts::host_tick(agent.config.game_id, public_summary, host_hint)
                }
                AgentRole::Player { seat } => prompts::player_tick(
                    &agent.config.display_name,
                    seat,
                    agent.config.game_id,
                    public_summary,
                ),
            };
            match spawn_tick(&self.cfg, &mut self.auth, agent, &prompt) {
                Ok(TickOutcome::Spawned) => n += 1,
                Ok(TickOutcome::SkippedStillRunning) => {}
                Err(e) => last_err = Some(e),
            }
        }
        if n == 0 {
            if let Some(e) = last_err {
                return Err(e);
            }
        }
        Ok(n)
    }

    /// Turn-routed tick: run only the agents the scheduler selected this
    /// cycle, each with a targeted role/phase prompt. Skips agents whose previous
    /// tick is still running. Returns how many were spawned.
    pub fn tick_scheduled(
        &mut self,
        targets: &[SchedTarget],
        public_summary: &str,
        host_hint: &str,
    ) -> std::io::Result<usize> {
        let mut n = 0;
        let mut last_err: Option<std::io::Error> = None;
        for target in targets {
            let idx = match target {
                SchedTarget::Host(_) => self
                    .agents
                    .iter()
                    .position(|a| matches!(a.config.role, AgentRole::Host)),
                SchedTarget::Player { seat, .. } => {
                    let seat = *seat;
                    self.agents.iter().position(
                        |a| matches!(a.config.role, AgentRole::Player { seat: s } if s == seat),
                    )
                }
            };
            let Some(idx) = idx else { continue };
            let prompt = match target {
                SchedTarget::Host(task) => {
                    let a = &self.agents[idx];
                    prompts::host_task_tick(a.config.game_id, task, public_summary, host_hint)
                }
                SchedTarget::Player { seat, task } => {
                    let a = &self.agents[idx];
                    prompts::player_task_tick(
                        &a.config.display_name,
                        *seat,
                        a.config.game_id,
                        task,
                        public_summary,
                    )
                }
            };
            match spawn_tick(&self.cfg, &mut self.auth, &mut self.agents[idx], &prompt) {
                Ok(TickOutcome::Spawned) => n += 1,
                Ok(TickOutcome::SkippedStillRunning) => {}
                Err(e) => last_err = Some(e),
            }
        }
        if n == 0 {
            if let Some(e) = last_err {
                return Err(e);
            }
        }
        Ok(n)
    }

    pub(super) fn release_inference(&mut self) {
        self.inference.take();
    }

    /// Kill all agent children and remove workdirs containing tokens.
    pub fn stop_all(&mut self) {
        for agent in &mut self.agents {
            agent.child.take_and_kill();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while self.agents.iter().any(|a| *a.running.lock().unwrap())
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        for agent in &self.agents {
            if *agent.running.lock().unwrap() {
                if let Some(lane) = super::trajectory::actor(&agent.config.token) {
                    lane.event(serde_json::json!({"event":"shutdown_timeout"}));
                }
            }
        }
        self.release_inference();
        // Best-effort secret cleanup.
        if self.cfg.work_root.exists() {
            let _ = fs::remove_dir_all(&self.cfg.work_root);
        }
    }

    /// Respawn any agent whose headless process has exited so continuous
    /// `await_turn` sessions can recover.
    ///
    /// Caps respawns per agent so a crash-loop cannot burn tokens forever.
    pub fn ensure_alive(&mut self) -> EnsureAliveReport {
        let mut report = EnsureAliveReport::default();
        for agent in &mut self.agents {
            if *agent.running.lock().unwrap() {
                continue;
            }
            if agent.reconnects >= MAX_RECONNECTS {
                report.capped.push(agent_label(&agent.config.role));
                continue;
            }
            let prompt =
                prompts::reconnect_await_loop(&agent.config.display_name, agent.config.game_id);
            match spawn_tick(&self.cfg, &mut self.auth, agent, &prompt) {
                Ok(TickOutcome::Spawned) => {
                    agent.reconnects = agent.reconnects.saturating_add(1);
                    report.respawned += 1;
                }
                Ok(TickOutcome::SkippedStillRunning) => {}
                Err(e) => {
                    agent.reconnects = agent.reconnects.saturating_add(1);
                    report
                        .errors
                        .push(format!("{}: {e}", agent_label(&agent.config.role)));
                }
            }
        }
        report
    }

    /// Reset a capped agent's reconnect budget before retrying the stopped session.
    pub fn reset_reconnect_cap(&mut self, index: usize) -> bool {
        let Some(agent) = self.agents.get_mut(index) else {
            return false;
        };
        if *agent.running.lock().unwrap() || agent.reconnects < MAX_RECONNECTS {
            return false;
        }
        agent.reconnects = 0;
        true
    }
}

/// Result of [`AgentPool::ensure_alive`].
#[derive(Debug, Default, Clone)]
pub struct EnsureAliveReport {
    pub respawned: usize,
    /// Agent labels that hit the reconnect cap and were not respawned.
    pub capped: Vec<String>,
    /// Spawn failures for individual agents. Other agents are still processed.
    pub errors: Vec<String>,
}

impl Drop for AgentPool {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// Publish a fresh token file without following a stale file or symlink.
fn write_agent_token(workdir: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    let temp_path = workdir.join(format!(".agent-token-{}", uuid::Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp_path)?;
    let result = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(token.as_bytes())?;
        drop(file);
        fs::rename(&temp_path, workdir.join("agent.token"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn write_agent_mcp_config(
    workdir: &Path,
    cfg: &HarnessConfig,
    token: &str,
    game_id: u64,
    role: AgentRole,
) -> std::io::Result<()> {
    let mcp_bin = resolve_agent_mcp_bin(cfg);
    let token_path = workdir.join("agent.token");
    write_agent_token(workdir, token)?;
    let sock = cfg.socket_path.display();
    let bin = mcp_bin.display();
    let tok = token_path.display();
    let role_s = match role {
        AgentRole::Host => "host",
        AgentRole::Player { .. } => "player",
    };
    // Timeout layering (seconds):
    //   AWAIT_SERVER_BUDGET (300)  < socket read for await (360)  < await_turn client
    //   (AWAIT_CLIENT_TIMEOUT)     < tool_timeout_sec fallback for *other* tools.
    // tool_timeout_sec is Grok's per-call fallback when a tool has no override;
    // normal tools still hit the socket 120s read first. Keep it high so a mis-set
    // override cannot cancel await_turn earlier than AWAIT_CLIENT_TIMEOUT.
    let await_client = crate::harness::wake::AWAIT_CLIENT_TIMEOUT_SECS;
    let tool_fallback = await_client.saturating_add(60);
    // Base the agent config on the user's global ~/.grok/config.toml with every
    // [mcp_servers.*] table stripped (drops github + its PAT). Keeping the rest
    // preserves the user's model/channel settings — e.g. an alpha-channel default
    // model like `grok-4-5` only resolves with `[cli] channel` + `[models]`
    // present — while, combined with HOME isolation, the agent loads ONLY the botc
    // server appended below. Empty when the user has no global config (botc-only).
    let mut toml = read_global_grok_config_stripped();
    toml.push_str(&format!(
        r#"# Auto-generated by botc-tui — do not commit. Only this MCP server loads.
[mcp_servers.botc]
command = "{bin}"
args = ["--socket", "{sock}", "--token-file", "{tok}", "--game-id", "{game_id}", "--role", "{role_s}"]
enabled = true
startup_timeout_sec = 60
tool_timeout_sec = {tool_fallback}
tool_timeouts = {{ await_turn = {await_client} }}
"#
    ));
    fs::write(workdir.join(".grok/config.toml"), toml)?;
    // Grok reads configuration and credentials from the isolated workdir.
    copy_grok_auth(workdir);
    Ok(())
}

/// The user's global `~/.grok/config.toml` with every `[mcp_servers.*]` table
/// (including nested tables like `[mcp_servers.github.headers]`) removed, so
/// agents inherit model/channel/UI settings but none of the global MCP servers or
/// the PAT embedded in them. Empty string when there is no readable global config.
fn read_global_grok_config_stripped() -> String {
    let Some(home) = std::env::var_os("HOME") else {
        return String::new();
    };
    match fs::read_to_string(PathBuf::from(home).join(".grok/config.toml")) {
        Ok(src) => strip_mcp_server_tables(&src),
        Err(_) => String::new(),
    }
}

/// Remove every `[mcp_servers.*]` table (including nested tables such as
/// `[mcp_servers.github.headers]`) from a grok config, keeping all other sections.
fn strip_mcp_server_tables(src: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in src.lines() {
        let t = line.trim_start();
        if t.starts_with('[') {
            // Any `[mcp_servers…]` header starts a skip; the next non-mcp header ends it.
            skipping = t.starts_with("[mcp_servers");
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Seed the agent's isolated grok HOME with the user's credential so the headless
/// session can authenticate after HOME is redirected to the workdir. Best-effort:
/// on failure the agent fails to authenticate visibly in its stream. The copy is
/// mode 0600 and lives under the work root, which is removed on quit.
fn copy_grok_auth(workdir: &Path) {
    let Some(home) = std::env::var_os("HOME") else {
        crate::dlog!("AUTH copy skipped: no HOME in harness env");
        return;
    };
    let src = PathBuf::from(home).join(".grok/auth.json");
    let dst = workdir.join(".grok/auth.json");
    if let Err(e) = fs::copy(&src, &dst) {
        crate::dlog!(
            "AUTH copy {} -> {} failed: {e}",
            src.display(),
            dst.display()
        );
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
    }
}

// ---- Claude Code backend spawn plumbing ----

/// Claude reads the prompt from stdin. Strict MCP configuration limits
/// discovery to the botc server.
pub fn build_claude_tick_args(
    model: &str,
    workdir: &Path,
    session_id: &str,
    session_started: bool,
) -> Vec<String> {
    let mut args = vec![
        "-p".into(),
        "--model".into(),
        model.to_string(),
        "--output-format".into(),
        "stream-json".into(),
        // Required alongside -p + stream-json, else claude refuses to stream events.
        "--verbose".into(),
        "--permission-mode".into(),
        "bypassPermissions".into(),
        // Keep ONLY `ToolSearch` from the built-in set — the meta-tool claude uses to
        // discover/load the (deferred) botc MCP tools, analogous to grok's search_tool.
        // Every file/shell/web built-in is dropped (confinement), but `--tools ""` would
        // ALSO drop ToolSearch, leaving the MCP tools unreachable — the model then can't
        // call them and fakes `<function_calls>` text instead.
        "--tools".into(),
        "ToolSearch".into(),
        "--mcp-config".into(),
        workdir.join(".mcp.json").display().to_string(),
        "--strict-mcp-config".into(),
        "--add-dir".into(),
        workdir.display().to_string(),
    ];
    if session_started {
        args.push("--resume".into());
    } else {
        args.push("--session-id".into());
    }
    args.push(session_id.to_string());
    args
}

/// Give each Claude child a separate configuration directory and clear inherited
/// session and routing settings.
fn claude_env(cmd: &mut Command, iso_home: &Path) {
    cmd.env("HOME", iso_home)
        .env("CLAUDE_CONFIG_DIR", iso_home.join(".claude"))
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("XDG_CONFIG_HOME");
    for var in [
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_CODE_EXECPATH",
        "CLAUDE_AGENT_SDK_VERSION",
        "CLAUDE_EFFORT",
        "AI_AGENT",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ] {
        cmd.env_remove(var);
    }
}

/// Configure the `claude` [`Command`] for one tick (argv + isolated env + piped
/// stdio). stdin is piped so the caller can feed the prompt; the argv carries no
/// prompt, so the debug log (argv + prompt_first_line) leaks nothing.
fn configure_claude_command(
    cfg: &HarnessConfig,
    agent: &LiveAgent,
    label: &str,
    prompt: &str,
    session_id: &str,
    session_started: bool,
) -> Command {
    let args = build_claude_tick_args(
        &agent.config.model,
        &agent.workdir,
        session_id,
        session_started,
    );
    crate::dlog!(
        "SPAWN {label} backend=claude model={} mode={} session={} prompt_first_line={:?} argv=[{}]",
        agent.config.model,
        if session_started { "resume" } else { "fresh" },
        session_id,
        prompt.lines().next().unwrap_or(""),
        args.join(" ")
    );
    let iso_home = agent
        .workdir
        .canonicalize()
        .unwrap_or_else(|_| agent.workdir.clone());
    let mut cmd = Command::new(&cfg.claude_bin);
    cmd.args(&args);
    claude_env(&mut cmd, &iso_home);
    // Symmetry with grok's `--cwd workdir` + `--no-memory`: pin the child's working
    // dir to the clean isolated workdir (which has no CLAUDE.md / .claude/settings.json)
    // so claude discovers NO project memory or settings from wherever botc-tui was
    // launched — matching grok's context confinement.
    cmd.current_dir(&iso_home);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Write a claude seat's per-game `.mcp.json` (only the botc stdio server) + its
/// `agent.token`. `--strict-mcp-config` then ensures no global `~/.claude.json`
/// servers load. Reuses the same `botc-agent-mcp` proxy invocation as grok.
fn write_claude_mcp_config(
    workdir: &Path,
    cfg: &HarnessConfig,
    token: &str,
    game_id: u64,
    role: AgentRole,
) -> std::io::Result<()> {
    let mcp_bin = resolve_agent_mcp_bin(cfg);
    let token_path = workdir.join("agent.token");
    write_agent_token(workdir, token)?;
    let role_s = match role {
        AgentRole::Host => "host",
        AgentRole::Player { .. } => "player",
    };
    let config = serde_json::json!({
        "mcpServers": {
            "botc": {
                "type": "stdio",
                "command": mcp_bin.display().to_string(),
                "args": [
                    "--socket", cfg.socket_path.display().to_string(),
                    "--token-file", token_path.display().to_string(),
                    "--game-id", game_id.to_string(),
                    "--role", role_s,
                ],
                "env": {},
            }
        }
    });
    fs::write(
        workdir.join(".mcp.json"),
        serde_json::to_string_pretty(&config).unwrap_or_default(),
    )?;
    Ok(())
}

fn resolve_agent_mcp_bin(cfg: &HarnessConfig) -> PathBuf {
    if cfg.agent_mcp_bin.is_absolute() && cfg.agent_mcp_bin.exists() {
        return cfg.agent_mcp_bin.clone();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("botc-agent-mcp");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    if let Ok(p) = which("botc-agent-mcp") {
        return p;
    }
    cfg.agent_mcp_bin.clone()
}

/// Build the `grok` argv for one headless tick (pure — unit-tested without spawning).
///
/// Uses a single auto-approve flag (`--yolo`). Do **not** also pass `--always-approve`
/// (alias of the same clap flag → "cannot be used multiple times").
pub fn build_grok_tick_args(
    cfg: &HarnessConfig,
    model: &str,
    workdir: &Path,
    prompt_file: &Path,
    session_id: &str,
    session_started: bool,
) -> Vec<String> {
    let mut args = vec![
        "--prompt-file".into(),
        prompt_file.display().to_string(),
        "-m".into(),
        model.to_string(),
        "--cwd".into(),
        workdir.display().to_string(),
        "--max-turns".into(),
        cfg.max_turns_per_tick.to_string(),
        "--output-format".into(),
        "streaming-json".into(),
        // Single auto-approve flag only (--yolo == --always-approve).
        "--yolo".into(),
        "--no-subagents".into(),
        "--disable-web-search".into(),
    ];
    // Confine the agent to *playing* (not exploring the repo): remove built-in
    // file/shell tools, drop the global coding context, and sandbox the fs.
    if !cfg.disallowed_tools.is_empty() {
        args.push("--disallowed-tools".into());
        args.push(cfg.disallowed_tools.join(","));
    }
    if cfg.no_memory {
        args.push("--no-memory".into());
    }
    if let Some(profile) = &cfg.grok_sandbox {
        args.push("--sandbox".into());
        args.push(profile.clone());
    }
    if session_started {
        args.push("--resume".into());
        args.push(session_id.into());
    } else {
        args.push("--session-id".into());
        args.push(session_id.into());
    }
    args
}

/// Per-backend stream-line dispatch.
fn establishes_session_for(backend: Backend, line: &str) -> bool {
    match backend {
        Backend::Grok => stream_line_establishes_session(line),
        Backend::Claude => stream_line_establishes_session_claude(line),
        Backend::OpenRouter | Backend::Ollama | Backend::Nemotron => {
            parse_openrouter_stream_line_usage(line).is_some()
        }
    }
}

fn parse_usage_for(backend: Backend, line: &str) -> Option<TickUsage> {
    match backend {
        Backend::Grok => parse_stream_line_usage(line),
        Backend::Claude => parse_claude_stream_line_usage(line),
        Backend::OpenRouter | Backend::Ollama | Backend::Nemotron => {
            parse_openrouter_stream_line_usage(line)
        }
    }
}

fn apply_event_for(backend: Backend, log: &Mutex<Vec<LogLine>>, line: &str) {
    match backend {
        Backend::Grok => apply_stream_event(log, line),
        Backend::Claude => apply_claude_stream_event(log, line),
        Backend::OpenRouter | Backend::Ollama | Backend::Nemotron => {
            apply_openrouter_stream_event(log, line)
        }
    }
}

fn configure_chat_command(bin: &Path, cfg: &HarnessConfig, agent: &LiveAgent) -> Command {
    let role = match agent.config.role {
        AgentRole::Host => "host",
        AgentRole::Player { .. } => "player",
    };
    let mut cmd = Command::new(bin);
    cmd.arg("--socket")
        .arg(&cfg.socket_path)
        .arg("--token-file")
        .arg(agent.workdir.join("agent.token"))
        .arg("--game-id")
        .arg(agent.config.game_id.to_string())
        .arg("--role")
        .arg(role);
    if agent.config.backend == Backend::Nemotron {
        cmd.env_remove("OPENROUTER_API_KEY")
            .arg("--nemotron-model")
            .arg(&agent.config.model);
    } else if agent.config.backend == Backend::Ollama {
        cmd.env_remove("OPENROUTER_API_KEY")
            .arg("--ollama-model")
            .arg(&agent.config.model);
    } else {
        cmd.arg("--openrouter-model").arg(&agent.config.model);
    }
    if agent.config.backend != Backend::Ollama {
        cmd.arg("--openrouter-reasoning")
            .arg(cfg.openrouter_reasoning.label());
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "GROK_API_KEY",
        "XAI_API_KEY",
        "OPENAI_API_KEY",
        "AZURE_OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "DEEPSEEK_API_KEY",
        "MISTRAL_API_KEY",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

/// The single spawn seam: launch one headless tick for the seat's [`Backend`]. The
/// running-gate, stream reader, and session/exit waiter are shared; only the command
/// (binary + argv + env + stdin) and the per-format stream parsers differ per backend.
fn spawn_tick(
    cfg: &HarnessConfig,
    auth: &mut claude_auth::Auth,
    agent: &mut LiveAgent,
    prompt: &str,
) -> std::io::Result<TickOutcome> {
    let label = agent_label(&agent.config.role);
    let backend = agent.config.backend;
    if *agent.running.lock().unwrap() {
        crate::dlog!("SPAWN {label} SKIPPED (previous tick still running)");
        return Ok(TickOutcome::SkippedStillRunning);
    }

    let prompt_file = agent.workdir.join("prompt.txt");
    fs::write(&prompt_file, prompt)?;

    let session_started = *agent.session_started.lock().unwrap();
    let session_id = agent.session_id.lock().unwrap().clone();

    let bin = match backend {
        Backend::Grok => cfg.grok_bin.clone(),
        Backend::Claude => cfg.claude_bin.clone(),
        Backend::OpenRouter | Backend::Ollama | Backend::Nemotron => resolve_agent_mcp_bin(cfg),
    };
    let mut cmd = match backend {
        Backend::Grok => {
            let args = build_grok_tick_args(
                cfg,
                &agent.config.model,
                &agent.workdir,
                &prompt_file,
                &session_id,
                session_started,
            );
            crate::dlog!(
                "SPAWN {label} model={} mode={} session={} prompt_first_line={:?} argv=[{}]",
                agent.config.model,
                if session_started { "resume" } else { "fresh" },
                session_id,
                prompt.lines().next().unwrap_or(""),
                args.join(" ")
            );

            // Redirect the agent's grok config/auth/session dir to its workdir so it
            // loads ONLY the per-game botc config written by `write_agent_mcp_config`
            // — never the user's global ~/.grok/config.toml (github + PAT) or
            // ~/.cursor/mcp.json (pyre-tracer). `--no-memory` does NOT exclude global
            // MCP servers.
            //   - HOME redirects the default config dir and ~/.cursor.
            //   - GROK_HOME takes PRECEDENCE over HOME for grok's own config dir, so
            //     set it explicitly to the isolated `.grok` — an inherited GROK_HOME
            //     (relocated grok dirs, CI) would otherwise outrank HOME and leak.
            // Canonicalized to match grok's session-dir encoding.
            let iso_home = agent
                .workdir
                .canonicalize()
                .unwrap_or_else(|_| agent.workdir.clone());
            let grok_dir = iso_home.join(".grok");
            let mut cmd = Command::new(&cfg.grok_bin);
            cmd.args(&args)
                .env("HOME", &iso_home)
                .env("GROK_HOME", &grok_dir)
                .env_remove("OPENROUTER_API_KEY")
                .env_remove("XDG_CONFIG_HOME")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd
        }
        Backend::Claude => {
            configure_claude_command(cfg, agent, &label, prompt, &session_id, session_started)
        }
        Backend::OpenRouter | Backend::Ollama | Backend::Nemotron => {
            configure_chat_command(&bin, cfg, agent)
        }
    };

    if backend == Backend::Claude {
        auth.apply(&bin, &mut cmd)?;
    } else {
        claude_auth::clear_oauth(&mut cmd);
    }
    let lane = super::trajectory::actor(&agent.config.token);
    cmd.env_remove("BOTC_TRAJECTORY_STREAM");
    if let Some(lane) = &lane {
        let chat = matches!(
            backend,
            Backend::OpenRouter | Backend::Ollama | Backend::Nemotron
        );
        if chat {
            cmd.env("BOTC_TRAJECTORY_STREAM", "1");
        }
        lane.event(serde_json::json!({
            "event":"session_start", "session_id":session_id,
            "resume":session_started && !chat, "backend":backend.as_str(),
            "model":agent.config.model, "capture":if chat{"messages"}else{"cli_stream"},
            "prompt":prompt,
            "tools":(!chat).then(||super::proxy_acl::tool_descriptors(agent.config.role==AgentRole::Host)),
            "reasoning":matches!(backend,Backend::OpenRouter|Backend::Nemotron).then(||cfg.openrouter_reasoning.label())
        }));
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if let Some(lane) = &lane {
                lane.event(serde_json::json!({"event":"spawn_error","error":e.to_string()}));
            }
            let mut g = agent.log.lock().unwrap();
            push_full_line(
                &mut g,
                LineKind::System,
                format!("ERROR failed to spawn {}: {e}", bin.display()),
            );
            return Err(e);
        }
    };

    let log = Arc::clone(&agent.log);
    let running_flag = Arc::clone(&agent.running);
    let session_started_flag = Arc::clone(&agent.session_started);
    let session_id_slot = Arc::clone(&agent.session_id);
    let usage_slot = Arc::clone(&agent.usage);
    let workdir = agent.workdir.clone();
    let child_slot = Arc::clone(&agent.child);
    let game_id = agent.config.game_id;
    let model = agent.config.model.clone();
    let agent_role_label = label.clone();
    let run_id = crate::harness::results_log::current_run_id();
    let mut reasoning_log = cfg
        .reasoning_log
        .clone()
        .filter(|_| backend == Backend::OpenRouter);
    let preset = cfg.openrouter_reasoning;
    // Backend-specific stream events indicate whether a session started.
    let session_established = Arc::new(AtomicBool::new(false));
    *running_flag.lock().unwrap() = true;

    let stdout_reader = child.stdout.take().map(|stdout| {
        let lane = lane
            .clone()
            .filter(|_| matches!(backend, Backend::Grok | Backend::Claude));
        let log = Arc::clone(&log);
        let usage_slot = Arc::clone(&usage_slot);
        let established = Arc::clone(&session_established);
        thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stdout);
            let mut thoughts = String::new();
            for line in reader.lines().map_while(Result::ok) {
                if let Some(lane) = &lane {
                    lane.stream(backend, &line);
                }
                if establishes_session_for(backend, &line) {
                    established.store(true, Ordering::SeqCst);
                }
                if let Some(tick) = parse_usage_for(backend, &line) {
                    let mut u = usage_slot.lock().unwrap();
                    u.record_tick(tick.clone());
                    // Claude reports context in-stream through result.modelUsage.
                    if backend == Backend::Claude {
                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                            if let Some(ctx) = claude_context_from_result(&v, &model) {
                                u.context = Some(ctx);
                            }
                        }
                    }
                    crate::dlog!(
                        "USAGE {agent_role_label} tick_total={} Σ={} turns={:?}",
                        tick.total_tokens,
                        u.game_total.total_tokens,
                        tick.num_turns
                    );
                    // Ranking corpus: one line per spend-bearing tick.
                    let resolved = if backend == Backend::OpenRouter {
                        serde_json::from_str::<Value>(&line).ok()
                    } else {
                        None
                    };
                    crate::harness::results_log::log_tick_usage(
                        &run_id,
                        resolved.as_ref().and_then(|v| v["resolved_model"].as_str()),
                        game_id,
                        &agent_role_label,
                        &model,
                        backend.as_str(),
                        &tick,
                        u.context.as_ref(),
                        &u.game_total,
                        u.ticks_with_usage,
                    );
                }
                if let Some(file) = &reasoning_log {
                    if let Some(text) = completed_thoughts(&mut thoughts, &line) {
                        use std::io::Write;
                        let record = serde_json::json!({"game_id":game_id,"agent":agent_role_label,
                            "model":model,"reasoning":preset.label(),"text":text});
                        let result = writeln!(file.lock().unwrap(), "{record}");
                        if result.is_err() {
                            reasoning_log = None;
                            push_full_line(
                                &mut log.lock().unwrap(),
                                LineKind::System,
                                "Reasoning log write failed".into(),
                            );
                        }
                    }
                }
                if matches!(
                    backend,
                    Backend::OpenRouter | Backend::Ollama | Backend::Nemotron
                ) && line.contains("\"expired\"")
                {
                    if let Ok(event) = serde_json::from_str::<Value>(&line) {
                        if event["type"] == "expired" {
                            crate::dlog!("EXPIRED {agent_role_label} wake_id={}", event["wake_id"]);
                        }
                    }
                }
                apply_event_for(backend, &log, &line);
            }
        })
    });
    if let Some(stderr) = child.stderr.take() {
        let log = Arc::clone(&agent.log);
        thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let mut g = log.lock().unwrap();
                push_full_line(&mut g, LineKind::Stderr, line);
            }
        });
    }

    // Drain stdout concurrently while the child reads the prompt.
    if matches!(
        backend,
        Backend::Claude | Backend::OpenRouter | Backend::Ollama | Backend::Nemotron
    ) {
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(prompt.as_bytes());
            // Close stdin so the child receives EOF and begins the turn.
        }
    }

    child_slot.store(child);

    // Waiter: session_started from stream evidence, not exit code alone.
    let child_slot_w = Arc::clone(&child_slot);
    let exit_label = label.clone();
    let usage_slot_w = Arc::clone(&usage_slot);
    let session_id_for_ctx = Arc::clone(&session_id_slot);
    thread::spawn(move || {
        let status = child_slot_w.wait_exit();
        if let Some(reader) = stdout_reader {
            // CLI descendants may inherit stdout and keep the pipe open after exit.
            for _ in 0..50 {
                if reader.is_finished() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            if reader.is_finished() {
                let _ = reader.join();
            } else if let Some(lane) = &lane {
                lane.event(serde_json::json!({"event":"stream_timeout"}));
            }
        }
        if let Some(lane) = lane {
            lane.event(serde_json::json!({"event":"session_end","session_id":session_id,"exit_code":status.and_then(|s|s.code())}));
        }
        // Context window: grok reads signals.json after exit (file is final); claude
        // already set context in-stream from result.modelUsage.
        if backend == Backend::Grok {
            let sid = session_id_for_ctx.lock().unwrap().clone();
            if let Some(ctx) = read_session_context(&workdir, &sid) {
                usage_slot_w.lock().unwrap().context = Some(ctx.clone());
                crate::dlog!(
                    "CTX {exit_label} {}% used={} window={}",
                    ctx.usage_pct,
                    ctx.tokens_used,
                    ctx.window_tokens
                );
            }
        }
        let established = session_established.load(Ordering::SeqCst);
        let was_started = *session_started_flag.lock().unwrap();
        let mut regenerated = false;
        if established {
            *session_started_flag.lock().unwrap() = true;
        } else if !was_started {
            // Only unestablished sessions get a fresh ID.
            *session_id_slot.lock().unwrap() = uuid::Uuid::new_v4().to_string();
            regenerated = true;
        }
        *running_flag.lock().unwrap() = false;
        crate::dlog!(
            "EXIT {exit_label} status={:?} established={established} session_started(now)={} regenerated_id={regenerated}",
            status.map(|s| s.code()),
            established || was_started
        );
    });

    Ok(TickOutcome::Spawned)
}

/// Short label for an agent role (for logs / feed).
pub(super) fn agent_label(role: &AgentRole) -> String {
    match role {
        AgentRole::Host => "Host".to_string(),
        AgentRole::Player { seat } => format!("P{}", seat.0),
    }
}

/// True if a streaming-json line means grok created/used a session.
///
/// `max_turns_reached` and `end` both mean the session is on disk and resumable,
/// even when the process exits non-zero.
pub fn stream_line_establishes_session(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    matches!(
        v.get("type").and_then(|t| t.as_str()),
        Some("end") | Some("max_turns_reached")
    )
}

/// Kind of a stream line — used only for colouring the display (no in-text tags).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// Model assistant text.
    Text,
    /// Model reasoning ("thinking").
    Thought,
    /// Child process stderr.
    Stderr,
    /// Harness / turn notices (turn end, errors).
    System,
}

/// One display line of an agent's stream (kinded for colour; grown live).
#[derive(Debug, Clone)]
pub struct LogLine {
    pub kind: LineKind,
    pub text: String,
    /// True once a newline closed the line (no further appends).
    pub closed: bool,
}

const STREAM_LOG_CAP: usize = 800;

fn cap_log(log: &mut Vec<LogLine>) {
    if log.len() > STREAM_LOG_CAP {
        let drain = log.len() - STREAM_LOG_CAP;
        log.drain(0..drain);
    }
}

/// Append a streaming chunk **live**: extend the current open line of the same
/// kind, breaking to a new line on `\n`. The visible tail updates on every chunk
/// (no buffering until a block ends), so the stream shows text as it arrives.
pub fn append_chunk(log: &mut Vec<LogLine>, kind: LineKind, data: &str) {
    if data.is_empty() {
        return;
    }
    let cont = matches!(log.last(), Some(l) if l.kind == kind && !l.closed);
    if !cont {
        log.push(LogLine {
            kind,
            text: String::new(),
            closed: false,
        });
    }
    let mut parts = data.split('\n');
    if let Some(first) = parts.next() {
        if let Some(last) = log.last_mut() {
            last.text.push_str(first);
        }
    }
    for part in parts {
        if let Some(last) = log.last_mut() {
            last.closed = true;
        }
        log.push(LogLine {
            kind,
            text: part.to_string(),
            closed: false,
        });
    }
    cap_log(log);
}

/// Push a complete standalone line (stderr line / system notice).
pub fn push_full_line(log: &mut Vec<LogLine>, kind: LineKind, text: String) {
    if let Some(last) = log.last_mut() {
        last.closed = true;
    }
    log.push(LogLine {
        kind,
        text,
        closed: true,
    });
    cap_log(log);
}

/// Parse one grok `streaming-json` line and append it to `log` live.
pub fn apply_stream_event(log: &Mutex<Vec<LogLine>>, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let mut guard = log.lock().unwrap();
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        push_full_line(&mut guard, LineKind::Text, line.to_string());
        return;
    };
    let data = |v: &Value| {
        v.get("data")
            .and_then(|d| d.as_str())
            .unwrap_or("")
            .to_string()
    };
    match v.get("type").and_then(|t| t.as_str()) {
        Some("text") => append_chunk(&mut guard, LineKind::Text, &data(&v)),
        Some("thought") => append_chunk(&mut guard, LineKind::Thought, &data(&v)),
        Some("end") => {
            let note = parse_tick_usage(&v)
                .map(|u| format!("— turn end · {} tok —", format_token_count(u.total_tokens)))
                .unwrap_or_else(|| "— turn end —".into());
            push_full_line(&mut guard, LineKind::System, note);
        }
        Some("max_turns_reached") => {
            let note = parse_tick_usage(&v)
                .map(|u| format!("— max turns · {} tok —", format_token_count(u.total_tokens)))
                .unwrap_or_else(|| "— max turns reached —".into());
            push_full_line(&mut guard, LineKind::System, note);
        }
        Some("error") => {
            let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("?");
            push_full_line(&mut guard, LineKind::System, format!("error: {msg}"));
        }
        Some(other) => {
            // Surface other events (tool calls, etc.) compactly rather than dropping them.
            let name = v
                .get("name")
                .or_else(|| v.get("tool"))
                .and_then(|x| x.as_str());
            let note = match name {
                Some(n) => format!("· {other}: {n}"),
                None => format!("· {other}"),
            };
            push_full_line(&mut guard, LineKind::System, note);
        }
        None => {}
    }
}

// ---- Claude Code stream-json parsers ----
//
// `claude --print --output-format stream-json` emits one JSON object per line. Only
// the terminal `type:"result"` line carries authoritative usage; `assistant` lines
// repeat a partial `message.usage`, so counting them would multi-count. Verified
// against the committed fixtures in `testdata/claude_stream_*.jsonl`.

/// Sum Claude's four disjoint prompt/output token buckets into a [`TickUsage`].
/// `cache_creation_input_tokens` is included and load-bearing — it can be orders of
/// magnitude larger than the rest. Claude has no `total_tokens`, so it is always
/// reconstructed here.
fn claude_usage(usage: &Value) -> TickUsage {
    let f = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
    let input = f("input_tokens");
    let cache_read = f("cache_read_input_tokens");
    let cache_creation = f("cache_creation_input_tokens");
    let output = f("output_tokens");
    TickUsage {
        input_tokens: input,
        cache_read_input_tokens: cache_read,
        cache_creation_input_tokens: cache_creation,
        output_tokens: output,
        reasoning_tokens: 0,
        total_tokens: input
            .saturating_add(cache_read)
            .saturating_add(cache_creation)
            .saturating_add(output),
        num_turns: None,
    }
}

/// Usage from an already-parsed Claude line — only the terminal `type:"result"`.
fn claude_result_usage(v: &Value) -> Option<TickUsage> {
    if v.get("type").and_then(Value::as_str) != Some("result") {
        return None;
    }
    let mut tick = claude_usage(v.get("usage")?);
    if tick.total_tokens == 0 && tick.input_tokens == 0 && tick.output_tokens == 0 {
        return None;
    }
    tick.num_turns = v.get("num_turns").and_then(Value::as_u64).map(|n| n as u32);
    Some(tick)
}

/// Usage for one Claude tick from a stream-json line. Returns `Some` **only** for the
/// terminal `result` event; `assistant` lines carry a duplicate `message.usage` and
/// must return `None` so the spend is not multi-counted.
pub fn parse_claude_stream_line_usage(line: &str) -> Option<TickUsage> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    claude_result_usage(&v)
}

/// OpenRouter prompt tokens include cache read and write tokens. Keep those
/// buckets disjoint, while retaining reasoning as a subset of completion tokens.
pub fn parse_openrouter_stream_line_usage(line: &str) -> Option<TickUsage> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("type").and_then(Value::as_str) != Some("usage") {
        return None;
    }
    let usage = v.get("usage")?;
    let prompt = usage.get("prompt_tokens").and_then(Value::as_u64);
    let output = usage.get("completion_tokens").and_then(Value::as_u64);
    let total = usage.get("total_tokens").and_then(Value::as_u64);
    if prompt.is_none() && output.is_none() && total.is_none() {
        return None;
    }
    let prompt = prompt.unwrap_or(0);
    let output = output.unwrap_or(0);
    let cached = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation = usage
        .pointer("/prompt_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = usage
        .pointer("/completion_tokens_details/reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = total.unwrap_or_else(|| prompt.saturating_add(output));
    Some(TickUsage {
        input_tokens: prompt.saturating_sub(cached).saturating_sub(cache_creation),
        cache_read_input_tokens: cached,
        cache_creation_input_tokens: cache_creation,
        output_tokens: output,
        reasoning_tokens: reasoning,
        total_tokens: total,
        num_turns: Some(1),
    })
}

fn completed_thoughts(buffer: &mut String, line: &str) -> Option<String> {
    let event: Value = serde_json::from_str(line).ok()?;
    match event["type"].as_str()? {
        "expired" => buffer.clear(),
        "thought" => buffer.push_str(event["text"].as_str()?),
        "usage" if !buffer.is_empty() => return Some(std::mem::take(buffer)),
        _ => {}
    }
    None
}

fn apply_openrouter_stream_event(log: &Mutex<Vec<LogLine>>, line: &str) {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let mut guard = log.lock().unwrap();
    let text = v["text"].as_str().unwrap_or_default();
    match v["type"].as_str() {
        Some("delta") => append_chunk(&mut guard, LineKind::Text, text),
        Some("thought") => append_chunk(&mut guard, LineKind::Thought, text),
        Some("status" | "expired") => {
            push_full_line(&mut guard, LineKind::System, text.to_string())
        }
        Some("text") => {
            for line in text.lines() {
                push_full_line(&mut guard, LineKind::Text, line.to_string());
            }
        }
        _ => {}
    }
}

/// A Claude session is resumable once its terminal `type:"result"` line lands
/// (mirrors grok's `end`/`max_turns_reached`). The first `system`/`init` line is too
/// eager — marking the session resumable mid-tick would wedge `--resume` on a kill.
pub fn stream_line_establishes_session_claude(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    v.get("type").and_then(|t| t.as_str()) == Some("result")
}

/// Context-window fill for a Claude tick, from the `result` line's `modelUsage`,
/// keyed by the configured model id (Claude may title the entry `<model>[1m]`). The
/// window fill is prompt-side tokens (input + cache read + cache write); output does
/// not occupy the window. Tagged `claude_modelusage` (a per-request estimate, unlike
/// grok's cumulative `signals.json`).
pub fn claude_context_from_result(v: &Value, model: &str) -> Option<ContextWindow> {
    let mu = v.get("modelUsage")?.as_object()?;
    let entry = mu
        .iter()
        .find(|(k, _)| k.as_str() == model || k.trim_end_matches("[1m]") == model)
        .map(|(_, val)| val)?;
    let g = |k: &str| entry.get(k).and_then(Value::as_u64).unwrap_or(0);
    let window_tokens = g("contextWindow");
    let tokens_used = g("inputTokens")
        .saturating_add(g("cacheReadInputTokens"))
        .saturating_add(g("cacheCreationInputTokens"));
    if tokens_used == 0 && window_tokens == 0 {
        return None;
    }
    let usage_pct = tokens_used
        .saturating_mul(100)
        .checked_div(window_tokens)
        .unwrap_or(0) as u32;
    Some(ContextWindow {
        tokens_used,
        window_tokens,
        usage_pct,
        source: "claude_modelusage",
    })
}

/// Parse one Claude `stream-json` line and append it to `log` live: walks the
/// assistant message content blocks (text / thinking / tool_use) and surfaces the
/// `result` as a turn-end note. `system`/`rate_limit_event`/`user` chatter is ignored.
pub fn apply_claude_stream_event(log: &Mutex<Vec<LogLine>>, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let mut guard = log.lock().unwrap();
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        push_full_line(&mut guard, LineKind::Text, line.to_string());
        return;
    };
    match v.get("type").and_then(|t| t.as_str()) {
        Some("assistant") => {
            let content = v
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array());
            for block in content.into_iter().flatten() {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("text") => append_chunk(
                        &mut guard,
                        LineKind::Text,
                        block.get("text").and_then(|x| x.as_str()).unwrap_or(""),
                    ),
                    Some("thinking") => append_chunk(
                        &mut guard,
                        LineKind::Thought,
                        block.get("thinking").and_then(|x| x.as_str()).unwrap_or(""),
                    ),
                    Some("tool_use") => {
                        let name = block.get("name").and_then(|x| x.as_str()).unwrap_or("tool");
                        push_full_line(&mut guard, LineKind::System, format!("· tool: {name}"));
                    }
                    _ => {}
                }
            }
        }
        Some("result") => {
            let note = claude_result_usage(&v)
                .map(|u| format!("— turn end · {} tok —", format_token_count(u.total_tokens)))
                .unwrap_or_else(|| "— turn end —".into());
            push_full_line(&mut guard, LineKind::System, note);
        }
        _ => {}
    }
}

/// Best-effort: resolve grok binary.
pub fn find_grok() -> PathBuf {
    if let Ok(p) = which("grok") {
        return p;
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let candidate = PathBuf::from(home).join(".grok/bin/grok");
    if candidate.exists() {
        candidate
    } else {
        PathBuf::from("grok")
    }
}

fn which(name: &str) -> Result<PathBuf, ()> {
    let path = std::env::var_os("PATH").ok_or(())?;
    for dir in std::env::split_paths(&path) {
        let p = dir.join(name);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(())
}

pub fn find_agent_mcp_bin() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.parent().map(|d| d.join("botc-agent-mcp"));
        if let Some(p) = sibling {
            if p.exists() {
                return p;
            }
        }
    }
    if let Ok(p) = which("botc-agent-mcp") {
        return p;
    }
    PathBuf::from("botc-agent-mcp")
}

/// True if the resolved agent MCP binary exists on disk.
pub fn agent_mcp_bin_ok(cfg: &HarnessConfig) -> bool {
    resolve_agent_mcp_bin(cfg).exists()
}

/// Resolved path used for setup UI / error messages.
pub fn resolve_agent_mcp_bin_for_display(cfg: &HarnessConfig) -> PathBuf {
    resolve_agent_mcp_bin(cfg)
}

pub fn sleep_ms(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openrouter_usage_counts_disjoint_prompt_buckets_and_completion_once() {
        let line = r#"{"type":"usage","usage":{"prompt_tokens":100,"completion_tokens":50,"total_tokens":150,"prompt_tokens_details":{"cached_tokens":60,"cache_write_tokens":10},"completion_tokens_details":{"reasoning_tokens":15}}}"#;
        let tick = parse_usage_for(Backend::OpenRouter, line).unwrap();
        assert_eq!(tick.input_tokens, 30);
        assert_eq!(tick.cache_read_input_tokens, 60);
        assert_eq!(tick.cache_creation_input_tokens, 10);
        assert_eq!(tick.output_tokens, 50);
        assert_eq!(tick.reasoning_tokens, 15);
        assert_eq!(tick.total_tokens, 150);
        assert_eq!(tick.num_turns, Some(1));

        let line = r#"{"type":"usage","usage":{"prompt_tokens":10,"completion_tokens":5}}"#;
        let next = parse_usage_for(Backend::OpenRouter, line).unwrap();
        let mut usage = AgentUsage::default();
        usage.record_tick(tick);
        usage.record_tick(next);
        assert_eq!(usage.game_total.total_tokens, 165);
        assert_eq!(usage.ticks_with_usage, 2);
        assert!(
            parse_usage_for(Backend::OpenRouter, r#"{"type":"text","text":"hello"}"#).is_none()
        );
    }

    #[test]
    fn private_log_collects_only_completed_reasoning() {
        let mut buffer = String::new();
        for event in [
            r#"{"type":"thought","text":"stale"}"#,
            r#"{"type":"expired"}"#,
            r#"{"type":"thought","text":"one"}"#,
            r#"{"type":"thought","text":" two"}"#,
            r#"{"type":"delta","text":"action"}"#,
            r#"{"type":"status","text":"notice"}"#,
        ] {
            assert!(completed_thoughts(&mut buffer, event).is_none());
        }
        assert_eq!(
            completed_thoughts(&mut buffer, r#"{"type":"usage"}"#).unwrap(),
            "one two"
        );
        assert!(completed_thoughts(&mut buffer, r#"{"type":"usage"}"#).is_none());
    }

    #[test]
    fn openrouter_deltas_coalesce_within_each_request() {
        let log = Mutex::new(Vec::new());
        for (kind, text) in [
            ("status", "start"),
            ("thought", "note"),
            ("delta", "hel"),
            ("delta", "lo"),
            ("status", "next"),
            ("delta", "world"),
        ] {
            apply_event_for(
                Backend::OpenRouter,
                &log,
                &serde_json::json!({"type":kind,"text":text}).to_string(),
            );
        }
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 5);
        assert_eq!(log[0].kind, LineKind::System);
        assert_eq!(log[1].kind, LineKind::Thought);
        assert_eq!(log[2].kind, LineKind::Text);
        assert_eq!(log[2].text, "hello");
        assert_eq!(log[4].text, "world");
    }

    #[test]
    fn openrouter_text_events_display_each_line() {
        let log = Mutex::new(Vec::new());
        apply_event_for(
            Backend::OpenRouter,
            &log,
            r#"{"type":"text","text":"hello\nworld"}"#,
        );
        apply_event_for(
            Backend::OpenRouter,
            &log,
            r#"{"type":"usage","usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        );
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].kind, LineKind::Text);
        assert_eq!(log[0].text, "hello");
        assert_eq!(log[1].text, "world");
    }

    #[test]
    fn chat_backends_prepare_token_file_and_runner_commands() {
        let root = std::env::temp_dir().join(format!("botc-openrouter-{}", uuid::Uuid::new_v4()));
        let cfg = HarnessConfig {
            work_root: root.clone(),
            socket_path: root.join("engine.sock"),
            openrouter_models: vec!["openrouter/auto".into(), "provider/model".into()],
            ..Default::default()
        };
        assert_eq!(Backend::Claude.cycle(1), Backend::OpenRouter);
        assert_eq!(Backend::OpenRouter.cycle(1), Backend::Ollama);
        assert_eq!(Backend::Grok.cycle(-1), Backend::Ollama);
        assert_eq!(cfg.default_model(Backend::OpenRouter), "openrouter/auto");
        assert_eq!(cfg.models_for(Backend::OpenRouter), cfg.openrouter_models);

        let pool = AgentPool::prepare(
            &cfg,
            vec![AgentConfig {
                role: AgentRole::Player { seat: SeatId(2) },
                backend: Backend::OpenRouter,
                display_name: "P2".into(),
                token: "test-token".into(),
                game_id: 42,
                model: "provider/model".into(),
            }],
        )
        .unwrap();
        let agent = &pool.agents[0];
        let token_file = agent.workdir.join("agent.token");
        assert_eq!(fs::read_to_string(&token_file).unwrap(), "test-token");
        let cmd = configure_chat_command(Path::new("botc-agent-mcp"), &cfg, agent);
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--socket",
                cfg.socket_path.to_str().unwrap(),
                "--token-file",
                token_file.to_str().unwrap(),
                "--game-id",
                "42",
                "--role",
                "player",
                "--openrouter-model",
                "provider/model",
                "--openrouter-reasoning",
                "auto",
            ]
        );
        assert!(cmd.get_envs().all(|(name, _)| name != "OPENROUTER_API_KEY"));
        let removed: Vec<_> = cmd
            .get_envs()
            .filter_map(|(name, value)| value.is_none().then_some(name.to_str().unwrap()))
            .collect();
        assert!(removed.contains(&"XAI_API_KEY"));
        assert!(removed.contains(&"ANTHROPIC_API_KEY"));
        assert!(removed.contains(&"OPENAI_API_KEY"));
        let mut pool = pool;
        let local = &mut pool.agents[0];
        local.config.backend = Backend::Ollama;
        local.config.model = "qwen3.5:9b".into();
        let cmd = configure_chat_command(Path::new("botc-agent-mcp"), &cfg, local);
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert!(args.ends_with(&["--ollama-model", "qwen3.5:9b"]));
        assert!(cmd
            .get_envs()
            .any(|(name, value)| name == "OPENROUTER_API_KEY" && value.is_none()));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn token_file_replacement_is_owner_only_and_does_not_follow_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("botc-token-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let token = dir.join("agent.token");
        let target = dir.join("other.token");
        fs::write(&target, "other-token").unwrap();
        symlink(&target, &token).unwrap();
        write_agent_token(&dir, "new-token").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "other-token");
        assert_eq!(fs::read_to_string(&token).unwrap(), "new-token");
        assert!(!fs::symlink_metadata(&token)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::metadata(&token).unwrap().permissions().mode() & 0o777,
            0o600
        );

        fs::set_permissions(&token, fs::Permissions::from_mode(0o644)).unwrap();
        write_agent_token(&dir, "replacement-token").unwrap();
        assert_eq!(fs::read_to_string(&token).unwrap(), "replacement-token");
        assert_eq!(
            fs::metadata(&token).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    const CLAUDE_SUCCESS: &str = include_str!("testdata/claude_stream_success.jsonl");

    fn claude_lines() -> Vec<&'static str> {
        CLAUDE_SUCCESS
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect()
    }

    fn claude_first_of_type(ty: &str) -> &'static str {
        claude_lines()
            .into_iter()
            .find(|l| {
                serde_json::from_str::<Value>(l)
                    .ok()
                    .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_string))
                    .as_deref()
                    == Some(ty)
            })
            .unwrap_or_else(|| panic!("no {ty} line in fixture"))
    }

    #[test]
    fn claude_usage_only_from_result_line() {
        let u = parse_claude_stream_line_usage(claude_first_of_type("result"))
            .expect("result line carries usage");
        // input 10 + cache_read 0 + cache_creation 6894 + output 45 = 6949.
        assert_eq!(
            u.cache_creation_input_tokens, 6894,
            "cache_creation captured"
        );
        assert_eq!(
            u.total_tokens,
            u.input_tokens
                + u.cache_read_input_tokens
                + u.cache_creation_input_tokens
                + u.output_tokens
        );
        assert!(
            u.total_tokens > u.input_tokens + u.output_tokens,
            "cache_creation dominates the total ({})",
            u.total_tokens
        );
        assert_eq!(u.reasoning_tokens, 0);
        assert_eq!(u.num_turns, Some(1));
        // assistant lines repeat message.usage — must NOT be counted.
        assert!(parse_claude_stream_line_usage(claude_first_of_type("assistant")).is_none());
        assert!(parse_claude_stream_line_usage(claude_first_of_type("system")).is_none());
    }

    #[test]
    fn claude_session_established_only_on_result() {
        assert!(stream_line_establishes_session_claude(
            claude_first_of_type("result")
        ));
        // system/init, system/thinking_tokens, assistant, rate_limit_event: not terminal.
        assert!(!stream_line_establishes_session_claude(
            claude_first_of_type("system")
        ));
        assert!(!stream_line_establishes_session_claude(
            claude_first_of_type("assistant")
        ));
        assert!(!stream_line_establishes_session_claude(
            claude_first_of_type("rate_limit_event")
        ));
        assert!(!stream_line_establishes_session_claude("not json"));
        assert!(!stream_line_establishes_session_claude(""));
    }

    #[test]
    fn claude_context_matches_model_and_folds_1m() {
        let result: Value = serde_json::from_str(claude_first_of_type("result")).unwrap();
        let ctx = claude_context_from_result(&result, "claude-haiku-4-5-20251001").expect("ctx");
        assert_eq!(ctx.window_tokens, 200_000);
        assert_eq!(ctx.source, "claude_modelusage");
        // inputTokens 537 + cacheRead 0 + cacheCreation 6894.
        assert_eq!(ctx.tokens_used, 537 + 6894);
        assert_eq!(ctx.usage_pct, ((537 + 6894) * 100 / 200_000) as u32);
        // A different configured model must not match.
        assert!(claude_context_from_result(&result, "claude-opus-4-8").is_none());
        // [1m] fold: the modelUsage key carries the 1M-window marker; the config id doesn't.
        let folded = serde_json::json!({
            "type": "result",
            "modelUsage": { "claude-opus-4-8[1m]": {
                "inputTokens": 100, "cacheReadInputTokens": 0,
                "cacheCreationInputTokens": 0, "contextWindow": 1_000_000
            }}
        });
        let c = claude_context_from_result(&folded, "claude-opus-4-8").expect("folded match");
        assert_eq!(c.window_tokens, 1_000_000);
        assert_eq!(c.tokens_used, 100);
    }

    #[test]
    fn claude_apply_event_renders_text_thinking_result() {
        let log = Mutex::new(Vec::new());
        for l in claude_lines() {
            apply_claude_stream_event(&log, l);
        }
        let g = log.lock().unwrap();
        assert!(
            g.iter()
                .any(|l| l.kind == LineKind::Text && l.text.contains("ok")),
            "assistant text is rendered"
        );
        assert!(
            g.iter().any(|l| l.kind == LineKind::Thought),
            "thinking is rendered"
        );
        assert!(
            g.iter()
                .any(|l| l.kind == LineKind::System && l.text.contains("turn end")),
            "result becomes a turn-end note"
        );
    }

    #[test]
    fn grok_usage_leaves_cache_creation_zero() {
        let grok =
            r#"{"type":"end","usage":{"input_tokens":100,"output_tokens":50,"total_tokens":150}}"#;
        let u = parse_stream_line_usage(grok).unwrap();
        assert_eq!(u.cache_creation_input_tokens, 0);
        assert_eq!(u.total_tokens, 150);
    }

    #[test]
    fn claude_argv_has_required_flags_and_no_grok_flags() {
        let wd = Path::new("/tmp/wd");
        let has_pair =
            |v: &[String], a: &str, b: &str| v.windows(2).any(|w| w[0] == a && w[1] == b);
        let fresh = build_claude_tick_args("claude-opus-4-8", wd, "sid-123", false);
        assert!(fresh.contains(&"-p".to_string()));
        assert!(has_pair(&fresh, "--output-format", "stream-json"));
        assert!(fresh.contains(&"--verbose".to_string()));
        assert!(has_pair(&fresh, "--permission-mode", "bypassPermissions"));
        assert!(has_pair(&fresh, "--model", "claude-opus-4-8"));
        assert!(fresh.contains(&"--strict-mcp-config".to_string()));
        assert!(fresh
            .windows(2)
            .any(|w| w[0] == "--mcp-config" && w[1].ends_with(".mcp.json")));
        // `--tools ToolSearch` — only the MCP-discovery meta-tool survives (no
        // file/shell/web built-ins), so the deferred botc MCP tools stay reachable.
        let ti = fresh.iter().position(|a| a == "--tools").expect("--tools");
        assert_eq!(
            fresh[ti + 1],
            "ToolSearch",
            "--tools keeps ToolSearch for MCP access"
        );
        // Fresh vs resumed session flag.
        assert!(has_pair(&fresh, "--session-id", "sid-123"));
        assert!(!fresh.contains(&"--resume".to_string()));
        let resumed = build_claude_tick_args("claude-opus-4-8", wd, "sid-123", true);
        assert!(has_pair(&resumed, "--resume", "sid-123"));
        assert!(!resumed.contains(&"--session-id".to_string()));
        // No grok-only / claude-absent flags may leak in.
        for bad in [
            "--max-turns",
            "--sandbox",
            "--no-memory",
            "--no-subagents",
            "--disallowed-tools",
            "streaming-json",
            "--prompt-file",
        ] {
            assert!(!fresh.iter().any(|a| a == bad), "unexpected flag {bad}");
        }
    }

    #[test]
    fn claude_mcp_config_lists_only_botc() {
        let dir = std::env::temp_dir().join(format!("botc_claude_mcp_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let cfg = HarnessConfig {
            socket_path: PathBuf::from("/tmp/x.sock"),
            agent_mcp_bin: PathBuf::from("botc-agent-mcp"),
            ..Default::default()
        };
        write_claude_mcp_config(
            &dir,
            &cfg,
            "tok-abc",
            7,
            AgentRole::Player { seat: SeatId(2) },
        )
        .unwrap();
        let text = fs::read_to_string(dir.join(".mcp.json")).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        let servers = v.get("mcpServers").and_then(|s| s.as_object()).unwrap();
        // ONLY botc — with --strict-mcp-config this is the complete server set, so no
        // global ~/.claude.json server can leak in.
        assert_eq!(
            servers.keys().map(String::as_str).collect::<Vec<_>>(),
            ["botc"]
        );
        let botc = &servers["botc"];
        assert_eq!(botc["type"], "stdio");
        let args: Vec<&str> = botc["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        assert!(args.windows(2).any(|w| w == ["--game-id", "7"]));
        assert!(args.windows(2).any(|w| w == ["--role", "player"]));
        assert_eq!(
            fs::read_to_string(dir.join("agent.token")).unwrap(),
            "tok-abc"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_tick_usage_from_end_event() {
        let line = r#"{"type":"end","stopReason":"EndTurn","usage":{"input_tokens":100,"cache_read_input_tokens":900,"output_tokens":50,"reasoning_tokens":10,"total_tokens":1050},"num_turns":3}"#;
        let u = parse_stream_line_usage(line).expect("usage");
        assert_eq!(u.input_tokens, 100);
        assert_eq!(u.cache_read_input_tokens, 900);
        assert_eq!(u.output_tokens, 50);
        assert_eq!(u.reasoning_tokens, 10);
        assert_eq!(u.total_tokens, 1050);
        assert_eq!(u.num_turns, Some(3));
        // Reconstruct total when omitted.
        let bare = r#"{"type":"end","usage":{"input_tokens":10,"cache_read_input_tokens":5,"output_tokens":2}}"#;
        let u2 = parse_stream_line_usage(bare).unwrap();
        assert_eq!(u2.total_tokens, 17);
        assert!(parse_stream_line_usage(r#"{"type":"text","data":"hi"}"#).is_none());
    }

    #[test]
    fn agent_usage_accumulates_and_formats_board() {
        let mut u = AgentUsage::default();
        assert_eq!(u.board_short(), "—");
        u.record_tick(TickUsage {
            total_tokens: 12_000,
            input_tokens: 10_000,
            output_tokens: 2_000,
            ..Default::default()
        });
        u.record_tick(TickUsage {
            total_tokens: 3_500,
            ..Default::default()
        });
        assert_eq!(u.ticks_with_usage, 2);
        assert_eq!(u.game_total.total_tokens, 15_500);
        u.context = Some(ContextWindow {
            tokens_used: 35_586,
            window_tokens: 512_000,
            usage_pct: 6,
            source: "grok_signals",
        });
        let s = u.board_short();
        assert!(s.contains('Σ'), "{s}");
        assert!(s.contains("ctx 6%"), "{s}");
        assert!(s.contains("last"), "{s}");
    }

    #[test]
    fn format_token_count_scales() {
        assert_eq!(format_token_count(940), "940");
        assert_eq!(format_token_count(1_500), "1.5k");
        assert_eq!(format_token_count(12_400), "12k");
    }

    #[test]
    fn parse_grok_models_output_reads_list_and_default() {
        let sample = r#"
You are logged in with grok.com.

Default model: grok-code-fast-1

Available models:
  - v9-stickynote
  - grok-build
  - sxs-claude-opus-4-6
  * grok-code-fast-1 (default)
  - opus-4-5-caching
"#;
        let (models, default) = parse_grok_models_output(sample);
        assert_eq!(
            models,
            vec![
                "v9-stickynote",
                "grok-build",
                "sxs-claude-opus-4-6",
                "grok-code-fast-1",
                "opus-4-5-caching",
            ]
        );
        assert_eq!(default.as_deref(), Some("grok-code-fast-1"));
    }

    #[test]
    fn cycle_model_wraps_and_recovers_from_custom() {
        let mut cfg = HarnessConfig {
            available_models: vec!["grok-build".into(), "v9-stickynote".into(), "other".into()],
            model: "grok-build".into(),
            ..Default::default()
        };
        cfg.cycle_model(1);
        assert_eq!(cfg.model, "v9-stickynote");
        cfg.cycle_model(-1);
        assert_eq!(cfg.model, "grok-build");
        // Wrap past ends.
        cfg.cycle_model(-1);
        assert_eq!(cfg.model, "other");
        cfg.cycle_model(1);
        assert_eq!(cfg.model, "grok-build");
        // Custom / unknown id lands on an edge of the list.
        cfg.model = "my-custom-model".into();
        cfg.cycle_model(1);
        assert_eq!(cfg.model, "grok-build");
        cfg.model = "my-custom-model".into();
        cfg.cycle_model(-1);
        assert_eq!(cfg.model, "other");
    }

    #[test]
    fn load_models_applies_parsed_default() {
        let mut cfg = HarnessConfig::default();
        // Simulate what load_models_from_grok does after a successful parse,
        // without spawning the real binary.
        let (models, default) = parse_grok_models_output(
            "Default model: alpha\nAvailable models:\n  - beta\n  * alpha (default)\n",
        );
        cfg.available_models = models;
        if let Some(d) = default {
            cfg.model = d;
        }
        assert_eq!(cfg.model, "alpha");
        assert_eq!(cfg.available_models, vec!["beta", "alpha"]);
    }

    #[test]
    fn grok_args_use_the_per_agent_model() {
        // Models are picked per seat: the argv must carry the CALLER's model,
        // not the config default.
        let cfg = HarnessConfig {
            model: "config-default-model".into(),
            ..Default::default()
        };
        for model in ["host-model-a", "seat-model-b"] {
            let args = build_grok_tick_args(
                &cfg,
                model,
                Path::new("/tmp/wd"),
                Path::new("/tmp/wd/prompt.txt"),
                "11111111-1111-1111-1111-111111111111",
                false,
            );
            let mi = args.iter().position(|a| a == "-m").expect("-m present");
            assert_eq!(args[mi + 1], model);
            assert!(!args.contains(&"config-default-model".to_string()));
        }
    }

    #[test]
    fn cycle_in_list_steps_and_wraps() {
        let list: Vec<String> = vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(cycle_in_list("a", &list, 1), "b");
        assert_eq!(cycle_in_list("c", &list, 1), "a");
        assert_eq!(cycle_in_list("a", &list, -1), "c");
        // Unknown current: forward → first, backward → last.
        assert_eq!(cycle_in_list("zzz", &list, 1), "a");
        assert_eq!(cycle_in_list("zzz", &list, -1), "c");
        // Empty list / zero delta are no-ops.
        assert_eq!(cycle_in_list("keep", &[], 1), "keep");
        assert_eq!(cycle_in_list("keep", &list, 0), "keep");
    }

    #[test]
    fn grok_args_confine_agent_to_playing() {
        let cfg = HarnessConfig::default();
        let args = build_grok_tick_args(
            &cfg,
            "grok-build",
            Path::new("/tmp/wd"),
            Path::new("/tmp/wd/prompt.txt"),
            "11111111-1111-1111-1111-111111111111",
            false,
        );
        // Built-in file/shell tools removed (so it can't hunt for source / tokens)…
        let di = args
            .iter()
            .position(|a| a == "--disallowed-tools")
            .expect("--disallowed-tools present");
        let list = &args[di + 1];
        assert!(list.contains("run_terminal_command"));
        assert!(list.contains("read_file"));
        assert!(list.contains("list_dir"));
        // …but the MCP dispatch tools are NEVER removed (they ARE the game tools).
        assert!(!list.contains("search_tool"));
        assert!(!list.contains("use_tool"));
        // Global coding context dropped + filesystem sandboxed.
        assert!(args.contains(&"--no-memory".into()));
        let sb = args
            .iter()
            .position(|a| a == "--sandbox")
            .expect("--sandbox");
        assert_eq!(args[sb + 1], "workspace");
    }

    #[test]
    fn grok_args_use_yolo_once_not_always_approve() {
        let cfg = HarnessConfig::default();
        let args = build_grok_tick_args(
            &cfg,
            "grok-build",
            Path::new("/tmp/wd"),
            Path::new("/tmp/wd/prompt.txt"),
            "11111111-1111-1111-1111-111111111111",
            false,
        );
        let yolo_count = args.iter().filter(|a| *a == "--yolo").count();
        let always = args.iter().filter(|a| *a == "--always-approve").count();
        assert_eq!(yolo_count, 1, "expected single --yolo: {args:?}");
        assert_eq!(
            always, 0,
            "must not pass --always-approve (alias): {args:?}"
        );
        assert!(args.contains(&"--session-id".into()));
        assert!(!args.contains(&"--resume".into()));
    }

    #[test]
    fn grok_args_resume_after_session_started() {
        let cfg = HarnessConfig::default();
        let args = build_grok_tick_args(
            &cfg,
            "grok-build",
            Path::new("/tmp/wd"),
            Path::new("/tmp/wd/prompt.txt"),
            "11111111-1111-1111-1111-111111111111",
            true,
        );
        assert!(args.contains(&"--resume".into()));
        assert!(!args.contains(&"--session-id".into()));
        assert_eq!(args.iter().filter(|a| *a == "--yolo").count(), 1);
        assert_eq!(args.iter().filter(|a| *a == "--always-approve").count(), 0);
    }

    #[test]
    fn no_duplicate_flag_pairs() {
        let cfg = HarnessConfig::default();
        let args = build_grok_tick_args(
            &cfg,
            "grok-build",
            Path::new("/tmp/wd"),
            Path::new("/tmp/p"),
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            false,
        );
        for flag in [
            "--prompt-file",
            "-m",
            "--cwd",
            "--max-turns",
            "--output-format",
            "--yolo",
            "--no-subagents",
            "--disable-web-search",
            "--session-id",
        ] {
            let c = args.iter().filter(|a| a.as_str() == flag).count();
            assert!(c <= 1, "flag {flag} appears {c} times: {args:?}");
        }
    }

    #[test]
    fn max_turns_stream_establishes_session() {
        // exit 1 on max-turns still means the session exists and is resumable.
        assert!(stream_line_establishes_session(
            r#"{"type":"max_turns_reached"}"#
        ));
        assert!(stream_line_establishes_session(
            r#"{"type":"end","stopReason":"Cancelled","sessionId":"x"}"#
        ));
        assert!(!stream_line_establishes_session(
            r#"{"type":"error","message":"auth failed"}"#
        ));
        assert!(!stream_line_establishes_session("not json"));
        // After establish, next tick must use --resume.
        let cfg = HarnessConfig::default();
        let args = build_grok_tick_args(
            &cfg,
            "grok-build",
            Path::new("/tmp/wd"),
            Path::new("/tmp/wd/prompt.txt"),
            "11111111-1111-1111-1111-111111111111",
            true, // session_started after max-turns establish
        );
        assert!(args.contains(&"--resume".into()));
        assert!(!args.contains(&"--session-id".into()));
    }

    #[test]
    fn stream_events_append_live_and_coalesce_by_kind() {
        let log = Mutex::new(Vec::<LogLine>::new());
        for line in [
            r#"{"type":"thought","data":"The"}"#,
            r#"{"type":"thought","data":" task"}"#,
            r#"{"type":"thought","data":" is"}"#,
            r#"{"type":"text","data":"Hello"}"#,
            r#"{"type":"text","data":" world"}"#,
            r#"{"type":"end","stopReason":"EndTurn","sessionId":"x"}"#,
        ] {
            apply_stream_event(&log, line);
        }
        let g = log.lock().unwrap();
        // Consecutive same-kind chunks coalesce into one growing line; kinds are
        // kept (for colour) rather than tagged in-text.
        assert_eq!(g.len(), 3);
        assert_eq!(g[0].kind, LineKind::Thought);
        assert_eq!(g[0].text, "The task is");
        assert_eq!(g[1].kind, LineKind::Text);
        assert_eq!(g[1].text, "Hello world");
        assert_eq!(g[2].kind, LineKind::System);
        // No in-text tags.
        assert!(!g.iter().any(|l| l.text.contains("[think]")));
    }

    #[test]
    fn append_chunk_breaks_on_newlines() {
        let mut log = Vec::new();
        append_chunk(&mut log, LineKind::Text, "line one\nline ");
        append_chunk(&mut log, LineKind::Text, "two");
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].text, "line one");
        assert!(log[0].closed);
        assert_eq!(log[1].text, "line two"); // second chunk continued the open line
    }

    #[test]
    fn stop_all_removes_work_root() {
        let id = uuid::Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("botc-stop-test-{id}"));
        let cfg = HarnessConfig {
            work_root: root.clone(),
            socket_path: root.join("engine.sock"),
            ..Default::default()
        };
        let pool = AgentPool::prepare(
            &cfg,
            vec![AgentConfig {
                role: AgentRole::Host,
                display_name: "ST".into(),
                token: "tok".into(),
                game_id: 1,
                model: "grok-build".into(),
                backend: Backend::Grok,
            }],
        )
        .unwrap();
        assert!(root.exists());
        assert!(root.join("host/agent.token").exists());
        drop(pool); // Drop → stop_all → remove work root
        assert!(!root.exists(), "work root should be removed on stop");
    }

    #[test]
    fn capped_or_failed_session_does_not_prevent_other_reconnects() {
        let root = std::env::temp_dir().join(format!("botc-reconnect-{}", uuid::Uuid::new_v4()));
        let cfg = HarnessConfig {
            work_root: root.clone(),
            socket_path: root.join("engine.sock"),
            grok_bin: "/bin/true".into(),
            ..Default::default()
        };
        let configs = [
            (AgentRole::Host, Backend::Grok),
            (AgentRole::Player { seat: SeatId(0) }, Backend::Grok),
            (AgentRole::Player { seat: SeatId(1) }, Backend::Grok),
        ]
        .into_iter()
        .map(|(role, backend)| AgentConfig {
            role,
            backend,
            display_name: agent_label(&role),
            token: "tok".into(),
            game_id: 1,
            model: "test".into(),
        })
        .collect();
        let mut pool = AgentPool::prepare(&cfg, configs).unwrap();
        pool.agents[0].reconnects = MAX_RECONNECTS;
        fs::remove_dir_all(&pool.agents[1].workdir).unwrap();

        let report = pool.ensure_alive();
        assert_eq!(report.capped, ["Host"]);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.respawned, 1);
        assert_eq!(pool.agents[0].reconnects, MAX_RECONNECTS);
        assert_eq!(pool.agents[1].reconnects, 1);
        assert_eq!(pool.agents[2].reconnects, 1);

        assert!(pool.reset_reconnect_cap(0));
        assert_eq!(pool.agents[0].reconnects, 0);
        assert!(!pool.reset_reconnect_cap(1));
        let _ = pool.ensure_alive();
        assert_eq!(pool.agents[0].reconnects, 1);
    }

    /// Waiter must not hold the slot lock across a blocking wait, or
    /// take_and_kill / stop_all deadlocks while a child is still running.
    #[test]
    fn take_and_kill_while_waiter_running_does_not_deadlock() {
        let slot = Arc::new(ChildSlot::default());
        let child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        slot.store(child);

        let slot_w = Arc::clone(&slot);
        let waiter = thread::spawn(move || slot_w.wait_exit());

        // Give the waiter time to enter its poll loop.
        thread::sleep(Duration::from_millis(50));

        let start = std::time::Instant::now();
        slot.take_and_kill();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "take_and_kill hung while waiter was running (deadlock #52)"
        );

        let status = waiter.join().expect("waiter join");
        // Either we observed the killed exit status, or kill already cleared it.
        if let Some(st) = status {
            assert!(!st.success(), "killed child should not report success");
        }
        // Process must be gone (best-effort — already reaped by wait).
        let _ = pid;
    }

    #[test]
    fn stop_all_with_running_child_returns_quickly() {
        let id = uuid::Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("botc-stop-run-{id}"));
        let cfg = HarnessConfig {
            work_root: root.clone(),
            socket_path: root.join("engine.sock"),
            ..Default::default()
        };
        let mut pool = AgentPool::prepare(
            &cfg,
            vec![AgentConfig {
                role: AgentRole::Host,
                display_name: "ST".into(),
                token: "tok".into(),
                game_id: 1,
                model: "grok-build".into(),
                backend: Backend::Grok,
            }],
        )
        .unwrap();

        // Match the child and waiter ownership in spawn_tick.
        let agent = &mut pool.agents[0];
        let child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let _ = child.id();
        agent.child.store(child);
        *agent.running.lock().unwrap() = true;
        let slot = Arc::clone(&agent.child);
        let running = Arc::clone(&agent.running);
        let started = Arc::clone(&agent.session_started);
        let sid = Arc::clone(&agent.session_id);
        thread::spawn(move || {
            let status = slot.wait_exit();
            let ok = status.map(|s| s.success()).unwrap_or(false);
            if ok {
                *started.lock().unwrap() = true;
            } else if !*started.lock().unwrap() {
                *sid.lock().unwrap() = uuid::Uuid::new_v4().to_string();
            }
            *running.lock().unwrap() = false;
        });
        thread::sleep(Duration::from_millis(50));

        let start = std::time::Instant::now();
        pool.stop_all();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stop_all hung with running child (#52)"
        );
        assert!(!root.exists());
    }

    #[test]
    fn signals_path_resolves_under_workdir_not_env_home() {
        // The agent's grok HOME is its workdir, so signals must resolve UNDER the
        // workdir — never the harness's $HOME. Regression guard for MCP isolation.
        let dir = std::env::temp_dir().join(format!("botc-sig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = grok_session_signals_path(&dir, "sess-1").expect("path");
        let abs = dir.canonicalize().unwrap();
        assert!(
            p.starts_with(&abs),
            "signals {p:?} must be under workdir {abs:?}, not $HOME"
        );
        assert!(p.ends_with("sess-1/signals.json"), "{p:?}");
        assert!(grok_session_signals_path(&dir, "").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_mcp_servers_drops_all_mcp_tables_and_pat_keeps_settings() {
        let cfg = "[cli]\nchannel = \"alpha\"\n\
                   [models]\ndefault = \"grok-4-5\"\n\
                   [mcp_servers.github]\nurl = \"x\"\n\
                   [mcp_servers.github.headers]\nAuthorization = \"Bearer SECRET_PAT\"\n\
                   [ui]\ntheme = \"dark\"\n";
        let s = strip_mcp_server_tables(cfg);
        // Keeps model/channel/UI settings (so the alpha-channel default resolves)...
        assert!(s.contains("channel = \"alpha\""), "keeps [cli]: {s}");
        assert!(s.contains("default = \"grok-4-5\""), "keeps [models]");
        assert!(
            s.contains("theme = \"dark\""),
            "keeps a section that FOLLOWS the mcp block"
        );
        // ...but drops every mcp_servers table and the embedded PAT.
        assert!(!s.contains("mcp_servers"), "drops [mcp_servers.*]: {s}");
        assert!(!s.contains("SECRET_PAT"), "drops the PAT header: {s}");
    }
}
