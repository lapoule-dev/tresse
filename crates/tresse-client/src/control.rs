//! Control socket protocol: one line in (`status`), text out.

use std::fmt::Write;

use tresse_io::Stats;

/// Human-readable status, as `tresse-ctl status` prints it.
pub fn format_status(session_id: u32, s: &Stats) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "session {session_id:08x}");
    let _ = writeln!(
        out,
        "{:<4} {:<8} {:>9} {:>7} {:>9} {:>7}  remote",
        "path", "state", "srtt_ms", "loss_%", "acked", "lost"
    );
    for p in &s.paths {
        let loss_pct = u64::from(p.loss_q16) * 100 / 65536;
        let _ = writeln!(
            out,
            "{:<4} {:<8} {:>9.1} {:>7} {:>9} {:>7}  {}",
            p.path_id,
            format!("{:?}", p.state),
            p.srtt.as_micros() as f64 / 1000.0,
            loss_pct,
            p.acked,
            p.lost,
            p.remote.map_or_else(|| "-".to_string(), |r| r.to_string()),
        );
    }
    let _ = writeln!(
        out,
        "tun rx {} tx {} | udp rx {} tx {} | rejected {} | dropped send {} congested {} udp {} too big {} limited {}",
        s.device_rx,
        s.device_tx,
        s.udp_rx,
        s.udp_tx,
        s.rejected,
        s.send_dropped,
        s.congested,
        s.udp_dropped,
        s.udp_too_big,
        s.udp_limited
    );
    out
}

/// Seconds with six decimals from microseconds, without floating point
/// rounding surprises.
fn seconds(us: i128) -> String {
    let sign = if us < 0 { "-" } else { "" };
    let us = us.unsigned_abs();
    format!("{sign}{}.{:06}", us / 1_000_000, us % 1_000_000)
}

/// The same figures in the Prometheus text format, as `tresse-ctl metrics`
/// prints them: one sample per path and per counter, for a scraper or the
/// node exporter's textfile collector (docs/adr/0028-metrics.md).
pub fn format_metrics(session_id: u32, s: &Stats) -> String {
    let mut out = String::new();
    let session = format!("{session_id:08x}");
    let mut family = |name: &str, kind: &str, help: &str, rows: Vec<(String, String)>| {
        let _ = writeln!(out, "# HELP tresse_{name} {help}");
        let _ = writeln!(out, "# TYPE tresse_{name} {kind}");
        for (labels, value) in rows {
            let _ = writeln!(
                out,
                "tresse_{name}{{session=\"{session}\"{labels}}} {value}"
            );
        }
    };
    let per_path = |value: &dyn Fn(&tresse_io::PathInfo) -> String| {
        s.paths
            .iter()
            .map(|p| (format!(",path=\"{}\"", p.path_id), value(p)))
            .collect::<Vec<_>>()
    };
    family(
        "path_state",
        "gauge",
        "1 for the state the path is in.",
        s.paths
            .iter()
            .map(|p| {
                (
                    format!(",path=\"{}\",state=\"{:?}\"", p.path_id, p.state),
                    "1".to_string(),
                )
            })
            .collect(),
    );
    family(
        "path_srtt_seconds",
        "gauge",
        "Smoothed round-trip time.",
        per_path(&|p| seconds(p.srtt.as_micros() as i128)),
    );
    family(
        "path_rttvar_seconds",
        "gauge",
        "Round-trip time variation (RFC 6298).",
        per_path(&|p| seconds(p.rttvar.as_micros() as i128)),
    );
    family(
        "path_relative_delay_seconds",
        "gauge",
        "One-way delay above the path's windowed minimum.",
        per_path(&|p| seconds(i128::from(p.relative_delay_us))),
    );
    family(
        "path_queue_delay_seconds",
        "gauge",
        "Standing queue towards the peer, as the peer reports it.",
        per_path(&|p| seconds(i128::from(p.queue_delay_us))),
    );
    family(
        "path_loss_ratio",
        "gauge",
        "Smoothed loss, 0 to 1.",
        per_path(&|p| seconds(i128::from(p.loss_q16) * 1_000_000 / 65536)),
    );
    family(
        "path_bandwidth_bits_per_second",
        "gauge",
        "Estimated delivery rate.",
        per_path(&|p| (u64::from(p.bandwidth_kbps) * 1000).to_string()),
    );
    family(
        "path_pacing_bits_per_second",
        "gauge",
        "Rate striped traffic is paced at.",
        per_path(&|p| (u64::from(p.pacing_kbps) * 1000).to_string()),
    );
    family(
        "path_mtu_bytes",
        "gauge",
        "Largest datagram the path is given.",
        per_path(&|p| p.mtu.to_string()),
    );
    family(
        "path_mtu_black_holes_total",
        "counter",
        "Times the path was sent back to the base datagram size.",
        per_path(&|p| p.mtu_black_holes.to_string()),
    );
    family(
        "path_in_flight_bytes",
        "gauge",
        "Bytes sent and not yet acknowledged or lost.",
        per_path(&|p| p.in_flight.to_string()),
    );
    family(
        "path_stripe_window_bytes",
        "gauge",
        "Bytes striped traffic may keep in flight (ADR 0021).",
        per_path(&|p| p.stripe_window.to_string()),
    );
    family(
        "path_acked_packets_total",
        "counter",
        "Packets acknowledged.",
        per_path(&|p| p.acked.to_string()),
    );
    family(
        "path_lost_packets_total",
        "counter",
        "Packets declared lost.",
        per_path(&|p| p.lost.to_string()),
    );
    if let Some(ppb) = s.clock_skew_ppb {
        family(
            "peer_clock_skew_ppb",
            "gauge",
            "How much faster the PoP's clock runs than ours, parts per billion (ADR 0029).",
            vec![(String::new(), ppb.to_string())],
        );
    }
    for (name, help, v) in [
        (
            "fragmented_payloads_total",
            "Payloads sent in two parts because their path carries no more (ADR 0032).",
            s.fragmented,
        ),
        (
            "reassembled_payloads_total",
            "Payloads received in two parts and put back together.",
            s.reassembled,
        ),
        (
            "device_rx_packets_total",
            "Packets read from the tunnel device.",
            s.device_rx,
        ),
        (
            "device_tx_packets_total",
            "Packets written to the tunnel device.",
            s.device_tx,
        ),
        (
            "udp_rx_datagrams_total",
            "Datagrams received on the paths.",
            s.udp_rx,
        ),
        (
            "udp_tx_datagrams_total",
            "Datagrams sent on the paths.",
            s.udp_tx,
        ),
        (
            "rejected_datagrams_total",
            "Datagrams refused: bad MAC, replay, malformed.",
            s.rejected,
        ),
        (
            "send_dropped_packets_total",
            "Packets the session refused to send.",
            s.send_dropped,
        ),
        (
            "congested_packets_total",
            "Packets dropped for congestion.",
            s.congested,
        ),
        (
            "udp_dropped_datagrams_total",
            "Datagrams a socket refused.",
            s.udp_dropped,
        ),
        (
            "udp_limited_datagrams_total",
            "Datagrams dropped by the send rate cap.",
            s.udp_limited,
        ),
    ] {
        family(name, "counter", help, vec![(String::new(), v.to_string())]);
    }
    out
}
