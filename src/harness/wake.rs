//! Durable wake mailbox + long-poll `await_turn` for continuous agent sessions.
//!
//! Agents stay in one headless process and call [`WakeCoordinator::await_turn`]
//! when idle. The coordinator plans from engine state ([`plan_ticks`]) and either
//! returns a wake payload, a soft `idle` before the client tool timeout, or
//! `game_over`. A retry redelivers a wake while it remains current.
//! Completion, offer expiry or a changed plan can retire it.

mod morning;

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::auth::Actor;
use crate::game::{Game, GameId, Phase, SeatId};
use crate::harness::prompts;
use crate::harness::scheduler::{
    plan_ticks, wait_signature, HostTask, PlayerTask, SchedTarget, STALL_ESCALATE,
};
use crate::mcp_server::SharedStore;
use crate::store::GameStore;

/// Default server-side long-poll budget (seconds). Must stay well under Grok's
/// per-tool `tool_timeouts.await_turn` (harness sets 3600s).
pub const AWAIT_SERVER_BUDGET_SECS: u64 = 300;

/// Grok client timeout for `await_turn` written into per-agent MCP config.
pub const AWAIT_CLIENT_TIMEOUT_SECS: u64 = 3600;

/// How often an unchanged wait signature increments the stall counter while
/// agents are long-polling (wall-clock, not process ticks).
pub const STALL_BUMP_SECS: u64 = 45;

/// Who is waiting for a wake (host or a seat).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WakeActor {
    Host,
    Player(SeatId),
}

impl WakeActor {
    pub fn from_auth(actor: Actor) -> Self {
        match actor {
            Actor::Host => WakeActor::Host,
            Actor::Player { seat } => WakeActor::Player(seat),
        }
    }

    pub fn label(self) -> String {
        match self {
            WakeActor::Host => "Host".into(),
            WakeActor::Player(s) => format!("P{}", s.0),
        }
    }
}

/// Max deliveries before skipping an unfinished discussion/nomination offer.
/// Night and vote wakes retain their elapsed stall timers until the planner
/// advances to another voter or host fallback.
const MAX_WAKE_REDELIVERIES: u32 = 8;

#[derive(Debug, Clone)]
struct WakeEnvelope {
    seq: u64,
    wake_id: String,
    /// Exact engine wait for which this target was scheduled.
    wait_sig: Option<String>,
    target: SchedTarget,
    /// Private guesses are added at delivery so retries see the latest revisions.
    prompt_text: String,
    kind: String,
    /// How many times this envelope has been returned to a waiting client.
    deliveries: u32,
}

#[derive(Default)]
pub(crate) struct TurnCheck<'a> {
    pub gated: bool,
    pub expected: Option<&'a str>,
}

struct Inner {
    morning: Option<morning::Morning>,
    game_id: Option<u64>,
    rotation: usize,
    stall: usize,
    wait_sig: Option<String>,
    stage_key: String,
    last_stall_bump: Option<Instant>,
    /// Per-actor sequence, so public replies cannot reveal intervening private wakes.
    next_seq: HashMap<WakeActor, u64>,
    /// Delivered wakes not yet completed by a resolving tool.
    outstanding: HashMap<WakeActor, WakeEnvelope>,
    /// Actors currently blocked inside `await_turn` (for UI).
    waiters: HashMap<WakeActor, Instant>,
    /// Wall-clock of each actor's most recent harness RPC (any tool). Lets the
    /// harness spot a seat that holds a wake but has gone silent ("green but
    /// idle": handed a turn, then its process stalled without acting or polling).
    last_seen: HashMap<WakeActor, Instant>,
    /// Shut down all waiters (TUI quit).
    stopped: bool,
}

/// Shared scheduler + mailbox for harness long-poll wakes.
#[derive(Clone)]
pub struct WakeCoordinator {
    inner: Arc<Mutex<Inner>>,
    cv: Arc<Condvar>,
}

