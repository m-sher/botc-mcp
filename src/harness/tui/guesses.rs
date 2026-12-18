use super::*;
use ui::{row, text, ACCENT, BASE, CARD, GOLD, MUTED};

#[derive(Clone, Default)]
pub(super) struct Viewport {
    index: Option<usize>,
    player: usize,
    seat: usize,
}

impl Viewport {
    pub(super) fn navigate(&mut self, code: KeyCode, wake: &WakeCoordinator) -> bool {
        match code {
            KeyCode::Char(ch @ ('[' | ']')) => {
                if let Some((_, latest)) = wake.operator_guesses(self.index) {
                    let i = self.index.unwrap_or(latest);
                    let next = if ch == '[' {
                        i.saturating_sub(1)
                    } else {
                        i + 1
                    };
                    self.index = (next < latest).then_some(next);
                }
            }
            KeyCode::End => self.index = None,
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
    let snapshot = app.wake.operator_guesses(view.index);
    let (remaining, area) = if split {
        let height = snapshot.as_ref().map_or(1, |(round, _)| {
            (round.actual.len() as u16 + 3).min((area.height.saturating_mul(2) / 5).max(3))
        });
        let [top, bottom] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(height)]).areas(area);
        app.hit_guesses = bottom;
        (top, bottom)
    } else {
        (Rect::default(), area)
    };
    let Some((round, latest)) = snapshot else {
        text(f, row(area, 0), " Guesses appear at first dawn.", MUTED);
        return remaining;
    };
    let n = round.actual.len();
    let cell = if split {
        ((area.width as usize - 4) / (n + 1)).clamp(9, 16)
    } else {
        16
    };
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
    let open = view.index.unwrap_or(latest) == latest && Instant::now() < round.deadline;
    let heading = if split {
        format!(
            " Guesses · Day {} · {}/{} submitted    ← → Players   [ ] Seats   5 Expand",
            round.day,
            round.guesses.len(),
            n
        )
    } else {
        format!(
            " Day {}   {}/{} submitted   Guesses",
            round.day,
            round.guesses.len(),
            n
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
                .filter(|(guess, actual)| guess == actual)
                .count();
            format!("{hits}/{n}")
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
            let guess = round.guesses.get(&SeatId(p as u8)).and_then(|r| r.get(i));
            cells.push(match guess {
                Some(role) if role == actual => Span::styled(
                    format!("✓ {:<width$}", role_label(role, width)),
                    Style::default().fg(ACCENT).bold(),
                ),
                Some(role) => Span::styled(
                    format!("  {:<width$}", role_label(role, width)),
                    Style::default().fg(Color::White),
                ),
                None => Span::styled(format!("  {:<width$}", "·"), Style::default().fg(MUTED)),
            });
        }
        let bg = if i % 2 == 0 { CARD } else { BASE };
        f.render_widget(
            Paragraph::new(Line::from(cells)).bg(bg),
            row(area, offset as u16 + start),
        );
    }
    remaining
}
