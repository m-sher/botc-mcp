//! Shared local benchmark protocol. Only controlled, completed games enter the fit.
mod fit;
mod search;
use super::balance::node_key;
use crate::game::{RoleAssignment, SeatId};
use crate::roles::{self, Character, Team};
use fit::Fit;
pub use fit::Priors;
pub use search::Proposal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

pub fn cache_file(name: &str) -> Option<std::path::PathBuf> {
    let dir = std::env::home_dir()?.join(".cache/botc-mcp");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(name))
}

pub const VERSION: u32 = 1;
fn pool() -> Vec<Character> {
    [
        roles::all_townsfolk(),
        roles::all_outsiders(),
        roles::all_minions(),
        roles::all_demons(),
    ]
    .concat()
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub models: Vec<String>,
    pub anchor: Option<String>,
    pub allow_subset: bool,
    pub sizes: Vec<usize>,
    pub seed: u64,
    pub requests: Option<u64>,
    pub dollars: Option<f64>,
    pub priors: Priors,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            models: vec![],
            anchor: None,
            allow_subset: false,
            sizes: vec![7],
            seed: 42,
            requests: None,
            dollars: None,
            priors: Priors::default(),
        }
    }
}
impl Config {
    pub fn check(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        if self.models.len() < 2
            || self
                .models
                .iter()
                .chain(&self.anchor)
                .any(|m| m.is_empty() || m.contains(char::is_whitespace) || !seen.insert(m))
        {
            return Err(
                "Select at least two distinct targets and a separate optional anchor".into(),
            );
        }
        if self.sizes.is_empty() || self.sizes.iter().any(|n| !(5..=15).contains(n)) {
            return Err("Choose player counts from 5 to 15".into());
        }
        if self.dollars.is_some_and(|v| v < 0. || !v.is_finite())
            || serde_json::to_value(self.priors)
                .unwrap()
                .as_object()
                .unwrap()
                .values()
                .any(|v| !v.as_f64().is_some_and(|x| x > 0.))
        {
            return Err("Invalid budget or prior".into());
        }
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq, Hash)]
pub struct Seat {
    pub model: String,
    pub role: Character,
    pub face: Option<Character>,
}
pub type Table = Vec<Seat>;
pub fn assignments(t: &Table) -> Vec<RoleAssignment> {
    t.iter()
        .enumerate()
        .map(|(i, s)| RoleAssignment {
            seat: SeatId(i as u8),
            true_character: s.role,
            believed_character: s.face,
        })
        .collect()
}
pub struct GameRow {
    pub table: Table,
    pub good: bool,
    pub run: String,
}
#[derive(Default)]
pub struct History {
    pub games: Vec<GameRow>,
    pub excluded: Vec<Value>,
    pub failures: BTreeMap<String, usize>,
    pub legacy: usize,
    pub resolved: BTreeMap<String, std::collections::BTreeSet<String>>,
    usage: HashMap<String, Vec<[f64; 3]>>,
    pub prices: HashMap<String, [f64; 3]>,
}
pub fn read_log(path: &Path) -> Result<Vec<Value>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, line)| {
            serde_json::from_str(line).map_err(|e| format!("Invalid results line {}: {e}", i + 1))
        })
        .collect()
}
impl History {
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut h = Self::parse(read_log(path)?)?;
        h.prices = cache_file("prices.json")
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        Ok(h)
    }
    pub fn parse(rows: Vec<Value>) -> Result<Self, String> {
        let mut h = Self::default();
        let mut starts = HashMap::new();
        let mut bad = HashSet::new();
        let mut done = HashSet::new();
        for row in rows {
            let id = (
                row["run_id"].as_str().unwrap_or_default().to_owned(),
                row["game_id"].as_u64().unwrap_or_default(),
            );
            match row["event"].as_str() {
                Some("game_start") => {
                    starts.insert(id, row);
                }
                Some("tick_usage") => {
                    if let (Some(model), Some(resolved)) =
                        (row["model"].as_str(), row["resolved_model"].as_str())
                    {
                        h.resolved
                            .entry(node_key(row["backend"].as_str().unwrap_or_default(), model))
                            .or_default()
                            .insert(resolved.into());
                    }
                }
                Some("benchmark_fallback") => {
                    bad.insert(id);
                }
                Some("game_end" | "game_abort") => {
                    if !done.insert(id.clone()) {
                        continue;
                    }
                    let start = starts.remove(&id).unwrap_or_default();
                    let seats = start["seats"].as_array().cloned().unwrap_or_default();
                    if row["event"] == "game_end" {
                        for u in row["usage"].as_array().into_iter().flatten() {
                            let Some(s) = u["agent"]
                                .as_str()
                                .and_then(|s| s.strip_prefix('P'))
                                .and_then(|s| s.parse::<usize>().ok())
                                .and_then(|i| seats.get(i))
                            else {
                                continue;
                            };
                            let t = &u["game_total"];
                            let count = u["ticks_with_usage"].as_f64().unwrap_or_default();
                            if count <= 0. {
                                continue;
                            }
                            let usage = [
                                count,
                                [
                                    "input_tokens",
                                    "cache_read_input_tokens",
                                    "cache_creation_input_tokens",
                                ]
                                .iter()
                                .filter_map(|k| t[k].as_f64())
                                .sum(),
                                t["output_tokens"].as_f64().unwrap_or_default(),
                            ];
                            let backend = s["backend"].as_str().unwrap_or("grok");
                            let key = node_key(backend, s["model"].as_str().unwrap_or_default());
                            for k in buckets(&key, backend, seats.len(), s["team"] == "Good") {
                                h.usage.entry(k).or_default().push(usage);
                            }
                        }
                    }
                    if start["benchmark"].is_null() {
                        h.legacy += 1;
                        continue;
                    }
                    let b = &start["benchmark"];
                    let reason = if b["version"] != VERSION
                        || start["st_choice_mode"] != "random"
                        || start["host"]["backend"] != "engine"
                    {
                        Some("protocol")
                    } else if row["event"] == "game_abort" {
                        Some("aborted")
                    } else if bad.contains(&id) {
                        Some("forced action")
                    } else if row["winner"] != "Good" && row["winner"] != "Evil" {
                        Some("missing outcome")
                    } else {
                        None
                    };
                    if let Some(why) = reason {
                        h.excluded.push(json!({"run":id.0,"reason":why}));
                        for m in seats
                            .iter()
                            .map(|s| {
                                node_key(
                                    s["backend"].as_str().unwrap_or_default(),
                                    s["model"].as_str().unwrap_or_default(),
                                )
                            })
                            .collect::<HashSet<_>>()
                        {
                            *h.failures.entry(m).or_default() += 1;
                        }
                        continue;
                    }
                    let table: Table = serde_json::from_value(b["proposal"]["table"].clone())
                        .map_err(|e| e.to_string())?;
                    if !(5..=15).contains(&table.len())
                        || table.len() != seats.len()
                        || crate::game::setup::validate_fixed_assignments(
                            table.len(),
                            &assignments(&table),
                        )
                        .is_err()
                        || table.iter().any(|s| s.model.is_empty())
                        || table.iter().map(|s| s.role).collect::<HashSet<_>>().len() != table.len()
                        || table.iter().zip(&seats).any(|(a, s)| {
                            s["true_character"] != a.role.display_name()
                                || a.model
                                    != node_key(
                                        s["backend"].as_str().unwrap_or_default(),
                                        s["model"].as_str().unwrap_or_default(),
                                    )
                        })
                    {
                        return Err(format!("Inconsistent benchmark {}", id.0));
                    }
                    h.games.push(GameRow {
                        table,
                        good: row["winner"] == "Good",
                        run: id.0,
                    });
                }
                _ => {}
            }
        }
        for ((run, _), s) in starts {
            if !s["benchmark"].is_null() {
                h.excluded.push(json!({"run":run,"reason":"unfinished"}));
            }
        }
        Ok(h)
    }
    pub fn participants(&self) -> Vec<String> {
        self.games
            .iter()
            .flat_map(|g| g.table.iter().map(|s| s.model.clone()))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }
    pub fn evaluate<'a>(&'a self, c: &'a Config) -> Result<Evaluation<'a>, String> {
        if !c.models.is_empty() {
            c.check()?
        }
        let fit = Fit::new(c, self)?;
        let draws = fit.draws(c.seed, DRAWS);
        Ok(Evaluation {
            fit,
            draws,
            h: self,
            c,
        })
    }
}
const DRAWS: usize = 4096;
pub struct Evaluation<'a> {
    h: &'a History,
    c: &'a Config,
    fit: Fit,
    draws: fit::Draws,
}
impl Evaluation<'_> {
    pub fn report(&self) -> Value {
        self.fit.report(self.h, &self.draws)
    }
}
fn buckets(m: &str, b: &str, n: usize, g: bool) -> [String; 4] {
    [
        format!("{m}/{n}/{g}"),
        format!("{m}/{g}"),
        format!("{b}/{n}/{g}"),
        format!("{b}/{g}"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> Config {
        Config {
            models: vec!["a".into(), "b".into()],
            ..Default::default()
        }
    }
    fn table() -> Table {
        use Character::*;
        [
            Imp,
            Poisoner,
            Empath,
            Washerwoman,
            Monk,
            FortuneTeller,
            Undertaker,
        ]
        .map(|role| Seat {
            role,
            face: None,
            model: if role.team() == Team::Good { "a" } else { "b" }.into(),
        })
        .into()
    }
    #[test]
    fn controlled_results_only() {
        let t = table();
        let seats = t
            .iter()
            .map(|s| json!({"model":s.model,"true_character":s.role.display_name()}))
            .collect::<Vec<_>>();
        let mut rows = vec![];
        for id in 1..=4 {
            rows.push(json!({"run_id":id.to_string(),"event":"game_start","benchmark":{"version":1,"proposal":{"table":t}},"host":{"backend":"engine"},"st_choice_mode":"random","seats":seats}));
            if id == 2 {
                rows.push(json!({"run_id":"2","event":"benchmark_fallback"}));
            }
            if id < 4 {
                rows.push(json!({"run_id":id.to_string(),"event":if id==3{"game_abort"}else{"game_end"},"winner":"Good"}));
            }
        }
        rows.push(json!({"event":"game_end","run_id":"old"}));
        let h = History::parse(rows).unwrap();
        assert_eq!((h.games.len(), h.excluded.len(), h.legacy), (1, 3, 1));
    }
    #[test]
    fn mirrored_results_separate_alignment_and_skill() {
        let c = config();
        let mut h = History::default();
        for i in 0..30 {
            let mut t = table();
            if i % 2 == 1 {
                for s in &mut t {
                    s.model = if s.model == "a" { "b" } else { "a" }.into();
                }
            }
            h.games.push(GameRow {
                run: i.to_string(),
                table: t,
                good: i % 2 == 0,
            });
        }
        let r = h.evaluate(&c).unwrap().report();
        assert_eq!(r["ratings"][0]["model"], "a");
        assert!(r["entropy"].as_f64().unwrap() < 0.1);
        for g in &mut h.games {
            g.good = true;
        }
        assert!(
            h.evaluate(&c).unwrap().report()["entropy"]
                .as_f64()
                .unwrap()
                > 0.99
        );
    }
    #[test]
    fn search_beats_cancelling_design_and_replays() {
        let c = config();
        let h = History::default();
        let r = h
            .evaluate(&c)
            .unwrap()
            .recommend(Some(&table()), None, || false)
            .unwrap();
        assert!(r[0].bits > 0.2);
        assert_eq!(
            r[0].table,
            h.evaluate(&c)
                .unwrap()
                .recommend(Some(&table()), None, || false)
                .unwrap()[0]
                .table
        );
        let f = Fit::new(&c, &h).unwrap();
        let d = f.draws(42, 4096);
        let mut best = 0f64;
        for mask in 0..128 {
            let mut t = table();
            for (i, s) in t.iter_mut().enumerate() {
                s.model = if mask & (1 << i) == 0 { "a" } else { "b" }.into();
            }
            best = best.max(d.score(&f.design(&t), 4096).0);
        }
        assert!(best - r[0].bits < 0.002);
        assert!(h
            .evaluate(&c)
            .unwrap()
            .recommend(None, None, || true)
            .is_err());
    }
}
