//! Offline inspection of local benchmark history and recommendations.
use botc_mcp::harness::{benchmark::*, results_log};
use clap::{Parser, ValueEnum};
use serde_json::json;
use std::path::PathBuf;
#[derive(Clone, ValueEnum)]
enum Mode {
    Rankings,
    Recommend,
    Compare,
    History,
    Validate,
}
#[derive(Parser)]
struct Args {
    mode: Mode,
    #[arg(long)]
    log: Option<PathBuf>,
    #[arg(long, value_delimiter = ',')]
    models: Vec<String>,
    #[arg(long, value_delimiter = ',', default_value = "7")]
    sizes: Vec<usize>,
    #[arg(long)]
    anchor: Option<String>,
    #[arg(long)]
    include_all: bool,
    #[arg(long, default_value = "42")]
    seed: u64,
    #[arg(long)]
    requests: Option<u64>,
    #[arg(long)]
    dollars: Option<f64>,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    priors: Option<PathBuf>,
}
fn main() -> Result<(), String> {
    let args = Args::parse();
    let h = History::load(&args.log.unwrap_or_else(results_log::log_path))?;
    let c = Config {
        models: if args.models.is_empty() {
            h.participants()
        } else {
            args.models
        },
        sizes: args.sizes,
        anchor: args.anchor,
        allow_subset: !args.include_all,
        seed: args.seed,
        requests: args.requests,
        dollars: args.dollars,
        priors: if let Some(p) = args.priors {
            serde_json::from_slice(&std::fs::read(p).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?
        } else {
            Priors::default()
        },
    };
    let result = match args.mode {
        Mode::History => {
            json!({"historical":h.legacy,"excluded":h.excluded,"benchmarks":h.games.iter().map(|g|json!({"run":g.run,"good_won":g.good,"table":g.table})).collect::<Vec<_>>()})
        }
        Mode::Validate => {
            json!({"benchmarks":h.games.len(),"historical":h.legacy,"excluded":h.excluded})
        }
        Mode::Recommend => {
            json!({"search":"sampled","config":c,"recommendations":h.evaluate(&c)?.recommend(None,None,||false)?})
        }
        Mode::Rankings | Mode::Compare => {
            let report = h.evaluate(&c)?.report();
            if matches!(args.mode, Mode::Compare) {
                report["pairs"].clone()
            } else {
                report
            }
        }
    };
    if args.json {
        println!("{result}");
    } else {
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
    }
    Ok(())
}
