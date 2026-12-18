use super::*;
use crate::harness::action_log::clip_chars;
use ratatui::widgets::BorderType;

const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::Indexed(246);
const FOCUS: Color = Color::Indexed(24);

pub(super) fn panel(title: impl Into<String>) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Indexed(60)))
        .title(Span::styled(
            format!(" {} ", title.into()),
            Style::default().fg(ACCENT).bold(),
        ))
}

fn shortcuts(items: &[(&str, &str)]) -> Line<'static> {
    Line::from(
        items
            .iter()
            .flat_map(|(key, label)| {
                [
                    Span::styled(format!(" {key} "), Style::default().fg(ACCENT).bold()),
                    Span::raw(format!("{label} ")),
                ]
            })
            .collect::<Vec<_>>(),
    )
}

pub(super) fn draw(f: &mut Frame, app: &mut App) {
    let [header, body, status, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let setup = app.focus == Focus::Setup;
    let mut title = vec![Span::styled(
        if setup {
            " TROUBLE BREWING "
        } else if app.results_terminal_logged {
            " FINAL "
        } else {
            " LIVE "
        },
        Style::default().fg(Color::Black).bg(ACCENT).bold(),
    )];
    if setup {
        title.push(Span::raw(format!(
            "  Game setup    {} players + host",
            app.player_count
        )));
    } else {
        title.extend(app.status_spans());
    }
    f.render_widget(Line::from(title), header);
    app.hit_agents = Rect::default();
    app.hit_feed = Rect::default();
    app.hit_stream = Rect::default();
    app.setup_hits.clear();
    let hints = if app.help {
        draw_help(f, body, app);
        shortcuts(&[("Esc", "Back"), ("↑↓", "Scroll")])
    } else if let Some(picker) = &app.model_picker {
        draw_model_picker(f, body, app, picker);
        shortcuts(&[
            ("Esc", "Cancel"),
            ("↑↓", "Select"),
            ("Enter", "Choose"),
            ("Tab", "Use typed ID"),
        ])
    } else if setup {
        draw_setup(f, body, app);
        shortcuts(&[
            ("Enter", "Start game"),
            ("?", "Help"),
            ("↑↓", "Row"),
            ("←→", "Change"),
            ("q", "Quit"),
        ])
    } else {
        draw_monitor(f, body, app);
        shortcuts(&[
            ("?", "Help"),
            ("1/2/3", "Zoom"),
            ("0", "Overview"),
            ("Tab", "Agent"),
            ("h", "Thinking"),
            ("f", "Filter"),
            ("q", "Quit"),
        ])
    };
    if app.confirm_quit {
        f.render_widget(
            Line::styled(
                " End this game and stop all agents?",
                Style::default().fg(Color::Yellow).bold(),
            ),
            status,
        );
        f.render_widget(
            shortcuts(&[("y", "End game"), ("Esc", "Keep playing")]),
            keys,
        );
    } else {
        let message = if app.status.is_empty() && setup {
            if app.seat_choices.iter().all(|c| {
                c.backend == app.seat_choices[0].backend && c.model == app.seat_choices[0].model
            }) {
                " All seats share one model. Select a seat to change it.".into()
            } else {
                " Review the assignments before starting.".into()
            }
        } else if app.status.is_empty() {
            app.agents
                .as_ref()
                .and_then(|p| p.agents.get(app.selected_agent))
                .map(|a| {
                    format!(
                        " {} · {} · {} · {}",
                        a.config.display_name,
                        a.config.backend.as_str(),
                        a.config.model,
                        a.usage.lock().unwrap().board_short()
                    )
                })
                .unwrap_or_default()
        } else {
            format!(" {}", app.status)
        };
        f.render_widget(Line::raw(message), status);
        f.render_widget(hints, keys);
    }
}

fn draw_help(f: &mut Frame, area: Rect, app: &mut App) {
    let mut lines = if app.focus == Focus::Setup {
        vec![
            "↑ ↓ / Tab / click   Select player count, host or player",
            "← →              Change count or cycle models",
            "b                Switch backend for this seat",
            "/                Search OpenRouter or enter an ID",
            "a                Copy backend and model to every seat",
            "t                Cycle reasoning for all OpenRouter seats",
            "r                Reroll roles using assignment history",
            "s                Shuffle player models, keep host",
            "Enter            Start game with the displayed roles",
            "q or Esc         Quit",
        ]
    } else {
        vec![
            "1 / 2 / 3        Zoom board, actions or stream",
            "0 or Esc         Return to overview",
            "Tab / Shift+Tab  Next / previous agent",
            "↑ ↓ / PgUp PgDn  Scroll stream or enlarged panel",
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
            "Green dot = working   Yellow dot = waiting   Hollow = stopped",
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

fn highlighted(line: Line<'static>, selected: bool) -> Line<'static> {
    if selected {
        line.style(Style::default().bg(FOCUS).fg(Color::White).bold())
    } else {
        line
    }
}

fn draw_setup(f: &mut Frame, area: Rect, app: &mut App) {
    let router = app
        .seat_choices
        .iter()
        .any(|c| c.backend == Backend::OpenRouter);
    let details = if area.height >= 12 { 4 } else { 1 };
    let roster_height =
        (app.seat_choices.len() as u16 + 3).min(area.height.saturating_sub(details + 1));
    let [count, seats, options] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(roster_height),
        Constraint::Min(1),
    ])
    .areas(area);
    f.render_widget(
        highlighted(
            Line::raw(format!(
                " {} Players   ‹ {} ›     r  Reroll roles    s  Shuffle models",
                if app.setup_row == 0 { "›" } else { " " },
                app.player_count
            )),
            app.setup_row == 0,
        ),
        count,
    );
    app.setup_hits.push((count, 0));
    let height = seats.height.saturating_sub(3) as usize;
    let total = app.seat_choices.len();
    let start = app
        .setup_row
        .saturating_sub(height)
        .min(total.saturating_sub(height));
    let title = if height == 0 {
        "Seats".into()
    } else if height < total {
        format!("Seats  {}–{} of {total}", start + 1, start + height)
    } else {
        "Seats".into()
    };
    let block = panel(title);
    let inner = block.inner(seats);
    f.render_widget(block, seats);
    let role_w = if inner.width >= 88 {
        27
    } else if inner.width >= 65 {
        18
    } else {
        13
    };
    let mut rows = vec![Line::styled(
        format!(
            "   {:6}{:role_w$}{:12}Model",
            "Seat", "Character", "Backend"
        ),
        Style::default().fg(MUTED).bold(),
    )];
    for (i, c) in app.seat_choices.iter().enumerate().skip(start).take(height) {
        let selected = app.setup_row == i + 1;
        let name = if i == 0 {
            "Host".to_string()
        } else {
            format!("P{}", i - 1)
        };
        let (role, style) = if i == 0 {
            (
                "Storyteller".to_string(),
                Style::default().fg(Color::Magenta),
            )
        } else {
            app.setup_roles
                .get(i - 1)
                .map(|a| (role_label(a), role_style(a.true_character)))
                .unwrap_or_default()
        };
        let model_w = (inner.width as usize).saturating_sub(21 + role_w);
        let row = Line::from(vec![
            Span::raw(format!(" {} {name:6}", if selected { "›" } else { " " })),
            Span::styled(format!("{:role_w$}", clip_chars(&role, role_w - 1)), style),
            Span::raw(format!("{:12}", c.backend.as_str())),
            Span::raw(clip_chars(&c.model, model_w)),
        ]);
        app.setup_hits.push((
            Rect::new(inner.x, inner.y + rows.len() as u16, inner.width, 1),
            i + 1,
        ));
        rows.push(highlighted(row, selected));
    }
    f.render_widget(Paragraph::new(rows), inner);
    let choice = app
        .setup_row
        .checked_sub(1)
        .and_then(|i| app.seat_choices.get(i));
    let mut hints = vec![("b", "Backend"), ("a", "Apply to all")];
    if choice.is_some_and(|c| c.backend == Backend::OpenRouter) {
        hints.insert(1, ("/", "Find model"));
    }
    let mut lines = vec![if choice.is_some() {
        shortcuts(&hints)
    } else {
        shortcuts(&[("↓", "Configure seats"), ("←→", "5 to 15 players")])
    }];
    if router {
        let (key, color) = if openrouter_key_present() {
            ("Key set", Color::Green)
        } else {
            ("Missing OPENROUTER_API_KEY", Color::Yellow)
        };
        lines.push(Line::from(vec![
            Span::raw(" OpenRouter   "),
            Span::styled(key, Style::default().fg(color)),
            Span::styled("    t ", Style::default().fg(ACCENT).bold()),
            Span::raw(format!(
                "Reasoning: {} (all seats)",
                app.cfg.openrouter_reasoning.label()
            )),
        ]));
    }
    if let Some(c) = choice {
        let role = app
            .setup_row
            .checked_sub(2)
            .and_then(|i| app.setup_roles.get(i))
            .map(role_label)
            .unwrap_or_else(|| "Storyteller".into());
        lines.push(Line::raw(format!(" {role}  ·  {}", c.model)));
    }
    for (backend, bin) in [
        (Backend::Grok, &app.cfg.grok_bin),
        (Backend::Claude, &app.cfg.claude_bin),
    ] {
        if app.seat_choices.iter().any(|c| c.backend == backend)
            && !(bin.is_absolute() && bin.exists())
        {
            lines.push(Line::styled(
                format!(
                    " Missing {} CLI. Press b on its seats to change backend.",
                    backend.as_str()
                ),
                Style::default().fg(Color::Yellow),
            ));
        }
    }
    if options.height as usize >= lines.len() + 4 {
        lines.push(Line::raw(""));
        lines.push(Line::styled(" Character types", Style::default().fg(MUTED)));
        lines.push(Line::from(vec![
            Span::styled(" Townsfolk   ", Style::default().fg(Color::Green)),
            Span::styled("Outsider   ", Style::default().fg(Color::Yellow)),
            Span::styled("Minion   ", Style::default().fg(Color::Red)),
            Span::styled("Demon", Style::default().fg(Color::Red).bold()),
        ]));
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), options);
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
        let row = app.setup_hits[1].0.y;
        let expected = app.setup_hits[1].1;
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
    fn monitor_resizes_and_modal_keys_never_end_a_game_by_accident() {
        let mut app = table();
        app.focus = Focus::Monitor;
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
