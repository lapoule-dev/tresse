//! RTP-like probe.

use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use serde::{Deserialize, Serialize};
use socket2::SockRef;

const MAGIC: u32 = 0x7472_7362; // "trsb"
/// DSCP EF in the TOS byte.
const TOS_EF: u32 = 0xb8;

#[derive(Subcommand)]
pub enum Side {
    /// Send the stream.
    Send {
        #[arg(long)]
        to: SocketAddr,
        /// Packets per second.
        #[arg(long, default_value_t = 50)]
        rate: u32,
        /// Packet size in bytes (UDP payload).
        #[arg(long, default_value_t = 160)]
        size: usize,
        /// Duration in seconds.
        #[arg(long)]
        duration: f64,
    },
    /// Receive the stream and write statistics.
    Recv {
        #[arg(long)]
        listen: SocketAddr,
        /// Packets per second of the sender (for the outage computation).
        #[arg(long, default_value_t = 50)]
        rate: u32,
        /// Packets the sender will send.
        #[arg(long)]
        expect: u64,
        /// Give up this many seconds after the last packet.
        #[arg(long, default_value_t = 3.0)]
        idle: f64,
        /// Result file (JSON); standard output if absent.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

/// Statistics of one probe run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ProbeStats {
    pub expected: u64,
    pub received: u64,
    pub duplicates: u64,
    pub loss_pct: f64,
    /// Longest run of consecutive lost packets.
    pub max_burst: u64,
    /// Longest silence minus one packet interval, ms.
    pub outage_ms: f64,
    /// When that silence started, seconds after the first packet.
    pub outage_at_s: f64,
    pub delay_p50_ms: f64,
    pub delay_p99_ms: f64,
    pub delay_max_ms: f64,
    /// Mean absolute difference of consecutive delays (RFC 3550 style), ms.
    pub jitter_ms: f64,
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub fn run(side: Side) -> Result<(), Box<dyn std::error::Error>> {
    match side {
        Side::Send {
            to,
            rate,
            size,
            duration,
        } => send(to, rate, size, duration),
        Side::Recv {
            listen,
            rate,
            expect,
            idle,
            out,
        } => {
            let stats = recv(listen, rate, expect, idle)?;
            let text = serde_json::to_string_pretty(&stats)?;
            match out {
                Some(p) => std::fs::write(p, text)?,
                None => println!("{text}"),
            }
            Ok(())
        }
    }
}

fn send(
    to: SocketAddr,
    rate: u32,
    size: usize,
    duration: f64,
) -> Result<(), Box<dyn std::error::Error>> {
    let local = if to.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let socket = UdpSocket::bind(local)?;
    SockRef::from(&socket).set_tos_v4(TOS_EF).ok();
    let interval = Duration::from_secs(1) / rate.max(1);
    let count = (duration * f64::from(rate)) as u64;
    let mut buf = vec![0u8; size.max(20)];
    let start = Instant::now();
    for seq in 0..count {
        let due = start + interval * u32::try_from(seq).unwrap_or(u32::MAX);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        buf[..4].copy_from_slice(&MAGIC.to_be_bytes());
        buf[4..12].copy_from_slice(&seq.to_be_bytes());
        buf[12..20].copy_from_slice(&now_ns().to_be_bytes());
        // A send error (no route during a cut) is a lost packet, not a failure.
        let _ = socket.send_to(&buf, to);
    }
    Ok(())
}

/// One received packet.
struct Arrival {
    seq: u64,
    at: Instant,
    delay_ns: i64,
}

fn recv(listen: SocketAddr, rate: u32, expect: u64, idle: f64) -> std::io::Result<ProbeStats> {
    let socket = UdpSocket::bind(listen)?;
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    let idle = Duration::from_secs_f64(idle);
    let mut arrivals: Vec<Arrival> = Vec::with_capacity(expect as usize);
    let mut seen = vec![false; expect as usize];
    let mut duplicates = 0;
    let mut last = Instant::now();
    let mut buf = [0u8; 2048];
    let first_wait = Duration::from_secs(30);
    loop {
        match socket.recv_from(&mut buf) {
            Ok((n, _)) if n >= 20 && buf[..4] == MAGIC.to_be_bytes() => {
                let at = Instant::now();
                let rx_ns = now_ns();
                let seq = u64::from_be_bytes(buf[4..12].try_into().unwrap_or_default());
                let tx_ns = u64::from_be_bytes(buf[12..20].try_into().unwrap_or_default());
                last = at;
                match seen.get_mut(seq as usize) {
                    Some(s) if *s => duplicates += 1,
                    Some(s) => {
                        *s = true;
                        arrivals.push(Arrival {
                            seq,
                            at,
                            delay_ns: rx_ns as i64 - tx_ns as i64,
                        });
                    }
                    None => {}
                }
                if seq + 1 >= expect && arrivals.len() as u64 >= expect {
                    break;
                }
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e),
        }
        let limit = if arrivals.is_empty() {
            first_wait
        } else {
            idle
        };
        if last.elapsed() > limit {
            break;
        }
    }
    Ok(compute(&arrivals, &seen, duplicates, expect, rate))
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

fn compute(
    arrivals: &[Arrival],
    seen: &[bool],
    duplicates: u64,
    expect: u64,
    rate: u32,
) -> ProbeStats {
    let interval_ms = 1000.0 / f64::from(rate.max(1));
    let received = arrivals.len() as u64;
    let mut max_burst = 0u64;
    let mut run = 0u64;
    for &s in seen {
        if s {
            run = 0;
        } else {
            run += 1;
            max_burst = max_burst.max(run);
        }
    }
    // Silence: largest gap between consecutive arrivals (arrival order).
    let mut outage_ms = 0.0;
    let mut outage_at_s = 0.0;
    if let Some(first) = arrivals.first() {
        for w in arrivals.windows(2) {
            let gap = w[1].at.duration_since(w[0].at).as_secs_f64() * 1000.0 - interval_ms;
            if gap > outage_ms {
                outage_ms = gap;
                outage_at_s = w[0].at.duration_since(first.at).as_secs_f64();
            }
        }
        // Packets lost at the very end count as silence too.
        if let Some(lastp) = arrivals.iter().max_by_key(|a| a.seq) {
            let tail = (expect.saturating_sub(lastp.seq + 1)) as f64 * interval_ms;
            if tail > outage_ms {
                outage_ms = tail;
                outage_at_s = lastp.at.duration_since(first.at).as_secs_f64();
            }
        }
    } else {
        outage_ms = expect as f64 * interval_ms;
    }
    let mut delays: Vec<f64> = arrivals.iter().map(|a| a.delay_ns as f64 / 1e6).collect();
    let mut by_seq: Vec<&Arrival> = arrivals.iter().collect();
    by_seq.sort_by_key(|a| a.seq);
    let jitter_ms = if by_seq.len() > 1 {
        by_seq
            .windows(2)
            .map(|w| ((w[1].delay_ns - w[0].delay_ns) as f64 / 1e6).abs())
            .sum::<f64>()
            / (by_seq.len() - 1) as f64
    } else {
        0.0
    };
    delays.sort_by(f64::total_cmp);
    ProbeStats {
        expected: expect,
        received,
        duplicates,
        loss_pct: if expect == 0 {
            0.0
        } else {
            100.0 * (expect - received.min(expect)) as f64 / expect as f64
        },
        max_burst,
        outage_ms: outage_ms.max(0.0),
        outage_at_s,
        delay_p50_ms: percentile(&delays, 0.50),
        delay_p99_ms: percentile(&delays, 0.99),
        delay_max_ms: delays.last().copied().unwrap_or(0.0),
        jitter_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrivals(seqs: &[u64], interval_ms: u64) -> (Vec<Arrival>, Vec<bool>) {
        let t0 = Instant::now();
        let mut seen = vec![false; 10];
        let a = seqs
            .iter()
            .map(|&s| {
                seen[s as usize] = true;
                Arrival {
                    seq: s,
                    at: t0 + Duration::from_millis(s * interval_ms),
                    delay_ns: 10_000_000,
                }
            })
            .collect();
        (a, seen)
    }

    #[test]
    fn outage_and_bursts() {
        let (a, seen) = arrivals(&[0, 1, 2, 6, 7, 8, 9], 20);
        let s = compute(&a, &seen, 0, 10, 50);
        assert_eq!(s.received, 7);
        assert_eq!(s.max_burst, 3);
        assert!((s.outage_ms - 60.0).abs() < 1.0, "{}", s.outage_ms);
        assert!((s.loss_pct - 30.0).abs() < 1e-9);
        assert!((s.delay_p50_ms - 10.0).abs() < 1e-9);
    }

    #[test]
    fn clean_run_has_no_outage() {
        let (a, seen) = arrivals(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], 20);
        let s = compute(&a, &seen, 0, 10, 50);
        assert!(s.outage_ms < 1.0);
        assert_eq!(s.max_burst, 0);
    }

    #[test]
    fn lost_tail_counts_as_outage() {
        let (a, seen) = arrivals(&[0, 1, 2, 3, 4, 5], 20);
        let s = compute(&a, &seen, 0, 10, 50);
        assert!((s.outage_ms - 80.0).abs() < 1.0);
    }
}
