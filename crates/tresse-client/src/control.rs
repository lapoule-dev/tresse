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
        "tun rx {} tx {} | udp rx {} tx {} | rejected {} | dropped send {} congested {} udp {}",
        s.device_rx,
        s.device_tx,
        s.udp_rx,
        s.udp_tx,
        s.rejected,
        s.send_dropped,
        s.congested,
        s.udp_dropped
    );
    out
}
