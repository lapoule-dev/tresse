//! Comparative report and gate B.
//!
//! A bench run writes one directory per (scenario, mode), holding:
//! - `meta.json`: `{"scenario": ..., "mode": ..., "description": ...}`;
//! - `probe.json`: the probe receiver's statistics;
//! - `iperf.json` (optional): `iperf3 -J` output of the background bulk flow
//!   (with `--get-server-output` for UDP: the receiver's intervals count
//!   what arrived, the sender's what was sent).

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;

use serde::Deserialize;

use crate::probe::ProbeStats;

#[derive(Debug, Deserialize)]
pub struct Meta {
    pub scenario: String,
    pub mode: String,
    #[serde(default)]
    pub description: String,
}

/// One scenario run in one mode.
#[derive(Debug)]
pub struct RunResult {
    pub meta: Meta,
    pub probe: ProbeStats,
    /// Bulk goodput per second, Mbit/s.
    pub bulk_mbps: Vec<f64>,
}

/// Scenario on which gate B is judged: one link cut under load.
pub const GATE_SCENARIO: &str = "cut-a";

/// Per-second goodput from `iperf3 -J` output: the receiver's intervals
/// when the output carries them, else the sender's.
pub fn iperf_series(v: &serde_json::Value) -> Vec<f64> {
    let server = &v["server_output_json"]["intervals"];
    let intervals = if server.is_array() {
        server
    } else {
        &v["intervals"]
    };
    intervals
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|i| i["sum"]["bits_per_second"].as_f64())
                .map(|b| b / 1e6)
                .collect()
        })
        .unwrap_or_default()
}

fn read_json<T: serde::de::DeserializeOwned>(p: &Path) -> Result<T, Box<dyn std::error::Error>> {
    let text = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?)
}

pub fn load(dir: &Path) -> Result<Vec<RunResult>, Box<dyn std::error::Error>> {
    let mut runs = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let d = entry?.path();
        if !d.join("meta.json").exists() {
            continue;
        }
        let iperf = d.join("iperf.json");
        // iperf3 stopped by the bench's timeout (a dead single path) may
        // leave partial output: no series then.
        let bulk_mbps = read_json::<serde_json::Value>(&iperf)
            .map(|v| iperf_series(&v))
            .unwrap_or_default();
        runs.push(RunResult {
            meta: read_json(&d.join("meta.json"))?,
            probe: read_json(&d.join("probe.json"))?,
            bulk_mbps,
        });
    }
    runs.sort_by(|a, b| (&a.meta.scenario, &a.meta.mode).cmp(&(&b.meta.scenario, &b.meta.mode)));
    Ok(runs)
}

fn bulk_cell(mbps: &[f64]) -> String {
    if mbps.is_empty() {
        return "–".into();
    }
    let min = mbps.iter().copied().fold(f64::INFINITY, f64::min);
    let mean = mbps.iter().sum::<f64>() / mbps.len() as f64;
    format!("{min:.0} / {mean:.0}")
}

/// Markdown report and the gate verdict (`None` if the gate scenario is absent).
pub fn render(runs: &[RunResult], gate_ms: u64) -> (String, Option<bool>) {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "| Scenario | Mode | Interactive loss | Longest burst | Perceived outage | Delay p50 / p99 | Bulk min / mean (Mbit/s) |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|---|---|");
    let mut descriptions = BTreeMap::new();
    for r in runs {
        if !r.meta.description.is_empty() {
            descriptions.insert(r.meta.scenario.clone(), r.meta.description.clone());
        }
        let p = &r.probe;
        let _ = writeln!(
            out,
            "| {} | {} | {:.2} % | {} | {:.0} ms | {:.1} / {:.1} ms | {} |",
            r.meta.scenario,
            r.meta.mode,
            p.loss_pct,
            p.max_burst,
            p.outage_ms,
            p.delay_p50_ms,
            p.delay_p99_ms,
            bulk_cell(&r.bulk_mbps)
        );
    }
    if !descriptions.is_empty() {
        let _ = writeln!(out, "\nScenarios:\n");
        for (s, d) in &descriptions {
            let _ = writeln!(out, "- `{s}`: {d}");
        }
    }
    let gated: Vec<&RunResult> = runs
        .iter()
        .filter(|r| r.meta.scenario == GATE_SCENARIO && r.meta.mode.starts_with("tresse"))
        .collect();
    let verdict = if gated.is_empty() {
        None
    } else {
        let ok = gated.iter().all(|r| r.probe.outage_ms < gate_ms as f64);
        let _ = writeln!(
            out,
            "\n**Gate B** (perceived outage of interactive traffic under {gate_ms} ms when one link is cut, `{GATE_SCENARIO}`): {}",
            if ok { "met" } else { "**not met**" }
        );
        for r in gated {
            let _ = writeln!(out, "- {}: {:.0} ms", r.meta.mode, r.probe.outage_ms);
        }
        Some(ok)
    };
    (out, verdict)
}

pub fn run(dir: &Path, gate: bool, gate_ms: u64) -> Result<(), Box<dyn std::error::Error>> {
    let runs = load(dir)?;
    let (text, verdict) = render(&runs, gate_ms);
    print!("{text}");
    if gate && verdict != Some(true) {
        return Err("gate B not met".into());
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn run(scenario: &str, mode: &str, outage: f64) -> RunResult {
        RunResult {
            meta: Meta {
                scenario: scenario.into(),
                mode: mode.into(),
                description: "d".into(),
            },
            probe: ProbeStats {
                outage_ms: outage,
                expected: 10,
                received: 10,
                ..Default::default()
            },
            bulk_mbps: vec![10.0, 30.0],
        }
    }

    #[test]
    fn gate_judges_tresse_modes_on_the_cut() {
        let runs = vec![
            run("cut-a", "tresse-wg", 20.0),
            run("cut-a", "wg-only", 5000.0),
        ];
        let (text, v) = render(&runs, 50);
        assert_eq!(v, Some(true), "the baseline is not gated");
        assert!(text.contains("10 / 20"));
        assert_eq!(
            render(&[run("cut-a", "tresse-wg", 80.0)], 50).1,
            Some(false)
        );
        assert_eq!(render(&[run("flap", "tresse-wg", 0.0)], 50).1, None);
    }

    #[test]
    fn reads_iperf3_intervals() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"intervals":[{"sum":{"bits_per_second":2e6}},{"sum":{"bits_per_second":4e6}}]}"#,
        )
        .unwrap();
        assert_eq!(iperf_series(&v), vec![2.0, 4.0]);
        // UDP with --get-server-output: what the receiver got.
        let v: serde_json::Value = serde_json::from_str(
            r#"{"intervals":[{"sum":{"bits_per_second":4e7}}],
               "server_output_json":{"intervals":[{"sum":{"bits_per_second":3.5e7}}]}}"#,
        )
        .unwrap();
        assert_eq!(iperf_series(&v), vec![35.0]);
    }
}
