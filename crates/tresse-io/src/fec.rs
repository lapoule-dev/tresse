//! Forward error correction of relayed interactive flows (ADR 0018): the
//! codec of `tresse_adapt::fec` for each protected flow of a session, on
//! the frames as the driver encodes them, so it is the same whatever the
//! flow carries.
//!
//! The sender keeps an encoder per flow and sends repairs as the codec
//! asks, plus one when the flow has sent frames and no repair for
//! [`REPAIR_EVERY`] (a slow flow, such as voice, would otherwise wait
//! many frames for its repair). The receiver keeps a decoder per flow,
//! hands on the frames repairs give back, drops copies of frames already
//! given back, and reports what it saw so the sender's repair rate
//! follows the loss. Tables are bounded: past [`MAX_FLOWS`] protected
//! flows, the one unused the longest is forgotten.

use std::collections::HashMap;

use std::time::Duration;
use tresse_adapt::fec::{Decoder, Encoder, REPAIR_HEADER, Report};
use tresse_adapt::udp::{FEC_HEADER, encode_repair_header, encode_report};

use tresse_core::Instant;

use crate::streams::MAX_FRAMES;

/// Largest coded symbol: a repair of it, with its headers, is no larger
/// than a relay frame. Frames up to two bytes less are protected; larger
/// ones cross unprotected.
pub const SYMBOL: usize = MAX_FRAMES - FEC_HEADER - REPAIR_HEADER;
/// Frames the sender keeps for repairs.
const SEND_WINDOW: usize = 64;
/// Frames the receiver keeps: the sender's window and the reordering
/// between paths.
const RECV_WINDOW: usize = 128;
/// Repairs the receiver keeps at once.
const REPAIRS: usize = 16;
/// Protected flows a session keeps state for, each way.
pub const MAX_FLOWS: usize = 32;
/// A flow that sent frames and no repair for this long sends one.
pub const REPAIR_EVERY: Duration = Duration::from_millis(60);
/// The same, while the receiver reports no loss.
const REPAIR_EVERY_CLEAN: Duration = Duration::from_millis(250);
/// A flow that stopped sending with frames not yet covered by a repair
/// sends one this long after its last frame: the end of a sentence, a
/// game's last move, would otherwise wait for the next frame.
pub const TAIL_REPAIR: Duration = Duration::from_millis(30);
/// Most repairs at the end of a burst of frames.
pub const TAIL_REPAIRS: u32 = 4;
/// A flow whose frames the paths refused (full windows) sends no repair
/// for this long: it is at the capacity of the paths, its losses are
/// congestion, and repairs would only add to it.
pub const CONGESTED_HOLD: Duration = Duration::from_secs(1);
/// Paths found without spare room carry no repair for this long, so a
/// momentary dip of their queue does not let a burst of repairs through.
pub const NO_SPARE_HOLD: Duration = Duration::from_millis(250);
/// Frames a report covers at least.
const REPORT_FRAMES: u32 = 64;

type Enc = Encoder<SEND_WINDOW, SYMBOL>;
type Dec = Decoder<RECV_WINDOW, SYMBOL, REPAIRS>;

#[derive(Debug)]
struct Flow {
    enc: Option<Box<Enc>>,
    dec: Option<Box<Dec>>,
    /// Frames sent since the last repair, and when the last one went.
    unrepaired: u32,
    last_sent: Instant,
    last_repair: Instant,
    /// The last report showed loss.
    lossy: bool,
    /// No repair before this: the flow met full windows.
    hold_until: Instant,
    used: Instant,
}

impl Flow {
    fn new(now: Instant) -> Self {
        Self {
            enc: None,
            dec: None,
            unrepaired: 0,
            last_sent: now,
            last_repair: now,
            lossy: false,
            hold_until: now,
            used: now,
        }
    }
}

/// Counters of the FEC of one driver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FecStats {
    /// Protected frames sent, and repairs sent.
    pub protected: u64,
    pub repairs_tx: u64,
    /// Repairs not sent for want of spare room on the paths, or held
    /// while the flow met full windows.
    pub repairs_skipped: u64,
    /// Repairs received, frames they gave back, copies dropped.
    pub repairs_rx: u64,
    pub recovered: u64,
    pub duplicates: u64,
    /// Protected frames lost for good (missing when they left the window).
    pub unrecovered: u64,
    /// Reports sent and received.
    pub reports_tx: u64,
    pub reports_rx: u64,
}

/// FEC state of a session's flows.
#[derive(Debug, Default)]
pub struct FecFlows {
    flows: HashMap<u32, Flow>,
    stats: FecStats,
    /// No repair of any flow before this: the paths had no spare room.
    hold_until: Instant,
}

impl FecFlows {
    /// Counters, with the frames the live flows lost for good.
    pub fn stats(&self) -> FecStats {
        let live: u64 = self
            .flows
            .values()
            .filter_map(|f| f.dec.as_ref())
            .map(|d| d.stats().lost)
            .sum();
        FecStats {
            unrecovered: self.stats.unrecovered + live,
            ..self.stats
        }
    }

    fn flow(&mut self, id: u32, now: Instant) -> &mut Flow {
        if !self.flows.contains_key(&id) && self.flows.len() >= MAX_FLOWS {
            let oldest = self
                .flows
                .iter()
                .min_by_key(|(_, f)| f.used)
                .map(|(&k, _)| k);
            if let Some(k) = oldest {
                self.forget(k);
            }
        }
        let f = self.flows.entry(id).or_insert_with(|| Flow::new(now));
        f.used = now;
        f
    }

