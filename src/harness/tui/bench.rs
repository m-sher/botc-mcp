//! Benchmark selection, recommendations and game transitions.
use super::*;
use crate::harness::{benchmark as bm, results_log};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

impl SeatChoice {
    pub(super) fn key(&self) -> String {
        crate::harness::balance::node_key(self.backend.as_str(), &self.model)
    }
    fn from_key(key: &str) -> Self {
        for backend in [
            Backend::OpenRouter,
            Backend::Claude,
            Backend::Ollama,
            Backend::Nemotron,
        ] {
            if let Some(model) = key
                .strip_prefix(backend.as_str())
                .and_then(|s| s.strip_prefix(':'))
            {
                return Self {
                    backend,
                    model: model.into(),
                };
            }
        }
        Self {
            backend: Backend::Grok,
            model: key.into(),
        }
    }
}

#[derive(Default, PartialEq)]
enum Page {
    #[default]
    Pool,
    Preview,
    Rankings,
}
type Analysis = Result<(Vec<bm::Proposal>, Value), String>;
#[derive(Default)]
pub(super) struct Panel {
    pub(super) visible: bool,
    pub(super) autoplay: bool,
    countdown: Option<Instant>,
    pub(super) rank_page: usize,
    resume_view: View,
    cfg: bm::Config,
    page: Page,
    filter: String,
    selected_only: bool,
    edit: Option<(char, String)>,
    row: usize,
    choice: usize,
    proposals: Vec<bm::Proposal>,
    worker: Option<mpsc::Receiver<Analysis>>,
    cancel: Arc<AtomicBool>,
    report: Value,
    previous: Option<(bm::Proposal, String)>,
    before: Value,
    note: String,
    last: String,
}
fn number(v: &Value) -> f64 {
    v.as_f64().unwrap_or_default()
}
impl Panel {
    fn ratings(&self) -> &[Value] {
        self.report["ratings"].as_array().map_or(&[], Vec::as_slice)
    }

