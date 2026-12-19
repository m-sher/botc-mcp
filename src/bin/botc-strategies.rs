//! Review public speech by model without touching ratings or running a model.

use botc_mcp::harness::{
    balance::node_key,
    results_log,
    strategy::{self, Statement, Tracker, GOALS},
};
use botc_mcp::roles::Team;
use clap::Parser;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Review strategy candidates in public player statements")]
struct Args {
    /// Read a different strategy log.
    #[arg(long)]
    input: Option<PathBuf>,
    /// Read game_start alignments from this results log.
    #[arg(long)]
    results: Option<PathBuf>,
    /// Match an exact backend-qualified model key.
    #[arg(long)]
    model: Option<String>,
    /// Match the start of a run ID.
    #[arg(long)]
    run: Option<String>,
    /// Show evidence only for this category.
    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(GOALS.iter().map(|g| g.0)))]
    tag: Option<String>,
    /// Show case and statement totals by model and alignment.
    #[arg(long, conflicts_with = "jsonl")]
    summary: bool,
    /// Include the full statement and preceding public discussion.
    #[arg(long, conflicts_with = "jsonl")]
    context: bool,
    /// Emit reclassified records, including unflagged speech unless filtered by tag.
    #[arg(long)]
    jsonl: bool,
    /// Emit one JSON object per candidate case with linked evidence.
    #[arg(long, conflicts_with_all = ["jsonl","summary","context"])]
    ledger: bool,
}

type CaseKey = (String, u64, u8, u8, u64);

#[derive(Default)]
struct Counts {
    statements: usize,
    seats: HashSet<(String, u64, u8)>,
    pushes: usize,
    cases: BTreeMap<String, HashSet<CaseKey>>,
}

fn goal(tag: &str) -> &'static str {
    GOALS.iter().find(|g| g.0 == tag).expect("known strategy").1
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

type Teams = HashMap<(String, u64, u8), Team>;

