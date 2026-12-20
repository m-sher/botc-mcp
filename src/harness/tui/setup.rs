use super::ui::{button, key, row, text, Action, ACCENT, BASE, CARD, FOCUS, GOLD, MUTED};
use super::*;
use crate::harness::{action_log::clip_chars, openrouter::Reasoning};
use clap::ValueEnum;

fn seat_name(index: usize) -> String {
    if index == 0 {
        "Host".into()
    } else {
        format!("P{}", index - 1)
    }
}
fn role(app: &App, index: usize) -> (String, Style) {
    if index == 0 {
        return (
            "Storyteller".into(),
            Style::default().fg(Color::LightMagenta),
        );
    }
    app.setup_roles
        .get(index - 1)
        .map(|a| (role_label(a), role_style(a.true_character)))
        .unwrap_or_default()
}

pub(super) fn readiness(f: &mut Frame, area: Rect, app: &App) {
    let mut missing = vec![];
    for backend in [
        Backend::Grok,
        Backend::Claude,
        Backend::OpenRouter,
        Backend::Ollama,
    ] {
        if !app.seat_choices.iter().any(|seat| seat.backend == backend) {
            continue;
        }
        match backend {
            Backend::Grok if !app.cfg.grok_bin.is_file() => missing.push("grok CLI"),
            Backend::Claude if !app.cfg.claude_bin.is_file() => missing.push("claude CLI"),
            Backend::Ollama if app.cfg.ollama_models.is_empty() => {
                missing.push("local Ollama models")
            }
            Backend::OpenRouter if !openrouter_key_present() => missing.push("OPENROUTER_API_KEY"),
            _ => {}
        }
    }
    if !agent_mcp_bin_ok(&app.cfg) {
        missing.push("botc-agent-mcp");
    }
    if missing.is_empty() {
        let hosted = app
            .seat_choices
            .iter()
            .any(|c| c.backend == Backend::OpenRouter);
        let local_host = app
            .seat_choices
            .first()
            .is_some_and(|c| c.backend == Backend::Ollama);
        let note = match (hosted, local_host) {
            (true, true) => " OpenRouter may charge. Local host uses engine night defaults.",
            (true, false) => {
                " Review assignments before launching. OpenRouter calls may incur charges."
            }
            (false, true) => " Local host · engine resolves night decisions using seeded defaults.",
            (false, false) => " Review the assignments before starting the game.",
        };
        text(f, area, note, MUTED);
    } else {
        text(
            f,
            area,
            format!(
                " Missing {}. Change backend or check setup with ?.",
                missing.join(", ")
            ),
            GOLD,
        );
    }
}

