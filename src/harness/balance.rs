//! Historical seat exposure for manual role rerolls.
use std::collections::HashMap;
use std::path::Path;

use rand::seq::SliceRandom;
use rand::Rng;
use serde_json::Value;

use crate::game::{RoleAssignment, SeatId};
use crate::roles::Character;

/// Per-model play history. Only models with ≥1 recorded game get an entry.
#[derive(Debug, Default, Clone)]
pub struct ModelStats {
    pub games: u32,
    /// "Good" / "Evil" → count.
    pub team: HashMap<String, u32>,
    /// "Townsfolk" / "Outsider" / "Minion" / "Demon" → count.
    pub role_type: HashMap<String, u32>,
    /// Role display name ("Fortune Teller", …) → count.
    pub role: HashMap<String, u32>,
}

impl ModelStats {
    fn team_n(&self, k: &str) -> u32 {
        *self.team.get(k).unwrap_or(&0)
    }
    fn type_n(&self, k: &str) -> u32 {
        *self.role_type.get(k).unwrap_or(&0)
    }
    fn role_n(&self, k: &str) -> u32 {
        *self.role.get(k).unwrap_or(&0)
    }
}

/// String keys for a character, matching the forms written to the results log
/// (`format!("{:?}", team())`, `format!("{:?}", character_type())`, `display_name()`).
fn keys(c: Character) -> (String, String, String) {
    (
        format!("{:?}", c.team()),
        format!("{:?}", c.character_type()),
        c.display_name().to_string(),
    )
}

pub fn node_key(backend: &str, model: &str) -> String {
    if model.is_empty() {
        String::new()
    } else if backend.is_empty() || backend == "grok" {
        model.to_string()
    } else {
        format!("{backend}:{model}")
    }
}

pub fn read_model_stats(path: &Path) -> HashMap<String, ModelStats> {
    let mut out = HashMap::<String, ModelStats>::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return out;
    };
    let mut starts = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let run = v.get("run_id").and_then(Value::as_str);
        let start = match v.get("event").and_then(Value::as_str) {
            Some("game_start") => {
                if let Some(id) = run {
                    starts.insert(id.to_owned(), v);
                }
                continue;
            }
            Some("game_abort") => {
                if let Some(id) = run {
                    starts.remove(id);
                }
                continue;
            }
            Some("game_end") => run.and_then(|id| starts.remove(id)),
            _ => continue,
        };
        let Some(seats) = v.get("seats").and_then(Value::as_array) else {
            continue;
        };
        for s in seats {
            let model = s.get("model").and_then(Value::as_str).unwrap_or("");
            // Compose-on-read: legacy rows (no backend) default to grok → bare model.
            let backend = s.get("backend").and_then(Value::as_str).unwrap_or("grok");
            let key = node_key(backend, model);
            if key.is_empty() {
                continue;
            }
            let entry = out.entry(key.clone()).or_default();
            entry.games += 1;
            if let Some(t) = s.get("team").and_then(Value::as_str) {
                *entry.team.entry(t.to_string()).or_insert(0) += 1;
            }
            // Legacy end records can recover starting roles by seat ID from game_start.
            let assigned = start
                .as_ref()
                .and_then(|g| g.get("seats")?.as_array())
                .and_then(|seats| {
                    let id = s.get("seat")?.as_u64()?;
                    seats.iter().find(|a| a["seat"].as_u64() == Some(id))
                });
            if let Some(ct) = s
                .get("starting_character_type")
                .and_then(Value::as_str)
                .or_else(|| assigned?.get("character_type")?.as_str())
                .or_else(|| s.get("character_type").and_then(Value::as_str))
            {
                *entry.role_type.entry(ct.to_string()).or_insert(0) += 1;
            }
            if let Some(r) = s
                .get("starting_character")
                .and_then(Value::as_str)
                .or_else(|| assigned?.get("true_character")?.as_str())
                .or_else(|| s.get("true_character").and_then(Value::as_str))
            {
                *entry.role.entry(r.to_string()).or_insert(0) += 1;
            }
        }
    }
    out
}
/// Greedy min-cost matching between `models` and `chars` on the shared lexicographic
/// cost (team → role type → specific role). Returns `out[i]` = the char index matched
/// to model `i`. Only models with ≥1 completed game drive the matching (they are the
/// only ones with an imbalance to correct); models with no history take the leftovers
/// at random. Shuffled order + strict `<` gives a random tie-break.
///
/// Used by [`balanced_assignment`] (`r`), where the seated models are pinned and the
/// drawn roles move onto them.
fn match_models_to_chars(
    models: &[&str],
    chars: &[Character],
    stats: &HashMap<String, ModelStats>,
    rng: &mut impl Rng,
) -> Vec<usize> {
    let n = models.len();
    debug_assert_eq!(n, chars.len());

    let mut char_order: Vec<usize> = (0..n).collect();
    char_order.shuffle(rng);
    let mut model_order: Vec<usize> = (0..n).collect();
    model_order.shuffle(rng);

    let mut known: Vec<usize> = Vec::new();
    let mut fresh: Vec<usize> = Vec::new();
    for &mi in &model_order {
        if stats.contains_key(models[mi]) {
            known.push(mi);
        } else {
            fresh.push(mi);
        }
    }

    let mut assign: Vec<Option<usize>> = vec![None; n];
    let mut remaining: Vec<usize> = char_order;

    // Cost of pairing char c with model m is (m's count of c.team, of c.role_type, of
    // c.role): giving a team/type/role to the model that has the fewest of it corrects
    // the imbalance.
    while !known.is_empty() && !remaining.is_empty() {
        let mut best: Option<(usize, usize, (u32, u32, u32))> = None; // (char_pos, known_pos, cost)
        for (cp, &ci) in remaining.iter().enumerate() {
            let (team, rtype, role) = keys(chars[ci]);
            for (kp, &mi) in known.iter().enumerate() {
                let st = &stats[models[mi]];
                let cost = (st.team_n(&team), st.type_n(&rtype), st.role_n(&role));
                if best.is_none_or(|(_, _, bc)| cost < bc) {
                    best = Some((cp, kp, cost));
                }
            }
        }
        let (cp, kp, _) = best.expect("non-empty");
        let ci = remaining.remove(cp);
        let mi = known.remove(kp);
        assign[mi] = Some(ci);
    }

    // The greedy consumed exactly one char per known model, so the leftovers line up
    // one-to-one with the shuffled no-history models.
    for (&mi, &ci) in fresh.iter().zip(remaining.iter()) {
        assign[mi] = Some(ci);
    }

    assign
        .into_iter()
        .map(|a| a.expect("every model matched a character"))
        .collect()
}

