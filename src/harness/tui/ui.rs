use super::*;
use crate::harness::action_log::clip_chars;
use crate::harness::openrouter::Reasoning;
use ratatui::widgets::BorderType;

pub(super) const ACCENT: Color = Color::Indexed(81);
pub(super) const GOLD: Color = Color::Indexed(222);
pub(super) const MUTED: Color = Color::Indexed(250);
pub(super) const BASE: Color = Color::Indexed(234);
pub(super) const CARD: Color = Color::Indexed(236);
pub(super) const FOCUS: Color = Color::Indexed(24);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Key(KeyCode),
    BenchmarkRow(usize),
    Seat(usize),
    Backend(Backend),
    Count(i32),
    Pick(usize),
    Budget,
    Reason(Reasoning),
    Inspect(usize),
    Clear,
}

impl App {
    pub(super) fn activate(&mut self, action: Action) {
        match action {
            Action::BenchmarkRow(i) => self.bench_click(i),
            Action::Key(code) => self.on_key(code),
            Action::Seat(row) => {
                self.setup_row = row;
                self.status.clear();
            }
            Action::Count(delta) => {
                let row = self.setup_row;
                self.setup_row = 0;
                self.setup_adjust(delta);
                self.setup_row = row.min(self.seat_choices.len());
            }
            Action::Backend(backend) => {
                self.setup_row = self.setup_row.max(1);
                let c = &mut self.seat_choices[self.setup_row - 1];
                if c.backend != backend {
                    c.backend = backend;
                    c.model = self.cfg.default_model(backend);
                }
                self.status.clear();
            }
            Action::Pick(idx) => {
                if let Some(picker) = &mut self.model_picker {
                    picker.selected = Some(idx);
                    self.on_model_picker_key(KeyCode::Enter);
                }
            }
            Action::Clear => {
                self.model_picker = Some(ModelPicker::default());
                self.status.clear();
            }
            Action::Budget => self.reason_menu = true,
            Action::Reason(preset) => {
                self.cfg.openrouter_reasoning = preset;
                self.reason_menu = false;
                self.status = format!(
                    "OpenRouter + Nano reasoning set to {} for all seats",
                    preset.label()
                );
            }
            Action::Inspect(index) => {
                self.selected_agent = index;
                self.follow = false;
                self.view = View::Stream;
                self.scroll_from_bottom = 0;
                self.status.clear();
            }
        }
    }
}

pub(super) fn panel(title: impl Into<String>) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Indexed(61)))
        .title(Span::styled(
            format!(" {} ", title.into()),
            Style::default().fg(ACCENT).bold(),
        ))
}

pub(super) fn row(area: Rect, n: u16) -> Rect {
    if area.height <= n {
        Rect::default()
    } else {
        Rect::new(area.x, area.y + n, area.width, 1)
    }
}

pub(super) fn key(c: char) -> Action {
    Action::Key(KeyCode::Char(c))
}

pub(super) fn button(
    f: &mut Frame,
    app: &mut App,
    line: &mut Rect,
    label: &str,
    action: Action,
    active: bool,
) {
    let len = Line::raw(label).width() as u16 + 2;
    if line.is_empty() || line.width < len {
        return;
    }
    let hit = Rect::new(line.x, line.y, len, 1);
    let style = if active {
        Style::default().fg(BASE).bg(ACCENT).bold()
    } else {
        Style::default().fg(Color::White).bg(Color::Indexed(239))
    };
    f.render_widget(Line::styled(format!(" {label} "), style), hit);
    app.buttons.push((hit, action));
    let step = (len + 1).min(line.width);
    line.x += step;
    line.width -= step;
}

pub(super) fn text(f: &mut Frame, r: Rect, label: impl Into<String>, color: Color) {
    if r.width > 0 {
        f.render_widget(
            Line::styled(
                clip_chars(&label.into(), r.width as usize),
                Style::default().fg(color),
            ),
            r,
        );
    }
}

