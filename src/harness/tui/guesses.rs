use super::*;
use ui::{row, text, ACCENT, BASE, CARD, GOLD, MUTED};

#[derive(Default)]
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

pub(super) fn draw(f: &mut Frame, area: Rect, app: &mut App) {
    let view = &mut app.guesses;
    let Some((round, latest)) = app.wake.operator_guesses(view.index) else {
        text(
            f,
            row(area, 0),
            " Private guesses appear at first dawn.",
            MUTED,
        );
        return;
    };
    let n = round.actual.len();
    let cols = (area.width.saturating_sub(20) as usize / 16).max(1).min(n);
    let rows = area.height.saturating_sub(3) as usize;
    view.player = view.player.min(n.saturating_sub(cols));
    view.seat = view.seat.min(n.saturating_sub(rows));
    let open = view.index.unwrap_or(latest) == latest && Instant::now() < round.deadline;
    let heading = format!(
        " Day {}   {}/{} submitted   Guesses",
        round.day,
        round.guesses.len(),
        n
    );
    text(f, row(area, 0), heading, GOLD);
    let mut header = vec![Span::styled(
        "Seat  Actual        ",
        Style::default().fg(GOLD).bold(),
    )];
    let mut score = vec![Span::styled(
        "      Correct       ",
        Style::default().fg(GOLD),
    )];
    let players = view.player..view.player + cols;
    for p in players.clone() {
        let label = format!("P{p}");
        header.push(Span::styled(
            format!("  {label:<14}"),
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
            format!("  {result:<14}"),
            Style::default().fg(MUTED),
        ));
    }
    f.render_widget(Line::from(header), row(area, 1));
    f.render_widget(Line::from(score), row(area, 2));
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
            format!("{label:<6}{actual:<14}"),
            Style::default().fg(GOLD),
        )];
        for p in players.clone() {
            let guess = round.guesses.get(&SeatId(p as u8)).and_then(|r| r.get(i));
            cells.push(match guess {
                Some(role) if role == actual => {
                    Span::styled(format!("✓ {role:<14}"), Style::default().fg(ACCENT).bold())
                }
                Some(role) => {
                    Span::styled(format!("  {role:<14}"), Style::default().fg(Color::White))
                }
                None => Span::styled("  ·             ", Style::default().fg(MUTED)),
            });
        }
        let bg = if i % 2 == 0 { CARD } else { BASE };
        f.render_widget(
            Paragraph::new(Line::from(cells)).bg(bg),
            row(area, offset as u16 + 3),
        );
    }
}