/// Reassign a fixed bag of characters to the given player seats so each model's
/// record stays balanced (team → role type → role, lexicographically). The models are
/// PINNED to their seats and the roles move — this is what `r` (reroll roles) does.
/// The bag (`true_character`, `believed_character` pairs — the latter carries a Drunk's
/// Townsfolk face) is preserved exactly; only *which seat* gets each entry changes,
/// so the result is always a valid setup for the same composition.
///
/// `seat_models[i]` is the model at `seats[i]`. `bag.len()` must equal `seats.len()`.
pub fn balanced_assignment(
    seats: &[SeatId],
    seat_models: &[&str],
    bag: &[(Character, Option<Character>)],
    stats: &HashMap<String, ModelStats>,
    rng: &mut impl Rng,
) -> Vec<RoleAssignment> {
    debug_assert_eq!(seats.len(), bag.len());
    debug_assert_eq!(seats.len(), seat_models.len());
    let chars: Vec<Character> = bag.iter().map(|(c, _)| *c).collect();
    // Models are indexed by seat, so pick[i] is the char for seat i.
    let pick = match_models_to_chars(seat_models, &chars, stats, rng);
    (0..seats.len())
        .map(|i| {
            let (true_character, believed_character) = bag[pick[i]];
            RoleAssignment {
                seat: seats[i],
                true_character,
                believed_character,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    /// Build one model's history from `(team, role_type, role, count)` rows.
    fn model(rows: &[(&str, &str, &str, u32)]) -> ModelStats {
        let mut s = ModelStats::default();
        for (team, rt, role, c) in rows {
            s.games += c;
            *s.team.entry(team.to_string()).or_insert(0) += c;
            *s.role_type.entry(rt.to_string()).or_insert(0) += c;
            *s.role.entry(role.to_string()).or_insert(0) += c;
        }
        s
    }

    fn stats_with(rows: Vec<(&str, ModelStats)>) -> HashMap<String, ModelStats> {
        rows.into_iter().map(|(m, s)| (m.to_string(), s)).collect()
    }

    fn team_of(assigns: &[RoleAssignment], seat: u8) -> String {
        let a = assigns.iter().find(|a| a.seat.0 == seat).unwrap();
        format!("{:?}", a.true_character.team())
    }

    // 5p bag: 3 Townsfolk (Good), 1 Minion + 1 Demon (Evil).
    fn bag_5p() -> Vec<(Character, Option<Character>)> {
        vec![
            (Character::Empath, None),
            (Character::FortuneTeller, None),
            (Character::Chef, None),
            (Character::Poisoner, None), // Minion
            (Character::Imp, None),      // Demon
        ]
    }

    #[test]
    fn team_balance_gives_evil_to_the_model_owed_evil() {
        // Strict owed-evil ordering by evil count: A(0) < D(1) < E(2) < C(3) < B(6).
        // With 2 Evil slots, the two lowest (A and D) must get Evil; B (most evil,
        // owed Good) must get Good. Asserting A + B is then deterministic.
        let stats = stats_with(vec![
            ("A", model(&[("Good", "Townsfolk", "Empath", 6)])),
            ("B", model(&[("Evil", "Minion", "Poisoner", 6)])),
            (
                "C",
                model(&[
                    ("Good", "Townsfolk", "Chef", 3),
                    ("Evil", "Demon", "Imp", 3),
                ]),
            ),
            (
                "D",
                model(&[
                    ("Good", "Townsfolk", "Chef", 5),
                    ("Evil", "Minion", "Poisoner", 1),
                ]),
            ),
            (
                "E",
                model(&[
                    ("Good", "Townsfolk", "Empath", 4),
                    ("Evil", "Demon", "Imp", 2),
                ]),
            ),
        ]);
        let seats: Vec<SeatId> = (0..5).map(SeatId).collect();
        let models = ["A", "B", "C", "D", "E"];
        let mut rng = StdRng::seed_from_u64(1);
        let a = balanced_assignment(&seats, &models, &bag_5p(), &stats, &mut rng);
        // A (never Evil) must be Evil; B (always Evil) must be Good.
        assert_eq!(team_of(&a, 0), "Evil", "A owed evil");
        assert_eq!(team_of(&a, 1), "Good", "B owed good");
        // D (evil=1) is the other owed-evil seat.
        assert_eq!(team_of(&a, 3), "Evil", "D is the second-most owed evil");
        // exactly 2 evil seats overall (valid composition preserved)
        let evil = (0..5).filter(|&s| team_of(&a, s) == "Evil").count();
        assert_eq!(evil, 2);
    }

    #[test]
    fn role_type_breaks_team_ties_demon_to_least_demon() {
        // Two models both owed Evil equally (0 evil each) but one has played the
        // Demon a lot and the other a Minion a lot -> Demon should go to the
        // model with fewer Demon games (secondary axis).
        let stats = stats_with(vec![
            (
                "A",
                model(&[
                    ("Good", "Townsfolk", "Empath", 4),
                    ("Evil", "Demon", "Imp", 4),
                ]),
            ),
            (
                "B",
                model(&[
                    ("Good", "Townsfolk", "Chef", 4),
                    ("Evil", "Minion", "Poisoner", 4),
                ]),
            ),
            // fillers owed Good so A and B take the two Evil slots
            ("C", model(&[("Evil", "Minion", "Poisoner", 5)])),
            ("D", model(&[("Evil", "Demon", "Imp", 5)])),
            ("E", model(&[("Evil", "Minion", "Baron", 5)])),
        ]);
        let seats: Vec<SeatId> = (0..5).map(SeatId).collect();
        let models = ["A", "B", "C", "D", "E"];
        let mut rng = StdRng::seed_from_u64(7);
        let a = balanced_assignment(&seats, &models, &bag_5p(), &stats, &mut rng);
        // A and B are the two owed-evil seats; among them the Demon (Imp) must go to
        // B (fewer demon games) and the Minion (Poisoner) to A.
        let a_char = a.iter().find(|x| x.seat.0 == 0).unwrap().true_character;
        let b_char = a.iter().find(|x| x.seat.0 == 1).unwrap().true_character;
        assert_eq!(
            a_char,
            Character::Poisoner,
            "A (played Demon) gets the Minion"
        );
        assert_eq!(b_char, Character::Imp, "B (played Minion) gets the Demon");
    }

    #[test]
    fn specific_role_breaks_type_ties() {
        // A, B, C are all owed Good (heavy Evil history) and have played Townsfolk
        // equally — they differ only in *which* Townsfolk. A has played the Empath a
        // lot; B and C have not. With team and role type tied among them, the Empath
        // must avoid A (the tertiary axis). D and E (never Evil) take the Evil slots.
        let stats = stats_with(vec![
            (
                "A",
                model(&[
                    ("Evil", "Minion", "Poisoner", 8),
                    ("Good", "Townsfolk", "Empath", 4),
                ]),
            ),
            (
                "B",
                model(&[
                    ("Evil", "Minion", "Poisoner", 8),
                    ("Good", "Townsfolk", "Chef", 4),
                ]),
            ),
            (
                "C",
                model(&[
                    ("Evil", "Minion", "Poisoner", 8),
                    ("Good", "Townsfolk", "Chef", 4),
                ]),
            ),
            ("D", model(&[("Good", "Townsfolk", "Chef", 8)])),
            ("E", model(&[("Good", "Townsfolk", "Chef", 8)])),
        ]);
        let seats: Vec<SeatId> = (0..5).map(SeatId).collect();
        let models = ["A", "B", "C", "D", "E"];
        let mut rng = StdRng::seed_from_u64(5);
        let a = balanced_assignment(&seats, &models, &bag_5p(), &stats, &mut rng);
        let a_char = a.iter().find(|x| x.seat.0 == 0).unwrap().true_character;
        assert_eq!(team_of(&a, 0), "Good", "A is owed Good");
        assert_ne!(
            a_char,
            Character::Empath,
            "A over-played the Empath; it must go to a model that hasn't"
        );
        // D and E (evil=0) are the two owed-evil seats.
        assert_eq!(team_of(&a, 3), "Evil");
        assert_eq!(team_of(&a, 4), "Evil");
    }

    #[test]
    fn only_known_models_drive_balance_new_models_fill_leftovers() {
        // One known model owed Good (all-evil history); the rest brand new (no
        // history). The known model must NOT be forced into Evil; a new seat takes
        // an Evil slot instead.
        let stats = stats_with(vec![("KNOWN", model(&[("Evil", "Demon", "Imp", 5)]))]);
        let seats: Vec<SeatId> = (0..5).map(SeatId).collect();
        let models = ["KNOWN", "new1", "new2", "new3", "new4"];
        let mut rng = StdRng::seed_from_u64(3);
        let a = balanced_assignment(&seats, &models, &bag_5p(), &stats, &mut rng);
        assert_eq!(
            team_of(&a, 0),
            "Good",
            "the known owed-Good model must get Good"
        );
        // still exactly 2 evil among the new seats
        let evil = (0..5).filter(|&s| team_of(&a, s) == "Evil").count();
        assert_eq!(evil, 2);
    }

    #[test]
    fn no_history_is_a_valid_random_assignment() {
        let stats: HashMap<String, ModelStats> = HashMap::new();
        let seats: Vec<SeatId> = (0..5).map(SeatId).collect();
        let models = ["m", "m", "m", "m", "m"];
        let mut rng = StdRng::seed_from_u64(9);
        let a = balanced_assignment(&seats, &models, &bag_5p(), &stats, &mut rng);
        assert_eq!(a.len(), 5);
        let evil = (0..5).filter(|&s| team_of(&a, s) == "Evil").count();
        assert_eq!(evil, 2, "composition preserved even with no history");
    }

    #[test]
    fn read_model_stats_counts_only_completed_games() {
        let path = std::env::temp_dir().join("botc_balance_read_model_stats_test.jsonl");
        let lines = [
            r#"{"event":"game_end","seats":[{"model":"grok","team":"Good","character_type":"Townsfolk","true_character":"Empath"}]}"#,
            r#"{"event":"game_abort","seats":[{"model":"grok","team":"Evil","character_type":"Demon","true_character":"Imp"}]}"#,
            r#"{"event":"game_start","seats":[{"model":"grok","team":"Evil","character_type":"Minion","true_character":"Poisoner"}]}"#,
        ];
        std::fs::write(&path, lines.join("\n")).unwrap();
        let stats = read_model_stats(&path);
        let _ = std::fs::remove_file(&path);

        let g = stats.get("grok").expect("grok has one completed game");
        assert_eq!(g.games, 1, "only the game_end seat counts");
        assert_eq!(g.team_n("Good"), 1);
        assert_eq!(g.team_n("Evil"), 0, "aborted/started games must not count");
        assert_eq!(g.type_n("Townsfolk"), 1);
        assert_eq!(g.role_n("Empath"), 1);
    }

    #[test]
    fn read_model_stats_counts_starting_minion_after_conversion() {
        let path =
            std::env::temp_dir().join(format!("botc_balance_{}.jsonl", uuid::Uuid::new_v4()));
        let lines = [
            r#"{"event":"game_start","run_id":"a","seats":[{"seat":3,"character_type":"Minion","true_character":"Spy"}]}"#,
            r#"{"event":"game_end","run_id":"a","seats":[{"seat":3,"model":"m","team":"Evil","character_type":"Demon","true_character":"Imp"}]}"#,
            r#"{"event":"game_end","seats":[{"model":"m","team":"Evil","character_type":"Demon","true_character":"Imp","starting_character_type":"Minion","starting_character":"Scarlet Woman"}]}"#,
            r#"{"event":"game_end","seats":[{"model":"m","team":"Evil","character_type":"Demon","true_character":"Imp"}]}"#,
        ];
        std::fs::write(&path, lines.join("\n")).unwrap();
        let stats = read_model_stats(&path);
        let _ = std::fs::remove_file(&path);
        let m = &stats["m"];
        assert_eq!(m.games, 3);
        assert_eq!(m.role_n("Spy"), 1);
        assert_eq!(m.type_n("Demon"), 1);
        assert_eq!(m.type_n("Minion"), 2);
        assert_eq!(m.role_n("Imp"), 1);
        assert_eq!(m.role_n("Scarlet Woman"), 1);
    }

    #[test]
    fn node_key_golden() {
        assert_eq!(
            node_key("openrouter", "provider/model:free"),
            "openrouter:provider/model:free"
        );
        // Legacy grok (no backend) and explicit grok both stay bare → same node.
        assert_eq!(node_key("", "grok-build"), "grok-build");
        assert_eq!(node_key("grok", "grok-build"), "grok-build");
        // Claude is namespaced and never conflates with grok:same-name.
        assert_eq!(
            node_key("claude", "claude-opus-4-8"),
            "claude:claude-opus-4-8"
        );
        assert_ne!(node_key("claude", "x"), node_key("grok", "x"));
        // Empty model → empty key (skipped by the caller).
        assert_eq!(node_key("claude", ""), "");
        assert_eq!(node_key("grok", ""), "");
    }

    #[test]
    fn read_model_stats_folds_legacy_grok_and_splits_claude() {
        let path = std::env::temp_dir().join("botc_balance_nodekey_test.jsonl");
        let lines = [
            // legacy grok row (no backend field) — Good
            r#"{"event":"game_end","seats":[{"model":"m","team":"Good","character_type":"Townsfolk","true_character":"Empath"}]}"#,
            // explicit grok row — Evil — must fold onto the SAME node as the legacy row
            r#"{"event":"game_end","seats":[{"model":"m","backend":"grok","team":"Evil","character_type":"Minion","true_character":"Poisoner"}]}"#,
            // native claude row with the SAME model name — a DISTINCT node
            r#"{"event":"game_end","seats":[{"model":"m","backend":"claude","team":"Good","character_type":"Townsfolk","true_character":"Chef"}]}"#,
        ];
        std::fs::write(&path, lines.join("\n")).unwrap();
        let stats = read_model_stats(&path);
        let _ = std::fs::remove_file(&path);
        let g = stats.get("m").expect("bare grok node");
        assert_eq!(g.games, 2, "legacy + explicit grok fold to one node");
        assert_eq!(g.team_n("Good"), 1);
        assert_eq!(g.team_n("Evil"), 1);
        let c = stats.get("claude:m").expect("claude node is separate");
        assert_eq!(c.games, 1);
        assert_eq!(c.team_n("Good"), 1);
    }
}