pub(super) fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let [mut count, rest] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    button(f, app, &mut count, "−", Action::Count(-1), false);
    button(
        f,
        app,
        &mut count,
        &format!("{} players", app.player_count),
        Action::Seat(0),
        app.setup_row == 0,
    );
    button(f, app, &mut count, "+", Action::Count(1), false);
    button(f, app, &mut count, "r Reroll roles", key('r'), false);
    button(f, app, &mut count, "s Balance models", key('s'), false);
    let wide = rest.width >= 78 && rest.height >= 15;
    let [list, editor] = if wide {
        Layout::horizontal([Constraint::Percentage(54), Constraint::Percentage(46)]).areas(rest)
    } else {
        Layout::vertical([
            Constraint::Min(4),
            Constraint::Length(if rest.height >= 13 { 7 } else { 5 }),
        ])
        .areas(rest)
    };
    let selected = app.setup_row.saturating_sub(1);
    let inner = list.inner(ratatui::layout::Margin::new(1, 1));
    let two = inner.height as usize >= 2 * app.seat_choices.len();
    let step = if two { 2 } else { 1 };
    let visible = inner.height as usize / step;
    let start = selected
        .saturating_sub(visible / 2)
        .min(app.seat_choices.len().saturating_sub(visible));
    let title = if visible < app.seat_choices.len() {
        format!(
            "Seats   {}–{} of {}",
            start + 1,
            start + visible,
            app.seat_choices.len()
        )
    } else {
        "Seats   Click to edit".into()
    };
    f.render_widget(panel(title), list);
    for (j, (idx, c)) in app
        .seat_choices
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .enumerate()
    {
        let hit = Rect::new(
            inner.x,
            inner.y + (j * step) as u16,
            inner.width,
            step as u16,
        );
        let active = idx == selected && app.setup_row > 0;
        f.render_widget(
            Block::default().bg(if active {
                FOCUS
            } else if j % 2 == 0 {
                CARD
            } else {
                BASE
            }),
            hit,
        );
        let (label, style) = role(app, idx);
        let seat = seat_name(idx);
        let mark = if active { '›' } else { ' ' };
        let mut spans = vec![
            Span::styled(format!(" {mark} {seat:5}"), Style::default().bold()),
            Span::styled(format!("{:16}", clip_chars(&label, 15)), style),
        ];
        if two {
            spans[1] = Span::styled(label, style);
            text(
                f,
                row(hit, 1),
                format!("   {} / {}", c.backend.as_str(), c.model),
                MUTED,
            );
        } else {
            spans.push(Span::styled(
                format!(" {} / {}", c.backend.as_str(), c.model),
                Style::default().fg(MUTED),
            ));
        }
        f.render_widget(Line::from(spans), row(hit, 0));
        app.buttons.push((hit, Action::Seat(idx + 1)));
    }
    if app.setup_row == 0 {
        f.render_widget(Paragraph::new(" Use − and + or ← and → to change the table size. Select a seat to edit its model.").wrap(Wrap{trim:true}).block(panel("Player count  /  5 to 15")),editor);
        return;
    }
    let choice = app.seat_choices[selected].clone();
    let (role, _) = role(app, selected);
    let label = format!("Edit {}  ·  {role}", seat_name(selected));
    let block = panel(label);
    let inside = block.inner(editor);
    f.render_widget(block, editor);
    let mut pick = row(inside, if wide { 1 } else { 0 });
    if wide {
        text(f, row(inside, 0), " Backend", MUTED);
    }
    for (b, name) in [
        (Backend::Grok, "Grok"),
        (Backend::Claude, "Claude"),
        (
            Backend::OpenRouter,
            if inside.width < 37 {
                "OR"
            } else {
                "OpenRouter"
            },
        ),
        (Backend::Ollama, "Ollama"),
    ] {
        button(
            f,
            app,
            &mut pick,
            name,
            Action::Backend(b),
            choice.backend == b,
        );
    }
    if wide {
        text(f, row(inside, 3), " Model", MUTED);
        let model = Rect::new(inside.x, inside.y + 4, inside.width, 2);
        f.render_widget(
            Paragraph::new(format!(" {}", choice.model))
                .fg(Color::White)
                .bg(CARD)
                .wrap(Wrap { trim: true }),
            model,
        );
        app.buttons.push((model, key('/')));
        button(
            f,
            app,
            &mut row(inside, 6),
            "/ Choose model",
            key('/'),
            false,
        );
        text(f, row(inside, 8), " Copy backend and model to", MUTED);
        let mut actions = row(inside, 9);
        button(f, app, &mut actions, "a All seats", key('a'), false);
        button(f, app, &mut actions, "p Players only", key('p'), false);
        if choice.backend == Backend::OpenRouter {
            text(
                f,
                row(inside, 11),
                " OpenRouter + Nano reasoning · all seats",
                MUTED,
            );
            button(
                f,
                app,
                &mut row(inside, 12),
                &format!("T  {}  ▾", app.cfg.openrouter_reasoning.label()),
                Action::Budget,
                false,
            );
        }
        if inside.height >= 16 {
            let count = app
                .seat_choices
                .iter()
                .filter(|c| c.model == choice.model && c.backend == choice.backend)
                .count();
            text(
                f,
                row(inside, 15),
                format!(
                    " {count} of {} seats use this model",
                    app.seat_choices.len()
                ),
                ACCENT,
            );
        }
    } else {
        let mut controls = row(inside, 1);
        button(f, app, &mut controls, "/ Model", key('/'), false);
        button(f, app, &mut controls, "a Copy all", key('a'), false);
        if choice.backend == Backend::OpenRouter {
            button(
                f,
                app,
                &mut controls,
                &format!("T {}", app.cfg.openrouter_reasoning.label()),
                Action::Budget,
                false,
            );
        }
        button(f, app, &mut controls, "p Players", key('p'), false);
        text(f, row(inside, 2), format!(" {}", choice.model), ACCENT);
        if choice.backend == Backend::OpenRouter {
            text(
                f,
                row(inside, 3),
                " t changes reasoning for OpenRouter and Nano seats.",
                MUTED,
            );
        }
    }
}

