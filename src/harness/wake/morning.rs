use super::*;
use crate::game::DayStage;

const WINDOW: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Guess {
    pub role: &'static str,
    pub confidence: &'static str,
}

impl Guess {
    fn parse(role: &Value, confidence: &Value, i: usize) -> Result<Self, String> {
        let name = role.as_str().unwrap_or_default().trim().replace(' ', "");
        let role = crate::tools::list_character_pool()
            .into_iter()
            .find(|c| c.name.replace(' ', "").eq_ignore_ascii_case(&name))
            .ok_or_else(|| format!("Use a Trouble Brewing character name for P{i}."))?
            .name;
        let confidence = match confidence.as_str() {
            Some("low") => "low",
            Some("medium") => "medium",
            Some("high") => "high",
            _ => return Err(format!("Use low, medium or high confidence for P{i}.")),
        };
        Ok(Self { role, confidence })
    }
}

type Beliefs = HashMap<SeatId, Arc<[Option<Guess>]>>;

#[derive(Default)]
pub(super) struct Morning {
    rounds: Vec<GuessRound>,
    working: Beliefs,
    history: Vec<GuessRound>,
}

#[derive(Clone)]
pub(crate) struct GuessRound {
    pub day: u32,
    pub actual: Vec<&'static str>,
    pub guesses: Beliefs,
    pub deadline: Instant,
    pub submitted: usize,
    pub label: String,
}

fn actual_roles(game: &Game) -> Vec<&'static str> {
    game.seats
        .iter()
        .map(|s| s.true_character.map_or("?", |c| c.display_name()))
        .collect()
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
                actual: actual_roles(game),
                submitted: 0,
                label: "Dawn".into(),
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
        if let Some(roles) = self.working.get(&seat) {
            let guesses = roles
                .iter()
                .enumerate()
                .filter_map(|(i, guess)| {
                    guess.map(|g| format!("P{i}={} ({})", g.role, g.confidence))
                })
                .collect::<Vec<_>>()
                .join(", ");
            prompt.insert_str(
                0,
                &format!("Your private guesses (hypotheses only): {guesses}\n\n"),
            );
        }
    }

    fn record(&mut self, game: &Game, seat: SeatId, guesses: Arc<[Option<Guess>]>, label: String) {
        self.working.insert(seat, guesses);
        let (day, submitted) = self.rounds.last().map_or((0, 0), |r| (r.day, r.submitted));
        self.history.push(GuessRound {
            day,
            submitted,
            label,
            actual: actual_roles(game),
            guesses: self.working.clone(),
            deadline: Instant::now(),
        });
    }
}

impl WakeCoordinator {
    pub(crate) fn guess_counts(&self) -> (usize, usize) {
        let g = self.inner.lock().unwrap();
        g.morning
            .as_ref()
            .map_or((0, 0), |m| (m.rounds.len(), m.history.len()))
    }

    pub(crate) fn operator_guesses(
        &self,
        dawn: Option<usize>,
        revision: Option<usize>,
    ) -> Option<GuessRound> {
        let g = self.inner.lock().unwrap();
        let m = g.morning.as_ref()?;
        if let Some(i) = revision {
            return m.history.get(i).cloned();
        }
        if let Some(i) = dawn {
            return m.rounds.get(i).cloned();
        }
        let mut live = m.rounds.last().or_else(|| m.history.last())?.clone();
        live.guesses = m.working.clone();
        live.label = "Live".into();
        Some(live)
    }

    pub(crate) fn update_guesses(
        &self,
        game: &Game,
        actor: WakeActor,
        expected: Option<&str>,
        args: &Value,
    ) -> Result<Value, String> {
        let mut g = self.inner.lock().unwrap();
        let WakeActor::Player(seat) = actor else {
            return Err(STALE_WAKE.into());
        };
        let env = current_wake(game, &g, actor)
            .filter(|env| {
                g.game_id == Some(game.id.0) && expected.is_none_or(|id| id == env.wake_id)
            })
            .ok_or(STALE_WAKE)?;
        let kind = env.kind.clone();
        let m = g.morning.as_mut().ok_or(STALE_WAKE)?;
        let count = game.seats.len();
        let updates = args["updates"]
            .as_array()
            .filter(|v| (1..=count).contains(&v.len()))
            .ok_or("Provide one update per changed seat.")?;
        let mut roles = m
            .working
            .get(&seat)
            .map_or_else(|| vec![None; count], |r| r.to_vec());
        let mut seen = vec![false; count];
        let mut changed = Vec::new();
        for entry in updates {
            let i = entry["seat"]
                .as_u64()
                .filter(|&i| i < count as u64)
                .ok_or("Invalid seat number.")? as usize;
            if seen[i] {
                return Err(format!("Duplicate update for P{i}."));
            }
            seen[i] = true;
            let guess = Guess::parse(&entry["role"], &entry["confidence"], i)?;
            if roles[i] != Some(guess) {
                changed.push(format!("P{i}"));
                roles[i] = Some(guess);
            }
        }
        if !changed.is_empty() {
            let phase = match game.phase {
                Phase::FirstNight { .. } => "Night 1".into(),
                Phase::Night { night, .. } => format!("Night {night}"),
                Phase::Day { day, .. } => format!("Day {day}"),
                _ => return Err(STALE_WAKE.into()),
            };
            let label = format!(
                "{phase} · {kind} · P{} revised {}",
                seat.0,
                changed.join(", ")
            );
            m.record(game, seat, roles.into(), label);
        }
        g.last_seen.insert(actor, Instant::now());
        Ok(json!({"accepted":true,"changed":changed}))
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
        let confidence = match args.get("confidence") {
            None => vec![json!("medium"); count],
            Some(Value::Array(c)) if c.len() == count => c.clone(),
            _ => {
                return Err(format!(
                    "Provide exactly {count} confidence levels in seat order."
                ))
            }
        };
        let roles: Arc<[Option<Guess>]> = entries
            .iter()
            .enumerate()
            .map(|(i, v)| Guess::parse(v, &confidence[i], i).map(Some))
            .collect::<Result<Vec<_>, _>>()?
            .into();
        let m = g.morning.as_mut().ok_or(STALE_WAKE)?;
        let round = m
            .rounds
            .last_mut()
            .filter(|r| r.day == day)
            .ok_or(STALE_WAKE)?;
        round.guesses.insert(seat, roles.clone());
        round.submitted = round.guesses.len();
        m.record(
            game,
            seat,
            roles,
            format!("Day {day} · P{} submitted at dawn", seat.0),
        );
        g.outstanding.remove(&actor);
        g.last_seen.insert(actor, Instant::now());
        self.cv.notify_all();
        Ok(json!({"accepted":true}))
    }
}
