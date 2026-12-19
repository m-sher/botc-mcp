use super::ui::{self, Action, ACCENT, CARD, FOCUS, GOLD, MUTED};
use super::*;
use crate::comms::PublicEvent;

fn story(events: &[(u64, &PublicEvent)]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (_, event) in events {
        match event {
            PublicEvent::Chat { seat, text, to, .. } => {
                let target = to.map(|s| format!("  →  P{}", s.0)).unwrap_or_default();
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    format!(" P{}{target}", seat.0),
                    Style::default().fg(actor_color(false, Some(seat.0))).bold(),
                ));
                lines.push(Line::raw(format!(
                    " {}",
                    text.split_whitespace().collect::<Vec<_>>().join(" ")
                )));
            }
            PublicEvent::StorytellerAnnounce { text } => {
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    " Storyteller",
                    Style::default().fg(GOLD).bold(),
                ));
                lines.push(Line::raw(format!(
                    " {}",
                    text.split_whitespace().collect::<Vec<_>>().join(" ")
                )));
            }
            PublicEvent::PhaseChanged { summary } => {
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    format!(" {summary}"),
                    Style::default().bg(FOCUS).fg(Color::White).bold(),
                ));
            }
            PublicEvent::VoteCast {
                seat,
                nominee,
                support,
            } => {
                lines.push(Line::from(vec![
                    Span::raw(format!(" P{}  ", seat.0)),
                    Span::styled(
                        if *support { "YES" } else { "NO" },
                        Style::default().fg(if *support { Color::LightGreen } else { MUTED }),
                    ),
                    Span::raw(format!("  ·  P{}", nominee.0)),
                ]));
            }
            other => {
                lines.push(Line::styled(
                    format!(" ◆ {}", crate::harness::wake::fmt_public_event(other)),
                    Style::default().fg(GOLD).bold(),
                ));
            }
        }
    }
    lines
}

pub(super) fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let [score, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    let [left, right] = if area.width >= 70 {
        Layout::horizontal([
            Constraint::Length((area.width / 3).clamp(26, 38)),
            Constraint::Min(1),
        ])
        .areas(body)
    } else {
        [Rect::default(), body]
    };
    let board = board_snapshot(app);
    if let Some(b) = &board {
        let living = b.seats.iter().filter(|s| s.alive).count();
        let info = if let Some(n) = &b.open_nom {
            let yes = n.votes.iter().filter(|(_, v)| *v).count();
            format!(
                "P{} nominated P{}   •   {yes} yes / {} needed   •   {} voted",
                n.by,
                n.target,
                living.div_ceil(2),
                n.votes.len() + n.passes.len()
            )
        } else if let Some(n) = b.closed_noms.last() {
            format!(
                "Last vote on P{}   •   {} yes   •   {}",
                n.target,
                n.yes,
                if n.meets_threshold {
                    "Reached threshold"
                } else {
                    "Below threshold"
                }
            )
        } else if let Some(seat) = b.pending_night {
            format!("Waiting for P{seat} to act")
        } else if b.pending_host.is_some() {
            "Waiting for the Storyteller".into()
        } else {
            format!("{} dead", b.seats.len() - living)
        };
        ui::text(f, score, format!(" {living} alive   /   {info}"), GOLD);
        if !left.is_empty() {
            roster(f, left, app, b);
        }
    }
    let mut lines = app
        .game_id
        .and_then(|id| {
            let st = app.store.lock().ok()?;
            let game = st.get(GameId(id))?;
            Some(story(&game.public_log.since(0)))
        })
        .unwrap_or_default();
    if lines.is_empty() {
        lines.push(Line::raw(" Waiting for the first public event."));
        lines.push(Line::styled(
            " Open Calls for private game activity.",
            Style::default().fg(MUTED),
        ));
    }
    app.story_area = right;
    let h = right.height.saturating_sub(2) as usize;
    let p = Paragraph::new(lines).wrap(Wrap { trim: false });
    let rows = p.line_count(right.width.saturating_sub(2).max(1));
    if app.story_scroll > 0 && rows > app.story_height {
        app.story_scroll += rows - app.story_height;
    }
    app.story_height = rows;
    app.story_scroll = app.story_scroll.min(rows.saturating_sub(h));
    let offset = stream_scroll_y(rows, h, app.story_scroll);
    let title = if app.story_scroll == 0 {
        "Town square   /   Live".into()
    } else {
        format!("Town square   /   {} lines below", app.story_scroll)
    };
    f.render_widget(
        p.block(panel(title))
            .scroll((offset.min(u16::MAX as usize) as u16, 0)),
        right,
    );
}

