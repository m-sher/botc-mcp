use super::*;
use ui::{row, text, ACCENT, BASE, CARD, GOLD, MUTED};

#[derive(Clone, Default)]
pub(super) struct Viewport {
    index: Option<usize>,
    revision: Option<usize>,
    player: usize,
    seat: usize,
}

impl Viewport {
    pub(super) fn navigate(&mut self, code: KeyCode, wake: &WakeCoordinator) -> bool {
        match code {
            KeyCode::Char(ch @ ('[' | ']' | 'd')) => {
                let (days, _) = wake.guess_counts();
                if let Some(last) = days.checked_sub(1) {
                    let current = self.index.unwrap_or(last);
                    self.index = match ch {
                        'd' => Some(last),
                        '[' => Some(current.saturating_sub(1)),
                        _ => (current < last).then_some(current + 1),
                    };
                    self.revision = None;
                }
            }
            KeyCode::Char(ch @ (',' | '.')) => {
                let (_, count) = wake.guess_counts();
                let i = self.revision.unwrap_or(count);
                self.revision = if ch == ',' {
                    i.checked_sub(1).or(self.revision)
                } else {
                    (i + 1 < count).then_some(i + 1)
                };
                self.index = None;
            }
            KeyCode::End => {
                self.index = None;
                self.revision = None;
            }
            KeyCode::Right | KeyCode::Tab => self.player += 1,
            KeyCode::Left | KeyCode::BackTab => self.player = self.player.saturating_sub(1),
            KeyCode::Up => self.seat = self.seat.saturating_sub(1),
            KeyCode::Down => self.seat += 1,
            KeyCode::PageUp => self.seat = self.seat.saturating_sub(5),
            KeyCode::PageDown => self.seat += 5,
            _ => return false,
        }
        true
    }
}

fn role_label(role: &str, width: usize) -> &str {
    if role.len() <= width {
        return role;
    }
    match role {
        "Fortune Teller" => "Fortune",
        "Scarlet Woman" => "Scarlet",
        "Washerwoman" => "Washer",
        "Ravenkeeper" => "Raven",
        "Investigator" => "Invest.",
        "Undertaker" => "Undert.",
        "Librarian" => "Libr.",
        "Poisoner" => "Poison",
        _ => role,
    }
}