fn read_teams(path: &std::path::Path) -> io::Result<Teams> {
    let mut teams = Teams::new();
    let file = File::open(path)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    for line in io::BufReader::new(file).lines() {
        let line = line?;
        if !line.contains("game_start") {
            continue;
        }
        let row: serde_json::Value = serde_json::from_str(&line)?;
        if row["event"] != "game_start" {
            continue;
        }
        let (Some(run), Some(game), Some(seats)) = (
            row["run_id"].as_str(),
            row["game_id"].as_u64(),
            row["seats"].as_array(),
        ) else {
            continue;
        };
        for seat in seats {
            let Some(id) = seat["seat"].as_u64().and_then(|n| u8::try_from(n).ok()) else {
                continue;
            };
            let team = match seat["team"].as_str() {
                Some("Good") => Team::Good,
                Some("Evil") => Team::Evil,
                _ => continue,
            };
            teams.insert((run.into(), game, id), team);
        }
    }
    Ok(teams)
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    let results = args.results.unwrap_or_else(results_log::log_path);
    let teams = read_teams(&results)?;
    let mut tracker = Tracker::default();
    let mut unknown = 0;
    let path = args.input.unwrap_or_else(|| strategy::log_path(&results));
    let file = File::open(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    let mut totals: BTreeMap<(String, &str), Counts> = BTreeMap::new();
    let mut ledger = BTreeMap::new();
    let mut seen = HashSet::new();
    let mut recent = std::collections::VecDeque::<Statement>::new();
    for (line_no, line) in io::BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let mut s: Statement = serde_json::from_str(&line).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("line {}: {e}", line_no + 1),
            )
        })?;
        if args
            .run
            .as_ref()
            .is_some_and(|run| !s.run_id.starts_with(run))
            || !seen.insert((s.run_id.clone(), s.game_id, s.event_id))
        {
            continue;
        }
        let team = teams.get(&(s.run_id.clone(), s.game_id, s.seat)).copied();
        if team.is_none() {
            unknown += 1;
        }
        s.flags = tracker.observe(&s, team);
        let model = node_key(&s.backend, &s.model);
        if args.model.as_ref().is_none_or(|m| m == &model) {
            if let Some(tag) = &args.tag {
                s.flags.retain(|f| f.tag == *tag);
            }
            if let Some(team) = team {
                let side = if team == Team::Evil { "Evil" } else { "Good" };
                let counts = totals.entry((model.clone(), side)).or_default();
                counts.statements += 1;
                counts.seats.insert((s.run_id.clone(), s.game_id, s.seat));
                counts.pushes += usize::from(!s.flags.is_empty());
                for f in &s.flags {
                    let key = (
                        s.run_id.clone(),
                        s.game_id,
                        s.seat,
                        f.target,
                        f.source_event,
                    );
                    counts
                        .cases
                        .entry(f.tag.clone())
                        .or_default()
                        .insert(key.clone());
                    if args.ledger {
                        let case = ledger.entry((key, f.tag.clone())).or_insert_with(|| serde_json::json!({
                            "run_id":s.run_id, "game_id":s.game_id, "seat":s.seat, "team":side, "model":model,
                            "tag":f.tag, "status":"candidate", "possible_goal":goal(&f.tag),
                            "target":f.target,
                            "target_team":teams.get(&(s.run_id.clone(),s.game_id,f.target)).map(|team|format!("{team:?}")),
                            "source":{"seat":f.source_seat.unwrap_or(f.target),"event_id":f.source_event,"text":f.source},
                            "rule_check":f.rule_check,"statements":[]
                        }));
                        case["statements"]
                            .as_array_mut()
                            .unwrap()
                            .push(serde_json::json!({
                                "event_id":s.event_id,"phase":s.phase,"text":f.evidence
                            }));
                    }
                }
            }
            if args.ledger {
                continue;
            }
            if args.jsonl {
                if args.tag.is_none() || !s.flags.is_empty() {
                    println!("{}", serde_json::to_string(&s)?);
                }
            } else if !args.summary && !s.flags.is_empty() {
                println!(
                    "\n{} / game {} / #{}   Day {} {}   P{}   {}",
                    clean(&s.run_id),
                    s.game_id,
                    s.event_id,
                    s.phase["day"],
                    clean(s.phase["stage"].as_str().unwrap_or("?")),
                    s.seat,
                    clean(&model)
                );
                if args.context {
                    for prev in recent
                        .iter()
                        .filter(|prev| prev.run_id == s.run_id && prev.game_id == s.game_id)
                    {
                        println!("  #{} P{}  {}", prev.event_id, prev.seat, clean(&prev.text));
                    }
                    println!("  #{} P{}  {}", s.event_id, s.seat, clean(&s.text));
                }
                for flag in &s.flags {
                    println!("  [{}] {}", flag.tag, goal(&flag.tag));
                    if flag.source_event != s.event_id {
                        println!(
                            "  #{} P{}  {}",
                            flag.source_event,
                            flag.source_seat.unwrap_or(flag.target),
                            clean(&flag.source)
                        );
                    }
                    if flag.tag == strategy::TAG {
                        println!(
                            "  Rule check   {}",
                            flag.rule_check
                                .as_deref()
                                .unwrap_or("Needs manual verification")
                        );
                    }
                    println!("  #{} P{}  {}", s.event_id, s.seat, clean(&flag.evidence));
                }
            }
        }
        if args.context {
            recent.push_back(s);
            if recent.len() > 3 {
                recent.pop_front();
            }
        }
    }
    if unknown > 0 {
        eprintln!("Excluded {unknown} statements with missing team data from strategy counts. Check --results.");
    }
    if args.ledger {
        for case in ledger.values() {
            println!("{case}");
        }
    } else if !args.jsonl {
        println!("\nCandidate cases by model and alignment");
        for ((model, side), c) in totals {
            println!(
                "{}   Cases {}   Flagged statements {}/{}   {} seat-games {}",
                clean(&model),
                c.cases.values().map(HashSet::len).sum::<usize>(),
                c.pushes,
                c.statements,
                side,
                c.seats.len()
            );
            for (tag, cases) in c.cases {
                println!("  {tag}   {}", cases.len());
            }
        }
    }
    Ok(())
}
