//! A session: every path between one device and its PoP, the scheduler that
//! spreads traffic over them, and first-copy delivery (BRIEF sections 4, 5).
//!
//! I/O-free and allocation-free: datagrams go out through [`Transmit`], data
//! comes in through [`Deliver`], time is passed in, and every table has a
//! fixed capacity (`P` paths, `H` sent packets and `R` received ranges per path).
//!
//! Scheduling by class (BRIEF section 5):
//! - `CTRL`: control frames for a path travel on that path.
//! - `RT`: duplicated on the two best paths, preferring different carriers;
//!   the receiver delivers the first copy.
//! - `BULK`, with striping (the default, ADR 0009): sent as `STRIPE`, each
//!   packet on the path where it would arrive first among those with room
//!   in their window and a delay close enough to the fastest; the receiver
//!   reorders per lane ([`crate::reorder`]). One flow uses every path.
//! - `BULK` without striping: one path per flow (flow pinning), chosen by
//!   estimated completion time; a flow moves at once when its path becomes
//!   unusable, otherwise only after a flowlet gap.

use core::time::Duration;

use tresse_proto::frame::{Frame, Frames, encode_all};
use tresse_proto::mac::{MacKey, seal};
use tresse_proto::{
    COMPACT_HEADER_LEN, Class, CompactHeader, Flags, Frag, HEADER_LEN, Header, PacketKind,
    PayloadType, seq,
};

use crate::config::PathConfig;
use crate::dedup::Dedup;
use crate::flows::FlowTable;
use crate::packet::{AnyHeader, Dropped, authenticate};
use crate::path::{LOSS_ONE, Need, Path, PathState, Role, RxVerdict, Transition};
use crate::reorder::{Item, Reorder, STRIPE_LANES, lane_of};
use crate::ring::Ring;
use crate::rng::SeededRng;
use crate::time::{Instant, micros};

/// Largest datagram the session builds, header included.
pub const MAX_DATAGRAM: usize = 1500;

/// Loss above which a bulk flow leaves its path for a clearly better one
/// (10 %, in units of 1/[`LOSS_ONE`]).
pub const LOSS_MOVE: u32 = LOSS_ONE / 10;

/// Header MAC keys of a session, one per direction (ADR 0002).
#[derive(Debug, Clone)]
pub struct SessionKeys {
    pub tx: MacKey,
    pub rx: MacKey,
}

/// Session tunables.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionConfig {
    /// A bulk flow idle this long may move to a better path.
    pub flowlet_gap: Duration,
    /// Interactive payloads up to this size use the compact header.
    pub compact_max_payload: usize,
    /// Rate assumed for a path before the peer reports one.
    pub default_rate_kbps: u32,
    /// Spread each bulk flow over every path (ADR 0009); without it, a flow
    /// is pinned to one path.
    pub stripe: bool,
    /// A path whose one-way delay exceeds the fastest one's by more than
    /// this carries no striped packet: the receiver would hold the others
    /// that long.
    pub max_skew: Duration,
    /// Bounds of the time a lane waits for a missing striped packet.
    pub reorder_hold_min: Duration,
    pub reorder_hold_max: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            flowlet_gap: Duration::from_millis(50),
            compact_max_payload: 256,
            default_rate_kbps: 10_000,
            stripe: true,
            max_skew: Duration::from_millis(80),
            reorder_hold_min: Duration::from_millis(5),
            reorder_hold_max: Duration::from_millis(150),
        }
    }
}

/// Where the session sends datagrams. The caller maps `path_id` to a socket
/// and a remote address.
pub trait Transmit {
    fn transmit(&mut self, path_id: u8, datagram: &[u8]);
}

/// A data payload delivered once, in arrival order of first copies.
#[derive(Debug, Clone, Copy)]
pub struct Delivery<'a> {
    pub path_id: u8,
    pub class: Class,
    pub flow_label: u16,
    pub payload_type: PayloadType,
    pub global_seq: u32,
    pub payload: &'a [u8],
}

/// Where the session hands received data.
pub trait Deliver {
    fn deliver(&mut self, d: Delivery<'_>);
}

/// Something the caller may want to know about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    PathAdded(u8),
    Path(Transition),
}