/// Split reserves the space above the latest guesses for the other live panels.
pub(super) fn draw(f: &mut Frame, area: Rect, app: &mut App) -> Rect {
    let split = app.view == View::Split;
    let view = if split {
        &mut app.split_guesses
    } else {
        &mut app.guesses
    };
    let snapshot = app.wake.operator_guesses(view.index, view.revision);
    let (remaining, area) = if split {
        let height = snapshot.as_ref().map_or(1, |round| {
            (round.actual.len() as u16 + 3).min((area.height.saturating_mul(2) / 5).max(3))
        });
        let (top, bottom) = if app.controlled.is_some() {
            app.bench.split_ranks(f, area, height)
        } else {
            Layout::vertical([Constraint::Min(1), Constraint::Length(height)])
                .areas::<2>(area)
                .into()
        };
        app.hit_guesses = bottom;
        (top, bottom)
    } else {
        (Rect::default(), area)
    };
    let Some(mut round) = snapshot else {
        text(
            f,
            row(area, 0),
            " Waiting for the first private guesses.",
            MUTED,
        );
        return remaining;
    };
    let live = view.index.is_none() && view.revision.is_none();
    let mut night = None;
    if live {
        if let Some(id) = app.game_id {
            let store = app.store.lock().unwrap();
            if let Some(game) = store.get(GameId(id)) {
                if let Phase::Night { night: number, .. } = game.phase {
                    night = Some(number);
                }
                for (role, seat) in round.actual.iter_mut().zip(&game.seats) {
                    *role = seat.true_character.map_or("?", |c| c.display_name());
                }
            }
        }
    }
    let n = round.actual.len();
    let cell = ((area.width as usize - 4) / (n + 1)).clamp(if split { 10 } else { 16 }, 17);
    let width = cell - 2;
    let cols = ((area.width as usize - 4) / cell).saturating_sub(1).min(n);
    let start = if split && area.height < n as u16 + 3 {
        2
    } else {
        3
    };
    let rows = area.height.saturating_sub(start) as usize;
    view.player = view.player.min(n.saturating_sub(cols));
    view.seat = view.seat.min(n.saturating_sub(rows));
    let open = Instant::now() < round.deadline
        && view
            .index
            .is_none_or(|i| i + 1 == app.wake.guess_counts().0);
    let heading = if let Some(i) = view.revision {
        format!(" Change {} · {}", i + 1, round.label)
    } else if round.day == 0 {
        " Night 1 · Live guesses".into()
    } else if let Some(number) = night {
        format!(" Night {number} · Live guesses   L/M/H confidence")
    } else if split {
        format!(
            " Guesses · Day {} · {}/{} submitted   L/M/H confidence   5 Expand",
            round.day, round.submitted, n
        )
    } else {
        format!(
            " Day {}   {}/{} submitted   {} guesses   L/M/H confidence",
            round.day, round.submitted, n, round.label
        )
    };
    f.render_widget(
        Paragraph::new(heading).bg(ui::FOCUS).fg(Color::White),
        row(area, 0),
    );
    let mut header = vec![Span::styled(
        format!("Seat  {:<width$}", "Actual"),
        Style::default().fg(GOLD).bold(),
    )];
    let mut score = vec![Span::styled(
        format!("      {:<width$}", "Correct"),
        Style::default().fg(GOLD),
    )];
    let players = view.player..view.player + cols;
    for p in players.clone() {
        let label = format!("P{p}");
        header.push(Span::styled(
            format!("  {label:<width$}"),
            Style::default().fg(ACCENT).bold(),
        ));
        let result = if let Some(roles) = round.guesses.get(&SeatId(p as u8)) {
            let hits = roles
                .iter()
                .zip(&round.actual)
                .filter(|(guess, actual)| guess.is_some_and(|g| g.role == **actual))
                .count();
            let total = roles.iter().flatten().count();
            format!("{hits}/{total}")
        } else if view.revision.is_some() || round.day == 0 {
            "No data".into()
        } else if open {
            "Pending".into()
        } else {
            "Missed".into()
        };
        score.push(Span::styled(
            format!("  {result:<width$}"),
            Style::default().fg(MUTED),
        ));
    }
    f.render_widget(Line::from(header), row(area, 1));
    if start == 3 {
        f.render_widget(Line::from(score), row(area, 2));
    }
    for (offset, (i, actual)) in round
        .actual
        .iter()
        .enumerate()
        .skip(view.seat)
        .take(rows)
        .enumerate()
    {
        let label = format!("P{i}");
        let mut cells = vec![Span::styled(
            format!("{label:<6}{:<width$}", role_label(actual, width)),
            Style::default().fg(GOLD),
        )];
        for p in players.clone() {
            let guess = round
                .guesses
                .get(&SeatId(p as u8))
                .and_then(|r| r.get(i))
                .copied()
                .flatten();
            if let Some(g) = guess {
                let confidence = g.confidence[..1].to_ascii_uppercase();
                let correct = g.role == *actual;
                let mark = if correct { "✓" } else { " " };
                let style = if correct {
                    Style::default().fg(ACCENT).bold()
                } else {
                    Style::default().fg(Color::White)
                };
                let label = role_label(g.role, width);
                let value = if label.len() == width {
                    format!("{confidence}{mark}{label}")
                } else {
                    format!("{confidence}{mark} {label:<pad$}", pad = width - 1)
                };
                cells.push(Span::styled(value, style));
            } else {
                cells.push(Span::styled(
                    format!("  {:<width$}", "·"),
                    Style::default().fg(MUTED),
                ));
            }
        }
        let bg = if i % 2 == 0 { CARD } else { BASE };
        f.render_widget(
            Paragraph::new(Line::from(cells)).bg(bg),
            row(area, offset as u16 + start),
        );
    }
    remaining
}
