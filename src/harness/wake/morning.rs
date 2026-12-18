use super::*;
use crate::game::DayStage;

const WINDOW: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(super) struct Morning {
    round: Option<(u32, Instant)>,
    guesses: HashMap<SeatId, (u32, Vec<&'static str>)>,
}

fn discussion_day(game: &Game) -> Option<u32> {
    match game.phase {
        Phase::Day {
            day,
            stage: DayStage::Discussion,
        } => Some(day),
        _ => None,
    }
}

impl Morning {
    #[cfg(test)]
    pub(super) fn expire(&mut self) {
        self.round.as_mut().unwrap().1 = Instant::now();
    }

    pub(super) fn start(&mut self, game: &Game, now: Instant) {
        if let Some(day) = discussion_day(game) {
            if self.round.is_none_or(|(d, _)| d != day) {
                self.round = Some((day, now + WINDOW));
            }
        }
    }

    pub(super) fn plan(&self, game: &Game) -> Option<Vec<SchedTarget>> {
        let day = discussion_day(game)?;
        if self
            .round
            .is_some_and(|(d, end)| d == day && Instant::now() >= end)
        {
            return None;
        }
        let pending: Vec<_> = game
            .seats
            .iter()
            .filter(|s| self.guesses.get(&s.id).is_none_or(|(d, _)| *d != day))
            .map(|s| SchedTarget::Player {
                seat: s.id,
                task: PlayerTask::Morning {
                    day,
                    count: game.seats.len(),
                },
            })
            .collect();
        (!pending.is_empty()).then_some(pending)
    }

    pub(super) fn recall(&self, actor: WakeActor, prompt: &mut String) {
        let WakeActor::Player(seat) = actor else {
            return;
        };
        if let Some((day, roles)) = self.guesses.get(&seat) {
            let guesses = roles
                .iter()
                .enumerate()
                .map(|(i, role)| format!("P{i}={role}"))
                .collect::<Vec<_>>()
                .join(", ");
            prompt.insert_str(
                0,
                &format!("Your private Day {day} guesses (hypotheses only): {guesses}\n\n"),
            );
        }
    }
}

impl WakeCoordinator {
    pub fn with_morning_guesses() -> Self {
        let coord = Self::new();
        coord.inner.lock().unwrap().morning = Some(Morning::default());
        coord
    }

    pub(crate) fn submit_guesses(
        &self,
        game: &Game,
        actor: WakeActor,
        expected: Option<&str>,
        args: &Value,
    ) -> Result<Value, String> {
        let mut g = self.inner.lock().unwrap();
        let env = current_wake(game, &g, actor)
            .filter(|env| {
                g.game_id == Some(game.id.0) && expected.is_none_or(|id| id == env.wake_id)
            })
            .ok_or(STALE_WAKE)?;
        let SchedTarget::Player {
            seat,
            task: PlayerTask::Morning { day, count },
        } = env.target
        else {
            return Err(STALE_WAKE.into());
        };
        if args["day"].as_u64() != Some(day.into()) {
            return Err(format!("Use the current morning's day number ({day})."));
        }
        let entries = args["roles"]
            .as_array()
            .filter(|roles| roles.len() == count)
            .ok_or_else(|| {
                format!("Provide exactly {count} character names in seat order starting with P0.")
            })?;
        let pool = crate::tools::list_character_pool();
        let roles = entries
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let name = v.as_str().unwrap_or_default().trim().replace(' ', "");
                pool.iter()
                    .find(|c| c.name.replace(' ', "").eq_ignore_ascii_case(&name))
                    .map(|c| c.name)
                    .ok_or_else(|| format!("Use a Trouble Brewing character name for P{i}."))
            })
            .collect::<Result<Vec<_>, _>>()?;
        g.morning
            .as_mut()
            .ok_or(STALE_WAKE)?
            .guesses
            .insert(seat, (day, roles));
        g.outstanding.remove(&actor);
        g.last_seen.insert(actor, Instant::now());
        self.cv.notify_all();
        Ok(json!({"accepted":true}))
    }
}