impl Default for WakeCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl WakeCoordinator {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                morning: None,
                game_id: None,
                rotation: 0,
                stall: 0,
                wait_sig: None,
                stage_key: String::new(),
                last_stall_bump: None,
                next_seq: HashMap::new(),
                outstanding: HashMap::new(),
                waiters: HashMap::new(),
                last_seen: HashMap::new(),
                stopped: false,
            })),
            cv: Arc::new(Condvar::new()),
        }
    }

    pub fn set_game_id(&self, game_id: u64) {
        let mut g = self.inner.lock().unwrap();
        g.game_id = Some(game_id);
        if let Some(morning) = &mut g.morning {
            *morning = Default::default();
        }
        g.rotation = 0;
        g.stall = 0;
        g.wait_sig = None;
        g.stage_key.clear();
        g.outstanding.clear();
        g.next_seq.clear();
        g.last_seen.clear();
        g.last_stall_bump = None;
        g.stopped = false;
        self.cv.notify_all();
    }

    /// Bind a previously unbound coordinator without overwriting an existing
    /// table if another client polls concurrently for a different game.
    pub(crate) fn bind_game_id(&self, game_id: u64) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        match g.game_id {
            None => {
                g.game_id = Some(game_id);
                self.cv.notify_all();
                Ok(())
            }
            Some(bound) if bound == game_id => Ok(()),
            Some(bound) => Err(format!(
                "await_turn game_id={game_id} does not match bound game_id={bound}"
            )),
        }
    }

    /// Current bound game id, if any.
    pub fn game_id(&self) -> Option<u64> {
        self.inner.lock().unwrap().game_id
    }

    pub fn stop(&self) {
        let mut g = self.inner.lock().unwrap();
        g.stopped = true;
        self.cv.notify_all();
    }

    /// Wake all long-pollers (e.g. after external state change).
    pub fn notify_all(&self) {
        self.cv.notify_all();
    }

    pub(crate) fn plan(&self, game: &Game) -> Vec<SchedTarget> {
        live_plan(game, &self.inner.lock().unwrap())
    }

    pub fn rotation(&self) -> usize {
        self.inner.lock().unwrap().rotation
    }

    pub fn stall(&self) -> usize {
        self.inner.lock().unwrap().stall
    }

    /// Actors currently blocked in `await_turn`.
    pub fn waiting_labels(&self) -> Vec<String> {
        let g = self.inner.lock().unwrap();
        g.waiters.keys().map(|a| a.label()).collect()
    }

    pub fn is_waiting(&self, actor: WakeActor) -> bool {
        self.inner.lock().unwrap().waiters.contains_key(&actor)
    }

    /// True when this actor has been handed a wake it has not yet completed
    /// (mid-turn). Steadier activity signal than `!is_waiting` (which briefly
    /// flips false in the idle re-poll gap between soft idles).
    pub fn has_outstanding(&self, actor: WakeActor) -> bool {
        self.inner.lock().unwrap().outstanding.contains_key(&actor)
    }

    /// Labels of actors mid-turn (outstanding wake not yet completed).
    pub fn working_labels(&self) -> Vec<String> {
        let g = self.inner.lock().unwrap();
        g.outstanding.keys().map(|a| a.label()).collect()
    }

    /// Whether a tool would complete the actor's current scheduled target.
    /// The harness additionally checks the delivered wake's identity when
    /// authorizing a host transition in `run_tool`.
    pub fn is_scheduled_for(&self, store: &SharedStore, actor: WakeActor, tool: &str) -> bool {
        let Ok(st) = store.lock() else { return false };
        let g = self.inner.lock().unwrap();
        let Some(game) = g.game_id.and_then(|id| st.get(GameId(id))) else {
            return false;
        };
        live_plan(game, &g)
            .iter()
            .any(|t| target_matches_actor(t, actor) && tool_completes_wake(tool, t))
    }

    /// Record that `actor` just made a harness RPC of any kind (for liveness /
    /// silence diagnostics). Cheap; called on every dispatched tool.
    pub fn note_activity(&self, actor: WakeActor) {
        self.inner
            .lock()
            .unwrap()
            .last_seen
            .insert(actor, Instant::now());
    }

    /// For every actor holding an outstanding wake, seconds since its last RPC.
    /// A large value = "green but silent": handed a turn, then its process went
    /// quiet without acting or re-polling. `None` = no RPC recorded yet.
    pub fn outstanding_silence(&self) -> Vec<(String, Option<u64>)> {
        let g = self.inner.lock().unwrap();
        let now = Instant::now();
        let mut v: Vec<(String, Option<u64>)> = g
            .outstanding
            .keys()
            .map(|a| {
                let secs = g
                    .last_seen
                    .get(a)
                    .map(|t| now.saturating_duration_since(*t).as_secs());
                (a.label(), secs)
            })
            .collect();
        v.sort();
        v
    }

    /// True when every listed actor is blocked in `await_turn` (all idle).
    pub fn all_waiting(&self, actors: &[WakeActor]) -> bool {
        let g = self.inner.lock().unwrap();
        !actors.is_empty() && actors.iter().all(|a| g.waiters.contains_key(a))
    }

    /// Probes leave delivery counts, activity timestamps and stall timers untouched.
    pub(crate) fn is_current(
        &self,
        game: &Game,
        id: GameId,
        actor: WakeActor,
        expected: &str,
    ) -> bool {
        let g = self.inner.lock().unwrap();
        g.game_id == Some(id.0)
            && current_wake(game, &g, actor).is_some_and(|env| env.wake_id == expected)
    }

    /// Run a game tool under the caller's store lock, with the wake mailbox
    /// locked from authorization through completion. Every gated action needs
    /// a delivered wake for this exact engine wait, still in the live plan.
    pub(crate) fn run_tool<F>(
        &self,
        store: &mut GameStore,
        game_id: Option<GameId>,
        actor: Option<WakeActor>,
        tool: &str,
        check: TurnCheck<'_>,
        invoke: F,
    ) -> Result<Value, String>
    where
        F: FnOnce(&mut GameStore) -> Result<Value, String>,
    {
        let mut g = self.inner.lock().unwrap();
        let game = game_id
            .filter(|id| Some(id.0) == g.game_id)
            .and_then(|id| store.get(id));
        let current = game
            .zip(actor)
            .and_then(|(game, actor)| current_wake(game, &g, actor));
        if let Some(expected) = check.expected {
            if current.is_none_or(|env| env.wake_id != expected) {
                return Err(STALE_WAKE.into());
            }
        }
        if matches!(
            tool,
            "say" | "nominate" | "day_action" | "st_announce" | "open_nominations"
        ) && game.is_some_and(|game| g.morning.as_ref().and_then(|m| m.plan(game)).is_some())
        {
            return Err("Wait for the private morning round to finish.".into());
        }
        let completed = current
            .filter(|env| tool_completes_wake(tool, &env.target))
            .map(|env| env.target.clone());
        if let Some((_, actor)) = game.zip(actor) {
            g.last_seen.insert(actor, Instant::now());
        }
        if check.gated && actor.is_some() && completed.is_none() {
            return Err(format!(
                "not your turn: `{tool}` is only legal when it is your scheduled turn. \
                 Call await_turn and act on the wake it returns."
            ));
        }

        let result = invoke(store);
        if matches!(&result, Ok(v) if v.get("isError").and_then(Value::as_bool) != Some(true)) {
            if let Some(game) = game_id
                .filter(|id| Some(id.0) == g.game_id)
                .and_then(|id| store.get_mut(id))
            {
                if let Some(target) = completed {
                    match target {
                        SchedTarget::Player {
                            seat,
                            task:
                                PlayerTask::Discuss {
                                    directed_reply: true,
                                    ..
                                },
                        } => {
                            // A directed say may already have queued the next
                            // recipient. Only consume the completed recipient.
                            if game.pending_directed_wake == Some(seat) {
                                game.pending_directed_wake = None;
                            }
                        }
                        SchedTarget::Player {
                            task:
                                PlayerTask::Discuss {
                                    directed_reply: false,
                                    ..
                                }
                                | PlayerTask::Nominate,
                            ..
                        } => {
                            g.rotation = g.rotation.wrapping_add(1);
                            g.stall = 0;
                            g.last_stall_bump = Some(Instant::now());
                        }
                        _ => {}
                    }
                    if let Some(actor) = actor {
                        g.outstanding.remove(&actor);
                    }
                }

                if tool_invalidates_all_wakes(tool) {
                    g.outstanding.clear();
                    g.stall = 0;
                    g.wait_sig = None;
                }
            }
        }
        self.cv.notify_all();
        result
    }

    #[cfg(test)]
    fn note_tool_success(&self, store: &SharedStore, actor: WakeActor, tool: &str) {
        let mut st = store.lock().unwrap();
        let game_id = self.game_id().map(GameId);
        self.run_tool(
            &mut st,
            game_id,
            Some(actor),
            tool,
            TurnCheck::default(),
            |_| Ok(json!({})),
        )
        .unwrap();
    }

    /// Long-poll until this actor has a wake, the server budget elapses (`idle`),
    /// the game ends, or the coordinator is stopped.
    pub fn await_turn(
        &self,
        store: &SharedStore,
        actor: WakeActor,
        display_name: &str,
        budget: Duration,
    ) -> Value {
        let deadline = Instant::now() + budget;
        let mut guard = self.inner.lock().unwrap();
        guard.waiters.insert(actor, Instant::now());

        let result = loop {
            if guard.stopped {
                break json!({
                    "status": "stopped",
                    "retry": false,
                    "hint": "Harness is shutting down.",
                });
            }

            match try_deliver(store, &mut guard, actor, display_name) {
                Deliver::GameOver(v) | Deliver::Wake(v) | Deliver::Error(v) => break v,
                Deliver::Idle => {
                    let now = Instant::now();
                    if now >= deadline {
                        let since = guard
                            .next_seq
                            .get(&actor)
                            .copied()
                            .unwrap_or(1)
                            .saturating_sub(1);
                        break json!({
                            "status": "idle",
                            "next_since_seq": since,
                            "retry": true,
                            "hint": "Call await_turn again after idle or a timeout. A current wake keeps its wake_id.",
                        });
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let slice = remaining.min(Duration::from_millis(500));
                    let (g2, _) = self.cv.wait_timeout(guard, slice).unwrap();
                    guard = g2;
                }
            }
        };

        guard.waiters.remove(&actor);
        drop(guard);
        result
    }
}

enum Deliver {
    GameOver(Value),
    Wake(Value),
    Idle,
    /// Permanent failure — do not retry in a hot loop.
    Error(Value),
}

fn try_deliver(
    store: &SharedStore,
    guard: &mut Inner,
    actor: WakeActor,
    display_name: &str,
) -> Deliver {
    let game_id = match guard.game_id {
        Some(id) => GameId(id),
        None => return Deliver::Idle,
    };

    // try_lock: never block on the store while holding the coordinator mutex.
    // Tool dispatch acquires the store before the coordinator.
    let mut st = match store.try_lock() {
        Ok(s) => s,
        Err(std::sync::TryLockError::WouldBlock) => return Deliver::Idle,
        Err(std::sync::TryLockError::Poisoned(_)) => {
            return Deliver::Error(json!({
                "status": "error",
                "retry": false,
                "hint": "Store lock poisoned; harness must restart.",
            }));
        }
    };
    let Some(game) = st.get_mut(game_id) else {
        return Deliver::Idle;
    };

    if matches!(game.phase, Phase::Ended { .. }) {
        let winner = format!("{:?}", game.winner);
        return Deliver::GameOver(json!({
            "status": "game_over",
            "retry": false,
            "winner": winner,
            "phase": game.phase.public_name(),
        }));
    }

    loop {
        let now = Instant::now();
        if let Some(morning) = &mut guard.morning {
            morning.start(game, now);
        }
        sync_wait(game, guard, now);
        let morning = guard.morning.as_ref().and_then(|m| m.plan(game));

        // Keep timing continuous for the same engine wait, regardless of
        // how often an agent polls for its already delivered wake.
        if morning.is_none()
            && guard.wait_sig.is_some()
            && guard
                .last_stall_bump
                .is_some_and(|t| now.duration_since(t) >= Duration::from_secs(STALL_BUMP_SECS))
        {
            guard.stall = guard.stall.saturating_add(1);
            guard.last_stall_bump = Some(now);
        }

        if guard.stall >= STALL_ESCALATE {
            // Only skip discussion/nomination offers here. Night and vote
            // stalls are handled by their own escalation plans.
            if let Some(target) = plan_ticks(game, guard.rotation, 0).first() {
                if skip_offer(game, guard, target, now) {
                    continue;
                }
            }
        }

        let plan = morning.unwrap_or_else(|| plan_ticks(game, guard.rotation, guard.stall));
        let sig = &guard.wait_sig;
        guard
            .outstanding
            .retain(|_, env| &env.wait_sig == sig && plan_still_contains(&plan, env));

        if let Some(env) = guard.outstanding.get(&actor).cloned() {
            if env.deliveries >= MAX_WAKE_REDELIVERIES && skip_offer(game, guard, &env.target, now)
            {
                continue;
            }
            let mut env = env;
            env.deliveries = env.deliveries.saturating_add(1);
            crate::dlog!(
                "WAKE redeliver {} kind={} wake_id={} deliv={}",
                actor.label(),
                env.kind,
                env.wake_id,
                env.deliveries
            );
            guard.outstanding.insert(actor, env.clone());
            let (summary, _) = public_summary(game);
            return Deliver::Wake(wake_json(
                &env,
                &summary,
                guard.morning.as_ref(),
                actor,
                game,
            ));
        }

        if let Some(target) = plan
            .iter()
            .find(|t| target_matches_actor(t, actor))
            .cloned()
        {
            let (summary, host_hint) = public_summary(game);
            let next = guard.next_seq.entry(actor).or_insert(1);
            let seq = *next;
            *next = next.saturating_add(1);
            let prompt_text = render_prompt(display_name, game.id.0, &target, &summary, &host_hint);
            let kind = kind_of(&target);
            let env = WakeEnvelope {
                seq,
                wake_id: format!("w-{}-{seq}", actor.label()),
                wait_sig: guard.wait_sig.clone(),
                target,
                prompt_text,
                kind,
                deliveries: 1,
            };
            crate::dlog!(
                "WAKE fresh {} kind={} wake_id={} deliv=1",
                actor.label(),
                env.kind,
                env.wake_id
            );
            let out = wake_json(&env, &summary, guard.morning.as_ref(), actor, game);
            guard.outstanding.insert(actor, env);
            return Deliver::Wake(out);
        }

        return Deliver::Idle;
    }
}