fn roster(f: &mut Frame, area: Rect, app: &mut App, b: &BoardSnapshot) {
    let block = panel("Grimoire");
    let inside = block.inner(area);
    f.render_widget(block, area);
    app.hit_agents = area;
    app.board_agent_rows.clear();
    let host_rows = usize::from(app.controlled.is_none());
    let seats = b.seats.len() + host_rows;
    let step = if inside.height as usize >= seats * 2 {
        2
    } else {
        1
    };
    let visible = inside.height as usize / step;
    let start = app
        .board_scroll
        .unwrap_or_else(|| app.selected_agent.saturating_sub(visible / 2))
        .min(seats.saturating_sub(visible));
    app.board_start = start;
    if app.board_scroll.is_some() {
        app.board_scroll = Some(start);
    }
    for (k, i) in (start..seats).take(visible).enumerate() {
        let seat = i.checked_sub(host_rows).and_then(|s| b.seats.get(s));
        let (name, role, style, actor) = if let Some(s) = seat {
            let role = if s.is_drunk_outsider {
                format!("Drunk / {}", s.believed.as_deref().unwrap_or("?"))
            } else {
                s.true_role.clone().unwrap_or_default()
            };
            (
                format!("P{}", s.seat),
                role,
                s.true_char.map(role_style).unwrap_or_default(),
                WakeActor::Player(SeatId(s.seat)),
            )
        } else {
            (
                "Host".into(),
                "Storyteller".into(),
                Style::default().fg(GOLD),
                WakeActor::Host,
            )
        };
        let working = app.wake.has_outstanding(actor);
        let stopped = app
            .agents
            .as_ref()
            .and_then(|pool| pool.agents.get(i))
            .is_some_and(|a| !*a.running.lock().unwrap());
        let dead = seat.is_some_and(|s| !s.alive);
        let icon = if stopped {
            "!"
        } else if working {
            "▶"
        } else if dead {
            "†"
        } else {
            " "
        };
        let state = if stopped {
            "Stopped"
        } else if working {
            "Acting"
        } else if dead {
            "Dead"
        } else {
            "Waiting"
        };
        let mut markers = vec![state.to_owned()];
        if let Some(s) = seat {
            if dead && state != "Dead" {
                markers.push("Dead".into());
            }
            if let Some(n) = &b.open_nom {
                if let Some((_, yes)) = n.votes.iter().find(|(who, _)| *who == s.seat) {
                    markers.push(if *yes { "Yes".into() } else { "No".into() });
                } else if n.passes.contains(&s.seat) {
                    markers.push("Passed".into());
                }
            }
            if s.poisoned {
                markers.push("Poisoned".into());
            }
            if s.monk_protected {
                markers.push("Protected".into());
            }
            if dead && s.ghost_vote_available {
                markers.push("Ghost vote".into());
            }
        }
        let hit = Rect::new(
            inside.x,
            inside.y + (k * step) as u16,
            inside.width,
            step as u16,
        );
        f.render_widget(
            Block::default().bg(if app.selected_agent == i {
                FOCUS
            } else if k % 2 == 0 {
                CARD
            } else {
                ui::BASE
            }),
            hit,
        );
        f.render_widget(
            Line::from(vec![
                Span::styled(
                    format!(" {icon} {name:5}"),
                    Style::default()
                        .fg(if stopped {
                            Color::LightRed
                        } else if working {
                            ACCENT
                        } else {
                            Color::White
                        })
                        .bold(),
                ),
                Span::styled(role, style),
            ]),
            ui::row(hit, 0),
        );
        if step == 2 {
            ui::text(
                f,
                ui::row(hit, 1),
                format!("   {}", markers.join(" · ")),
                if working { ACCENT } else { MUTED },
            );
        }
        app.buttons.push((hit, Action::Inspect(i)));
    }
}

pub(super) fn task_label(target: &SchedTarget) -> String {
    use crate::harness::scheduler::{HostTask, PlayerTask, DISCUSSION_ROUNDS};
    match target {
        SchedTarget::Host(task) => match task {
            HostTask::StartGame => "Starting the game".into(),
            HostTask::ResolveDecision { .. } => "Resolving a decision".into(),
            HostTask::AdvanceNight => "Advancing the night".into(),
            HostTask::SkipStuckWake { seat } => format!("Resolving P{}'s missed turn", seat.0),
            HostTask::CloseVoting => "Closing the vote".into(),
            HostTask::EndDay {
                in_discussion: true,
            } => "Opening nominations".into(),
            HostTask::EndDay {
                in_discussion: false,
            } => "Ending the day".into(),
        },
        SchedTarget::Player { task, .. } => match task {
            PlayerTask::Morning { .. } => "Private role guesses".into(),
            PlayerTask::NightWake { .. } => "Night action".into(),
            PlayerTask::Discuss {
                directed_reply: true,
                ..
            } => "Replying".into(),
            PlayerTask::Discuss { round, .. } => {
                format!("Speaking · round {} of {DISCUSSION_ROUNDS}", round + 1)
            }
            PlayerTask::Nominate => "Choosing whether to nominate".into(),
            PlayerTask::Vote { .. } => "Voting".into(),
        },
    }
}

pub(super) fn agent_header(f: &mut Frame, area: Rect, app: &mut App) -> Rect {
    let Some(pool) = &app.agents else {
        return area;
    };
    let Some(agent) = pool.agents.get(app.selected_agent) else {
        return area;
    };
    let name = agent.config.display_name.clone();
    let model = agent.config.model.clone();
    let retries = agent.reconnects;
    let usage = agent.usage.lock().unwrap().game_total.clone();
    let seats = pool.agents.len();
    let [mut strip, model_line, metrics, stream] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(2),
    ])
    .areas(area);
    let visible = (strip.width as usize / 6).max(1);
    let start = app
        .selected_agent
        .saturating_sub(visible / 2)
        .min(seats.saturating_sub(visible));
    for idx in (start..seats).take(visible) {
        let label = agent_label(&app.agents.as_ref().unwrap().agents[idx].config.role);
        ui::button(
            f,
            app,
            &mut strip,
            &label,
            Action::Inspect(idx),
            idx == app.selected_agent,
        );
    }
    ui::text(f, model_line, format!(" {name}   /   {model}"), ACCENT);
    ui::text(
        f,
        metrics,
        format!(
            " {} tokens   ·   {} output   ·   {} reasoning   ·   {retries} reconnects",
            usage.total_tokens, usage.output_tokens, usage.reasoning_tokens
        ),
        MUTED,
    );
    stream
}
