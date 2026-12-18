use super::*;
use crate::game::DayStage;

const WINDOW: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(super) struct Morning {
    rounds: Vec<GuessRound>,
}

#[derive(Clone)]
pub(crate) struct GuessRound {
    pub day: u32,
    pub actual: Vec<&'static str>,
    pub guesses: HashMap<SeatId, Vec<&'static str>>,
    pub deadline: Instant,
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
        self.rounds.last_mut().unwrap().deadline = Instant::now();
    }

    pub(super) fn start(&mut self, game: &Game, now: Instant) {
        let Some(day) = discussion_day(game) else {
            return;
        };
        if self.rounds.last().is_none_or(|r| r.day != day) {
            self.rounds.push(GuessRound {
                day,
                actual: game
                    .seats
                    .iter()
                    .map(|s| s.true_character.map_or("?", |c| c.display_name()))
                    .collect(),
                guesses: HashMap::new(),
                deadline: now + WINDOW,
            });
        }
    }

    pub(super) fn plan(&self, game: &Game) -> Option<Vec<SchedTarget>> {
        let day = discussion_day(game)?;
        let round = self.rounds.last().filter(|r| r.day == day);
        if round.is_some_and(|r| Instant::now() >= r.deadline) {
            return None;
        }
        let pending: Vec<_> = game
            .seats
            .iter()
            .filter(|s| round.is_none_or(|r| !r.guesses.contains_key(&s.id)))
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
        if let Some((day, roles)) = self
            .rounds
            .iter()
            .rev()
            .find_map(|r| r.guesses.get(&seat).map(|roles| (r.day, roles)))
        {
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
    pub(crate) fn operator_guesses(&self, index: Option<usize>) -> Option<(GuessRound, usize)> {
        let g = self.inner.lock().unwrap();
        let rounds = &g.morning.as_ref()?.rounds;
        let latest = rounds.len().checked_sub(1)?;
        Some((rounds[index.unwrap_or(latest).min(latest)].clone(), latest))
    }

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
            .and_then(|m| m.rounds.last_mut())
            .filter(|r| r.day == day)
            .ok_or(STALE_WAKE)?
            .guesses
            .insert(seat, roles);
        g.outstanding.remove(&actor);
        g.last_seen.insert(actor, Instant::now());
        self.cv.notify_all();
        Ok(json!({"accepted":true}))
    }
}