pub const STALE_WAKE: &str = "Scheduled turn expired";

fn current_wake<'a>(game: &Game, guard: &'a Inner, actor: WakeActor) -> Option<&'a WakeEnvelope> {
    let env = guard.outstanding.get(&actor)?;
    (!guard.stopped
        && guard.stage_key == stage_key_of(game)
        && env.wait_sig == scheduled_wait(game, guard)
        && plan_still_contains(&live_plan(game, guard), env))
    .then_some(env)
}

fn scheduled_wait(game: &Game, guard: &Inner) -> Option<String> {
    if guard.morning.as_ref().and_then(|m| m.plan(game)).is_some() {
        return Some("morning".into());
    }
    wait_signature(game, guard.rotation)
}

/// Refresh stage and wait tracking without advancing the wall clock.
fn sync_wait(game: &Game, guard: &mut Inner, now: Instant) {
    let key = stage_key_of(game);
    if key != guard.stage_key {
        guard.stage_key = key;
        guard.rotation = 0;
        guard.stall = 0;
        guard.wait_sig = None;
        guard.last_stall_bump = None;
        guard.outstanding.clear();
    }

    let sig = scheduled_wait(game, guard);
    if sig != guard.wait_sig {
        if sig.as_deref().is_some_and(|s| s.starts_with("noms_idle:")) {
            guard.rotation = 0;
        }
        guard.wait_sig = sig;
        guard.stall = 0;
        guard.last_stall_bump = Some(now);
        guard.outstanding.clear();
    }
}

/// The current plan may have changed before the next poll updates the
/// coordinator. Stale rotation/stall must never authorize a new host action.
fn live_plan(game: &Game, guard: &Inner) -> Vec<SchedTarget> {
    if let Some(plan) = guard.morning.as_ref().and_then(|m| m.plan(game)) {
        return plan;
    }
    let same_stage = stage_key_of(game) == guard.stage_key;
    let rotation = if same_stage { guard.rotation } else { 0 };
    let sig = wait_signature(game, rotation);
    let same_wait = same_stage && sig == guard.wait_sig;
    let stall = if same_wait { guard.stall } else { 0 };
    let rotation = if !same_wait && sig.as_deref().is_some_and(|s| s.starts_with("noms_idle:")) {
        0
    } else {
        rotation
    };
    plan_ticks(game, rotation, stall)
}

fn skip_offer(game: &mut Game, guard: &mut Inner, target: &SchedTarget, now: Instant) -> bool {
    match target {
        SchedTarget::Player {
            seat,
            task:
                PlayerTask::Discuss {
                    directed_reply: true,
                    ..
                },
        } => {
            if game.pending_directed_wake == Some(*seat) {
                game.pending_directed_wake = None;
            }
        }
        SchedTarget::Player {
            task:
                PlayerTask::Discuss {
                    directed_reply: false,
                    ..
                }
                | PlayerTask::Nominate,
            ..
        } => {
            guard.rotation = guard.rotation.wrapping_add(1);
        }
        _ => return false,
    }
    guard.stall = 0;
    guard.last_stall_bump = Some(now);
    guard.outstanding.clear();
    true
}

fn target_matches_actor(t: &SchedTarget, actor: WakeActor) -> bool {
    match (t, actor) {
        (SchedTarget::Host(_), WakeActor::Host) => true,
        (SchedTarget::Player { seat, .. }, WakeActor::Player(s)) => *seat == s,
        _ => false,
    }
}

fn plan_still_contains(plan: &[SchedTarget], env: &WakeEnvelope) -> bool {
    plan.contains(&env.target)
}

fn kind_of(t: &SchedTarget) -> String {
    match t {
        SchedTarget::Player {
            task: PlayerTask::Morning { .. },
            ..
        } => "morning_guesses".into(),
        SchedTarget::Host(HostTask::StartGame) => "host_start_game".into(),
        SchedTarget::Host(HostTask::ResolveDecision { .. }) => "host_decide".into(),
        SchedTarget::Host(HostTask::AdvanceNight) => "host_advance_night".into(),
        SchedTarget::Host(HostTask::SkipStuckWake { .. }) => "host_skip_stuck".into(),
        SchedTarget::Host(HostTask::CloseVoting) => "host_close_vote".into(),
        SchedTarget::Host(HostTask::EndDay { .. }) => "host_end_day".into(),
        SchedTarget::Player {
            task: PlayerTask::NightWake { .. },
            ..
        } => "night_action".into(),
        SchedTarget::Player {
            task: PlayerTask::Discuss { .. },
            ..
        } => "discuss".into(),
        SchedTarget::Player {
            task: PlayerTask::Nominate,
            ..
        } => "nominate".into(),
        SchedTarget::Player {
            task: PlayerTask::Vote { .. },
            ..
        } => "vote".into(),
    }
}

fn render_prompt(
    display_name: &str,
    game_id: u64,
    target: &SchedTarget,
    summary: &str,
    host_hint: &str,
) -> String {
    match target {
        SchedTarget::Host(task) => prompts::host_task_tick(game_id, task, summary, host_hint),
        SchedTarget::Player { seat, task } => {
            prompts::player_task_tick(display_name, *seat, game_id, task, summary)
        }
    }
}

fn wake_json(
    env: &WakeEnvelope,
    public_summary: &str,
    morning: Option<&morning::Morning>,
    actor: WakeActor,
    game: &Game,
) -> Value {
    let mut prompt = env.prompt_text.clone();
    if let Some(m) = morning {
        m.recall(actor, &mut prompt);
    }
    let mut wake = json!({
        "status": "wake",
        "wake_id": env.wake_id,
        "seq": env.seq,
        "next_since_seq": env.seq,
        "kind": env.kind,
        "prompt": prompt,
        "public_summary": public_summary,
        "retry": false,
        "hint": "Take the legal action(s) described in prompt, then call await_turn again. If you see the same wake_id twice, finish the action (redelivery after timeout is normal).",
    });
    if let SchedTarget::Player { seat, task } = &env.target {
        wake["player_count"] = json!(game.seats.len());
        match task {
            PlayerTask::Morning { day, .. } => wake["day"] = json!(day),
            PlayerTask::Vote { can_pass, .. } => {
                wake["nominee"] = json!(game.current_nomination.as_ref().map(|n| n.target.0));
                wake["can_pass"] = json!(can_pass);
            }
            PlayerTask::NightWake { .. } => {
                wake["living"] = json!(game
                    .seats
                    .iter()
                    .filter(|s| s.alive)
                    .map(|s| s.id.0)
                    .collect::<Vec<_>>())
            }
            PlayerTask::Discuss { .. } | PlayerTask::Nominate => {
                let can_nominate =
                    !game.day_nominators.contains(seat) && game.seats[seat.0 as usize].alive;
                wake["nomination_targets"] = json!(game
                    .seats
                    .iter()
                    .filter(|s| can_nominate
                        && s.alive
                        && s.id != *seat
                        && !game.day_nominees.contains(&s.id))
                    .map(|s| s.id.0)
                    .collect::<Vec<_>>());
            }
        }
    }
    if let Some(tool) = required_host_tool(&env.target) {
        wake["required_host_tool"] = json!(tool);
    }
    wake
}