pub(super) fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    f.render_widget(
        Block::default().style(Style::default().bg(BASE).fg(Color::Indexed(253))),
        area,
    );
    app.hit_agents = Rect::default();
    app.hit_feed = Rect::default();
    app.hit_guesses = Rect::default();
    app.hit_stream = Rect::default();
    app.story_area = Rect::default();
    app.buttons.clear();
    if area.width < 38 || area.height < 13 {
        f.render_widget(
            Paragraph::new("Enlarge terminal to at least 38 × 13").wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    if app.bench.visible && app.model_picker.is_none() {
        bench::draw(f, app);
        return;
    }
    let compact_split =
        app.view == View::Split && area.width < 61 && area.height == 13 && !app.confirm_quit;
    let [header, body, status, mut footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(u16::from(!compact_split)),
        Constraint::Length(1),
    ])
    .areas(area);
    let setup = app.focus == Focus::Setup;
    if app.bench.visible {
        text(f, header, " Benchmark · Add an OpenRouter model", ACCENT);
    } else if setup {
        f.render_widget(
            Line::from(vec![
                Span::styled(
                    "  TROUBLE BREWING  ",
                    Style::default().bg(GOLD).fg(BASE).bold(),
                ),
                Span::raw(format!(
                    "   New game    {} players + host",
                    app.player_count
                )),
            ]),
            header,
        );
    } else {
        if app.follow && !app.help && !app.confirm_quit {
            if let Some(pool) = &app.agents {
                if let Some(index) = pool.agents.iter().position(|a| {
                    app.wake.has_outstanding(match a.config.role {
                        AgentRole::Host => WakeActor::Host,
                        AgentRole::Player { seat } => WakeActor::Player(seat),
                    })
                }) {
                    if app.selected_agent != index {
                        app.selected_agent = index;
                        app.scroll_from_bottom = 0;
                        app.board_scroll = None;
                    }
                }
            }
        }
        f.render_widget(Line::from(app.status_spans()).bg(CARD), header);
    }
    if app.help {
        draw_help(f, body, app);
        button(
            f,
            app,
            &mut footer,
            "Esc  Back",
            Action::Key(KeyCode::Esc),
            true,
        );
        text(f, footer, "↑ ↓  Scroll", MUTED);
    } else if app.reason_menu {
        setup::budget(f, body, app);
        button(
            f,
            app,
            &mut footer,
            "Esc  Back",
            Action::Key(KeyCode::Esc),
            true,
        );
    } else if app.model_picker.is_some() {
        setup::picker(f, body, app);
        button(
            f,
            app,
            &mut footer,
            "Esc  Cancel",
            Action::Key(KeyCode::Esc),
            false,
        );
        button(
            f,
            app,
            &mut footer,
            "Enter  Choose",
            Action::Key(KeyCode::Enter),
            true,
        );
        if matches!(app.picker_backend(), Backend::OpenRouter | Backend::Claude) {
            button(
                f,
                app,
                &mut footer,
                "Tab  Use exact ID",
                Action::Key(KeyCode::Tab),
                false,
            );
        }
        button(f, app, &mut footer, "Clear search", Action::Clear, false);
    } else if setup {
        setup::draw(f, body, app);
        button(
            f,
            app,
            &mut footer,
            "Enter Start game",
            Action::Key(KeyCode::Enter),
            true,
        );
        button(f, app, &mut footer, "B Benchmark", key('B'), false);
        button(f, app, &mut footer, "? Help", key('?'), false);
        button(f, app, &mut footer, "q Quit", key('q'), false);
        text(f, footer, " Click a control or use ↑↓ and ←→", MUTED);
    } else {
        let compact = area.width < 61;
        let [nav, content] = Layout::vertical([
            Constraint::Length(if compact { 2 } else { 1 }),
            Constraint::Min(1),
        ])
        .areas(body);
        let mut tabs = row(nav, 0);
        for (c, label, v) in [
            ('0', "0 Table", View::Overview),
            ('1', "1 Board", View::Board),
            ('2', "2 Calls", View::Feed),
            ('3', "3 Agent", View::Stream),
            ('4', "4 Split", View::Split),
            ('5', "5 Guesses", View::Guesses),
        ] {
            if compact && v == View::Stream {
                tabs = row(nav, 1);
            }
            button(f, app, &mut tabs, label, key(c), app.view == v);
        }
        button(f, app, &mut tabs, "? Help", key('?'), false);
        draw_monitor(f, content, app);
        if app.confirm_quit {
            app.buttons.clear();
            text(f, status, "End this game and stop all agents?", GOLD);
            button(
                f,
                app,
                &mut footer,
                "Esc Keep playing",
                Action::Key(KeyCode::Esc),
                true,
            );
            button(f, app, &mut footer, "y End game", key('y'), false);
            return;
        }
        if app.benchmark_finished() {
            let (next, rematch) = if footer.width >= 46 {
                ("Shift+B Next game", "Shift+M Rematch")
            } else {
                ("B Next game", "M Rematch")
            };
            button(f, app, &mut footer, next, key('B'), true);
            button(f, app, &mut footer, rematch, key('M'), false);
        }
        if app.controlled.is_some() && !app.results_terminal_logged {
            button(
                f,
                app,
                &mut footer,
                app.bench.autoplay_label(),
                key('p'),
                app.bench.autoplay,
            );
        }
        button(f, app, &mut footer, "q Quit", key('q'), false);
        button(
            f,
            app,
            &mut footer,
            "End Latest",
            Action::Key(KeyCode::End),
            false,
        );
        match app.view {
            View::Guesses if area.width < 63 => {
                for (label, code) in [
                    ("[", KeyCode::Char('[')),
                    ("]", KeyCode::Char(']')),
                    ("←", KeyCode::Left),
                    ("→", KeyCode::Right),
                ] {
                    button(f, app, &mut footer, label, Action::Key(code), false);
                }
                text(f, status, " d Dawn  [ ] Day  , . Changes  ← →", MUTED);
                return;
            }
            View::Guesses => {
                button(f, app, &mut footer, "d Dawn", key('d'), false);
                button(f, app, &mut footer, ", Back", key(','), false);
                button(f, app, &mut footer, ". Next", key('.'), false);
                button(f, app, &mut footer, "[", key('['), false);
                button(f, app, &mut footer, "]", key(']'), false);
                button(
                    f,
                    app,
                    &mut footer,
                    "← Prev",
                    Action::Key(KeyCode::Left),
                    false,
                );
                button(
                    f,
                    app,
                    &mut footer,
                    "→ Next",
                    Action::Key(KeyCode::Right),
                    false,
                );
                text(
                    f,
                    status,
                    " ← → Players   ↑ ↓ Seats   [ ] Dawn   , . Changes   ✓ Correct",
                    MUTED,
                );
                return;
            }
            View::Feed => button(
                f,
                app,
                &mut footer,
                if app.feed_filter == FeedFilter::All {
                    "f Game only"
                } else {
                    "f All calls"
                },
                key('f'),
                false,
            ),
            View::Overview => {
                button(f, app, &mut footer, "3 Inspect seat", key('3'), false);
                button(f, app, &mut footer, "w Follow turn", key('w'), app.follow);
            }
            _ => {
                button(
                    f,
                    app,
                    &mut footer,
                    "Prev",
                    Action::Key(KeyCode::BackTab),
                    false,
                );
                button(
                    f,
                    app,
                    &mut footer,
                    "Tab Next",
                    Action::Key(KeyCode::Tab),
                    false,
                );
                button(f, app, &mut footer, "w Follow", key('w'), app.follow);
                if app.view != View::Board {
                    button(
                        f,
                        app,
                        &mut footer,
                        "h Thinking",
                        key('h'),
                        app.selected_thinking_expanded(),
                    );
                }
            }
        }
        if !app.results_terminal_logged {
            button(f, app, &mut footer, "t Recovery", key('t'), app.auto_tick);
            button(f, app, &mut footer, "r Retry seat", key('r'), false);
        }
    }
    if app.trajectory.as_ref().is_some_and(|run| run.failed()) {
        text(
            f,
            status,
            " Trajectory recording failed. This run is incomplete.",
            GOLD,
        );
    } else if !app.status.is_empty() {
        text(f, status, format!(" {}", app.status), GOLD);
    } else if !setup && app.view == View::Stream {
        text(
            f,
            status,
            if app.follow {
                " Following the current turn. Select a seat to stop following."
            } else {
                " Select a seat above or press w to follow the current turn."
            },
            MUTED,
        );
    } else if !setup {
        if let Some(a) = app
            .agents
            .as_ref()
            .and_then(|p| p.agents.get(app.selected_agent))
        {
            text(
                f,
                status,
                format!(
                    " {}   {} / {}   {}",
                    a.config.display_name,
                    a.config.backend.as_str(),
                    a.config.model,
                    a.usage.lock().unwrap().board_short()
                ),
                MUTED,
            );
        }
    } else if app.model_picker.is_none() && !app.help && !app.reason_menu {
        setup::readiness(f, status, app);
    }
}