    fn forget(&mut self, id: u32) {
        if let Some(f) = self.flows.remove(&id)
            && let Some(d) = f.dec
        {
            self.stats.unrecovered += d.stats().lost;
        }
    }

    /// A protected frame of `flow` was sent: how many repairs to send now.
    pub fn sent(&mut self, flow: u32, seq: u16, frame: &[u8], now: Instant) -> u32 {
        self.stats.protected += 1;
        let f = self.flow(flow, now);
        let enc = f.enc.get_or_insert_with(|| Box::new(Enc::new()));
        let mut due = enc.push(seq, frame);
        f.unrepaired += 1;
        f.last_sent = now;
        let every = if f.lossy {
            REPAIR_EVERY
        } else {
            REPAIR_EVERY_CLEAN
        };
        if due == 0 && now.saturating_since(f.last_repair) >= every {
            due = 1;
        }
        if now < f.hold_until {
            return 0;
        }
        due
    }

    /// When the next tail repair is due, if any.
    pub fn deadline(&self) -> Option<Instant> {
        self.flows
            .values()
            .filter(|f| f.unrepaired > 0 && f.enc.is_some())
            .map(|f| f.last_sent + TAIL_REPAIR)
            .min()
    }

    /// The flows whose tail repairs are due at `now`, into `out`, with how
    /// many: as many as the frames not yet covered call for at the flow's
    /// rate, and one more (a tail repair may be lost too), at most
    /// [`TAIL_REPAIRS`].
    pub fn tails_due(&self, now: Instant, out: &mut Vec<(u32, u32)>) {
        out.extend(self.flows.iter().filter_map(|(&k, f)| {
            let enc = f.enc.as_ref()?;
            if f.unrepaired == 0 || f.last_sent + TAIL_REPAIR > now {
                return None;
            }
            let n = 1 + f.unrepaired * enc.rate() / tresse_adapt::fec::RATE_ONE;
            Some((k, n.min(TAIL_REPAIRS)))
        }));
    }

    /// A frame of `flow` was refused by the paths: hold its repairs.
    pub fn refused(&mut self, flow: u32, now: Instant) {
        if let Some(f) = self.flows.get_mut(&flow) {
            f.hold_until = now + CONGESTED_HOLD;
        }
    }

    /// Write a repair frame of `flow` into `out`.
    pub fn repair(&mut self, flow: u32, now: Instant, out: &mut [u8]) -> Option<usize> {
        let f = self.flows.get_mut(&flow)?;
        let enc = f.enc.as_mut()?;
        let at = encode_repair_header(flow, out)?;
        let n = enc.repair(out.get_mut(at..)?)?;
        f.unrepaired = 0;
        f.last_repair = now;
        self.stats.repairs_tx += 1;
        Some(at + n)
    }

    /// Whether repairs are held for want of spare room on the paths.
    pub fn held(&self, now: Instant) -> bool {
        now < self.hold_until
    }

    /// A repair of `flow` was due but not sent: it is not owed later.
    /// With `no_spare` (the paths have no spare room now), no repair goes
    /// for [`NO_SPARE_HOLD`].
    pub fn skipped(&mut self, flow: u32, now: Instant, no_spare: bool) {
        self.stats.repairs_skipped += 1;
        if no_spare {
            self.hold_until = now + NO_SPARE_HOLD;
        }
        if let Some(f) = self.flows.get_mut(&flow) {
            f.unrepaired = 0;
            f.last_repair = now;
        }
    }

    /// A protected frame of `flow` arrived. `false`: a copy of a frame
    /// already given back, to drop.
    pub fn received(&mut self, flow: u32, seq: u16, frame: &[u8], now: Instant) -> bool {
        let f = self.flow(flow, now);
        let dec = f.dec.get_or_insert_with(|| Box::new(Dec::new()));
        let new = dec.on_frame(seq, frame);
        if !new {
            self.stats.duplicates += 1;
        }
        new
    }

    /// A repair of `flow` arrived.
    pub fn on_repair(&mut self, flow: u32, body: &[u8], now: Instant) {
        self.stats.repairs_rx += 1;
        let f = self.flow(flow, now);
        f.dec
            .get_or_insert_with(|| Box::new(Dec::new()))
            .on_repair(body);
    }

    /// The receiver of `flow` reported what it saw.
    pub fn on_report(&mut self, flow: u32, r: Report) {
        self.stats.reports_rx += 1;
        if let Some(f) = self.flows.get_mut(&flow)
            && let Some(enc) = f.enc.as_mut()
        {
            enc.adapt(r);
            f.lossy = r.loss_permille > 0;
        }
    }

    /// A frame of `flow` that repairs gave back, written into `out`.
    pub fn recovered(&mut self, flow: u32, out: &mut [u8]) -> Option<usize> {
        let dec = self.flows.get_mut(&flow)?.dec.as_mut()?;
        let (_, n) = dec.poll(out)?;
        self.stats.recovered += 1;
        Some(n)
    }

    /// A report frame of `flow`, once enough frames were seen since the
    /// last one.
    pub fn report(&mut self, flow: u32, out: &mut [u8]) -> Option<usize> {
        let dec = self.flows.get_mut(&flow)?.dec.as_mut()?;
        let r = dec.report(REPORT_FRAMES)?;
        let n = encode_report(flow, r, out)?;
        self.stats.reports_tx += 1;
        Some(n)
    }
}