fn required_host_tool(target: &SchedTarget) -> Option<&'static str> {
    match target {
        SchedTarget::Host(HostTask::AdvanceNight | HostTask::SkipStuckWake { .. }) => {
            Some("skip_night_action")
        }
        SchedTarget::Host(HostTask::CloseVoting) => Some("close_vote"),
        SchedTarget::Host(HostTask::EndDay { in_discussion }) => Some(if *in_discussion {
            "open_nominations"
        } else {
            "end_nominations"
        }),
        _ => None,
    }
}

fn tool_completes_wake(tool: &str, target: &SchedTarget) -> bool {
    match target {
        SchedTarget::Player {
            task: PlayerTask::Morning { .. },
            ..
        } => tool == "submit_role_guesses",
        SchedTarget::Player {
            task: PlayerTask::NightWake { .. },
            ..
        } => tool == "night_action",
        SchedTarget::Player {
            task: PlayerTask::Discuss { .. },
            ..
        } => tool == "say" || tool == "nominate",
        SchedTarget::Player {
            task: PlayerTask::Nominate,
            ..
        } => tool == "nominate" || tool == "say",
        SchedTarget::Player {
            task: PlayerTask::Vote { .. },
            ..
        } => tool == "vote" || tool == "pass_vote",
        SchedTarget::Host(HostTask::StartGame) => tool == "start_game",
        SchedTarget::Host(HostTask::ResolveDecision { .. }) => {
            tool == "host_decide" || tool == "skip_night_action"
        }
        SchedTarget::Host(_) => required_host_tool(target) == Some(tool),
    }
}

/// Tools that change day/night stage (or end a game segment) and must drop every
/// outstanding wake so concurrent agents cannot act on a superseded turn.
fn tool_invalidates_all_wakes(tool: &str) -> bool {
    matches!(
        tool,
        "open_nominations"
            | "end_nominations"
            | "close_vote"
            | "start_game"
            | "skip_night_action"
            | "host_decide"
    )
}

/// Stage fingerprint for rotation reset. Day keys include **living count** so a
/// mid-discussion death (e.g. Slayer) restarts the round against the new roster
/// instead of mis-indexing `rotation / living.len()` in `plan_ticks`.
fn stage_key_of(game: &Game) -> String {
    let living = game.seats.iter().filter(|s| s.alive).count();
    match &game.phase {
        Phase::Lobby => "lobby".into(),
        Phase::FirstNight { .. } => "n1".into(),
        Phase::Night { night, .. } => format!("n{night}"),
        Phase::Day { day, stage } => format!("d{day}-{stage:?}-{living}"),
        Phase::Ended { .. } => "ended".into(),
    }
}