fn draw_help(f: &mut Frame, area: Rect, app: &mut App) {
    let mut lines = if app.focus == Focus::Setup {
        vec![
            "↑ ↓ / Tab        Select player count, host or player",
            "+ / -            Change the number of players",
            "← →              Change count or cycle models",
            "b                Switch backend for this seat",
            "/                Search models or enter a Claude or OpenRouter ID",
            "a / p            Copy to all seats / players only",
            "t / Shift+T      Cycle reasoning / choose a budget",
            "r                Reroll roles using assignment history",
            "s                Suggest players for these roles (unranked)",
            "B                Benchmark models with an engine host",
            "Enter            Start game with the displayed roles",
            "q or Esc         Quit",
        ]
    } else {
        vec![
            "0 or Esc         Table conversation and votes",
            "1 / 2 / 3        Board / calls / agent stream",
            "4                Split with live guesses · ← → players · [ ] seats",
            "Benchmark        p toggle autoplay · L next leaderboard page in Split",
            "5                Live guesses · d dawn · [ ] day · , . changes",
            "w                Follow the active agent",
            "Tab / Shift+Tab  Next / previous agent",
            "↑ ↓ / PgUp PgDn  Scroll current view or stream in Split",
            "Home / End       Return to latest activity",
            "Mouse wheel      Scroll the panel under the pointer",
            "Click            Select seat, expand action or toggle thinking",
            "h                Show or hide thinking for this agent",
            "f                Switch between game actions and all calls",
            "t                Toggle automatic recovery",
            "r                Retry selected agent after reconnect limit",
            "Space            Wake waiting agents and check sessions",
            "q                Quit game",
            "",
            "Table: ▶ acting    † dead    ! stopped",
        ]
    }
    .into_iter()
    .map(Line::raw)
    .collect::<Vec<_>>();
    lines.extend([
        Line::raw(""),
        Line::styled("Diagnostics", Style::default().fg(ACCENT).bold()),
        Line::raw(format!("Grok       {}", app.cfg.grok_bin.display())),
        Line::raw(format!("Claude     {}", app.cfg.claude_bin.display())),
        Line::raw(format!(
            "Proxy      {}",
            resolve_agent_mcp_bin_for_display(&app.cfg).display()
        )),
        Line::raw(format!("Workspace  {}", app.cfg.work_root.display())),
        Line::raw(format!(
            "Debug      {}",
            crate::harness::debug_log::log_path()
        )),
        Line::raw(format!(
            "Results    {}",
            crate::harness::results_log::log_path().display()
        )),
        Line::raw(format!(
            "Private trajectories    {}",
            crate::harness::trajectory::root().map_or_else(
                || "off".into(),
                |p| p.join(&app.run_id).display().to_string()
            )
        )),
        Line::raw(app.discovery_note.as_str()),
    ]);
    let p = Paragraph::new(lines).wrap(Wrap { trim: false });
    let max = p
        .line_count(area.width.saturating_sub(2).max(1))
        .saturating_sub(area.height.saturating_sub(2) as usize);
    app.help_scroll = app.help_scroll.min(max as u16);
    f.render_widget(
        p.scroll((app.help_scroll, 0))
            .block(panel("Keyboard & diagnostics")),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn table() -> App {
        let root = std::env::temp_dir().join(format!("botc-ui-{}", uuid::Uuid::new_v4()));
        let cfg = HarnessConfig {
            socket_path: root.join("engine.sock"),
            work_root: root,
            ..Default::default()
        };
        App::from_config(cfg, Backend::OpenRouter, String::new())
    }

    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    fn click(app: &mut App, y: u16) {
        app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row: y,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
    }

    fn press(app: &mut App, action: Action) {
        screen(app, 100, 26);
        let (r, _) = app
            .buttons
            .iter()
            .find(|(_, a)| *a == action)
            .unwrap_or_else(|| panic!("missing {action:?}"));
        app.on_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + 1,
            row: r.y,
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
    }

    #[test]
    fn benchmark_search_uses_the_catalog_without_changing_setup_seats() {
        let mut app = table();
        app.setup_row = 0;
        app.bench.visible = true;
        let host = app.seat_choices[0].model.clone();
        app.cfg.openrouter_models.clear();
        let (tx, rx) = mpsc::channel();
        app.catalog_request = Some(rx);
        app.on_key(KeyCode::Char('+'));
        for c in "GLM".chars() {
            app.on_key(KeyCode::Char(c));
        }
        tx.send(Ok(vec![
            "vendor/glm".into(),
            "vendor/glm-air:free".into(),
            "vendor/other".into(),
        ]))
        .unwrap();
        app.poll_catalog();
        let view = screen(&mut app, 100, 26).join(
            "
",
        );
        assert!(view.contains("2 matches") && !view.contains("vendor/other"));
        app.on_key(KeyCode::Down);
        app.on_key(KeyCode::Enter);
        assert!(app.model_picker.is_none() && app.bench.visible);
        assert!(app.bench.has_router("vendor/glm-air:free"));
        assert!(!app.bench.has_router("vendor/glm"));
        app.on_key(KeyCode::Char('+'));
        press(&mut app, Action::Pick(1));
        assert!(app.bench.has_router("vendor/glm-air:free"));
        app.on_key(KeyCode::Char('+'));
        app.on_key(KeyCode::Esc);
        assert!(app.bench.visible && app.model_picker.is_none());
        assert_eq!(app.seat_choices[0].model, host);
    }

    #[test]
    fn claude_picker_accepts_exact_ids_and_keeps_them_in_the_session() {
        let mut app = table();
        app.cfg.claude_models = vec!["claude-opus-5-5".into()];
        press(&mut app, Action::Backend(Backend::Claude));
        press(&mut app, key('/'));
        assert!(screen(&mut app, 100, 26)
            .join("\n")
            .contains("Built-in list"));
        for id in ["opus", "claude-invalid", "claude-6 --flag"] {
            app.model_picker.as_mut().unwrap().query = id.into();
            press(&mut app, Action::Key(KeyCode::Tab));
            assert!(app.model_picker.is_some());
        }
        for _ in 0..2 {
            app.model_picker.as_mut().unwrap().query = "claude-opus-6".into();
            press(&mut app, Action::Key(KeyCode::Tab));
            assert_eq!(app.seat_choices[0].model, "claude-opus-6");
            assert_eq!(app.cfg.claude_models.len(), 2);
            press(&mut app, key('/'));
        }
        app.model_picker.as_mut().unwrap().query = "opus-5".into();
        press(&mut app, Action::Key(KeyCode::Enter));
        assert_eq!(app.seat_choices[0].model, "claude-opus-5-5");
    }

    #[test]
    fn configure_a_mixed_table_by_mouse() {
        let mut app = table();
        app.cfg.available_models = vec!["grok-a".into(), "grok-b".into()];
        app.cfg.openrouter_models = vec!["sample/one".into(), "other/two:free".into()];
        app.catalog_loaded = true;
        press(&mut app, Action::Count(1));
        assert_eq!(app.player_count, 6);
        press(&mut app, Action::Seat(1));
        press(&mut app, Action::Backend(Backend::Grok));
        press(&mut app, key('/'));
        press(&mut app, Action::Pick(1));
        assert_eq!(app.seat_choices[0].model, "grok-b");
        press(&mut app, Action::Seat(3));
        press(&mut app, key('/'));
        app.on_key(KeyCode::Char('z'));
        press(&mut app, Action::Clear);
        press(&mut app, Action::Pick(1));
        press(&mut app, key('p'));
        assert_eq!(app.seat_choices[0].backend, Backend::Grok);
        assert!(app.seat_choices[1..]
            .iter()
            .all(|c| c.model == "other/two:free"));
        press(&mut app, Action::Budget);
        press(&mut app, Action::Reason(Reasoning::Tokens1024));
        assert_eq!(app.cfg.openrouter_reasoning, Reasoning::Tokens1024);
        press(&mut app, key('a'));
        assert_eq!(app.seat_choices[0].model, "other/two:free");
        assert!(!app.should_quit && app.game_id.is_none());
    }

    #[test]
    fn operator_can_compare_dawns_without_changing_player_context() {
        let mut app = table();
        let mut game = Game::create((0..5).map(|i| format!("P{i}")).collect(), 42)
            .unwrap()
            .game;
        game.phase = Phase::Day {
            day: 1,
            stage: crate::game::DayStage::Discussion,
        };
        game.seats[0].true_character = Some(Character::Mayor);
        let id = app.store.lock().unwrap().insert(game);
        app.game_id = Some(id.0);
        app.wake.set_game_id(id.0);
        app.focus = Focus::Monitor;
        press(&mut app, key('5'));
        assert!(screen(&mut app, 80, 20)
            .join("\n")
            .contains("first private guesses"));
        let actor = WakeActor::Player(SeatId(0));
        app.wake.await_turn(&app.store, actor, "P0", Duration::ZERO);
        {
            let mut store = app.store.lock().unwrap();
            let game = store.get_mut(id).unwrap();
            app.wake.submit_guesses(game,actor,None,&serde_json::json!({"day":1,"roles":["Mayor","Fortune Teller","Spy","Imp","Monk"]})).unwrap();
        }
        press(&mut app, key('4'));
        for (width, height) in [(120, 30), (80, 24), (38, 13)] {
            let rows = screen(&mut app, width, height);
            let panel = &rows[app.hit_guesses.y as usize..app.hit_guesses.bottom() as usize];
            assert!(panel[0].contains("Day 1 · 1/5"));
            assert!(panel.iter().any(|r| r.contains("✓ Mayor")));
            for other in [app.hit_feed, app.hit_stream, app.hit_agents] {
                assert!(other.height >= 3 && other.bottom() <= app.hit_guesses.y);
            }
            if width >= 80 {
                assert!(panel[1].contains("P4"));
                assert!(panel.last().unwrap().contains("Monk"));
            }
        }
        app.on_key(KeyCode::Char(']'));
        assert!(screen(&mut app, 38, 13).join("\n").contains("Fortune"));
        app.on_key(KeyCode::Right);
        assert!(!screen(&mut app, 38, 13).join("\n").contains("Fortune"));
        {
            let mut store = app.store.lock().unwrap();
            let game = store.get_mut(id).unwrap();
            game.seats[0].true_character = Some(Character::Imp);
            game.phase = Phase::Day {
                day: 2,
                stage: crate::game::DayStage::Discussion,
            };
        }
        let wake = app.wake.await_turn(&app.store, actor, "P0", Duration::ZERO);
        let live = screen(&mut app, 100, 26);
        assert!(live[app.hit_guesses.y as usize].contains("Day 2 · 0/5"));
        let y = app.hit_guesses.y;
        click(&mut app, y);
        assert!(app.view == View::Guesses);
        assert!(wake["prompt"].as_str().unwrap().contains("P0=Mayor"));
        let today = screen(&mut app, 100, 26).join("\n");
        assert!(today.contains("Day 2   0/5") && today.contains("P0    Imp"));
        {
            let store = app.store.lock().unwrap();
            let game = store.get(id).unwrap();
            app.wake
                .update_guesses(
                    game,
                    actor,
                    None,
                    &serde_json::json!({"updates":[{"seat":0,"role":"Imp","confidence":"high"}]}),
                )
                .unwrap();
        }
        let updated = screen(&mut app, 100, 26).join("\n");
        assert!(updated.contains("H✓ Imp"));
        press(&mut app, key(','));
        let change = screen(&mut app, 100, 26).join("\n");
        assert!(change.contains("P0 revised P0") && change.contains("H✓ Imp"));
        press(&mut app, key(','));
        assert!(screen(&mut app, 100, 26).join("\n").contains("M✓ Mayor"));
        press(&mut app, key('d'));
        assert!(!screen(&mut app, 100, 26).join("\n").contains("H✓ Imp"));
        let wake = app.wake.await_turn(&app.store, actor, "P0", Duration::ZERO);
        press(&mut app, key('['));
        let earlier = screen(&mut app, 100, 26).join("\n");
        assert!(earlier.contains("Day 1   1/5") && earlier.contains("P0    Mayor"));
        assert!(earlier.contains("✓ Mayor") && earlier.contains("Fortune Teller"));
        app.on_key(KeyCode::Right);
        let narrow = screen(&mut app, 38, 13).join("\n");
        assert!(narrow.contains("Missed") && !narrow.contains("✓ Mayor"));
        press(&mut app, Action::Key(KeyCode::End));
        assert!(screen(&mut app, 100, 26).join("\n").contains("Day 2   0/5"));
        assert_eq!(
            app.wake.await_turn(&app.store, actor, "P0", Duration::ZERO),
            wake
        );
    }

    #[test]
    fn table_shows_public_conversation_and_keeps_history_still_during_live_updates() {
        use crate::comms::PublicEvent;
        let mut app = table();
        let mut game = Game::create((0..5).map(|i| format!("P{i}")).collect(), 42)
            .unwrap()
            .game;
        game.phase = Phase::Day {
            day: 1,
            stage: crate::game::DayStage::Discussion,
        };
        for i in 0..20 {
            game.public_log.push(PublicEvent::Chat {
                seat: SeatId(1),
                name: "P1".into(),
                text: format!("Message {i} for the whole town"),
                to: Some(SeatId(2)),
            });
        }
        let id = app.store.lock().unwrap().insert(game);
        app.game_id = Some(id.0);
        app.focus = Focus::Monitor;
        let live = screen(&mut app, 100, 26).join("\n");
        assert!(live.contains("P1  →  P2") && live.contains("Message 19"));
        app.on_key(KeyCode::PageUp);
        let earlier = screen(&mut app, 100, 26);
        app.store
            .lock()
            .unwrap()
            .get_mut(id)
            .unwrap()
            .public_log
            .push(PublicEvent::Nominated {
                by: SeatId(3),
                target: SeatId(2),
            });
        let after = screen(&mut app, 100, 26);
        assert_eq!(earlier[4..23], after[4..23]);
        press(&mut app, Action::Key(KeyCode::End));
        assert!(screen(&mut app, 100, 26)
            .join("\n")
            .contains("P3 nominated P2"));
        press(&mut app, Action::Inspect(2));
        assert!(app.view == View::Stream && app.selected_agent == 2);
        press(&mut app, key('0'));
        assert!(app.view == View::Overview);
        press(&mut app, key('q'));
        press(&mut app, Action::Key(KeyCode::Esc));
        assert!(!app.should_quit && !app.confirm_quit);
    }

    #[test]
    fn local_table_keeps_ollama_when_adding_players() {
        let mut app = table();
        app.cfg.ollama_models = vec!["qwen3.5:9b".into()];
        app.setup_row = 1;
        press(&mut app, Action::Backend(Backend::Ollama));
        app.on_key(KeyCode::Char('a'));
        app.on_key(KeyCode::Char('+'));
        assert_eq!(app.seat_choices.len(), 7);
        assert!(app
            .seat_choices
            .iter()
            .all(|c| c.backend == Backend::Ollama && c.model == "qwen3.5:9b"));
    }

    #[test]
    fn large_setup_follows_selection_and_keeps_launch_visible() {
        let mut app = table();
        app.player_count = 15;
        app.seat_choices.resize(16, app.default_seat.clone());
        for _ in 0..16 {
            app.on_key(KeyCode::Tab);
        }
        for width in [62, 80, 120] {
            let rows = screen(&mut app, width, 16);
            assert!(rows.last().unwrap().contains("Enter Start game"));
            assert!(rows.iter().any(|row| row.contains("› P14 ")));
            assert!(!rows.iter().any(|row| row.contains("grok models")));
        }
        let (row, expected) = app
            .buttons
            .iter()
            .find_map(|(r, a)| match a {
                Action::Seat(i) if *i > 0 => Some((r.y, *i)),
                _ => None,
            })
            .unwrap();
        click(&mut app, row);
        assert_eq!(app.setup_row, expected);
        app.on_key(KeyCode::Char('?'));
        assert!(screen(&mut app, 80, 16)[1].contains("Keyboard"));
        app.on_key(KeyCode::Enter);
        assert!(app.game_id.is_none());
        app.on_key(KeyCode::Esc);
        assert!(!app.help && !app.should_quit);
    }

    #[test]
    fn benchmark_actions_survive_final_maintenance_and_view_changes() {
        use crate::harness::benchmark::{Config, History};
        let mut app = table();
        let cfg = Config {
            models: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        app.controlled = History::default()
            .evaluate(&cfg)
            .unwrap()
            .recommend(None, None, || false)
            .unwrap()
            .pop();
        app.focus = Focus::Monitor;
        let mut game = Game::create((0..7).map(|i| format!("P{i}")).collect(), 42)
            .unwrap()
            .game;
        game.phase = Phase::Ended {
            winner: crate::game::Winner::Good,
            reason: crate::game::EndReason::DemonDead,
        };
        app.game_id = Some(app.store.lock().unwrap().insert(game).0);
        assert!(!screen(&mut app, 80, 24).join("").contains("Next game"));
        app.results_poll();
        app.maintain_sessions();
        assert!(app.status.contains("Benchmark finished"));
        app.status.clear();
        for (view, width, height) in [
            (View::Overview, 80, 24),
            (View::Split, 38, 13),
            (View::Guesses, 60, 20),
        ] {
            app.view = view;
            let footer = screen(&mut app, width, height).pop().unwrap();
            assert!(
                footer.contains("B Next game")
                    && footer.contains("M Rematch")
                    && footer.contains("q Quit"),
                "{footer}"
            );
            for c in ['B', 'M'] {
                assert!(app.buttons.iter().any(|(_, action)| *action == key(c)));
            }
        }
        app.controlled = None;
        assert!(!screen(&mut app, 80, 24).join("").contains("Next game"));
    }

    #[test]
    fn monitor_resizes_and_modal_keys_never_end_a_game_by_accident() {
        let mut app = table();
        app.focus = Focus::Monitor;
        app.on_key(KeyCode::Char('4'));
        for (width, height) in [(120, 30), (80, 24), (40, 12), (10, 5), (1, 1)] {
            screen(&mut app, width, height);
            if width >= 96 {
                assert_eq!(app.hit_stream.y, app.hit_feed.y);
            }
            if width == 80 {
                assert!(app.hit_stream.y > app.hit_feed.y);
            }
        }
        app.on_key(KeyCode::Char('3'));
        screen(&mut app, 80, 24);
        assert_eq!(app.hit_stream.width, 80);
        assert!(app.hit_feed.is_empty() && app.hit_agents.is_empty());
        app.on_key(KeyCode::Esc);
        assert!(app.view == View::Overview);
        app.on_key(KeyCode::Char('q'));
        assert!(app.confirm_quit && !app.should_quit);
        app.on_key(KeyCode::Esc);
        assert!(!app.confirm_quit && !app.should_quit);
        app.on_key(KeyCode::Char('q'));
        app.on_key(KeyCode::Char('y'));
        assert!(app.should_quit);
    }

    #[test]
    fn wrapped_board_lines_select_the_rendered_agent_after_scrolling() {
        let mut app = table();
        let configs = (0..6)
            .map(|i| AgentConfig {
                role: AgentRole::Player { seat: SeatId(i) },
                display_name: format!("P{i}"),
                token: "local".into(),
                game_id: 1,
                backend: Backend::OpenRouter,
                model: "sample/very-long-model-name".repeat(3),
            })
            .collect();
        app.agents = Some(AgentPool::prepare(&app.cfg, configs).unwrap());
        app.focus = Focus::Monitor;
        app.view = View::Board;
        app.on_key(KeyCode::Down);
        let rows = screen(&mut app, 45, 21);
        let index = rows.iter().position(|s| s.contains(" P2 ")).unwrap();
        click(&mut app, index as u16 + 1);
        assert_eq!(app.selected_agent, 2);
        app.on_key(KeyCode::BackTab);
        assert_eq!(app.selected_agent, 1);
        assert!(app.board_scroll.is_none());
    }
}