pub(super) fn budget(f: &mut Frame, area: Rect, app: &mut App) {
    let block = panel("OpenRouter + Nano reasoning  /  All seats");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let desc = [
        "Provider default / Nano 128",
        "Less effort / Nano 128",
        "Balanced effort / Nano 256",
        "More effort / Nano 512",
        "1,024 tokens",
        "2,048 tokens",
        "4,096 tokens",
        "Request no reasoning",
    ];
    let cols = if inner.height < 9 { 2 } else { 1 };
    for (i, preset) in Reasoning::value_variants().iter().enumerate() {
        let w = inner.width / cols;
        let mut r = row(inner, i as u16 / cols);
        r.x += w * (i as u16 % cols);
        r.width = w;
        button(
            f,
            app,
            &mut r,
            &format!("{}  {:6}", i + 1, preset.label()),
            Action::Reason(*preset),
            *preset == app.cfg.openrouter_reasoning,
        );
        text(f, r, desc[i], MUTED);
    }
    text(
        f,
        row(inner, 10),
        "Settings apply per request. Provider support varies.",
        GOLD,
    );
}

pub(super) fn picker(f: &mut Frame, area: Rect, app: &mut App) {
    let backend = app.picker_backend();
    let router = backend == Backend::OpenRouter;
    let target = if app.bench.visible {
        "Benchmark".into()
    } else {
        seat_name(app.setup_row - 1)
    };
    let block = panel(format!("{target}  /  {} models", backend.as_str()));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let picker = app.model_picker.as_ref().unwrap();
    let matches = picker.matches(app.cfg.models_for(backend));
    let query = if picker.query.is_empty() {
        "Type to search…".to_string()
    } else {
        format!("{}▏", picker.query)
    };
    f.render_widget(
        Line::styled(
            format!(" /  {query}"),
            Style::default().bg(FOCUS).fg(Color::White),
        ),
        row(inner, 0),
    );
    let status = if router {
        app.catalog_note.as_str()
    } else if backend == Backend::Ollama {
        "Local models · ollama pull qwen3.5:9b · reopen to refresh"
    } else if backend == Backend::Claude {
        if app.cfg.claude_catalog_cached {
            "Claude Code cache · Tab uses a full claude-… ID."
        } else {
            "Built-in list · Tab uses a full claude-… ID."
        }
    } else {
        "Click a model or use ↑ ↓ and Enter."
    };
    text(
        f,
        row(inner, 1),
        format!(" {} matches   {status}", matches.len()),
        MUTED,
    );
    let h = inner.height.saturating_sub(3) as usize;
    let sel = picker.highlighted(&matches);
    let start = sel
        .saturating_sub(h / 2)
        .min(matches.len().saturating_sub(h));
    if matches.is_empty() {
        text(
            f,
            row(inner, 3),
            if router {
                " No match. Tab uses an exact provider/model ID."
            } else if backend == Backend::Ollama {
                "Local models · ollama pull qwen3.5:9b · reopen to refresh"
            } else if backend == Backend::Claude {
                " No match. Tab uses a full Claude ID, e.g. claude-opus-5-5."
            } else {
                " No match. Clear the search to see all models."
            },
            GOLD,
        );
    }
    for (j, (idx, model)) in matches.iter().enumerate().skip(start).take(h).enumerate() {
        let r = row(inner, j as u16 + 3);
        let active = idx == sel;
        let mark = if active { "›" } else { " " };
        let selected = if app.bench.visible {
            app.bench.has_router(model)
        } else {
            **model == app.seat_choices[app.setup_row - 1].model
        };
        let tag = if selected { " ✓" } else { "" };
        f.render_widget(
            Line::styled(
                format!(" {mark} {model}{tag}"),
                Style::default().bg(if active {
                    FOCUS
                } else if j % 2 == 0 {
                    CARD
                } else {
                    BASE
                }),
            ),
            r,
        );
        app.buttons.push((r, Action::Pick(idx)));
    }
}