pub(crate) fn fmt_public_event(e: &crate::comms::PublicEvent) -> String {
    use crate::comms::PublicEvent::*;
    // Each event MUST be a single line: the snapshot lists one event per line.
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    match e {
        Chat {
            seat,
            text,
            to: Some(target),
            ..
        } => format!("P{} → P{}: {}", seat.0, target.0, one_line(text)),
        Chat { seat, text, .. } => format!("P{}: {}", seat.0, one_line(text)),
        StorytellerAnnounce { text } => format!("Storyteller: {}", one_line(text)),
        Nominated { by, target } => format!("P{} nominated P{}", by.0, target.0),
        VoteCast {
            seat,
            nominee,
            support,
        } => format!(
            "P{} voted {} on P{}",
            seat.0,
            if *support { "YES" } else { "no" },
            nominee.0
        ),
        Executed { seat } => format!("P{} was executed", seat.0),
        NoExecution => "No one was executed today".to_string(),
        DiedInNight { seats } => {
            if seats.is_empty() {
                "No one died in the night".to_string()
            } else {
                format!(
                    "Died in the night: {}",
                    seats
                        .iter()
                        .map(|s| format!("P{}", s.0))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        PlayerDied { seat } => format!("P{} died", seat.0),
        SlayerMiss { slayer, target } => {
            format!(
                "P{} tried to slay P{} — nothing happened",
                slayer.0, target.0
            )
        }
        PhaseChanged { summary } => summary.clone(),
        GameEnded { winner } => format!("Game over — {winner:?} wins"),
    }
}

fn public_summary(game: &Game) -> (String, String) {
    let phase = game.phase.public_name();
    // Player-facing roster: publicly-known alive so a night kill isn't leaked
    // into a later night-order agent's prompt before the dawn announcement.
    let living: Vec<_> = game
        .seats
        .iter()
        .filter(|s| game.seat_publicly_alive(s))
        .map(|s| format!("P{}", s.id.0))
        .collect();
    let dead: Vec<_> = game
        .seats
        .iter()
        .filter(|s| !game.seat_publicly_alive(s))
        .map(|s| format!("P{}", s.id.0))
        .collect();
    let recent: Vec<_> = game
        .public_log
        .since(0)
        .into_iter()
        .rev()
        .take(16)
        .map(|(_, e)| fmt_public_event(e))
        .collect();
    let recent: Vec<_> = recent.into_iter().rev().collect();
    let recent_str = if recent.is_empty() {
        "(nothing public has happened yet)".to_string()
    } else {
        recent.join("\n")
    };
    let summary = format!(
        "phase: {phase}\nliving: {}\ndead: {}\nrecent public events:\n{}",
        living.join(", "),
        if dead.is_empty() {
            "none".to_string()
        } else {
            dead.join(", ")
        },
        recent_str
    );
    let hint = if game.pending_host.is_some() {
        "pending_host set — resolve with host_decide or skip_night_action".into()
    } else if let Some(w) = &game.pending_night {
        format!("pending night wake seat {}", w.seat.0)
    } else {
        "no pending host/night wait".into()
    };
    (summary, hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::{Game, StartOpts};
    use crate::harness::scheduler::STALL_ESCALATE;
    use crate::store::GameStore;
    use std::thread;

    fn five_names() -> Vec<String> {
        (0..5).map(|i| format!("P{i}")).collect()
    }

    fn started_store() -> (SharedStore, u64) {
        let mut games = GameStore::new();
        let created = Game::create_with_salt(five_names(), 42, 0).unwrap();
        let host = created.host_token.clone();
        let mut game = created.game;
        game.start_game(&host, StartOpts::default()).unwrap();
        let id = games.insert(game);
        (Arc::new(Mutex::new(games)), id.0)
    }

    fn day_store(stage: crate::game::DayStage) -> (SharedStore, u64, WakeCoordinator) {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let game = st.get_mut(GameId(gid)).unwrap();
            game.phase = Phase::Day { day: 1, stage };
            game.pending_night = None;
            game.pending_host = None;
            for seat in &mut game.seats {
                seat.alive = true;
            }
        }
        (store, gid, coord)
    }

    fn poll(store: &SharedStore, coord: &WakeCoordinator, actor: WakeActor) -> Value {
        coord.await_turn(store, actor, &actor.label(), Duration::ZERO)
    }

    #[test]
    fn morning_waits_for_every_seat_and_keeps_each_guess_private() {
        let (store, gid, _) = day_store(crate::game::DayStage::Discussion);
        let coord = WakeCoordinator::with_morning_guesses();
        coord.set_game_id(gid);
        let player = |i| WakeActor::Player(SeatId(i));
        {
            let mut st = store.lock().unwrap();
            let game = st.get_mut(GameId(gid)).unwrap();
            game.seats[4].alive = false;
            game.public_log
                .push(crate::comms::PublicEvent::DiedInNight {
                    seats: vec![SeatId(4)],
                });
        }
        assert_eq!(poll(&store, &coord, WakeActor::Host)["status"], "idle");
        for i in 0..5 {
            let wake = poll(&store, &coord, player(i));
            assert_eq!(wake["kind"], "morning_guesses");
            assert_eq!(wake["player_count"], 5);
            assert_eq!(wake["day"], 1);
            assert!(wake["prompt"]
                .as_str()
                .unwrap()
                .contains("Died in the night: P4"));
            assert!(!wake.to_string().contains("P0=Mayor"));
            assert_eq!(wake, poll(&store, &coord, player(i)));
        }
        let submit = |actor, args: Value| {
            let st = store.lock().unwrap();
            coord.submit_guesses(st.get(GameId(gid)).unwrap(), actor, None, &args)
        };
        let guesses = json!({"day":1,"roles":["Mayor","Monk","Baron","Imp","Chef"]});
        assert!(submit(WakeActor::Host, guesses.clone()).is_err());
        assert!(submit(player(0), json!({"day":1,"roles":["Imp"]})).is_err());
        assert!(submit(
            player(0),
            json!({"day":1,"roles":["unknown","Monk","Baron","Imp","Chef"]})
        )
        .is_err());
        submit(player(0), guesses.clone()).unwrap();
        assert!(submit(player(0), guesses.clone()).is_err());
        for i in 1..5 {
            assert_eq!(poll(&store, &coord, player(0))["status"], "idle");
            submit(
                player(i),
                json!({"day":1,"roles":["Imp","Mayor","Monk","Chef","Spy"]}),
            )
            .unwrap();
        }
        let first = poll(&store, &coord, player(0));
        assert_eq!(first["kind"], "discuss");
        assert!(first["prompt"].as_str().unwrap().contains("P0=Mayor"));
        assert!(!first["public_summary"]
            .as_str()
            .unwrap()
            .contains("P0=Mayor"));
        coord.note_tool_success(&store, player(0), "say");
        let second = poll(&store, &coord, player(1));
        assert!(second["prompt"].as_str().unwrap().contains("P0=Imp"));
        assert!(!second.to_string().contains("P0=Mayor"));
        store.lock().unwrap().get_mut(GameId(gid)).unwrap().phase = Phase::Day {
            day: 2,
            stage: crate::game::DayStage::Discussion,
        };
        let next = poll(&store, &coord, player(0));
        assert_eq!(next["kind"], "morning_guesses");
        assert!(next["prompt"].as_str().unwrap().contains("P0=Mayor"));
        assert!(submit(player(0), guesses).is_err());
        coord.set_game_id(gid);
        assert!(!poll(&store, &coord, player(0))
            .to_string()
            .contains("P0=Mayor"));
    }

    #[test]
    fn private_revisions_are_atomic_and_never_consume_the_turn() {
        let (store, gid, _) = day_store(crate::game::DayStage::Discussion);
        let coord = WakeCoordinator::with_morning_guesses();
        coord.set_game_id(gid);
        let player = WakeActor::Player(SeatId(0));
        let baseline = json!({"day":1,"roles":["Mayor","Monk","Baron","Imp","Chef"],"confidence":["high","low","medium","low","low"]});
        for i in 0..5 {
            let actor = WakeActor::Player(SeatId(i));
            poll(&store, &coord, actor);
            let st = store.lock().unwrap();
            let game = st.get(GameId(gid)).unwrap();
            let mut invalid = baseline.clone();
            invalid["confidence"][2] = json!("unknown");
            assert!(coord.submit_guesses(game, actor, None, &invalid).is_err());
            coord.submit_guesses(game, actor, None, &baseline).unwrap();
        }
        let wake = poll(&store, &coord, player);
        let id = wake["wake_id"].as_str();
        let update = |actor, expected: Option<&str>, changes: Value| {
            let st = store.lock().unwrap();
            coord.update_guesses(
                st.get(GameId(gid)).unwrap(),
                actor,
                expected,
                &json!({"updates":changes}),
            )
        };
        let change = json!({"seat":1,"role":"Spy","confidence":"high"});
        let batch = json!([change,{"seat":3,"role":"Imp","confidence":"medium"}]);
        for invalid in [
            json!([]),
            json!([change, change]),
            json!([change,{"seat":8,"role":"Spy","confidence":"low"}]),
            json!([change,{"seat":2,"role":"fake","confidence":"low"}]),
            json!([change,{"seat":2,"role":"Monk","confidence":"maybe"}]),
        ] {
            assert!(update(player, id, invalid).is_err());
        }
        assert!(update(WakeActor::Host, None, batch.clone()).is_err());
        assert!(update(WakeActor::Player(SeatId(1)), None, batch.clone()).is_err());
        assert!(update(player, Some("old"), batch.clone()).is_err());
        assert_eq!(poll(&store, &coord, player), wake);
        let timer = coord.inner.lock().unwrap().last_stall_bump;
        assert_eq!(
            update(player, id, batch.clone()).unwrap()["changed"],
            json!(["P1", "P3"])
        );
        assert_eq!(
            update(player, id, batch.clone()).unwrap()["changed"],
            json!([])
        );
        assert_eq!(coord.guess_counts(), (1, 6));
        assert_eq!(coord.inner.lock().unwrap().last_stall_bump, timer);
        let retry = poll(&store, &coord, player);
        assert_eq!(wake["wake_id"], retry["wake_id"]);
        let prompt = retry["prompt"].as_str().unwrap();
        assert!(
            prompt.contains("P0=Mayor (high)")
                && prompt.contains("P1=Spy (high)")
                && prompt.contains("P3=Imp (medium)")
        );
        assert_eq!(retry["public_summary"], wake["public_summary"]);
        let old = coord.operator_guesses(Some(0), None).unwrap();
        assert_eq!(old.guesses[&SeatId(0)][1].unwrap().role, "Monk");
        assert_eq!(old.guesses[&SeatId(0)][3].unwrap().confidence, "low");
        coord.note_tool_success(&store, player, "say");
        assert!(update(player, id, batch).is_err());
        let next = poll(&store, &coord, WakeActor::Player(SeatId(1)));
        assert!(next["prompt"].as_str().unwrap().contains("P1=Monk (low)"));
        assert!(!next.to_string().contains("P1=Spy"));
        store.lock().unwrap().get_mut(GameId(gid)).unwrap().phase = Phase::Day {
            day: 2,
            stage: crate::game::DayStage::Discussion,
        };
        let dawn = poll(&store, &coord, player);
        assert!(dawn["prompt"].as_str().unwrap().contains("P1=Spy (high)"));
        coord.set_game_id(gid);
        assert_eq!(coord.guess_counts(), (0, 0));
    }

    #[test]
    fn morning_timeout_retires_guesses_without_skipping_first_speaker() {
        let (store, gid, _) = day_store(crate::game::DayStage::Discussion);
        let coord = WakeCoordinator::with_morning_guesses();
        coord.set_game_id(gid);
        let actor = WakeActor::Player(SeatId(0));
        let wake = poll(&store, &coord, actor);
        assert_eq!(wake["kind"], "morning_guesses");
        {
            let mut st = store.lock().unwrap();
            for tool in ["say", "nominate", "day_action", "open_nominations"] {
                assert!(coord
                    .run_tool(
                        &mut st,
                        Some(GameId(gid)),
                        Some(actor),
                        tool,
                        TurnCheck::default(),
                        |_| panic!("premature discussion")
                    )
                    .is_err());
            }
            coord
                .inner
                .lock()
                .unwrap()
                .morning
                .as_mut()
                .unwrap()
                .expire();
            let game = st.get(GameId(gid)).unwrap();
            assert!(!coord.is_current(game, GameId(gid), actor, wake["wake_id"].as_str().unwrap()));
            assert_eq!(
                coord
                    .submit_guesses(game, actor, None, &Value::Null)
                    .unwrap_err(),
                STALE_WAKE
            );
        }
        elapse_stall_tick(&coord);
        let discussion = poll(&store, &coord, actor);
        assert_eq!(discussion["kind"], "discuss");
        assert_eq!(coord.rotation(), 0);
        assert_ne!(discussion["wake_id"], wake["wake_id"]);
    }

    fn elapse_stall_tick(coord: &WakeCoordinator) {
        coord.inner.lock().unwrap().last_stall_bump =
            Some(Instant::now() - Duration::from_secs(STALL_BUMP_SECS));
    }

    #[test]
    fn expired_nomination_cannot_use_the_same_players_next_turn() {
        let (store, gid, coord) = day_store(crate::game::DayStage::Nominations);
        let actor = WakeActor::Player(SeatId(0));
        let first = poll(&store, &coord, actor);
        let old = first["wake_id"].as_str().unwrap();
        let id = GameId(gid);
        let current = |actor, expected: &str| {
            coord.is_current(store.lock().unwrap().get(id).unwrap(), id, actor, expected)
        };
        for _ in 0..20 {
            assert!(current(actor, old));
            assert!(!current(WakeActor::Player(SeatId(1)), old));
        }
        assert_eq!(
            coord.inner.lock().unwrap().outstanding[&actor].deliveries,
            1
        );
        for _ in 0..STALL_ESCALATE {
            elapse_stall_tick(&coord);
            poll(&store, &coord, WakeActor::Host);
        }
        assert!(!current(actor, old));
        store.lock().unwrap().get_mut(id).unwrap().phase = Phase::Day {
            day: 2,
            stage: crate::game::DayStage::Nominations,
        };
        let next = poll(&store, &coord, actor);
        let new = next["wake_id"].as_str().unwrap();
        assert_ne!(old, new);
        let err = coord
            .run_tool(
                &mut store.lock().unwrap(),
                Some(id),
                Some(actor),
                "nominate",
                TurnCheck {
                    gated: false,
                    expected: Some(old),
                },
                |_| panic!("stale nomination reached engine"),
            )
            .unwrap_err();
        assert_eq!(err, STALE_WAKE);
        assert!(current(actor, new));
    }

    #[test]
    fn idle_nominations_advance_past_disconnected_seats_and_mixed_passes() {
        let (store, _, coord) = day_store(crate::game::DayStage::Nominations);
        assert_eq!(poll(&store, &coord, WakeActor::Host)["status"], "idle");
        // Nobody polls for P0. Each timeout interval still counts toward their
        // turn, and only P0's offer expires at the threshold.
        for _ in 0..STALL_ESCALATE {
            elapse_stall_tick(&coord);
            assert_eq!(poll(&store, &coord, WakeActor::Host)["status"], "idle");
        }
        assert_eq!(coord.rotation(), 1);
        for seat in 1..5 {
            let actor = WakeActor::Player(SeatId(seat));
            assert_eq!(poll(&store, &coord, actor)["kind"], "nominate");
            if seat == 2 {
                // A different disconnected seat times out after the first
                // live player has declined.
                for _ in 0..STALL_ESCALATE {
                    elapse_stall_tick(&coord);
                    assert_eq!(poll(&store, &coord, WakeActor::Host)["status"], "idle");
                }
            } else {
                coord.note_tool_success(&store, actor, "say");
            }
            assert_eq!(coord.rotation(), usize::from(seat) + 1);
        }
        let wake = poll(&store, &coord, WakeActor::Host);
        assert_eq!(wake["kind"], "host_end_day");
        assert_eq!(wake["required_host_tool"], "end_nominations");
    }

    #[test]
    fn rapid_redeliveries_cannot_restart_night_fallback_timer() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let game = st.get_mut(GameId(gid)).unwrap();
            game.pending_host = None;
            game.pending_night = Some(crate::game::PendingWake {
                step: crate::game::NightStep::Poisoner { seat: SeatId(0) },
                seat: SeatId(0),
                schema: crate::game::ChoiceSchema::Ack,
                prompt: "poison".into(),
            });
        }
        let actor = WakeActor::Player(SeatId(0));
        let first = poll(&store, &coord, actor);
        for tick in 1..=STALL_ESCALATE {
            // Spin past the redelivery cap each time, including after a stall
            // tick. The same engine wait must keep the same wall-clock budget.
            for _ in 0..(MAX_WAKE_REDELIVERIES * 2) {
                assert_eq!(poll(&store, &coord, actor)["wake_id"], first["wake_id"]);
            }
            elapse_stall_tick(&coord);
            let host = poll(&store, &coord, WakeActor::Host);
            assert_eq!(coord.stall(), tick);
            if tick == STALL_ESCALATE {
                assert_eq!(host["kind"], "host_skip_stuck");
            }
        }
    }

    #[test]
    fn rapid_vote_redeliveries_preserve_elapsed_stall() {
        let (store, gid, coord) = day_store(crate::game::DayStage::Nominations);
        {
            let mut st = store.lock().unwrap();
            st.get_mut(GameId(gid)).unwrap().current_nomination =
                Some(crate::game::OpenNomination {
                    by: SeatId(0),
                    target: SeatId(1),
                    votes: vec![(SeatId(0), true)],
                    passes: vec![],
                });
        }
        for (tick, seat) in [2, 3, 4, 1].into_iter().enumerate() {
            let actor = WakeActor::Player(SeatId(seat));
            let first = poll(&store, &coord, actor);
            assert_eq!(first["kind"], "vote");
            // Repeated delivery must preserve the current voter and elapsed stall.
            for _ in 0..(MAX_WAKE_REDELIVERIES * 2) {
                assert_eq!(poll(&store, &coord, actor)["wake_id"], first["wake_id"]);
            }
            assert_eq!(coord.stall(), tick);
            elapse_stall_tick(&coord);
        }
        assert_eq!(
            poll(&store, &coord, WakeActor::Host)["kind"],
            "host_close_vote"
        );
    }

    #[test]
    fn host_fallback_cannot_skip_a_new_engine_wait() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let game = st.get_mut(GameId(gid)).unwrap();
            game.pending_host = None;
            game.pending_night = Some(crate::game::PendingWake {
                step: crate::game::NightStep::Poisoner { seat: SeatId(0) },
                seat: SeatId(0),
                schema: crate::game::ChoiceSchema::Ack,
                prompt: "poison".into(),
            });
        }
        poll(&store, &coord, WakeActor::Host);
        for _ in 0..STALL_ESCALATE {
            elapse_stall_tick(&coord);
            poll(&store, &coord, WakeActor::Host);
        }
        assert!(coord.has_outstanding(WakeActor::Host));
        // The old seat recovered before the fallback RPC acquired the store.
        // Even if the next wake happens to use the same seat and prompt, the
        // cursor identifies a different engine step.
        let mut st = store.lock().unwrap();
        st.get_mut(GameId(gid)).unwrap().phase = Phase::FirstNight { cursor: 99 };
        let result = coord.run_tool(
            &mut st,
            Some(GameId(gid)),
            Some(WakeActor::Host),
            "skip_night_action",
            TurnCheck {
                gated: true,
                expected: None,
            },
            |_| panic!("stale skip reached the engine"),
        );
        assert!(result.unwrap_err().contains("not your turn"));
    }

    #[test]
    fn directed_reply_chains_preserve_the_next_recipient() {
        let (store, gid, coord) = day_store(crate::game::DayStage::Discussion);
        for (seat, to) in [(0, Some(1)), (1, Some(2)), (2, None)] {
            let actor = WakeActor::Player(SeatId(seat));
            assert_eq!(poll(&store, &coord, actor)["kind"], "discuss");
            let mut st = store.lock().unwrap();
            coord
                .run_tool(
                    &mut st,
                    Some(GameId(gid)),
                    Some(actor),
                    "say",
                    TurnCheck::default(),
                    |st| {
                        st.get_mut(GameId(gid))
                            .unwrap()
                            .say(SeatId(seat), "Public reply".into(), to.map(SeatId))
                            .unwrap();
                        Ok(json!({}))
                    },
                )
                .unwrap();
            assert_eq!(
                st.get(GameId(gid)).unwrap().pending_directed_wake,
                to.map(SeatId)
            );
            assert_eq!(
                coord.rotation(),
                1,
                "only the ordinary speaker consumes a rotation slot"
            );
        }
        assert_eq!(
            poll(&store, &coord, WakeActor::Player(SeatId(1)))["kind"],
            "discuss"
        );
    }

    #[test]
    fn wake_sequence_only_counts_the_recipient_wakes() {
        let (store, _, coord) = day_store(crate::game::DayStage::Discussion);
        for seat in 0..5 {
            let actor = WakeActor::Player(SeatId(seat));
            let wake = poll(&store, &coord, actor);
            assert_eq!(wake["seq"], 1);
            coord.note_tool_success(&store, actor, "say");
        }
        let actor = WakeActor::Player(SeatId(0));
        let wake = poll(&store, &coord, actor);
        assert_eq!(wake["seq"], 2);
        assert_eq!(wake["wake_id"], poll(&store, &coord, actor)["wake_id"]);
    }

    #[test]
    fn submitted_targets_reach_only_the_host_prompt() {
        use crate::game::{NightInfoPayload, NightStep, PendingHostDecision};
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let game = st.get_mut(GameId(gid)).unwrap();
            game.phase = Phase::FirstNight { cursor: 8 };
            game.pending_night = None;
            game.pending_host = Some(PendingHostDecision::NightInfo {
                seat: SeatId(0),
                step: NightStep::FortuneTeller { seat: SeatId(0) },
                ability: "Fortune Teller".into(),
                reason: "registration".into(),
                payload: Some(NightInfoPayload::PickTwo {
                    a: SeatId(1),
                    b: SeatId(3),
                }),
            });
        }
        let wake = poll(&store, &coord, WakeActor::Host);
        assert!(wake["prompt"]
            .as_str()
            .unwrap()
            .contains("target seats 1 and 3"));
        assert!(!wake["public_summary"]
            .as_str()
            .unwrap()
            .contains("target seats"));
        assert_eq!(
            poll(&store, &coord, WakeActor::Player(SeatId(2)))["status"],
            "idle"
        );
    }

    #[test]
    fn public_wake_summary_omits_night_cursor() {
        let (store, gid) = started_store();
        let st = store.lock().unwrap();
        let (summary, _) = public_summary(st.get(GameId(gid)).unwrap());
        assert!(!summary.contains("cursor"), "{summary}");
    }

    #[test]
    fn await_returns_idle_or_wake_quickly() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        let v = coord.await_turn(
            &store,
            WakeActor::Player(SeatId(4)),
            "P4",
            Duration::from_millis(80),
        );
        let status = v["status"].as_str().unwrap();
        assert!(
            status == "idle" || status == "wake",
            "unexpected status {status}: {v}"
        );
        if status == "idle" {
            assert_eq!(v["retry"], true);
        }
    }

    fn first_planned_actor(store: &SharedStore, gid: u64, coord: &WakeCoordinator) -> WakeActor {
        let st = store.lock().unwrap();
        let g = st.get(GameId(gid)).unwrap();
        let plan = plan_ticks(g, coord.rotation(), coord.stall());
        match &plan[0] {
            SchedTarget::Host(_) => WakeActor::Host,
            SchedTarget::Player { seat, .. } => WakeActor::Player(*seat),
        }
    }

    #[test]
    fn redelivery_after_wake_without_action() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        let actor = first_planned_actor(&store, gid, &coord);
        let name = actor.label();
        let v1 = coord.await_turn(&store, actor, &name, Duration::from_secs(2));
        assert_eq!(v1["status"], "wake", "{v1}");
        let id1 = v1["wake_id"].as_str().unwrap().to_string();
        assert!(
            coord.has_outstanding(actor),
            "delivered wake must be outstanding (TUI activity signal)"
        );
        assert!(
            coord.working_labels().iter().any(|l| l == &actor.label()),
            "working_labels should list the mid-turn actor"
        );
        let v2 = coord.await_turn(&store, actor, &name, Duration::from_secs(2));
        assert_eq!(v2["status"], "wake", "{v2}");
        assert_eq!(
            v2["wake_id"].as_str().unwrap(),
            id1,
            "same wake redelivered"
        );
    }

    #[test]
    fn note_tool_clears_outstanding() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        let actor = first_planned_actor(&store, gid, &coord);
        let name = actor.label();
        let v1 = coord.await_turn(&store, actor, &name, Duration::from_secs(2));
        assert_eq!(v1["status"], "wake", "{v1}");
        let kind = v1["kind"].as_str().unwrap();
        let tool = match kind {
            "night_action" => "night_action",
            "discuss" | "nominate" => "say",
            "vote" => "vote",
            k if k.starts_with("host_") => "skip_night_action",
            other => panic!("unexpected kind {other}"),
        };
        // Host end-day / close-vote need different tools.
        let tool = match kind {
            "host_close_vote" => "close_vote",
            "host_end_day" => "end_nominations",
            "host_start_game" => "start_game",
            _ => tool,
        };
        coord.note_tool_success(&store, actor, tool);
        assert!(
            !coord.inner.lock().unwrap().outstanding.contains_key(&actor),
            "kind={kind} tool={tool} still outstanding"
        );
    }

    #[test]
    fn concurrent_waiter_wakes_on_notify() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        let coord2 = coord.clone();
        let store2 = Arc::clone(&store);
        let h = thread::spawn(move || {
            coord2.await_turn(&store2, WakeActor::Host, "Host", Duration::from_millis(200))
        });
        thread::sleep(Duration::from_millis(30));
        coord.notify_all();
        let v = h.join().unwrap();
        let status = v["status"].as_str().unwrap();
        assert!(status == "idle" || status == "wake", "{v}");
    }

    #[test]
    fn redelivery_cap_skips_mute_discuss_speaker() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let g = st.get_mut(GameId(gid)).unwrap();
            g.phase = Phase::Day {
                day: 1,
                stage: crate::game::DayStage::Discussion,
            };
            g.pending_night = None;
            g.pending_host = None;
            for s in &mut g.seats {
                s.alive = true;
            }
        }
        let actor = WakeActor::Player(SeatId(0));
        let first = coord.await_turn(&store, actor, "P0", Duration::from_secs(1));
        assert_eq!(first["status"], "wake", "{first}");
        // Exhaust redeliveries without completing (wrong-tool / mute agent spin).
        for _ in 0..MAX_WAKE_REDELIVERIES {
            let v = coord.await_turn(&store, actor, "P0", Duration::from_secs(1));
            // May still be wake for this actor until cap fires, or already skipped.
            let _ = v;
        }
        assert!(
            coord.rotation() >= 1,
            "after MAX_WAKE_REDELIVERIES the discuss seat must be skipped (rot={})",
            coord.rotation()
        );
    }

    #[test]
    fn wrong_tool_does_not_complete_discuss_wake() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let g = st.get_mut(GameId(gid)).unwrap();
            g.phase = Phase::Day {
                day: 1,
                stage: crate::game::DayStage::Discussion,
            };
            g.pending_night = None;
            g.pending_host = None;
            for s in &mut g.seats {
                s.alive = true;
            }
        }
        let actor = WakeActor::Player(SeatId(0));
        let v = coord.await_turn(&store, actor, "P0", Duration::from_secs(2));
        assert_eq!(v["status"], "wake", "{v}");
        assert_eq!(v["kind"], "discuss");
        // Misbehaving agent answers with night_action — must not clear the wake.
        coord.note_tool_success(&store, actor, "night_action");
        assert!(
            coord.inner.lock().unwrap().outstanding.contains_key(&actor),
            "wrong tool must leave discuss wake outstanding"
        );
        let v2 = coord.await_turn(&store, actor, "P0", Duration::from_secs(2));
        assert_eq!(v2["status"], "wake", "{v2}");
        assert_eq!(
            v2["wake_id"], v["wake_id"],
            "same discuss wake redelivered after wrong tool"
        );
    }

    #[test]
    fn mute_discussion_speaker_skipped_after_stall() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let g = st.get_mut(GameId(gid)).unwrap();
            g.phase = Phase::Day {
                day: 1,
                stage: crate::game::DayStage::Discussion,
            };
            g.pending_night = None;
            g.pending_host = None;
            for s in &mut g.seats {
                s.alive = true;
            }
        }
        // Deliver P0's discuss wake, then force stall past escalate without say.
        let _ = coord.await_turn(
            &store,
            WakeActor::Player(SeatId(0)),
            "P0",
            Duration::from_secs(1),
        );
        assert_eq!(coord.rotation(), 0);
        {
            let mut g = coord.inner.lock().unwrap();
            g.stall = STALL_ESCALATE;
            g.wait_sig = Some("disc:1:r0:p0:5".into());
            g.last_stall_bump = Some(Instant::now());
        }
        // Any await_turn poll runs try_deliver, which should skip the mute seat.
        let _ = coord.await_turn(
            &store,
            WakeActor::Player(SeatId(1)),
            "P1",
            Duration::from_secs(1),
        );
        assert_eq!(
            coord.rotation(),
            1,
            "mute speaker must be skipped after STALL_ESCALATE"
        );
    }

    #[test]
    fn phase_change_clears_all_outstanding_wakes() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let g = st.get_mut(GameId(gid)).unwrap();
            g.phase = Phase::Day {
                day: 1,
                stage: crate::game::DayStage::Nominations,
            };
            g.pending_night = None;
            g.pending_host = None;
            for s in &mut g.seats {
                s.alive = true;
            }
        }
        // Hand P0 a nominate wake.
        let actor = WakeActor::Player(SeatId(0));
        let v = coord.await_turn(&store, actor, "P0", Duration::from_secs(2));
        assert_eq!(v["status"], "wake", "{v}");
        assert!(coord.has_outstanding(actor));
        // Host ends the day — supersedes every in-flight player wake.
        coord.note_tool_success(&store, WakeActor::Host, "end_nominations");
        assert!(
            !coord.has_outstanding(actor),
            "end_nominations must drop superseded nominate wakes"
        );
        assert!(
            coord.working_labels().is_empty(),
            "no mid-turn actors after phase-busting tool"
        );
    }

    #[test]
    fn directed_reply_say_does_not_advance_rotation() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let g = st.get_mut(GameId(gid)).unwrap();
            g.phase = Phase::Day {
                day: 1,
                stage: crate::game::DayStage::Discussion,
            };
            g.pending_night = None;
            g.pending_host = None;
            g.pending_directed_wake = Some(SeatId(3));
            for s in &mut g.seats {
                s.alive = true;
            }
        }
        let actor = WakeActor::Player(SeatId(3));
        let v = coord.await_turn(&store, actor, "P3", Duration::from_secs(2));
        assert_eq!(v["status"], "wake", "{v}");
        assert_eq!(v["kind"], "discuss", "{v}");
        let rot_before = coord.rotation();
        coord.note_tool_success(&store, actor, "say");
        assert_eq!(
            coord.rotation(),
            rot_before,
            "directed-reply must not burn a discussion RR slot"
        );
        assert!(
            store
                .lock()
                .unwrap()
                .get(GameId(gid))
                .unwrap()
                .pending_directed_wake
                .is_none(),
            "successful directed reply clears pending_directed_wake"
        );
    }

    #[test]
    fn tool_completes_wake_matrix() {
        let night = SchedTarget::Player {
            seat: SeatId(0),
            task: PlayerTask::NightWake { prompt: "x".into() },
        };
        assert!(tool_completes_wake("night_action", &night));
        assert!(!tool_completes_wake("say", &night));
        let disc = SchedTarget::Player {
            seat: SeatId(0),
            task: PlayerTask::Discuss {
                round: 0,
                last_round: false,
                directed_reply: false,
            },
        };
        assert!(tool_completes_wake("say", &disc));
        assert!(tool_completes_wake("nominate", &disc));
        let directed = SchedTarget::Player {
            seat: SeatId(0),
            task: PlayerTask::Discuss {
                round: 0,
                last_round: false,
                directed_reply: true,
            },
        };
        assert!(tool_completes_wake("say", &directed));
    }

    #[test]
    fn is_scheduled_for_gates_on_the_live_plan() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        let host = WakeActor::Host;
        let p0 = WakeActor::Player(SeatId(0));

        // Put the game in Day/Nominations with every living seat having already
        // nominated, so plan_ticks schedules Host(EndDay{in_discussion:false}).
        {
            let mut st = store.lock().unwrap();
            let g = st.get_mut(GameId(gid)).unwrap();
            g.phase = Phase::Day {
                day: 1,
                stage: crate::game::DayStage::Nominations,
            };
            g.pending_host = None;
            g.pending_night = None;
            g.current_nomination = None;
            for s in &mut g.seats {
                s.alive = true;
            }
            g.day_nominators = g.seats.iter().map(|s| s.id).collect();
        }

        // It IS the Host's scheduled turn to end the day...
        assert!(coord.is_scheduled_for(&store, host, "end_nominations"));
        // ...but only that tool (a different phase-advance is not scheduled),
        assert!(!coord.is_scheduled_for(&store, host, "close_vote"));
        // ...and a player is not scheduled to end nominations.
        assert!(!coord.is_scheduled_for(&store, p0, "end_nominations"));

        // Authorization tracks the LIVE plan, not a stale mailbox: once seats can
        // still nominate again, the plan schedules a player and the Host's
        // end-the-day turn is gone — so the gate must revoke it.
        {
            let mut st = store.lock().unwrap();
            st.get_mut(GameId(gid)).unwrap().day_nominators.clear();
        }
        assert!(
            !coord.is_scheduled_for(&store, host, "end_nominations"),
            "Host end-day authorization must vanish once the plan schedules a player"
        );

        // A coordinator with no bound game schedules nobody for anything.
        let unbound = WakeCoordinator::new();
        assert!(!unbound.is_scheduled_for(&store, host, "end_nominations"));
    }

    #[test]
    fn host_gets_wake_when_planned() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        // host_first start usually has pending_host; if not, force stall skip path.
        {
            let mut g = coord.inner.lock().unwrap();
            g.stall = STALL_ESCALATE;
            let sig = {
                let st = store.lock().unwrap();
                wait_signature(st.get(GameId(gid)).unwrap(), 0)
            };
            g.wait_sig = sig;
            g.last_stall_bump = Some(Instant::now());
        }
        let v = coord.await_turn(&store, WakeActor::Host, "Host", Duration::from_secs(2));
        // Host is planned on pending_host, advance-night, or stall skip — not always,
        // but with STALL_ESCALATE and a night wait it should be.
        let status = v["status"].as_str().unwrap();
        if status == "wake" {
            assert!(v["kind"].as_str().unwrap().starts_with("host_"), "{v}");
        } else {
            // No host work in this seed/state — acceptable; still a valid soft idle.
            assert_eq!(status, "idle", "{v}");
        }
    }

    #[test]
    fn stage_key_includes_living_count_on_day() {
        let (store, gid) = started_store();
        // Force Day Discussion with known living roster.
        {
            let mut st = store.lock().unwrap();
            let g = st.get_mut(GameId(gid)).unwrap();
            g.phase = Phase::Day {
                day: 1,
                stage: crate::game::DayStage::Discussion,
            };
            g.pending_night = None;
            g.pending_host = None;
            for s in &mut g.seats {
                s.alive = true;
            }
            let k5 = stage_key_of(g);
            assert!(
                k5.ends_with("-5") || k5.contains("-5"),
                "living=5 should appear in stage key: {k5}"
            );
            g.seats[2].alive = false;
            let k4 = stage_key_of(g);
            assert_ne!(k5, k4, "death must change stage key so rotation resets");
            assert!(
                k4.contains("-4"),
                "living=4 should appear in stage key: {k4}"
            );
        }
    }

    #[test]
    fn mid_discussion_death_resets_rotation() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);
        {
            let mut st = store.lock().unwrap();
            let g = st.get_mut(GameId(gid)).unwrap();
            g.phase = Phase::Day {
                day: 1,
                stage: crate::game::DayStage::Discussion,
            };
            g.pending_night = None;
            g.pending_host = None;
            for s in &mut g.seats {
                s.alive = true;
            }
        }
        // Deliver a discuss wake so stage_key is stamped with living=5.
        let v = coord.await_turn(
            &store,
            WakeActor::Player(SeatId(0)),
            "P0",
            Duration::from_secs(1),
        );
        assert_eq!(v["status"], "wake", "{v}");
        assert_eq!(v["kind"], "discuss");
        // Simulate several speakers having already gone (high rotation).
        {
            let mut g = coord.inner.lock().unwrap();
            g.rotation = 7;
        }
        // Mid-day death shrinks living 5→4; next deliver must reset rotation.
        {
            let mut st = store.lock().unwrap();
            st.get_mut(GameId(gid)).unwrap().seats[1].alive = false;
        }
        let _ = coord.await_turn(
            &store,
            WakeActor::Player(SeatId(0)),
            "P0",
            Duration::from_secs(1),
        );
        assert_eq!(
            coord.rotation(),
            0,
            "rotation must reset when living count changes mid-discussion"
        );
    }

    /// await_turn must not block on the store while holding the coordinator
    /// (inverted order vs note_tool_success / TUI maintain).
    #[test]
    fn try_lock_avoids_deadlock_under_store_hold() {
        let (store, gid) = started_store();
        let coord = WakeCoordinator::new();
        coord.set_game_id(gid);

        let store_hold = Arc::clone(&store);
        let blocker = thread::spawn(move || {
            let _guard = store_hold.lock().unwrap();
            thread::sleep(Duration::from_millis(400));
        });

        // Give the blocker the store first.
        thread::sleep(Duration::from_millis(20));

        let coord2 = coord.clone();
        let store2 = Arc::clone(&store);
        let waiter = thread::spawn(move || {
            // Must return (idle) without hanging while store is held.
            coord2.await_turn(
                &store2,
                WakeActor::Player(SeatId(0)),
                "P0",
                Duration::from_millis(150),
            )
        });

        // Concurrent completion waits for the store safely; the poll above
        // must still return without waiting on that lock.
        thread::sleep(Duration::from_millis(30));
        coord.note_tool_success(&store, WakeActor::Player(SeatId(0)), "say");
        // TUI-style: hold store then read coordinator (would deadlock if await blocked).
        {
            let _st = store.lock().unwrap();
            let _ = coord.rotation();
            let _ = coord.waiting_labels();
        }

        let v = waiter
            .join()
            .expect("await_turn thread must not hang/panic");
        let status = v["status"].as_str().unwrap();
        assert!(
            status == "idle" || status == "wake",
            "expected soft result under store contention: {v}"
        );
        blocker.join().unwrap();
    }
}