/// Properties of a path known to the caller, used by the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PathMeta {
    /// Mobile network (MCC × 1000 + MNC); 0 if unknown or not cellular.
    pub carrier: u32,
}

/// Errors of session operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionError {
    /// No path may carry anything.
    NoPath,
    /// The path id is unknown.
    UnknownPath,
    /// The path id is already in use.
    PathExists,
    /// All `P` path slots are in use.
    Full,
    /// The payload does not fit in one datagram.
    TooLarge,
    /// Bulk only: the flow's path has no room in its congestion window.
    /// The payload is dropped at the ingress, as a full router queue would;
    /// the inner transport (TCP) slows down.
    Congested,
}

/// Which paths one send used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SendReport {
    pub first: Option<u8>,
    pub duplicate: Option<u8>,
}

/// Where an outgoing payload comes from: caller bytes, or the session's
/// own frame buffer (control packets).
#[derive(Debug, Clone, Copy)]
enum Payload<'a> {
    Bytes(&'a [u8]),
    Frames(usize),
}

#[derive(Debug, Clone)]
struct Slot<const H: usize, const R: usize> {
    path: Path<H, R>,
    meta: PathMeta,
}

/// One session. See the module documentation.
#[derive(Debug)]
pub struct Session<
    const P: usize = 8,
    const H: usize = 1024,
    const R: usize = 32,
    const S: usize = 256,
> {
    id: u32,
    role: Role,
    keys: SessionKeys,
    cfg: SessionConfig,
    path_cfg: PathConfig,
    paths: [Option<Slot<H, R>>; P],
    global_seq: u32,
    /// Next sequence number of each striping lane.
    stripe_seq: [u32; STRIPE_LANES],
    reorder: Reorder<S>,
    dedup: Dedup<64>,
    flows: FlowTable<256>,
    rng: SeededRng,
    events: Ring<Option<Event>, 64>,
    scratch: [u8; MAX_DATAGRAM],
    frames: [u8; MAX_DATAGRAM],
}

impl<const P: usize, const H: usize, const R: usize, const S: usize> Session<P, H, R, S> {
    /// Create a session. `seed` feeds path challenges; it must be secret and
    /// random (the caller owns entropy).
    pub fn new(
        role: Role,
        id: u32,
        keys: SessionKeys,
        seed: [u8; 16],
        path_cfg: PathConfig,
        cfg: SessionConfig,
    ) -> Self {
        Self {
            id,
            role,
            keys,
            cfg,
            path_cfg,
            paths: core::array::from_fn(|_| None),
            global_seq: 0,
            stripe_seq: [0; STRIPE_LANES],
            reorder: Reorder::default(),
            dedup: Dedup::default(),
            flows: FlowTable::default(),
            rng: SeededRng::new(seed),
            events: Ring::default(),
            scratch: [0; MAX_DATAGRAM],
            frames: [0; MAX_DATAGRAM],
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    fn slot(&self, path_id: u8) -> Option<&Slot<H, R>> {
        self.paths.iter().flatten().find(|s| s.path.id() == path_id)
    }

    fn slot_index(&self, path_id: u8) -> Option<usize> {
        self.paths
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.path.id() == path_id))
    }

    /// A path, by id.
    pub fn path(&self, path_id: u8) -> Option<&Path<H, R>> {
        self.slot(path_id).map(|s| &s.path)
    }

    /// Every path.
    pub fn paths(&self) -> impl Iterator<Item = &Path<H, R>> {
        self.paths.iter().flatten().map(|s| &s.path)
    }

    /// Open a path. A closed path's slot is reused.
    pub fn add_path(
        &mut self,
        now: Instant,
        path_id: u8,
        meta: PathMeta,
    ) -> Result<(), SessionError> {
        if let Some(i) = self.slot_index(path_id) {
            let closed = self
                .paths
                .get(i)
                .and_then(|s| s.as_ref())
                .is_some_and(|s| s.path.state() == PathState::Closed);
            if !closed {
                return Err(SessionError::PathExists);
            }
            if let Some(s) = self.paths.get_mut(i) {
                *s = None;
            }
        }
        let free = self
            .paths
            .iter()
            .position(|s| {
                s.as_ref()
                    .is_none_or(|s| s.path.state() == PathState::Closed)
            })
            .ok_or(SessionError::Full)?;
        let challenge = self.rng.bytes8();
        let path = Path::new(path_id, self.role, self.path_cfg.clone(), now, challenge);
        if let Some(s) = self.paths.get_mut(free) {
            *s = Some(Slot { path, meta });
        }
        self.flows.unpin_path(path_id);
        self.events.push(Some(Event::PathAdded(path_id)));
        Ok(())
    }

