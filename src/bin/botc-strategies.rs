//! Review public speech by model without touching ratings or running a model.

use botc_mcp::harness::{
    balance::node_key,
    results_log,
    strategy::{self, Statement, TAGS},
};
use clap::Parser;
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Review strategy candidates in public player statements")]
struct Args {
    /// Read a different strategy log.
    #[arg(long)]
    input: Option<PathBuf>,
    /// Match an exact backend-qualified model key.
    #[arg(long)]
    model: Option<String>,
    /// Match the start of a run ID.
    #[arg(long)]
    run: Option<String>,
    /// Show evidence only for this category.
    #[arg(long, value_parser = TAGS)]
    tag: Option<String>,
    /// Show model counts and rates without individual statements.
    #[arg(long, conflicts_with = "jsonl")]
    summary: bool,
    /// Include the full statement and preceding public discussion.
    #[arg(long, conflicts_with = "jsonl")]
    context: bool,
    /// Emit reclassified records, including unflagged speech unless filtered by tag.
    #[arg(long)]
    jsonl: bool,
}

#[derive(Default)]
struct Counts {
    statements: usize,
    seats: HashSet<(String, u64, u8)>,
    flags: [usize; TAGS.len()],
}

fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    let path = args
        .input
        .unwrap_or_else(|| strategy::log_path(&results_log::log_path()));
    let file = File::open(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    let mut totals: BTreeMap<String, Counts> = BTreeMap::new();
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
        let model = node_key(&s.backend, &s.model);
        if args.model.as_ref().is_none_or(|m| m == &model) {
            s.flags = strategy::classify(&s.text);
            let counts = totals.entry(model.clone()).or_default();
            counts.statements += 1;
            counts.seats.insert((s.run_id.clone(), s.game_id, s.seat));
            for (i, tag) in TAGS.iter().enumerate() {
                counts.flags[i] += usize::from(s.flags.iter().any(|f| f.tag == *tag));
            }
            if let Some(tag) = &args.tag {
                s.flags.retain(|f| f.tag == *tag);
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
                    println!("  [{}] {}", flag.tag, clean(&flag.evidence));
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
    if !args.jsonl {
        println!("\nCandidate statements by model");
        for (model, c) in totals {
            println!(
                "{}   Statements {}   Seat-games {}",
                clean(&model),
                c.statements,
                c.seats.len()
            );
            for (tag, count) in TAGS.iter().zip(c.flags) {
                if args.tag.as_ref().is_none_or(|t| t == tag) {
                    println!(
                        "  {tag:<24} {count:>4}   {:5.1}%",
                        100.0 * count as f64 / c.statements as f64
                    );
                }
            }
        }
    }
    Ok(())
}