    pub(super) fn split_ranks(&self, f: &mut Frame, area: Rect, guess_height: u16) -> (Rect, Rect) {
        let rows = self.ratings();
        let side = area.width >= 110 && area.height >= 14;
        let height = if side {
            guess_height.max((rows.len() as u16 + 1).min(area.height.saturating_mul(2) / 5))
        } else {
            guess_height + u16::from(!rows.is_empty())
        };
        let [top, bottom] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(height)]).areas(area);
        if rows.is_empty() {
            return (top, bottom);
        }
        let (ranks, guesses, per_page) = if side {
            let [guesses, ranks] = Layout::horizontal([
                Constraint::Min(1),
                Constraint::Length((area.width / 3).min(46)),
            ])
            .areas(bottom);
            (
                ranks,
                guesses,
                ranks.height.saturating_sub(1).max(1) as usize,
            )
        } else {
            let [ranks, guesses] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(bottom);
            (ranks, guesses, ((area.width as usize - 12) / 22).max(1))
        };
        let pages = rows.len().div_ceil(per_page);
        let page = self.rank_page % pages;
        let more = if pages > 1 { " L›" } else { "" };
        let mut line = Line::from(Span::styled(
            if side {
                format!(
                    " {:<width$} Rating Games",
                    format!("Leaderboard{more}"),
                    width = ranks.width as usize - 14
                )
            } else {
                format!(" Rank{more} ")
            },
            Style::default().fg(Color::Cyan).bold(),
        ));
        let start = page * per_page;
        for (i, r) in rows.iter().enumerate().skip(start).take(per_page) {
            let key = r["model"].as_str().unwrap_or_default();
            let model = key
                .strip_prefix("openrouter:")
                .and_then(|s| s.split_once('/').map(|(_, m)| m))
                .or_else(|| key.strip_prefix("claude:"))
                .or_else(|| key.strip_prefix("nemotron:"))
                .unwrap_or(key);
            let rated = r["unrated"] != true;
            let score = if rated {
                format!("{:.0}", number(&r["overall"]["rating"]))
            } else {
                "new".into()
            };
            let rank = if rated {
                format!("{}", i + 1)
            } else {
                "·".into()
            };
            let color = if !rated {
                ui::MUTED
            } else if i == 0 {
                ui::GOLD
            } else {
                Color::White
            };
            let width = if side {
                ranks.width as usize - 16
            } else {
                (area.width as usize - 10) / per_page - 10
            };
            let model = crate::harness::action_log::clip_chars(model, width);
            if side {
                let label = format!(
                    " {rank:>2} {model:<width$} {score:>5} {:>4}",
                    r["games"].as_u64().unwrap_or_default()
                );
                ui::text(f, ui::row(ranks, (i - start + 1) as u16), label, color);
            } else {
                line.spans.push(Span::styled(
                    format!(" {rank} {model} {score} "),
                    Style::default().fg(color),
                ));
            }
        }
        f.render_widget(line.bg(ui::FOCUS), ui::row(ranks, 0));
        (top, guesses)
    }

    pub(super) fn autoplay_label(&self) -> &'static str {
        if self.autoplay {
            "p Autoplay ON"
        } else {
            "p Autoplay off"
        }
    }
    fn stop(&mut self) {
        self.autoplay = false;
        self.countdown = None;
    }
    fn schedule(&mut self) {
        let Some(p) = self.proposals.first() else {
            self.stop();
            return;
        };
        if p.exceeds_budget(&self.cfg) || (self.cfg.dollars.is_some() && p.dollars.is_none()) {
            self.stop();
            self.note = "Autoplay paused · Check usage estimates before launching".into();
        } else {
            self.countdown = Some(Instant::now() + Duration::from_secs(5));
        }
    }
    pub(super) fn record(&self, proposal: &bm::Proposal, reasoning: &str) -> Value {
        serde_json::json!({
        "version":bm::VERSION,
        "config":self.cfg,
        "proposal":proposal,
        "reasoning":reasoning
        })
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Some((_, s)) = &mut self.edit {
            s.extend(text.trim().chars().filter(|c| !c.is_control()))
        }
    }
    fn analyze(&mut self, reverse: bool, ratings: bool) {
        let cfg = self.cfg.clone();
        let required_run = self
            .previous
            .as_ref()
            .filter(|_| self.autoplay)
            .map(|(_, id)| id.clone());
        if let Err(e) = cfg.check() {
            self.note = e;
            return;
        }
        let mut prior = None;
        if reverse {
            let Some((p, run)) = &self.previous else {
                self.note = "No previous game".into();
                return;
            };
            prior = Some((p.clone(), run.clone()));
        }
        if let Some(path) = bm::cache_file("benchmark.json") {
            if let Err(e) = std::fs::write(path, serde_json::to_vec(&cfg).unwrap()) {
                self.note = e.to_string();
                return;
            }
        }
        let (tx, rx) = mpsc::channel();
        self.worker = Some(rx);
        self.cancel = Arc::default();
        let stop = self.cancel.clone();
        self.note = if self.autoplay {
            "Autoplay · Recommending next game · p Stop · Esc Cancel".into()
        } else {
            "Analyzing controlled games…  Esc cancel".into()
        };
        std::thread::spawn(move || {
            let _ = tx.send((|| {
                let h = bm::History::load(&results_log::log_path())?;
                if let Some(id) = required_run {
                    if !h.games.iter().any(|g| g.run == id) {
                        let reason = h
                            .excluded
                            .iter()
                            .find(|e| e["run"] == id)
                            .and_then(|e| e["reason"].as_str())
                            .unwrap_or("result missing");
                        return Err(format!("Autoplay paused · {reason} · R to review"));
                    }
                }
                let analysis = h.evaluate(&cfg)?;
                let report = analysis.report();
                let choices = if ratings {
                    vec![]
                } else {
                    analysis.recommend(None, prior.as_ref().map(|(p, r)| (p, r.clone())), || {
                        stop.load(Ordering::Relaxed)
                    })?
                };
                Ok((choices, report))
            })());
        });
    }
    fn toggle(&mut self, key: String, anchor: bool) {
        let c = &mut self.cfg;
        if c.anchor.as_ref() == Some(&key) {
            c.anchor = None;
            if anchor {
                return;
            }
        }
        if let Some(i) = c.models.iter().position(|m| m == &key) {
            c.models.remove(i);
            if !anchor {
                return;
            }
        }
        if anchor {
            c.anchor = Some(key)
        } else {
            c.models.push(key)
        }
    }
    pub(super) fn has_router(&self, model: &str) -> bool {
        self.cfg
            .models
            .iter()
            .any(|key| key.strip_prefix("openrouter:") == Some(model))
    }
    pub(super) fn add_router(&mut self, model: &str) {
        self.add_model(format!("openrouter:{model}"));
    }
    fn add_model(&mut self, key: String) {
        if !self.cfg.models.contains(&key) {
            self.toggle(key, false);
        }
        self.filter.clear();
        self.selected_only = true;
        self.row = 0;
    }
    fn edit_done(&mut self, k: char, s: String) -> Result<(), String> {
        let s = s.trim();
        let err = |_| "Enter a nonnegative integer".to_string();
        match k {
            '/' => {
                self.selected_only = false;
                self.filter = s.into();
                self.row = 0;
            }
            'N' => {
                let mut sizes = s
                    .split(',')
                    .map(|v| v.trim().parse::<usize>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(err)?;
                if sizes.iter().any(|n| !(5..=15).contains(n)) {
                    return Err("Choose sizes 5–15".into());
                }
                sizes.sort();
                sizes.dedup();
                self.cfg.sizes = sizes;
            }
            '#' => {
                self.cfg.requests = if s.is_empty() {
                    None
                } else {
                    Some(s.parse().map_err(err)?)
                }
            }
            '$' => {
                self.cfg.dollars = if s.is_empty() {
                    None
                } else {
                    Some(
                        s.parse::<f64>()
                            .ok()
                            .filter(|x| x.is_finite() && *x >= 0.)
                            .ok_or("Invalid dollar amount")?,
                    )
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}
fn local_pilot(cfg: &HarnessConfig) -> Option<&String> {
    cfg.nemotron_models
        .iter()
        .find(|id| id.starts_with("pilot-"))
}

impl App {
    fn bench_models(&self) -> Vec<String> {
        let b = &self.bench;
        let mut keys: Vec<_> = b.cfg.models.iter().chain(&b.cfg.anchor).cloned().collect();
        for backend in [
            Backend::Claude,
            Backend::OpenRouter,
            Backend::Ollama,
            Backend::Nemotron,
            Backend::Grok,
        ] {
            for m in self.cfg.models_for(backend) {
                keys.push(crate::harness::balance::node_key(backend.as_str(), m));
            }
        }
        keys.sort();
        keys.dedup();
        let query = b
            .edit
            .as_ref()
            .filter(|e| e.0 == '/')
            .map_or(&b.filter, |e| &e.1)
            .to_lowercase();
        keys.retain(|k| {
            !k.is_empty()
                && k.to_lowercase().contains(&query)
                && (!b.selected_only
                    || b.edit.is_some()
                    || b.cfg.models.contains(k)
                    || b.cfg.anchor.as_ref() == Some(k))
        });
        keys
    }
    fn fresh_setup(&mut self) {
        self.shutdown();
        let mut cfg = self.cfg.clone();
        cfg.work_root = std::env::temp_dir().join(format!("botc-harness-{}", uuid::Uuid::new_v4()));
        cfg.socket_path = cfg.work_root.join("engine.sock");
        cfg.reasoning_log = None;
        let b = std::mem::take(&mut self.bench);
        let reasoning = cfg.openrouter_reasoning;
        *self = Self::from_config(cfg, self.default_seat.backend, String::new());
        self.cfg.openrouter_reasoning = reasoning;
        self.bench = b;
        results_log::set_run_id(&self.run_id);
    }
    pub(super) fn open_bench(&mut self, reverse: bool) {
        if let Some(p) = self.controlled.take() {
            let tokens: u64 = self
                .agent_usage_for_results()
                .iter()
                .map(|(_, u)| u.game_total.total_tokens)
                .sum();
            let result = self
                .game_id
                .and_then(|id| {
                    let store = self.store.lock().ok()?;
                    if let Phase::Ended { winner, .. } = store.get(GameId(id))?.phase {
                        Some(format!("{winner:?} won"))
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            self.bench.last = format!("{result} · {tokens} reported tokens");
            self.bench.previous = Some((p, self.run_id.clone()));
            self.bench.before = self.bench.report.take();
            self.bench.resume_view = self.view;
            self.fresh_setup();
            self.bench.cfg.seed = self.bench.cfg.seed.wrapping_add(1);
            self.bench.analyze(reverse, false);
            if self.bench.worker.is_none() {
                self.bench.stop();
            }
        } else if self.bench.cfg.models.is_empty() && self.bench.previous.is_none() {
            self.bench.cfg = bm::cache_file("benchmark.json")
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|s| serde_json::from_slice(&s).ok())
                .unwrap_or_default();
        }
        self.bench.visible = true;
        self.bench.page = Page::Pool;
        self.bench.row = 0;
    }
    pub(super) fn poll_bench(&mut self) {
        if self.should_quit || self.confirm_quit || self.help {
            return;
        }
        if self.bench.autoplay && self.benchmark_finished() {
            if self.trajectory.as_ref().is_some_and(|r| r.failed()) {
                self.bench.stop();
                return;
            }
            self.open_bench(false);
            return;
        }
        if self.bench.countdown.is_some_and(|t| Instant::now() >= t) {
            self.launch_benchmark();
            return;
        }
        let b = &mut self.bench;
        let Some(rx) = &b.worker else { return };
        let outcome = match rx.try_recv() {
            Ok(x) => x,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => Err("Analysis worker stopped".into()),
        };
        b.worker = None;
        match outcome {
            Ok((choices, report)) => {
                if let Some((_, run)) = &b.previous {
                    if let Some(reason) = report["excluded"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|v| v["run"] == *run)
                    {
                        b.last = format!("Unrated · {}", reason["reason"]);
                    }
                }
                b.report = report;
                b.proposals = choices;
                b.choice = 0;
                b.row = 0;
                b.note.clear();
                b.page = if b.proposals.is_empty() {
                    Page::Rankings
                } else {
                    Page::Preview
                };
                if b.autoplay {
                    b.schedule();
                }
            }
            Err(e) => {
                b.stop();
                b.note = e;
            }
        }
    }
    fn launch_benchmark(&mut self) {
        let b = &mut self.bench;
        b.countdown = None;
        if !results_log::enabled() {
            b.stop();
            b.note = "Results log unavailable. Check BOTC_RESULTS_LOG before launching.".into();
            return;
        }
        let p = b.proposals[b.choice].clone();
        self.setup_roles = bm::assignments(&p.table);
        self.player_count = p.table.len();
        // Setup reserves row zero for the host. Controlled launches skip that row.
        self.seat_choices = p
            .table
            .first()
            .into_iter()
            .chain(&p.table)
            .map(|s| SeatChoice::from_key(&s.model))
            .collect();
        self.controlled = Some(p);
        self.launch();
        if self.focus == Focus::Monitor {
            self.view = self.bench.resume_view;
            self.bench.visible = false
        } else {
            let msg = self.status.clone();
            self.bench.stop();
            self.fresh_setup();
            self.bench.note = msg;
        }
    }
    pub(super) fn bench_click(&mut self, i: usize) {
        if self.bench.worker.is_some() || self.bench.edit.is_some() {
            return;
        }
        self.bench.row = i;
        self.bench_key(KeyCode::Enter);
    }
    pub(super) fn bench_key(&mut self, key: KeyCode) {
        let b = &mut self.bench;
        if b.worker.is_some() {
            if key == KeyCode::Char('p') && b.autoplay {
                b.stop();
                b.note = "Autoplay off · Analyzing for review".into();
            }
            if key == KeyCode::Esc {
                b.stop();
                b.cancel.store(true, Ordering::Relaxed);
                b.worker = None;
                b.note.clear()
            }
            return;
        }
        b.note.clear();
        if let Some((_, s)) = &mut b.edit {
            match key {
                KeyCode::Esc => b.edit = None,
                KeyCode::Backspace => {
                    s.pop();
                }
                KeyCode::Char(c) => s.push(c),
                KeyCode::Enter => {
                    let (k, s) = b.edit.take().unwrap();
                    if let Err(e) = b.edit_done(k, s) {
                        b.note = e
                    }
                }
                _ => {}
            }
            return;
        }
        if b.page == Page::Preview && key == KeyCode::Char('p') {
            if b.autoplay {
                b.stop();
            } else {
                b.autoplay = true;
            }
            return;
        }
        if matches!(key, KeyCode::Esc | KeyCode::Char('R' | 'r' | 'M' | 'L'))
            || b.countdown.is_some() && matches!(key, KeyCode::Left | KeyCode::Right)
        {
            b.stop();
        }
        match key {
            KeyCode::Esc => {
                match b.page {
                    Page::Pool => b.visible = false,
                    _ => b.page = Page::Pool,
                }
                b.row = 0;
            }
            KeyCode::Up => b.row = b.row.saturating_sub(1),
            KeyCode::Down => b.row += 1,
            KeyCode::Char('M') => b.analyze(true, false),
            KeyCode::Char('R' | 'r') => b.analyze(false, false),
            KeyCode::Char('L') => b.analyze(false, true),
            KeyCode::Left | KeyCode::Right if b.page == Page::Preview => {
                let total = b.proposals.len();
                b.choice = (b.choice + if key == KeyCode::Right { 1 } else { total - 1 }) % total;
                b.row = 0;
            }
            KeyCode::Enter if b.page == Page::Preview => self.launch_benchmark(),
            _ if b.page == Page::Pool => match key {
                KeyCode::Char('n') => {
                    let Some(id) = local_pilot(&self.cfg) else {
                        b.note = "Install the local base model and pilot adapter. See docs/sft.md."
                            .into();
                        return;
                    };
                    b.add_model(crate::harness::balance::node_key("nemotron", id));
                    b.note = format!("Pilot in pool · {} selected · R review", b.cfg.models.len());
                }
                KeyCode::Char('I' | 'i') => b.cfg.allow_subset = !b.cfg.allow_subset,
                KeyCode::Tab => {
                    b.selected_only = !b.selected_only;
                    b.filter.clear();
                    b.row = 0;
                }
                KeyCode::Char('C') => {
                    b.selected_only = false;
                    b.filter.clear();
                    b.row = 0;
                    self.fetch_catalog()
                }
                KeyCode::Char('+') => self.open_model_picker(),
                KeyCode::Char(k @ ('/' | 'N' | '#' | '$')) => b.edit = Some((k, String::new())),
                KeyCode::Enter | KeyCode::Char(' ' | 'A') => {
                    if let Some(k) = self.bench_models().get(self.bench.row) {
                        self.bench.toggle(k.clone(), key == KeyCode::Char('A'));
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}
fn lines(b: &Panel) -> Vec<String> {
    match b.page {
        Page::Pool => unreachable!(),
        Page::Preview => {
            let p = &b.proposals[b.choice];
            let mut v = vec![format!(
                "OpenRouter ~{}–{} requests   Cost {}   Planning only",
                p.requests[0],
                p.requests[1],
                p.dollars
                    .map_or("unknown".into(), |[l, h]| format!("${l:.3}–${h:.3}"))
            )];
            v.extend(p.warnings.iter().map(|w| format!("! {w}")));
            for m in &b.cfg.models {
                if !p.table.iter().any(|s| s.model == *m) {
                    v.push(format!("! Sitting out this game · {m}"));
                }
            }
            v.extend(p.why.lines().map(str::to_owned));
            v.push(format!(
                "Seat assignments · Good win estimate {:.0}%",
                p.good * 100.
            ));
            for (i, s) in p.table.iter().enumerate() {
                v.push(format!(
                    "P{i:<2} {:?}  {:<23} {}",
                    s.role.team(),
                    s.face.map_or_else(
                        || s.role.display_name().to_string(),
                        |f| format!("Drunk ({})", f.display_name())
                    ),
                    s.model
                ))
            }
            v.push(format!(
                "Bluffs {:?} · Red herring {:?} · Seed {}",
                p.bluffs, p.herring, p.seed
            ));
            v.push(format!(
                "Expected reduction in ranking uncertainty · {:.4} bits per pair",
                p.bits
            ));
            v.push(format!("Compared {} lineups. Higher gain means the result tells us more about who ranks above whom.",p.tried));
            v
        }
        Page::Rankings => {
            let mut v =
                vec!["Rating   95% interval   Good  Evil  First  Games / excluded   Model".into()];
            for r in b.ratings() {
                let a = &r["overall"];
                let i = &a["interval"];
                v.push(format!(
                    "{:5.0}   {:4.0}–{:4.0}      {:4.0}  {:4.0}  {:4.0}%  {} / {}  {} {}",
                    number(&a["rating"]),
                    number(&i[0]),
                    number(&i[1]),
                    number(&r["good"]["rating"]),
                    number(&r["evil"]["rating"]),
                    100. * number(&r["first"]),
                    r["games"],
                    r["excluded"],
                    r["model"].as_str().unwrap(),
                    if r["unrated"] == true {
                        "(unrated)"
                    } else {
                        ""
                    }
                ));
            }
            for r in b.ratings() {
                if let Some(old) = b.before["ratings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|o| o["model"] == r["model"])
                {
                    v.push(format!(
                        "{}   {:+.1} rating",
                        r["model"],
                        number(&r["overall"]["rating"]) - number(&old["overall"]["rating"])
                    ));
                }
            }
            for pair in b.report["pairs"].as_array().unwrap() {
                v.push(format!(
                    "{:5.1}%  {} above {}",
                    100. * number(&pair["probability"]),
                    pair["model"],
                    pair["above"]
                ))
            }
            for r in b.ratings() {
                let roles = r["roles"].as_object().unwrap();
                if !roles.is_empty() {
                    v.push(format!("{} · Role estimates and 95% intervals", r["model"]));
                    for (name, entry) in roles {
                        let estimate = &entry["estimate"];
                        v.push(format!(
                            "  {name:<20} {:4.0}  [{:.0}, {:.0}]   {} seats",
                            number(&estimate["rating"]),
                            number(&estimate["interval"][0]),
                            number(&estimate["interval"][1]),
                            entry["seats"]
                        ));
                    }
                }
            }
            v
        }
    }
}
pub(super) fn draw(f: &mut Frame, app: &mut App) {
    let keys = (app.bench.page == Page::Pool).then(|| app.bench_models());
    let b = &mut app.bench;
    let block = panel(match b.page {
        Page::Pool => "Benchmark   1/2   Choose models",
        Page::Preview => "Benchmark   2/2   Review game",
        Page::Rankings => "Benchmark   Rankings",
    });
    let area = block.inner(f.area());
    f.render_widget(block, f.area());
    let [head, sub, mut body, note, mut foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let mut rows = if let Some(keys) = keys {
        let n = b.cfg.models.len();
        let mode = if b.cfg.allow_subset {
            "Subset allowed"
        } else {
            "All play"
        };
        let sizes = b
            .cfg
            .sizes
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join("/");
        ui::text(
            f,
            head,
            format!("{n} selected · {mode} · {sizes} seats · N change seats · I change rule"),
            Color::Cyan,
        );
        ui::text(
            f,
            sub,
            "Space select/remove · A anchor · / filter · C catalog · # $ warnings",
            Color::White,
        );
        if !b.selected_only && n > 0 {
            let limit = (body.height as usize / 2).max(1);
            let visible = n.min(limit);
            for (i, model) in b.cfg.models.iter().enumerate().take(visible) {
                let label = if i + 1 == visible && n > visible {
                    format!("+ {} more · Tab to see selected", n - i)
                } else {
                    format!("✓ {model}")
                };
                ui::text(f, ui::row(body, i as u16), label, Color::Green);
            }
            body.y += visible as u16;
            body.height -= visible as u16;
        }
        let title = if b.selected_only {
            "Selected models · Tab returns to catalog".into()
        } else if b.filter.is_empty() {
            format!("Available models ({}) · Tab shows selected", keys.len())
        } else {
            format!("Matches for {} · / change filter", b.filter)
        };
        ui::text(f, ui::row(body, 0), title, Color::Cyan);
        body.y += 1;
        body.height -= 1;
        keys.into_iter()
            .map(|k| {
                format!(
                    "{}  {k}",
                    if b.cfg.models.contains(&k) {
                        "[✓]"
                    } else if b.cfg.anchor.as_ref() == Some(&k) {
                        "[A]"
                    } else {
                        "[ ]"
                    }
                )
            })
            .collect()
    } else if b.page == Page::Preview {
        let p = &b.proposals[b.choice];
        let label = if p.reverse_of.is_some() {
            "Reversed teams"
        } else if b.choice == 0 {
            "Recommended"
        } else {
            "Alternative"
        };
        let playing = b
            .cfg
            .models
            .iter()
            .filter(|m| p.table.iter().any(|s| s.model == **m))
            .count();
        ui::text(
            f,
            head,
            format!(
                "{label} {}/{} · {} seats · {playing}/{} selected models playing",
                b.choice + 1,
                b.proposals.len(),
                p.table.len(),
                b.cfg.models.len()
            ),
            Color::Cyan,
        );
        ui::text(
            f,
            sub,
            if b.choice == 0 && p.reverse_of.is_none() {
                "Best for learning who ranks higher · ← → compare lineups"
            } else {
                "← → compare lineups · ↑ ↓ scroll to inspect roles"
            },
            Color::White,
        );
        lines(b)
    } else {
        let e = number(&b.report["entropy"]);
        let targets = |report: &Value| {
            report["ratings"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| r["model"].to_string())
                .collect::<HashSet<_>>()
        };
        let delta = if b.before.is_null() || targets(&b.before) != targets(&b.report) {
            String::new()
        } else {
            format!(" ({:+.4})", e - number(&b.before["entropy"]))
        };
        ui::text(
            f,
            head,
            format!(
                "{} games · Rank uncertainty {e:.4} bits{delta}   {}",
                b.report["games"], b.last
            ),
            Color::Cyan,
        );
        ui::text(
            f,
            sub,
            "Rankings by expected place · ↑↓ scroll",
            Color::White,
        );
        lines(b)
    };
    if matches!(b.page, Page::Rankings | Page::Preview) {
        rows = rows
            .into_iter()
            .flat_map(|s| {
                s.chars()
                    .collect::<Vec<_>>()
                    .chunks(body.width as usize)
                    .map(|c| c.iter().collect::<String>())
                    .collect::<Vec<_>>()
            })
            .collect();
    }
    if rows.is_empty() {
        rows.push(
            if b.selected_only {
                "No selections · Tab for all models"
            } else {
                "No matches · / clear filter or + add a model"
            }
            .into(),
        )
    }
    b.row = b.row.min(rows.len() - 1);
    let selectable = b.page == Page::Pool;
    let start = if selectable {
        (b.row + 1).saturating_sub(body.height as usize)
    } else {
        b.row.min(rows.len().saturating_sub(body.height as usize))
    };
    if !selectable {
        b.row = start;
    }
    for (i, s) in rows
        .iter()
        .enumerate()
        .skip(start)
        .take(body.height as usize)
    {
        let r = ui::row(body, (i - start) as u16);
        let mut line = Line::raw(s.as_str());
        if s.starts_with('!') {
            line = line.yellow()
        }
        if selectable {
            app.buttons.push((r, ui::Action::BenchmarkRow(i)));
            if i == b.row {
                line = line.black().on_cyan()
            }
        }
        f.render_widget(line, r)
    }
    if let Some((k, s)) = &b.edit {
        ui::text(
            f,
            note,
            format!(
                "{}  {s}▏  Enter apply",
                match k {
                    'N' => "Sizes (5,7,9)",
                    '#' => "Request warning",
                    '$' => "Dollar warning",
                    _ => "Filter",
                }
            ),
            Color::Yellow,
        )
    } else {
        let hint = if !b.note.is_empty() {
            b.note.clone()
        } else if b.page == Page::Pool {
            if !b.selected_only && !app.catalog_note.is_empty() && !app.catalog_loaded {
                app.catalog_note.clone()
            } else if b.cfg.models.len() < 2 {
                "Select at least two models. Press + to search OpenRouter.".into()
            } else if !b.cfg.allow_subset && b.cfg.sizes.iter().all(|n| *n < b.cfg.models.len()) {
                "Too many models · N more seats or I allow a subset".into()
            } else {
                format!(
                    "R builds teams for review · Anchor {} · Warnings #{}  ${}",
                    b.cfg.anchor.as_deref().unwrap_or("none"),
                    b.cfg.requests.map_or("—".into(), |v| v.to_string()),
                    b.cfg.dollars.map_or("—".into(), |v| v.to_string())
                )
            }
        } else if b.page == Page::Preview {
            if let Some(t) = b.countdown {
                format!(
                    "Next game in {}s · p Stop autoplay · {}",
                    t.saturating_duration_since(Instant::now()).as_secs() + 1,
                    b.last
                )
            } else if b.autoplay {
                "Autoplay ON · Repeats recommendations until stopped · Hosted calls may incur charges".into()
            } else if b.last.is_empty() {
                "↑↓ scroll · Starts one game · Hosted calls may incur charges".into()
            } else {
                b.last.clone()
            }
        } else {
            b.last.clone()
        };
        ui::text(f, note, hint, Color::Yellow);
    }
    let mut controls = vec![];
    if b.edit.is_some() {
        controls.push(("Enter Apply", KeyCode::Enter));
    } else if b.worker.is_none() {
        match b.page {
            Page::Pool => {
                controls.push(("R Review game", KeyCode::Char('R')));
                if local_pilot(&app.cfg).is_some() {
                    controls.push(("n Add pilot", KeyCode::Char('n')));
                }
                controls.push(("+ OpenRouter", KeyCode::Char('+')));
                controls.push((
                    if b.selected_only {
                        "Tab All models"
                    } else {
                        "Tab Selected"
                    },
                    KeyCode::Tab,
                ));
                controls.push((
                    if b.cfg.allow_subset {
                        "I Require all"
                    } else {
                        "I Allow subset"
                    },
                    KeyCode::Char('I'),
                ));
            }
            Page::Preview => {
                controls.push(("Enter Start game", KeyCode::Enter));
                controls.push((b.autoplay_label(), KeyCode::Char('p')));
                if b.proposals.len() > 1 {
                    controls.push(("← Prev", KeyCode::Left));
                    controls.push(("→ Next", KeyCode::Right));
                }
            }
            Page::Rankings => controls.push(("R Review game", KeyCode::Char('R'))),
        }
        if b.page != Page::Rankings {
            controls.push(("L Rankings", KeyCode::Char('L')));
        }
        if b.previous.is_some() {
            controls.push(("M Rematch", KeyCode::Char('M')));
        }
    }
    controls.push(("Esc Back", KeyCode::Esc));
    for (i, (label, key)) in controls.into_iter().enumerate() {
        ui::button(f, app, &mut foot, label, ui::Action::Key(key), i == 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn autoplay_recommends_from_completed_run_and_preserves_split() {
        if std::env::var_os("BOTC_AUTOPLAY_TEST").is_none() {
            let root = std::env::temp_dir().join(format!("botc-auto-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("BOTC_AUTOPLAY_TEST", "1")
                .env("HOME", &root)
                .env("BOTC_RESULTS_LOG", root.join("results.jsonl"))
                .env_remove("BOTC_REASONING_DIR")
                .output()
                .unwrap();
            std::fs::remove_dir_all(root).unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{result:?}"
            );
            return;
        }
        let path = results_log::init();
        let root = path.parent().unwrap().join("work");
        let cfg = HarnessConfig {
            work_root: root.clone(),
            socket_path: root.join("engine.sock"),
            grok_bin: "/bin/true".into(),
            agent_mcp_bin: "/bin/true".into(),
            ..Default::default()
        };
        let mut app = App::from_config(cfg, Backend::Grok, String::new());
        app.bench.cfg.models = vec!["first".into(), "second".into()];
        app.open_bench(false);
        app.on_key(KeyCode::Char('R'));
        let wait = |app: &mut App, expected: Page| {
            let until = Instant::now() + Duration::from_secs(20);
            while app.bench.worker.is_some() {
                assert!(Instant::now() < until);
                std::thread::sleep(Duration::from_millis(10));
                app.poll_bench();
            }
            assert!(app.bench.page == expected, "{}", app.bench.note);
        };
        wait(&mut app, Page::Preview);
        assert!(!app.bench.autoplay && app.bench.countdown.is_none());
        app.on_key(KeyCode::Char('p'));
        app.on_key(KeyCode::Enter);
        assert!(app.focus == Focus::Monitor, "{}", app.bench.note);
        app.on_key(KeyCode::Char('4'));
        let run = app.run_id.clone();
        let seed = app.bench.cfg.seed;
        let gid = GameId(app.game_id.unwrap());
        app.store.lock().unwrap().get_mut(gid).unwrap().phase = Phase::Ended {
            winner: crate::game::Winner::Good,
            reason: crate::game::EndReason::DemonDead,
        };
        app.results_poll();
        app.poll_bench();
        wait(&mut app, Page::Preview);
        assert_ne!(app.run_id, run);
        assert_eq!(app.bench.cfg.seed, seed + 1);
        assert_eq!(app.bench.report["games"], 1);
        assert!(app.bench.countdown.is_some());
        assert_eq!(app.bench.choice, 0);
        app.bench.countdown = Some(Instant::now());
        app.poll_bench();
        assert!(
            app.view == View::Split && app.focus == Focus::Monitor,
            "{}",
            app.bench.note
        );
        for (w, h) in [(38, 13), (80, 24), (130, 32)] {
            let mut t = Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            t.draw(|f| ui::draw(f, &mut app)).unwrap();
            let screen: String = t
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(screen.contains("p Autoplay ON"));
            assert!(
                screen.contains(if w >= 110 { "Leaderboard" } else { " Rank" }),
                "{w} {screen}"
            );
            let leader = &app.bench.ratings()[0];
            assert!(screen.contains(leader["model"].as_str().unwrap()));
            assert!(screen.contains(&format!("{:.0}", number(&leader["overall"]["rating"]))));
            if w == 38 {
                app.on_key(KeyCode::Char('L'));
                t.draw(|f| ui::draw(f, &mut app)).unwrap();
                let page: String = t
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(page.contains(app.bench.ratings()[1]["model"].as_str().unwrap()));
            }
        }
        app.on_key(KeyCode::Char('p'));
        assert!(!app.bench.autoplay && app.agents.is_some());
        app.shutdown();
        assert_eq!(bm::History::load(&path).unwrap().games.len(), 1);
        app.bench.autoplay = true;
        app.open_bench(false);
        wait(&mut app, Page::Pool);
        assert!(!app.bench.autoplay && app.bench.note.contains("aborted"));
    }

    #[test]
    fn adding_pilot_preserves_mixed_pool_and_settings() {
        let cfg = HarnessConfig {
            nemotron_models: vec!["base-4b".into(), "pilot-4b-12345678".into()],
            ..Default::default()
        };
        let mut app = App::from_config(cfg, Backend::Grok, String::new());
        app.bench.visible = true;
        app.bench.cfg.models = vec!["claude:c".into(), "openrouter:nvidia/super:free".into()];
        app.bench.cfg.anchor = Some("anchor".into());
        app.bench.cfg.allow_subset = true;
        app.on_key(KeyCode::Char('n'));
        app.on_key(KeyCode::Char('n'));
        assert_eq!(
            app.bench.cfg.models,
            [
                "claude:c",
                "openrouter:nvidia/super:free",
                "nemotron:pilot-4b-12345678"
            ]
        );
        assert_eq!(app.bench.cfg.anchor.as_deref(), Some("anchor"));
        assert!(app.bench.cfg.allow_subset);
        assert!(!app.bench_models().contains(&"nemotron:base-4b".into()));
    }

    #[test]
    fn local_pair_has_distinct_rating_keys_and_skips_provider_costs() {
        let cfg = HarnessConfig {
            nemotron_models: vec!["base-4b".into(), "pilot-4b-12345678".into()],
            ..Default::default()
        };
        let mut app = App::from_config(cfg, Backend::Grok, String::new());
        app.bench.visible = true;
        app.bench.cfg.models = vec!["nemotron:base-4b".into()];
        app.on_key(KeyCode::Char('n'));
        assert_eq!(
            app.bench.cfg.models,
            ["nemotron:base-4b", "nemotron:pilot-4b-12345678"]
        );
        assert_eq!(app.bench_models(), app.bench.cfg.models);
        for key in &app.bench.cfg.models {
            let seat = SeatChoice::from_key(key);
            assert_eq!(seat.backend, Backend::Nemotron);
            assert_eq!(&seat.key(), key);
        }
        let history = bm::History::default();
        let eval = history.evaluate(&app.bench.cfg).unwrap();
        let choices = eval.recommend(None, None, || false).unwrap();
        assert_eq!(choices[0].requests, [0, 0]);
        assert_eq!(choices[0].dollars, Some([0., 0.]));
        assert!(app
            .bench
            .cfg
            .models
            .iter()
            .all(|key| choices[0].table.iter().any(|s| s.model == *key)));
    }
    #[test]
    fn selection_budgets_and_custom_ids() {
        let mut p = Panel::default();
        p.add_router("owner/model:free");
        p.toggle("claude:c".into(), false);
        p.toggle("ollama:q:4b".into(), true);
        p.edit_done('N', "15,5,7,5".into()).unwrap();
        p.edit_done('#', "50".into()).unwrap();
        p.edit_done('$', "0.25".into()).unwrap();
        assert!(p.edit_done('N', "1,5".into()).is_err());
        assert!(p.edit_done('$', "NaN".into()).is_err());
        assert_eq!(p.cfg.dollars, Some(0.25));
        assert_eq!(p.cfg.sizes, [5, 7, 15]);
        assert_eq!(p.cfg.requests, Some(50));
        assert_eq!(p.cfg.models, ["openrouter:owner/model:free", "claude:c"]);
        for k in p.cfg.models.iter().chain(&p.cfg.anchor) {
            assert_eq!(SeatChoice::from_key(k).key(), *k)
        }
        p.cfg.check().unwrap();
        p.toggle("claude:c".into(), true);
        assert!(p.cfg.check().is_err());
    }
    #[test]
    fn review_does_not_start_a_session_and_escape_cancels() {
        let mut a = App::from_config(HarnessConfig::default(), Backend::OpenRouter, String::new());
        a.bench.cfg.models = vec!["a".into(), "b".into()];
        a.on_key(KeyCode::Char('B'));
        assert!(a.bench.visible);
        let h = bm::History::default();
        let evaluation = h.evaluate(&a.bench.cfg).unwrap();
        let choices = evaluation.recommend(None, None, || false).unwrap();
        let record = a.bench.record(&choices[0], "auto");
        assert_eq!(record["config"]["models"], serde_json::json!(["a", "b"]));
        assert_eq!(record["proposal"]["table"].as_array().unwrap().len(), 7);
        let (tx, rx) = mpsc::channel();
        a.bench.worker = Some(rx);
        tx.send(Ok((choices, evaluation.report()))).unwrap();
        a.poll_bench();
        assert!(a.bench.page == Page::Preview);
        a.on_key(KeyCode::Right);
        assert_eq!(a.bench.choice, 1);
        a.on_key(KeyCode::Left);
        assert_eq!(a.bench.choice, 0);
        for (w, h) in [(38, 13), (120, 30)] {
            let mut t = Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            t.draw(|f| draw(f, &mut a)).unwrap();
            let s: String = t
                .backend()
                .buffer()
                .content
                .iter()
                .map(|x| x.symbol())
                .collect();
            assert!(s.contains("Enter Start game"));
            assert!(s.contains("Some costs unknown"));
            assert!(s.contains("Recommended 1/"));
            assert!(a
                .buttons
                .iter()
                .any(|(_, action)| *action == ui::Action::Key(KeyCode::Enter)));
            if w >= 100 {
                assert!(
                    s.contains("2/2 selected models playing")
                        && s.contains("Good  ")
                        && s.contains("Evil   ")
                );
            }
        }
        a.on_key(KeyCode::Char('p'));
        assert!(a.bench.autoplay && a.bench.countdown.is_none());
        a.bench.schedule();
        assert!(a.bench.countdown.is_some());
        a.on_key(KeyCode::Char('p'));
        assert!(!a.bench.autoplay && a.bench.countdown.is_none());
        a.bench.cfg.requests = Some(1);
        a.bench.proposals[0].requests = [1, 2];
        a.on_key(KeyCode::Char('p'));
        a.bench.schedule();
        assert!(!a.bench.autoplay && a.bench.countdown.is_none());
        assert!(a.bench.note.contains("paused"));
        assert!(a.agents.is_none() && a.socket.is_none() && a.controlled.is_none());
        a.on_key(KeyCode::Esc);
        assert!(a.bench.page == Page::Pool);
        a.on_key(KeyCode::Tab);
        assert_eq!(a.bench_models(), ["a", "b"]);
        a.on_key(KeyCode::Char('I'));
        assert!(a.bench.cfg.allow_subset);
        let (_, rx) = mpsc::channel();
        a.bench.worker = Some(rx);
        a.on_key(KeyCode::Esc);
        assert!(a.bench.cancel.load(Ordering::Relaxed));
        assert!(a.bench.worker.is_none());
    }
}