    /// Close a path at once: its interface went away. Its flows move at
    /// their next packet; its slot can be reused by [`Session::add_path`].
    pub fn close_path(&mut self, now: Instant, path_id: u8) -> Result<(), SessionError> {
        let i = self.slot_index(path_id).ok_or(SessionError::UnknownPath)?;
        let t = match self.paths.get_mut(i) {
            Some(Some(s)) => s.path.close(now),
            _ => None,
        };
        self.note(t);
        Ok(())
    }

    /// Update what the caller knows about a path.
    pub fn set_path_meta(&mut self, path_id: u8, meta: PathMeta) -> Result<(), SessionError> {
        let i = self.slot_index(path_id).ok_or(SessionError::UnknownPath)?;
        if let Some(Some(s)) = self.paths.get_mut(i) {
            s.meta = meta;
        }
        Ok(())
    }

    /// Next event, if any.
    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop().flatten()
    }

    fn note(&mut self, t: Option<Transition>) {
        if let Some(t) = t {
            if t.to != PathState::Active {
                self.flows.unpin_path(t.path_id);
            }
            self.events.push(Some(Event::Path(t)));
        }
    }

    // ----- scheduling -----

    /// Lower is better: smoothed RTT plus variation, inflated by losses.
    fn score(p: &Path<H, R>) -> u64 {
        let srtt = micros(p.rtt().srtt());
        let var = micros(p.rtt().rttvar());
        let loss = srtt.saturating_mul(u64::from(p.loss_q16())) / u64::from(LOSS_ONE);
        srtt.saturating_add(var.saturating_mul(4))
            .saturating_add(loss.saturating_mul(4))
    }

    fn best(&self, class: Class, except: Option<u8>, carrier_not: Option<u32>) -> Option<u8> {
        self.paths
            .iter()
            .flatten()
            .filter(|s| s.path.usable_for(class))
            .filter(|s| Some(s.path.id()) != except)
            .filter(|s| {
                carrier_not.is_none_or(|c| c == 0 || s.meta.carrier == 0 || s.meta.carrier != c)
            })
            .min_by_key(|s| Self::score(&s.path))
            .map(|s| s.path.id())
    }

    /// Best path for `class`, falling back to less demanding classes so a
    /// packet is sent whenever any path is open.
    fn best_with_fallback(&self, class: Class) -> Option<u8> {
        self.best(class, None, None)
            .or_else(|| self.best(Class::Bulk, None, None))
            .or_else(|| self.best(Class::Ctrl, None, None))
    }

    fn pick_rt(&self) -> SendReport {
        let Some(first) = self.best_with_fallback(Class::Rt) else {
            return SendReport::default();
        };
        let carrier = self.slot(first).map(|s| s.meta.carrier);
        let duplicate = self
            .best(Class::Rt, Some(first), carrier)
            .or_else(|| self.best(Class::Rt, Some(first), None))
            .or_else(|| self.best(Class::Bulk, Some(first), None));
        SendReport {
            first: Some(first),
            duplicate,
        }
    }

    /// Estimated time to deliver `bytes` more on a path, in µs.
    fn completion_us(&self, s: &Slot<H, R>, bytes: usize) -> u64 {
        // The measured rate reflects use, not capacity: a path that carried
        // little would look slow forever. Assume at least the default.
        let rate = s
            .path
            .peer_delivery_kbps()
            .max(s.path.bandwidth_kbps())
            .max(self.cfg.default_rate_kbps);
        let queued = s.path.bytes_in_flight().saturating_add(bytes as u64);
        // bits / (kbit/s) = ms; × 1000 = µs.
        let drain = queued.saturating_mul(8_000) / u64::from(rate.max(1));
        // A lossy path delivers less of what it is given: 1 / (1 - loss).
        let kept = u64::from(
            LOSS_ONE
                .saturating_sub(s.path.loss_q16())
                .max(LOSS_ONE / 16),
        );
        let drain = drain.saturating_mul(u64::from(LOSS_ONE)) / kept;
        micros(s.path.rtt().srtt()) / 2 + drain
    }

    /// Whether a bulk flow should leave `pinned` now, whatever the flowlet
    /// gap: it loses more than [`LOSS_MOVE`] and another usable path loses
    /// less than half as much. A lossy path is not silent, so the state
    /// machine keeps it active; this is the rerouting on loss.
    fn should_leave(&self, pinned: &Path<H, R>) -> bool {
        let loss = pinned.loss_q16();
        loss > LOSS_MOVE
            && self.paths.iter().flatten().any(|s| {
                s.path.id() != pinned.id()
                    && s.path.usable_for(Class::Bulk)
                    && s.path.loss_q16() < loss / 2
            })
    }

    fn pick_bulk(&mut self, now: Instant, flow_label: u16, bytes: usize) -> SendReport {
        let none = SendReport {
            first: None,
            duplicate: None,
        };
        if let Some((pinned, last)) = self.flows.get(flow_label) {
            let keep = self.path(pinned).is_some_and(|p| {
                p.usable_for(Class::Bulk)
                    && now.saturating_since(last) < self.cfg.flowlet_gap
                    && !self.should_leave(p)
            });
            if keep {
                if !self.path(pinned).is_some_and(|p| p.has_room(bytes)) {
                    return none; // Congested: dropped, the flow stays.
                }
                self.flows.pin(flow_label, pinned, now);
                return SendReport {
                    first: Some(pinned),
                    duplicate: None,
                };
            }
        }
        let any_usable = self
            .paths
            .iter()
            .flatten()
            .any(|s| s.path.usable_for(Class::Bulk));
        let best = self
            .paths
            .iter()
            .flatten()
            .filter(|s| {
                s.path.usable_for(Class::Bulk)
                    && s.path.has_room(bytes)
                    && !self.should_leave(&s.path)
            })
            .min_by_key(|s| self.completion_us(s, bytes))
            .map(|s| s.path.id());
        let best = match best {
            Some(p) => Some(p),
            // Usable paths, all full: congested.
            None if any_usable => return none,
            // No path fit for bulk: the degraded fallbacks, unpaced.
            None => self.best_with_fallback(Class::Bulk),
        };
        if let Some(p) = best {
            self.flows.pin(flow_label, p, now);
        }
        SendReport {
            first: best,
            duplicate: None,
        }
    }

    /// Path for one striped packet: where it would arrive first, among the
    /// usable paths with room, close enough in delay to the fastest, and
    /// not clearly lossier than another (ADR 0009).
    fn pick_stripe(&self, bytes: usize) -> SendReport {
        let none = SendReport::default();
        let usable = || {
            self.paths
                .iter()
                .flatten()
                .filter(|s| s.path.usable_for(Class::Bulk))
        };
        let Some(fastest) = usable().map(|s| micros(s.path.rtt().srtt()) / 2).min() else {
            // No path fit for bulk: the degraded fallbacks, unpaced.
            return SendReport {
                first: self.best_with_fallback(Class::Bulk),
                duplicate: None,
            };
        };
        let skew = micros(self.cfg.max_skew);
        let first = usable()
            .filter(|s| micros(s.path.rtt().srtt()) / 2 <= fastest.saturating_add(skew))
            .filter(|s| s.path.has_room(bytes) && !self.should_leave(&s.path))
            .min_by_key(|s| self.completion_us(s, bytes))
            .map(|s| s.path.id());
        // Usable paths, all full: congested (empty plan).
        first.map_or(none, |p| SendReport {
            first: Some(p),
            duplicate: None,
        })
    }

    /// How long a lane waits for a missing striped packet: the one-way
    /// delay skew between the usable paths, plus their jitter.
    fn reorder_hold(&self) -> Duration {
        let mut lo = u64::MAX;
        let (mut hi, mut var) = (0u64, 0u64);
        for s in self.paths.iter().flatten() {
            if s.path.usable_for(Class::Bulk) {
                let owd = micros(s.path.rtt().srtt()) / 2;
                lo = lo.min(owd);
                hi = hi.max(owd);
                var = var.max(s.path.owd_var_us());
            }
        }
        let skew = hi.saturating_sub(lo.min(hi));
        let us = skew
            .saturating_add(var.saturating_mul(4))
            .saturating_add(2_000);
        Duration::from_micros(us).clamp(self.cfg.reorder_hold_min, self.cfg.reorder_hold_max)
    }

    /// Give up the reorder gaps that are due.
    fn release_gaps(&mut self, now: Instant, deliver: &mut impl Deliver) {
        if self.reorder.poll_timeout(Duration::ZERO).is_none() {
            return;
        }
        let hold = self.reorder_hold();
        // The closure borrows the paths; the reorder buffer is separate.
        let paths = &self.paths;
        let probe = SentAfter { paths, now };
        self.reorder
            .on_timeout(now, hold, |ts| probe.check(ts), deliver);
    }

    /// Counters of the reorder buffer.
    pub fn reorder_stats(&self) -> crate::reorder::ReorderStats {
        self.reorder.stats()
    }

    // ----- sending -----

    /// Encode and send one packet on `path_id`. Returns false if the path
    /// refused it (closed, or amplification cap).
    #[allow(clippy::too_many_arguments)]
    fn emit(
        &mut self,
        now: Instant,
        path_id: u8,
        kind: PacketKind,
        class: Class,
        flags: Flags,
        flow_label: u16,
        payload_type: PayloadType,
        global_seq: u32,
        payload: Payload<'_>,
        tx: &mut impl Transmit,
    ) -> bool {
        let payload_len = match payload {
            Payload::Bytes(b) => b.len(),
            Payload::Frames(n) => n,
        };
        let Some(i) = self.slot_index(path_id) else {
            return false;
        };
        let compact_ok = kind == PacketKind::Data
            && class == Class::Rt
            && payload_len <= self.cfg.compact_max_payload
            && payload_type.0 <= 0x0F;
        let Some(Some(slot)) = self.paths.get_mut(i) else {
            return false;
        };
        let compact = compact_ok && slot.path.state() == PathState::Active;
        let header_len = if compact {
            COMPACT_HEADER_LEN
        } else {
            HEADER_LEN
        };
        let total = header_len + payload_len;
        if total > MAX_DATAGRAM {
            return false;
        }
        let Ok(path_seq) = slot.path.on_sent(now, total, kind == PacketKind::Data) else {
            return false;
        };
        let header = Header {
            kind,
            flags,
            path_id,
            class,
            session_id: self.id,
            path_seq,
            global_seq,
            ts_tx_us: now.wire_us(),
            flow_label,
            frag: Frag::NONE,
            payload_type,
            mac: 0,
        };
        let out = &mut self.scratch;
        let encoded = if compact {
            CompactHeader::from_header(&header).and_then(|c| c.encode(out).ok())
        } else {
            header.encode(out).ok()
        };
        let src: &[u8] = match payload {
            Payload::Bytes(b) => b,
            Payload::Frames(n) => self.frames.get(..n).unwrap_or(&[]),
        };
        let Some(dst) = encoded.and_then(|_| out.get_mut(header_len..total)) else {
            return false;
        };
        dst.copy_from_slice(src);
        let Some(datagram) = out.get_mut(..total) else {
            return false;
        };
        if seal(&self.keys.tx, datagram).is_err() {
            return false;
        }
        tx.transmit(path_id, datagram);
        true
    }

    /// Send one data payload of `class` for the flow `flow_label`.
    pub fn send(
        &mut self,
        now: Instant,
        class: Class,
        flow_label: u16,
        payload_type: PayloadType,
        payload: &[u8],
        tx: &mut impl Transmit,
    ) -> Result<SendReport, SessionError> {
        if HEADER_LEN + payload.len() > MAX_DATAGRAM {
            return Err(SessionError::TooLarge);
        }
        let stripe = matches!(class, Class::Bulk | Class::Stripe) && self.cfg.stripe;
        let class = if stripe { Class::Stripe } else { class };
        let plan = match class {
            Class::Rt => self.pick_rt(),
            Class::Stripe if stripe => self.pick_stripe(payload.len()),
            Class::Bulk | Class::Stripe => self.pick_bulk(now, flow_label, payload.len()),
            Class::Ctrl => SendReport {
                first: self.best_with_fallback(Class::Ctrl),
                duplicate: None,
            },
        };
        let lane = usize::from(lane_of(flow_label));
        let global_seq = if stripe {
            // The lane's sequence: consumed only if the packet goes out.
            self.stripe_seq.get(lane).copied().unwrap_or(0)
        } else {
            let g = self.global_seq;
            self.global_seq = self.global_seq.wrapping_add(1);
            g
        };
        let mut report = SendReport::default();
        for (copy, path) in [plan.first, plan.duplicate].into_iter().enumerate() {
            let Some(path_id) = path else { continue };
            let flags = if copy == 1 {
                Flags::default().with(Flags::DUPLICATE)
            } else {
                Flags::default()
            };
            let sent = self.emit(
                now,
                path_id,
                PacketKind::Data,
                class,
                flags,
                flow_label,
                payload_type,
                global_seq,
                Payload::Bytes(payload),
                tx,
            );
            if sent {
                if report.first.is_none() {
                    report.first = Some(path_id);
                } else {
                    report.duplicate = Some(path_id);
                }
            }
        }
        if stripe
            && report.first.is_some()
            && let Some(n) = self.stripe_seq.get_mut(lane)
        {
            *n = n.wrapping_add(1);
        }
        if report.first.is_none() {
            let congested = matches!(class, Class::Bulk | Class::Stripe)
                && plan.first.is_none()
                && self
                    .paths
                    .iter()
                    .flatten()
                    .any(|s| s.path.usable_for(Class::Bulk));
            return Err(if congested {
                SessionError::Congested
            } else {
                SessionError::NoPath
            });
        }
        Ok(report)
    }

    /// Send whatever control frames the paths need.
    fn flush(&mut self, now: Instant, tx: &mut impl Transmit) {
        for i in 0..P {
            let Some(Some(slot)) = self.paths.get_mut(i) else {
                continue;
            };
            let path_id = slot.path.id();
            let mut len = 0usize;
            while let Some(need) = slot.path.poll_transmit(now) {
                let frame = match need {
                    Need::Challenge(d) => Frame::PathChallenge(d),
                    Need::Response(d) => Frame::PathResponse(d),
                    Need::Status(s) => Frame::PathStatus(s),
                };
                let Some(dst) = self.frames.get_mut(len..MAX_DATAGRAM - HEADER_LEN) else {
                    break;
                };
                match encode_all(&[frame], dst) {
                    Ok(n) => len += n,
                    Err(_) => break,
                }
            }
            if len == 0 {
                continue;
            }
            let global_seq = self.global_seq;
            self.global_seq = self.global_seq.wrapping_add(1);
            self.emit(
                now,
                path_id,
                PacketKind::Control,
                Class::Ctrl,
                Flags::default(),
                0,
                PayloadType::NONE,
                global_seq,
                Payload::Frames(len),
                tx,
            );
        }
    }

    // ----- receiving -----

    /// Process one datagram. Returns the id of the path it was accepted on.
    pub fn on_datagram(
        &mut self,
        now: Instant,
        bytes: &[u8],
        tx: &mut impl Transmit,
        deliver: &mut impl Deliver,
    ) -> Result<u8, Dropped> {
        let pkt = authenticate(&self.keys.rx, bytes)?;
        if pkt.session_id() != self.id {
            return Err(Dropped::BadMac);
        }
        let path_id = pkt.path_id();
        if self.slot_index(path_id).is_none() {
            if self.role != Role::Responder {
                return Err(Dropped::BadMac);
            }
            // A new path of an authenticated session: open it, capped by the
            // amplification rule until validated.
            self.add_path(now, path_id, PathMeta::default())
                .map_err(|_| Dropped::BadMac)?;
        }
        let i = self.slot_index(path_id).ok_or(Dropped::BadMac)?;
        let Some(Some(slot)) = self.paths.get_mut(i) else {
            return Err(Dropped::BadMac);
        };
        let (verdict, t) = slot.path.on_packet(now, &pkt);
        self.note(t);
        match verdict {
            RxVerdict::Accept { .. } => {}
            RxVerdict::Replay | RxVerdict::Closed => return Err(Dropped::BadMac),
        }

        if pkt.is_control() {
            for frame in Frames::new(pkt.payload()).flatten() {
                self.on_frame(now, path_id, &frame);
            }
            self.flush(now, tx);
            return Ok(path_id);
        }

        let (class, flow_label, payload_type, global_seq, ts_tx) = match pkt.header() {
            AnyHeader::Full(h) => (
                h.class,
                h.flow_label,
                h.payload_type,
                h.global_seq,
                h.ts_tx_us,
            ),
            AnyHeader::Compact(h) => {
                let reference = self.dedup.highest().unwrap_or(0);
                let g = seq::expand(reference, u32::from(h.global_seq16), 16);
                (h.class, h.flow_label, h.payload_type, g, 0)
            }
        };
        if class == Class::Stripe {
            // Its own sequence space: reordered, not deduplicated here.
            let item = Item {
                path_id,
                flow_label,
                payload_type,
                ts_tx,
            };
            self.reorder
                .on_packet(now, global_seq, item, pkt.payload(), deliver);
            self.release_gaps(now, deliver);
        } else if self.dedup.first_time(global_seq) {
            deliver.deliver(Delivery {
                path_id,
                class,
                flow_label,
                payload_type,
                global_seq,
                payload: pkt.payload(),
            });
        }
        // Gaps call for immediate feedback.
        self.flush(now, tx);
        Ok(path_id)
    }

    fn on_frame(&mut self, now: Instant, arrived_on: u8, frame: &Frame<'_>) {
        match *frame {
            Frame::PathChallenge(d) => {
                if let Some(Some(s)) = self
                    .slot_index(arrived_on)
                    .and_then(|i| self.paths.get_mut(i))
                {
                    s.path.on_challenge(d);
                }
            }
            Frame::PathResponse(d) => {
                let t = self
                    .slot_index(arrived_on)
                    .and_then(|i| self.paths.get_mut(i))
                    .and_then(|s| s.as_mut())
                    .and_then(|s| s.path.on_response(now, d).1);
                self.note(t);
            }
            Frame::PathStatus(ref st) => {
                // A status names the path it describes; it may arrive on any path.
                let t = self
                    .slot_index(st.path_id)
                    .and_then(|i| self.paths.get_mut(i))
                    .and_then(|s| s.as_mut())
                    .and_then(|s| s.path.on_status(now, st));
                self.note(t);
            }
            _ => {}
        }
    }

    // ----- time -----

    /// Earliest instant at which [`Session::on_timeout`] has work.
    pub fn poll_timeout(&self, now: Instant) -> Option<Instant> {
        let paths = self
            .paths
            .iter()
            .flatten()
            .filter_map(|s| s.path.poll_timeout(now))
            .min();
        let gaps = self.reorder.poll_timeout(self.reorder_hold());
        match (paths, gaps) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Let time pass: update path states, send due control frames, and
    /// deliver striped packets whose missing predecessors are given up.
    pub fn on_timeout(&mut self, now: Instant, tx: &mut impl Transmit, deliver: &mut impl Deliver) {
        self.release_gaps(now, deliver);
        for i in 0..P {
            let t = self
                .paths
                .get_mut(i)
                .and_then(|s| s.as_mut())
                .and_then(|s| s.path.on_timeout(now));
            self.note(t);
        }
        self.flush(now, tx);
    }
}

/// Borrow of the paths for the reorder buffer's fast release.
///
/// Whether every active path that can carry striped traffic has delivered
/// a packet sent clearly after `ts` (sender's clock): a striped packet sent
/// before `ts` and still missing is then lost, paths being FIFO up to their
/// jitter.
struct SentAfter<'a, const H: usize, const R: usize, const P: usize> {
    paths: &'a [Option<Slot<H, R>>; P],
    now: Instant,
}

impl<const H: usize, const R: usize, const P: usize> SentAfter<'_, H, R, P> {
    fn check(&self, ts: u32) -> bool {
        let mut any = false;
        for s in self.paths.iter().flatten() {
            // Any path that may still carry a packet counts, usable for
            // sending or not: the receiver cannot know which path a
            // missing packet took.
            if s.path.state() == PathState::Closed || !s.path.is_active(self.now) {
                continue;
            }
            any = true;
            let slack = s.path.owd_var_us().saturating_mul(2).saturating_add(1_000);
            let ahead = i64::from(s.path.highest_rx_ts().wrapping_sub(ts) as i32);
            if ahead <= i64::try_from(slack).unwrap_or(i64::MAX) {
                return false;
            }
        }
        any
    }
}
