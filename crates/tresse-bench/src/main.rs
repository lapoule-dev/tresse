//! `tresse-bench`: the measuring end of the test bench (BRIEF section 9).
//!
//! - `probe send` / `probe recv`: an RTP-like stream (160-byte packets at
//!   50 per second, DSCP EF like a voice call). The receiver reports loss,
//!   the **perceived outage** (longest silence minus the packet interval) and
//!   one-way delay. Sender and receiver run on one host (network namespaces
//!   share the kernel clock), so one-way delay is exact.
//! - `report`: one Markdown table from the result files of a bench run, and
//!   the gate B verdict.
//!
//! Scenarios (netem, cuts, trace replay) are driven by `bench/run.sh`.

mod micro;
mod probe;
mod report;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "tresse test bench")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Interactive probe.
    Probe {
        #[command(subcommand)]
        side: probe::Side,
    },
    /// Build the comparative report from result files.
    Report {
        /// Directory of result files (`*.toml`).
        dir: PathBuf,
        /// Exit with an error if gate B is not met.
        #[arg(long)]
        gate: bool,
        /// Gate B threshold: perceived outage of interactive traffic, ms.
        #[arg(long, default_value_t = 50)]
        gate_ms: u64,
    },
    /// Micro-benchmarks of the per-packet work (core, classification, crypto).
    Micro {
        /// Wall time per case, ms.
        #[arg(long, default_value_t = 1000)]
        budget_ms: u64,
        /// Only the cases whose name contains this.
        #[arg(long)]
        only: Option<String>,
        /// Also write the results as JSON here.
        #[arg(long)]
        json: Option<PathBuf>,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    match Cli::parse().cmd {
        Cmd::Probe { side } => probe::run(side),
        Cmd::Report { dir, gate, gate_ms } => report::run(&dir, gate, gate_ms),
        Cmd::Micro {
            budget_ms,
            only,
            json,
        } => {
            let rs = micro::run(budget_ms, only.as_deref());
            print!("{}", micro::render(&rs));
            if let Some(path) = json {
                std::fs::write(path, serde_json::to_string_pretty(&rs)?)?;
            }
            Ok(())
        }
    }
}
