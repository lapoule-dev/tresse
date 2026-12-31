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
//! - `BULK`: one path per flow (flow pinning), chosen by estimated
//!   completion time; a flow moves at once when its path becomes unusable,
//!   otherwise only after a flowlet gap.
//! - Tagged payloads ([`Session::send_tagged`], class `STRIPE`): reliable
//!   data of the streams layer (ADR 0009). Each one goes on the path where
//!   it would arrive first among those with room in their window; the
//!   caller learns its fate ([`Session::poll_outcome`]) and sends lost ones
//!   again. Order is restored above, by stream offset, not here.

use core::time::Duration;

use tresse_proto::frame::{Frame, Frames, abandon, encode_all};
use tresse_proto::mac::{MacKey, path_key, seal};
use tresse_proto::peek_path_id;
use tresse_proto::{
    COMPACT_HEADER_LEN, Class, CompactHeader, Flags, Frag, HEADER_LEN, Header, PacketKind,
    PayloadType, seq,
};

use crate::clock::PeerClock;
use crate::config::PathConfig;
use crate::dedup::Dedup;
use crate::flows::FlowTable;
use crate::packet::{AnyHeader, Dropped, authenticate};
use crate::path::{LOSS_ONE, Need, Outcome, Path, PathState, Role, RxVerdict, Transition};
use crate::ring::Ring;
use crate::rng::SeededRng;
use crate::stash::{Meta, NoStash, Stash, StashBuf};
use crate::time::{Instant, micros};
use crate::trace::{NO_PATH, Record, Trace, flags, kind, refuse};

/// Largest datagram the session builds, header included.
pub const MAX_DATAGRAM: usize = 1500;
/// Largest control datagram: what every path carries (ADR 0032).
const CONTROL_MAX: usize = crate::pmtu::BASE as usize;
/// Bytes of a probe frame besides its padding: type, length, number.
const PROBE_FRAME: usize = 3 + 2;
/// Largest half of a payload cut in two (ADR 0032): the largest payload
/// is `MAX_DATAGRAM - HEADER_LEN` bytes.
const FRAGMENT_MAX: usize = MAX_DATAGRAM / 2;
/// Payloads being put back together at once.
const REASSEMBLY_SLOTS: usize = 8;

/// One payload received in two fragments, until both are there.
#[derive(Debug, Clone, Copy)]
struct Reassembly {
    global_seq: u32,
    /// Length of each half; 0 while it is missing.
    len: [u16; 2],
    bytes: [u8; 2 * FRAGMENT_MAX],
}

impl Reassembly {
    const EMPTY: Self = Self {
        global_seq: 0,
        len: [0; 2],
        bytes: [0; 2 * FRAGMENT_MAX],
    };
}

/// Loss above which a bulk flow leaves its path for a clearly better one
/// (10 %, in units of 1/[`LOSS_ONE`]).
pub const LOSS_MOVE: u32 = LOSS_ONE / 10;

/// Header MAC keys of a session, one per direction (ADR 0002).
/// Queueing delay above which a path has no spare room for repairs
/// (ADR 0018), microseconds.
pub const SPARE_QUEUE_US: i64 = 10_000;

/// Records the session's trace holds until the caller drains it (4 KiB).
pub const TRACE_RECORDS: usize = 256;
/// Period of the per-path samples of the trace.
pub const TRACE_SAMPLE: Duration = Duration::from_millis(100);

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
    /// Called this much later than the instant `poll_timeout` asked for,
    /// the host was paused (descheduled, loaded): what queued meanwhile is
    /// not a measure of the paths (see `Path::on_host_resume`).
    pub host_late: Duration,
    /// ECF waits for the fastest path only while the oldest striped
    /// payload of the caller's queue is younger than this (ADR 0026).
    pub ecf_patience: Duration,
    /// After a silence of every path at once (most likely the peer, paused,
    /// not every link), the paths still suspect when the first one comes
    /// back are given this long to come back too before what they carried
    /// is given back (see `Path::give_back`).
    pub regroup: Duration,
    /// Unreliable payloads first sent longer ago than this are not sent
    /// again when their path fails or loses them: the sender's transport
    /// has retransmitted them, or given up (ADR 0013, 0034).
    pub reinject_max_age: Duration,
    /// Bytes of data a backup path may carry per minute as probes and
    /// shadow copies while an available path is in service (ADR 0015), so
    /// re-evaluation does not spend a metered allowance.
    pub backup_probe_bytes: u32,
    /// An abandoned path is retired after 3 × the largest smoothed RTT of
    /// the session without news of it, and never sooner than this.
    pub retire_min: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            flowlet_gap: Duration::from_millis(50),
            compact_max_payload: 256,
            default_rate_kbps: 10_000,
            host_late: Duration::from_millis(10),
            ecf_patience: Duration::from_millis(10),
            regroup: Duration::from_millis(10),
            reinject_max_age: Duration::from_millis(250),
            backup_probe_bytes: 64 * 1024,
            retire_min: Duration::from_secs(1),
        }
    }
}

/// What a sent data packet's record carries besides its bytes.
#[derive(Debug, Clone, Copy)]
enum Mark {
    None,
    /// A reliable payload of the streams layer: its fate is reported.
    Tag(u32),
    /// An unreliable payload whose copy is in the stash.
    Stash(u32),
    /// A probe of the path's datagram size: the one packet allowed above
    /// the path's limit (ADR 0032).
    Probe,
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
    /// The peer closed a path with `PATH_ABANDON` (ADR 0015).
    PathAbandoned {
        path_id: u8,
        code: u16,
    },
    /// A closed path's slot was freed; its id can be used again, under a
    /// new generation (ADR 0015).
    PathRetired(u8),
}

/// Times a `PATH_ABANDON` is sent without an answer before giving up.
pub const ABANDON_SENDS: u8 = 8;
/// Shortest wait before sending a `PATH_ABANDON` again.
const ABANDON_MIN_WAIT: Duration = Duration::from_millis(10);

/// How the closing of a path is told to the peer (ADR 0015, point 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Abandon {
    /// Open, or closed without telling the peer.
    Quiet,
    /// Closed here: the peer is told until it answers with its own
    /// `PATH_ABANDON`, at most [`ABANDON_SENDS`] times.
    Telling {
        code: u16,
        sends: u8,
        next: Option<Instant>,
    },
    /// Closed here; the peer answered, or was told enough.
    Told,
    /// Closed by the peer: each of its `PATH_ABANDON` gets one answer.
    ByPeer { answer: bool },
}

/// Properties of a path known to the caller, used by the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PathMeta {
    /// Mobile network (MCC × 1000 + MNC); 0 if unknown or not cellular.
    pub carrier: u32,
    /// Keep this path for backup (metered, capped, low battery): it
    /// carries data only when no available path is in service. The peer
    /// is told with `PATH_PREFERENCE` (ADR 0015).
    pub backup: bool,
}

/// Times a `PATH_PREFERENCE` is sent for one change.
const PREFERENCE_SENDS: u8 = 3;
/// Window of [`SessionConfig::backup_probe_bytes`].
const BACKUP_BUDGET_WINDOW: Duration = Duration::from_secs(60);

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
    abandon: Abandon,
    pref: Preference,
    /// Generation of the path id this slot uses, and the header keys
    /// derived for it (ADR 0015).
    generation: u32,
    tx: MacKey,
    rx: MacKey,
    /// Once abandoned: when the slot is freed if nothing more is heard.
    retire_at: Option<Instant>,
    /// Our `PATH_CREDIT` went out with this path.
    credit_sent: bool,
}

/// Backup status of a path, ours and the peer's (ADR 0015, point 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Preference {
    /// Sequence of our latest `PATH_PREFERENCE` for the path.
    seq: u32,
    /// Copies of it still to send, and when the next is due.
    sends: u8,
    next: Option<Instant>,
    /// The peer keeps the path for backup.
    peer_backup: bool,
    /// Highest sequence seen from the peer.
    peer_seq: Option<u32>,
    /// Data bytes carried as a backup since `budget_since`.
    budget_used: u32,
    budget_since: Option<Instant>,
}

impl<const H: usize, const R: usize> Slot<H, R> {
    /// Kept for backup, by either end: each follows the stricter choice.
    fn backup(&self) -> bool {
        self.meta.backup || self.pref.peer_backup
    }
}

/// Stash size for user-space hosts with memory to spare (ADR 0013): 1 MiB
/// covers the last 150 ms of a session sending 50 Mbit/s, the time it
/// takes to declare a path suspect and get its packets out again.
pub const HOST_STASH: usize = 1 << 20;

/// One session. See the module documentation.
#[derive(Debug)]
///
/// `S` stores the copies of sent payloads kept for reinjection (ADR 0013):
/// none by default; see [`Session::with_stash`].
pub struct Session<
    const P: usize = 8,
    const H: usize = 1024,
    const R: usize = 32,
    S: StashBuf = NoStash,
> {
    id: u32,
    role: Role,
    keys: SessionKeys,
    cfg: SessionConfig,
    path_cfg: PathConfig,
    paths: [Option<Slot<H, R>>; P],
    global_seq: u32,
    dedup: Dedup<64>,
    flows: FlowTable<256>,
    rng: SeededRng,
    events: Ring<Option<Event>, 64>,
    scratch: [u8; MAX_DATAGRAM],
    frames: [u8; MAX_DATAGRAM],
    /// A tagged payload was refused for lack of room or pace: report the
    /// next pace release in `poll_timeout`.
    tagged_waiting: bool,
    /// Instant of the latest call that let time pass or brought a datagram.
    last_entry: Option<Instant>,
    /// No path could carry bulk at the latest check.
    all_down: bool,
    /// Until then, suspect paths keep what they carried: some path just
    /// came back after a silence of all of them.
    regroup_until: Option<Instant>,
    /// Latest instant the paths were told the session carries data.
    data_noted: Option<Instant>,
    /// Copies of unreliable payloads in flight, for reinjection.
    stash: Stash<S>,
    /// Stash handles given back by failed paths, to send again.
    reinject: Ring<u32, H>,
    /// Payloads sent again on another path after theirs failed.
    reinjected: u64,
    /// Payloads sent in two fragments, and received so and put back
    /// together (ADR 0032).
    fragmented: u64,
    reassembled: u64,
    reassembly: [Reassembly; REASSEMBLY_SLOTS],
    reassembly_next: usize,
    /// Generation of each path id: bumped each time a slot using the id
    /// is freed (ADR 0015).
    generations: [u32; 256],
    /// Highest number of open paths the peer accepts (`PATH_CREDIT`).
    peer_credit: Option<u8>,
    /// Some path is kept for backup, by either end: the scheduler checks
    /// the backup rules only then.
    has_backup: bool,
    /// Some `PATH_ABANDON` or `PATH_PREFERENCE` may be due.
    announcing: bool,
    /// Striped bytes waiting in the caller's ingress queue (see
    /// [`Session::set_stripe_backlog`]): ECF's `k`.
    stripe_backlog: u64,
    /// ECF's hysteresis: the last decision was to wait for the fast path.
    ecf_waiting: bool,
    stripe_waited: Duration,
    /// What the session decided and measured, for whoever asks (ADR 0025).
    trace: Trace<TRACE_RECORDS>,
    /// Latest periodic samples and latest refusal recorded.
    trace_sampled: Option<Instant>,
    /// The peer's clock against ours (ADR 0029).
    peer_clock: PeerClock,
    trace_refused: Option<Instant>,
    trace_waited: Option<Instant>,
}

/// A signed quantity of microseconds in the 32 bits of a trace record
/// (two's complement, saturating).
fn clamp_i64(v: i64) -> i32 {
    v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

impl<const P: usize, const H: usize, const R: usize, S: StashBuf + Default> Session<P, H, R, S> {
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
            dedup: Dedup::default(),
            flows: FlowTable::default(),
            rng: SeededRng::new(seed),
            events: Ring::default(),
            scratch: [0; MAX_DATAGRAM],
            frames: [0; MAX_DATAGRAM],
            tagged_waiting: false,
            last_entry: None,
            all_down: false,
            regroup_until: None,
            data_noted: None,
            stash: Stash::new(S::default()),
            reinject: Ring::default(),
            reinjected: 0,
            fragmented: 0,
            reassembled: 0,
            reassembly: [Reassembly::EMPTY; REASSEMBLY_SLOTS],
            reassembly_next: 0,
            generations: [0; 256],
            peer_credit: None,
            has_backup: false,
            stripe_backlog: 0,
            ecf_waiting: false,
            stripe_waited: Duration::ZERO,
            trace: Trace::default(),
            trace_sampled: None,
            peer_clock: PeerClock::new(),
            trace_refused: None,
            trace_waited: None,
            announcing: false,
        }
    }

    /// Keep copies of sent bulk payloads in `buf` (a power of two in size,
    /// [`HOST_STASH`] where memory allows), to send them again on another
    /// path when theirs fails (ADR 0013).
    #[must_use]
    pub fn with_stash(mut self, buf: S) -> Self {
        self.stash = Stash::new(buf);
        self
    }

    /// Unreliable payloads sent again on another path after theirs failed
    /// (ADR 0013).
    pub fn reinjected(&self) -> u64 {
        self.reinjected
    }

    /// Payloads sent in two fragments because their path carries no
    /// more, and payloads received so and put back together (ADR 0032).
    pub fn fragmented(&self) -> (u64, u64) {
        (self.fragmented, self.reassembled)
    }

    /// Largest payload every open path carries whole: what a sender that
    /// can choose its size (the streams) should not exceed.
    pub fn payload_limit(&self) -> usize {
        self.paths
            .iter()
            .flatten()
            .filter(|s| s.path.state() != PathState::Closed)
            .map(|s| s.path.mtu())
            .min()
            .unwrap_or(CONTROL_MAX)
            .saturating_sub(HEADER_LEN)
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
        let closed = |s: &Option<Slot<H, R>>| {
            s.as_ref()
                .is_some_and(|s| s.path.state() == PathState::Closed)
        };
        if let Some(i) = self.slot_index(path_id) {
            let slot = self.paths.get(i).and_then(|s| s.as_ref());
            // An abandoned id is used again only once retired: a late
            // PATH_ABANDON naming it would close the new opening.
            if !self.paths.get(i).is_some_and(closed) || slot.is_some_and(|s| s.retire_at.is_some())
            {
                return Err(SessionError::PathExists);
            }
            // Closed without telling (silence): free it now. The new
            // opening uses the next generation, which the peer recognises
            // from its first packet.
            self.free_slot(i);
        }
        if let Some(credit) = self.peer_credit {
            let open = self
                .paths
                .iter()
                .filter(|s| s.is_some() && !closed(s))
                .count();
            if open >= usize::from(credit) {
                return Err(SessionError::Full);
            }
        }
        let free = self
            .paths
            .iter()
            .position(Option::is_none)
            .or_else(|| self.paths.iter().position(closed))
            .ok_or(SessionError::Full)?;
        self.free_slot(free);
        let generation = self
            .generations
            .get(usize::from(path_id))
            .copied()
            .unwrap_or(0);
        let challenge = self.rng.bytes8();
        let path = Path::new(path_id, self.role, self.path_cfg.clone(), now, challenge);
        let tx = path_key(&self.keys.tx, path_id, generation);
        let rx = path_key(&self.keys.rx, path_id, generation);
        if let Some(s) = self.paths.get_mut(free) {
            *s = Some(Slot {
                path,
                meta,
                abandon: Abandon::Quiet,
                pref: Preference {
                    sends: if meta.backup { PREFERENCE_SENDS } else { 0 },
                    ..Preference::default()
                },
                generation,
                tx,
                rx,
                retire_at: None,
                credit_sent: false,
            });
        }
        self.flows.unpin_path(path_id);
        self.events.push(Some(Event::PathAdded(path_id)));
        self.announcing |= meta.backup;
        self.note_backups();
        Ok(())
    }

    /// Free a slot, if used: its path id moves to the next generation, so
    /// nothing sent under the old one is accepted again (ADR 0015).
    fn free_slot(&mut self, i: usize) {
        let Some(slot) = self.paths.get_mut(i).and_then(Option::take) else {
            return;
        };
        let id = slot.path.id();
        if let Some(g) = self.generations.get_mut(usize::from(id)) {
            *g = slot.generation.wrapping_add(1);
        }
        self.flows.unpin_path(id);
        self.events.push(Some(Event::PathRetired(id)));
        self.note_backups();
    }

    /// Delay before an abandoned path is retired: 3 × the largest smoothed
    /// RTT of the paths in use, at least `retire_min`.
    fn retire_delay(&self) -> Duration {
        let largest = self
            .paths
            .iter()
            .flatten()
            .filter(|s| s.path.state() != PathState::Closed)
            .map(|s| s.path.rtt().srtt())
            .max()
            .unwrap_or(Duration::ZERO);
        (largest * 3).max(self.cfg.retire_min)
    }

    /// Free the abandoned paths nothing was heard of for one retirement
    /// delay, once the peer was told.
    fn retire(&mut self, now: Instant) {
        for i in 0..P {
            let due = self.paths.get(i).and_then(|s| s.as_ref()).is_some_and(|s| {
                // Outcomes of its tagged payloads are polled first.
                !matches!(s.abandon, Abandon::Telling { .. })
                    && s.retire_at.is_some_and(|t| t <= now)
                    && !s.path.has_outcomes()
            });
            if due {
                self.free_slot(i);
            }
        }
    }

    /// Close a path at once: its interface went away. Its flows move at
    /// their next packet; its slot can be reused by [`Session::add_path`].
    /// The peer is told with `PATH_ABANDON` on the other paths.
    pub fn close_path(&mut self, now: Instant, path_id: u8) -> Result<(), SessionError> {
        self.abandon_path(now, path_id, abandon::INTERFACE_GONE)
    }

    /// Close a path at once and tell the peer why (`code`, ADR 0015), on
    /// the paths still in service, until it answers.
    pub fn abandon_path(
        &mut self,
        now: Instant,
        path_id: u8,
        code: u16,
    ) -> Result<(), SessionError> {
        let i = self.slot_index(path_id).ok_or(SessionError::UnknownPath)?;
        // Already abandoned: asking again must not postpone its retirement.
        if let Some(Some(s)) = self.paths.get(i)
            && s.path.state() == PathState::Closed
            && s.retire_at.is_some()
        {
            return Ok(());
        }
        let t = match self.paths.get_mut(i) {
            Some(Some(s)) => {
                let t = s.path.close(now);
                if t.is_some() {
                    s.abandon = Abandon::Telling {
                        code,
                        sends: 0,
                        next: None,
                    };
                }
                t
            }
            _ => None,
        };
        let at = now + self.retire_delay();
        if let Some(Some(s)) = self.paths.get_mut(i) {
            s.retire_at = Some(at);
        }
        self.announcing = true;
        self.note(t);
        Ok(())
    }

    /// Update what the caller knows about a path.
    pub fn set_path_meta(&mut self, path_id: u8, meta: PathMeta) -> Result<(), SessionError> {
        let i = self.slot_index(path_id).ok_or(SessionError::UnknownPath)?;
        if let Some(Some(s)) = self.paths.get_mut(i) {
            if s.meta.backup != meta.backup {
                s.pref.seq = s.pref.seq.wrapping_add(1);
                s.pref.sends = PREFERENCE_SENDS;
                s.pref.next = None;
            }
            s.meta = meta;
        }
        self.announcing = true;
        self.note_backups();
        Ok(())
    }

    /// Next event, if any.
    /// Record the trace kinds whose bit is set in `mask`
    /// ([`crate::trace::kind::bit`]); 0, the default, records nothing.
    pub fn set_trace_mask(&mut self, mask: u32) {
        self.trace.set_mask(mask);
    }

    /// The oldest trace record not yet taken.
    pub fn poll_trace(&mut self) -> Option<Record> {
        self.trace.pop()
    }

    /// Trace records lost because the caller did not take them in time.
    pub fn trace_overwritten(&self) -> u64 {
        self.trace.overwritten()
    }

    /// The periodic records of every path, when they are due.
    fn trace_samples(&mut self, now: Instant) {
        if !self.trace.wants_any(kind::SAMPLES)
            || self
                .trace_sampled
                .is_some_and(|t| now.saturating_since(t) < TRACE_SAMPLE)
        {
            return;
        }
        self.trace_sampled = Some(now);
        for i in 0..P {
            let Some(s) = self.paths.get(i).and_then(|s| s.as_ref()) else {
                continue;
            };
            let p = &s.path;
            let mut a = (p.state() as u16) << flags::STATE_SHIFT;
            for (on, bit) in [
                (p.in_startup(), flags::STARTUP),
                (self.in_service(s, Class::Stripe), flags::IN_SERVICE),
                (
                    p.bytes_in_flight().saturating_add(MAX_DATAGRAM as u64) <= p.stripe_window(),
                    flags::WINDOW,
                ),
                (p.stripe_queue_clear(now), flags::QUEUE_CLEAR),
                (p.pacing_ready(now), flags::PACE_READY),
            ] {
                if on {
                    a |= bit;
                }
            }
            let id = p.id();
            let sat = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
            let records = [
                (
                    kind::PATH_SAMPLE,
                    a,
                    p.bandwidth_kbps(),
                    sat(p.bytes_in_flight()),
                ),
                (
                    kind::PATH_RTT,
                    (p.loss_q16() >> 4).min(u32::from(u16::MAX)) as u16,
                    sat(micros(p.rtt().srtt())),
                    sat(micros(p.rtt().rttvar())),
                ),
                (
                    kind::PATH_DELAY,
                    0,
                    clamp_i64(p.queue_delay_us()) as u32,
                    clamp_i64(p.relative_delay_us()) as u32,
                ),
                (
                    kind::PATH_PACE,
                    0,
                    sat(p.stripe_window()),
                    p.pacing_rate_kbps(),
                ),
            ];
            for (k, a, b, c) in records {
                self.trace.push(now, k, id, a, b, c);
            }
        }
    }

    /// What the exchanges say of the peer's clock (ADR 0029).
    pub fn peer_clock(&self) -> &PeerClock {
        &self.peer_clock
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop().flatten()
    }

    fn note(&mut self, t: Option<Transition>) {
        if let Some(t) = t {
            if t.to != PathState::Active {
                self.flows.unpin_path(t.path_id);
            }
            if self.trace.wants(kind::PATH_STATE) {
                let (queue, threshold) = self
                    .path(t.path_id)
                    .map_or((0, 0), |p| (p.queue_delay_us(), p.delay_threshold_us()));
                let a = t.from as u16 | (t.to as u16) << 4;
                self.trace.push(
                    t.at,
                    kind::PATH_STATE,
                    t.path_id,
                    a,
                    clamp_i64(queue) as u32,
                    clamp_i64(threshold) as u32,
                );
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

    /// Recompute [`Session::has_backup`] after a change of preference.
    fn note_backups(&mut self) {
        self.has_backup = self.paths.iter().flatten().any(Slot::backup);
    }

    /// Whether an available path (not kept for backup) can carry `class`.
    fn available_in_service(&self, class: Class) -> bool {
        self.paths
            .iter()
            .flatten()
            .any(|s| !s.backup() && s.path.usable_for(class))
    }

    /// Whether `s` may carry `class` now: fit for it, and not kept for
    /// backup while an available path can carry it (ADR 0015).
    fn in_service(&self, s: &Slot<H, R>, class: Class) -> bool {
        s.path.usable_for(class)
            && (!self.has_backup || !s.backup() || !self.available_in_service(class))
    }

    /// Whether `s` may carry `bytes` of probe or shadow copy at `now`: a
    /// backup path only within its budget while an available path works.
    fn may_probe(&self, now: Instant, s: &Slot<H, R>, bytes: usize) -> bool {
        if !self.has_backup || !s.backup() || !self.available_in_service(Class::Bulk) {
            return true;
        }
        let used = match s.pref.budget_since {
            Some(t) if now.saturating_since(t) < BACKUP_BUDGET_WINDOW => s.pref.budget_used,
            _ => 0,
        };
        u64::from(used) + bytes as u64 <= u64::from(self.cfg.backup_probe_bytes)
    }

    fn best(&self, class: Class, except: Option<u8>, carrier_not: Option<u32>) -> Option<u8> {
        self.paths
            .iter()
            .flatten()
            .filter(|s| self.in_service(s, class))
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
            .or_else(|| self.best(Class::Bulk, Some(first), None))
            .or_else(|| self.backup_duplicate(first));
        SendReport {
            first: Some(first),
            duplicate,
        }
    }

    /// A backup path for an interactive duplicate, when fewer than two
    /// available paths are in service (ADR 0015).
    fn backup_duplicate(&self, first: u8) -> Option<u8> {
        if !self.has_backup {
            return None;
        }
        let available = self
            .paths
            .iter()
            .flatten()
            .filter(|s| !s.backup() && s.path.usable_for(Class::Rt))
            .count();
        if available >= 2 {
            return None;
        }
        self.paths
            .iter()
            .flatten()
            .filter(|s| s.backup() && s.path.id() != first && s.path.usable_for(Class::Rt))
            .min_by_key(|s| Self::score(&s.path))
            .map(|s| s.path.id())
    }

    /// Estimated time to deliver `bytes` more on a path, in µs.
    fn completion_us(&self, s: &Slot<H, R>, bytes: usize) -> u64 {
        // The rate the peer reports follows what was sent on the path; the
        // windowed maximum keeps a path that got little traffic from looking
        // slow forever.
        let rate = match Self::measured_kbps(s) {
            0 => self.cfg.default_rate_kbps,
            r => r,
        };
        self.completion_at(s, bytes, rate)
    }

    fn measured_kbps(s: &Slot<H, R>) -> u32 {
        s.path.peer_delivery_kbps().max(s.path.bandwidth_kbps())
    }

    /// Like [`Session::completion_us`] for a striped payload. A path that
    /// shows no queue delivered all it was given: its measured rate says
    /// how much it got, not how much it can carry, and judged on it a path
    /// that got little would stay unused while another overflows. Such a
    /// path is credited at least `default_rate_kbps`; once it queues, its
    /// measured rate holds.
    fn stripe_cost_us(&self, s: &Slot<H, R>, bytes: usize) -> u64 {
        let rtt = s.path.rtt();
        let queueing = match (rtt.latest(), rtt.min()) {
            (Some(last), Some(min)) => {
                last.saturating_sub(min) > (min / 4).max(Duration::from_millis(5))
            }
            _ => false,
        };
        let measured = Self::measured_kbps(s);
        let rate = if queueing && measured > 0 {
            measured
        } else {
            measured.max(self.cfg.default_rate_kbps)
        };
        self.completion_at(s, bytes, rate)
    }

    fn completion_at(&self, s: &Slot<H, R>, bytes: usize, rate: u32) -> u64 {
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
                    && self.in_service(s, Class::Bulk)
                    && s.path.loss_q16() < loss / 2
            })
    }

    fn pick_bulk(&mut self, now: Instant, flow_label: u16, bytes: usize) -> SendReport {
        let none = SendReport {
            first: None,
            duplicate: None,
        };
        if let Some((pinned, last)) = self.flows.get(flow_label) {
            let keep = self.slot(pinned).is_some_and(|s| {
                self.in_service(s, Class::Bulk)
                    && now.saturating_since(last) < self.cfg.flowlet_gap
                    && !self.should_leave(&s.path)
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
                self.in_service(s, Class::Bulk)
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

    /// Path for one striped payload (a relayed flow spread over every path,
    /// ADR 0016): where it would arrive first among the paths with room in
    /// their window and their pace (BBR: the pace first, the window as a
    /// bound), each payload on its own. Paths back in service carry their
    /// probe like tagged payloads do, so they are re-evaluated with real
    /// data. Without room, nothing: the caller's ingress queue keeps the
    /// payload (ADR 0021).
    ///
    /// With a backlog in that queue, ECF (Lim et al., CoNEXT 2017, §4,
    /// Algorithm 1): when the fastest path is full and a slower one has
    /// room, waiting for the fast one is better if `n · RTT_f < (1 +
    /// waiting · β)(RTT_s + δ)`, `n = 1 + k / W_f`, and the backlog would
    /// still take the slow path at least `2 RTT_f + δ` (`k / W_s · RTT_s`);
    /// `δ` is the larger RTT variation, `β = 1/4`. Without a backlog
    /// (`k = 0`), the slow path is used: nothing is gained by waiting.
    fn pick_stripe(&mut self, now: Instant, bytes: usize) -> SendReport {
        let any_usable = self
            .paths
            .iter()
            .flatten()
            .any(|s| s.path.usable_for(Class::Stripe));
        let best = self
            .paths
            .iter()
            .flatten()
            .filter(|s| {
                (self.in_service(s, Class::Stripe)
                    && s.path.has_stripe_room(now, bytes)
                    && s.path.pacing_ready(now))
                    || (s.path.can_probe(bytes) && self.may_probe(now, s, bytes))
            })
            .min_by_key(|s| self.stripe_cost_us(s, bytes))
            .map(|s| s.path.id());
        let best = match best {
            Some(id) if self.stripe_backlog > 0 => self.ecf(now, id),
            other => other,
        };
        let first = match best {
            Some(p) => Some(p),
            None if any_usable => None,
            None => self.best_with_fallback(Class::Bulk),
        };
        SendReport {
            first,
            duplicate: None,
        }
    }

    /// ECF's decision for the path `slow` the scheduler would use (see
    /// [`Session::pick_stripe`]): `slow`, or nothing to wait for the
    /// fastest path.
    fn ecf(&mut self, now: Instant, slow: u8) -> Option<u8> {
        let fast = self
            .paths
            .iter()
            .flatten()
            .filter(|s| self.in_service(s, Class::Stripe))
            .min_by_key(|s| s.path.rtt().srtt())
            .map(|s| &s.path)?;
        let s = self.path(slow)?;
        // ECF weighs a backlog that the fast path will finish. A flow
        // that offers more than the fast path carries has no such end:
        // what waits only grows older, until the ingress queue drops it.
        // A payload that has waited `ecf_patience` shows the fast path is
        // not keeping up: take the path that is free.
        if fast.id() == slow || self.stripe_waited >= self.cfg.ecf_patience {
            self.ecf_waiting = false;
            return Some(slow);
        }
        let (rtt_f, rtt_s) = (micros(fast.rtt().srtt()), micros(s.rtt().srtt()));
        let delta = micros(fast.rtt().rttvar().max(s.rtt().rttvar()));
        let (w_f, w_s) = (fast.stripe_window().max(1), s.stripe_window().max(1));
        let k = self.stripe_backlog;
        // n · RTT_f < (1 + waiting · β)(RTT_s + δ), times 4 · W_f.
        let lhs = w_f
            .saturating_add(k)
            .saturating_mul(rtt_f)
            .saturating_mul(4);
        let beta = if self.ecf_waiting { 5 } else { 4 };
        let rhs = rtt_s
            .saturating_add(delta)
            .saturating_mul(beta)
            .saturating_mul(w_f);
        if lhs < rhs {
            // k / W_s · RTT_s ≥ 2 RTT_f + δ, times W_s.
            let wait = k.saturating_mul(rtt_s)
                >= rtt_f
                    .saturating_mul(2)
                    .saturating_add(delta)
                    .saturating_mul(w_s);
            if wait {
                self.ecf_waiting = true;
                let (fast, backlog) = (u16::from(fast.id()), k);
                // At most one record a millisecond, as for refusals: the
                // caller asks again for every payload of its queue.
                if self
                    .trace_waited
                    .is_some_and(|t| now.saturating_since(t) < Duration::from_millis(1))
                {
                    return None;
                }
                self.trace_waited = Some(now);
                self.trace.push(
                    now,
                    kind::ECF_WAIT,
                    slow,
                    fast,
                    u32::try_from(backlog).unwrap_or(u32::MAX),
                    u32::try_from(rtt_s.saturating_sub(rtt_f)).unwrap_or(u32::MAX),
                );
                return None;
            }
            return Some(slow);
        }
        self.ecf_waiting = false;
        Some(slow)
    }

    /// When a path's pace next lets a striped payload go, if one holds it
    /// now: the caller's ingress queue is tried again then.
    pub fn stripe_release(&self, now: Instant) -> Option<Instant> {
        self.paths
            .iter()
            .flatten()
            .filter(|s| self.in_service(s, Class::Stripe))
            .filter_map(|s| s.path.pacing_release(now))
            .min()
    }

    /// Striped bytes waiting in the caller's ingress queue, for ECF (see
    /// [`Session::pick_stripe`]). The caller sets it before sending from
    /// that queue, and to zero when it is empty.
    pub fn set_stripe_backlog(&mut self, bytes: u64) {
        self.stripe_backlog = bytes;
    }

    /// How long the oldest striped payload has waited in the caller's
    /// ingress queue (see `SessionConfig::ecf_patience`).
    pub fn set_stripe_waited(&mut self, waited: Duration) {
        self.stripe_waited = waited;
    }

    /// Whether a striped payload of `len` bytes would be sent now. If not,
    /// the paths held the sender: their next samples measure the links,
    /// not its demand (BBRv3 §4.1.2), as when a payload is dropped.
    pub fn stripe_ready(&mut self, now: Instant, len: usize) -> bool {
        let ready = self.pick_stripe(now, len).first.is_some();
        if !ready {
            self.note_stripe_held(now, len);
        }
        ready
    }

    /// Path for a tagged payload: where it would arrive first, among the
    /// paths fit for bulk with room in their window, their pace and their
    /// history.
    fn pick_tagged(&self, now: Instant, bytes: usize) -> Result<u8, SessionError> {
        let usable = |s: &&Slot<H, R>| self.in_service(s, Class::Bulk);
        let any_usable = self.paths.iter().flatten().any(|s| usable(&s));
        let candidates = self.paths.iter().flatten().filter(|s| {
            // No `should_leave` here: losses of tagged payloads are
            // repaired, so a lossy path still adds capacity; the loss factor
            // of `completion_us` already weighs it down, and a path left
            // idle would keep a stale loss estimate forever. Paths back in
            // service carry a small probe of real data, so they are
            // re-evaluated at once, whatever the others do.
            let room = (usable(s) && s.path.has_tagged_room(bytes) && s.path.pacing_ready(now))
                || (s.path.can_probe(bytes) && self.may_probe(now, s, bytes))
                || (!any_usable && s.path.can_rescue(bytes));
            // Whole: a reliable payload is not cut in two (ADR 0032).
            room && s.path.has_tag_room() && s.path.mtu() >= bytes
        });
        if let Some(best) = candidates
            .min_by_key(|s| self.completion_us(s, bytes))
            .map(|s| s.path.id())
        {
            return Ok(best);
        }
        let warming = self
            .paths
            .iter()
            .flatten()
            .any(|s| s.path.can_probe(0) || (!any_usable && s.path.can_rescue(0)));
        if any_usable || warming {
            Err(SessionError::Congested)
        } else {
            Err(SessionError::NoPath)
        }
    }

    /// A second path for an urgent tagged payload sent on `primary`: the
    /// earliest arrival among the other paths with room, pace ignored (one
    /// packet).
    fn pick_urgent_copy(&self, primary: u8, bytes: usize) -> Option<u8> {
        self.paths
            .iter()
            .flatten()
            .filter(|s| s.path.id() != primary)
            .filter(|s| {
                self.in_service(s, Class::Bulk)
                    && s.path.has_tagged_room(bytes)
                    && s.path.can_send(bytes)
            })
            .min_by_key(|s| self.completion_us(s, bytes))
            .map(|s| s.path.id())
    }

    /// A path to carry a shadow copy of a tagged payload sent on `primary`.
    fn pick_shadow(&self, now: Instant, primary: u8, bytes: usize) -> Option<u8> {
        self.paths
            .iter()
            .flatten()
            .filter(|s| {
                s.path.id() != primary && s.path.can_shadow(bytes) && self.may_probe(now, s, bytes)
            })
            .min_by_key(|s| s.path.bytes_in_flight())
            .map(|s| s.path.id())
    }

    // ----- sending -----

    /// Encode and send one payload on `path_id`, in two fragments when
    /// it is larger than the path carries (ADR 0032). Returns false if
    /// the path refused it (closed, amplification cap, too large).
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
        mark: Mark,
        tx: &mut impl Transmit,
    ) -> bool {
        // The common case first, with no more work than before a path
        // had a limit: whole, in one datagram.
        if self.emit_whole(
            now,
            path_id,
            kind,
            class,
            flags,
            flow_label,
            payload_type,
            global_seq,
            payload,
            mark,
            Frag::NONE,
            tx,
        ) {
            return true;
        }
        let limit = self.path(path_id).map_or(0, Path::mtu);
        let bytes = match payload {
            Payload::Bytes(b) if kind == PacketKind::Data && HEADER_LEN + b.len() > limit => b,
            _ => return false,
        };
        // A reliable payload is not cut: its one tag has one fate, and the
        // streams size their payloads to `payload_limit`.
        let cut = bytes.len().div_ceil(2);
        if matches!(mark, Mark::Tag(_)) || cut > FRAGMENT_MAX || HEADER_LEN + cut > limit {
            return false;
        }
        let (first, second) = bytes.split_at(cut);
        let (Ok(head), Ok(tail)) = (Frag::new(0, true), Frag::new(1, false)) else {
            return false;
        };
        // Neither half is kept for reinjection: half a payload sent again
        // alone is of no use.
        let mut sent = true;
        for (half, frag) in [(first, head), (second, tail)] {
            sent = sent
                && self.emit_one(
                    now,
                    path_id,
                    kind,
                    class,
                    flags,
                    flow_label,
                    payload_type,
                    global_seq,
                    Payload::Bytes(half),
                    Mark::None,
                    frag,
                    tx,
                );
        }
        if sent {
            self.fragmented = self.fragmented.saturating_add(1);
        }
        sent
    }

    /// [`Session::emit_whole`] for the rare callers (halves of a cut
    /// payload, probes): one shared copy rather than one inlined each.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn emit_one(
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
        mark: Mark,
        frag: Frag,
        tx: &mut impl Transmit,
    ) -> bool {
        self.emit_whole(
            now,
            path_id,
            kind,
            class,
            flags,
            flow_label,
            payload_type,
            global_seq,
            payload,
            mark,
            frag,
            tx,
        )
    }

    /// Encode and send one packet on `path_id`. Inlined in
    /// [`Session::emit`], the path of every packet.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn emit_whole(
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
        mark: Mark,
        frag: Frag,
        tx: &mut impl Transmit,
    ) -> bool {
        let payload_len = match payload {
            Payload::Bytes(b) => b.len(),
            Payload::Frames(n) => n,
        };
        let Some(i) = self.slot_index(path_id) else {
            return false;
        };
        // Data on a backup path while an available one works counts against
        // its probe budget.
        let charge = kind == PacketKind::Data
            && self.has_backup
            && self
                .paths
                .get(i)
                .and_then(|s| s.as_ref())
                .is_some_and(|s| s.backup())
            && self.available_in_service(Class::Bulk);
        let compact_ok = kind == PacketKind::Data
            && class == Class::Rt
            && payload_len <= self.cfg.compact_max_payload
            && payload_type.0 <= 0x0F
            && frag == Frag::NONE;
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
        let probe = matches!(mark, Mark::Probe);
        if total > MAX_DATAGRAM || (!probe && total > slot.path.mtu()) {
            return false;
        }
        let recorded = match mark {
            Mark::Probe => slot.path.on_sent_probe(now, total),
            Mark::Tag(tag) => slot.path.on_sent_tagged(now, total, tag),
            Mark::Stash(h) => slot.path.on_sent_stashed(now, total, h, class == Class::Rt),
            Mark::None => slot.path.on_sent(now, total, kind == PacketKind::Data),
        };
        let Ok(path_seq) = recorded else {
            return false;
        };
        if kind == PacketKind::Data && class == Class::Stripe && !matches!(mark, Mark::Tag(_)) {
            slot.path.pace_stripe(now, total);
        }
        if charge {
            let b = &mut slot.pref;
            if b.budget_since
                .is_none_or(|t| now.saturating_since(t) >= BACKUP_BUDGET_WINDOW)
            {
                b.budget_since = Some(now);
                b.budget_used = 0;
            }
            b.budget_used = b
                .budget_used
                .saturating_add(u32::try_from(total).unwrap_or(u32::MAX));
        }
        if kind == PacketKind::Data {
            self.note_data(now);
        }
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
            frag,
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
        let Some(Some(slot)) = self.paths.get(i) else {
            return false;
        };
        if seal(&slot.tx, datagram).is_err() {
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
        let plan = match class {
            Class::Rt => self.pick_rt(),
            Class::Bulk => self.pick_bulk(now, flow_label, payload.len()),
            Class::Stripe => self.pick_stripe(now, payload.len()),
            Class::Ctrl => SendReport {
                first: self.best_with_fallback(Class::Ctrl),
                duplicate: None,
            },
        };
        if class == Class::Stripe && plan.first.is_none() {
            // Dropped at the ingress for want of room: the flow is not
            // application-limited, the samples of the paths that refused
            // it measure their links.
            self.note_stripe_held(now, payload.len());
        }
        let global_seq = self.global_seq;
        self.global_seq = self.global_seq.wrapping_add(1);
        // Kept to be sent again if its path fails or, for interactive
        // traffic, loses it (ADR 0013, 0034). An interactive payload that
        // leaves on two paths is not: its copy is the faster repair.
        let keep = match class {
            Class::Bulk | Class::Stripe => true,
            Class::Rt => plan.duplicate.is_none(),
            Class::Ctrl => false,
        };
        let mark = if keep && plan.first.is_some() {
            let meta = Meta {
                class,
                flow_label,
                payload_type,
                global_seq,
                sent_us: now.wire_us(),
            };
            self.stash
                .push(meta, payload)
                .map_or(Mark::None, Mark::Stash)
        } else {
            Mark::None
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
                if copy == 0 { mark } else { Mark::None },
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
        if report.first.is_none() {
            let congested = matches!(class, Class::Bulk | Class::Stripe)
                && plan.first.is_none()
                && self
                    .paths
                    .iter()
                    .flatten()
                    .any(|s| s.path.usable_for(class));
            return Err(if congested {
                SessionError::Congested
            } else {
                SessionError::NoPath
            });
        }
        Ok(report)
    }

    /// Send one reliable payload of the streams layer (ADR 0009). Its fate
    /// comes back through [`Session::poll_outcome`] under `tag`: acknowledged,
    /// or lost (also when its path goes out of service) and to be sent again
    /// by the caller, which may well land on another path. Returns the path
    /// used. `Congested`: every usable path's window is full, try again
    /// after outcomes; `NoPath`: nothing usable, hold the data (the stream
    /// freezes, BRIEF 4c).
    pub fn send_tagged(
        &mut self,
        now: Instant,
        flow_label: u16,
        payload_type: PayloadType,
        payload: &[u8],
        tag: u32,
        tx: &mut impl Transmit,
    ) -> Result<u8, SessionError> {
        self.send_tagged_with(now, flow_label, payload_type, payload, tag, false, tx)
    }

    /// As [`Session::send_tagged`], for a payload that blocks the receiver
    /// (a stream's head being resent): a copy also goes on the next best
    /// path with room, so one more loss does not cost another round trip.
    /// The copy is untagged; the receiver keeps the first by `global_seq`.
    pub fn send_tagged_urgent(
        &mut self,
        now: Instant,
        flow_label: u16,
        payload_type: PayloadType,
        payload: &[u8],
        tag: u32,
        tx: &mut impl Transmit,
    ) -> Result<u8, SessionError> {
        self.send_tagged_with(now, flow_label, payload_type, payload, tag, true, tx)
    }

    #[allow(clippy::too_many_arguments)]
    fn send_tagged_with(
        &mut self,
        now: Instant,
        flow_label: u16,
        payload_type: PayloadType,
        payload: &[u8],
        tag: u32,
        urgent: bool,
        tx: &mut impl Transmit,
    ) -> Result<u8, SessionError> {
        if HEADER_LEN + payload.len() > MAX_DATAGRAM {
            return Err(SessionError::TooLarge);
        }
        let path_id = match self.pick_tagged(now, HEADER_LEN + payload.len()) {
            Ok(p) => p,
            Err(SessionError::Congested) => {
                // Demand beyond what every path allows: the paths' rounds
                // now measure the links, and the caller wants to be woken
                // when a pace releases.
                self.note_congested(now);
                return Err(SessionError::Congested);
            }
            Err(e) => return Err(e),
        };
        let global_seq = self.global_seq;
        self.global_seq = self.global_seq.wrapping_add(1);
        let sent = self.emit(
            now,
            path_id,
            PacketKind::Data,
            Class::Stripe,
            Flags::default(),
            flow_label,
            payload_type,
            global_seq,
            Payload::Bytes(payload),
            Mark::Tag(tag),
            tx,
        );
        if !sent {
            return Err(SessionError::NoPath);
        }
        // Re-evaluation: a path warming up or suspect gets a copy, untagged
        // (nothing waits on it; the receiver keeps the first copy by
        // `global_seq`), so it is measured while the others carry the data.
        let total = HEADER_LEN + payload.len();
        let copy = if urgent {
            self.pick_urgent_copy(path_id, total)
                .or_else(|| self.pick_shadow(now, path_id, total))
        } else {
            self.pick_shadow(now, path_id, total)
        };
        if let Some(shadow) = copy {
            self.emit(
                now,
                shadow,
                PacketKind::Data,
                Class::Stripe,
                Flags::default().with(Flags::DUPLICATE),
                flow_label,
                payload_type,
                global_seq,
                Payload::Bytes(payload),
                Mark::None,
                tx,
            );
        }
        Ok(path_id)
    }

    /// Whether a tagged payload of `len` bytes would be sent now.
    pub fn can_send_tagged(&mut self, now: Instant, len: usize) -> bool {
        match self.pick_tagged(now, HEADER_LEN + len) {
            Ok(_) => true,
            Err(SessionError::Congested) => {
                // As a refused send: the paths' rounds measure the links
                // (not an application-limited sender), and a pacing release
                // must wake the caller. Without this, a caller that asks
                // before sending waits for an event that never comes.
                self.note_congested(now);
                false
            }
            Err(_) => false,
        }
    }

    /// Whether a payload of `len` bytes that may as well not be sent (a
    /// repair of forward error correction, ADR 0018) fits in spare room:
    /// no path in service for striped traffic builds a queue (smoothed
    /// one-way delay within [`SPARE_QUEUE_US`] of its minimum, so one late
    /// packet does not count as a queue), and together they
    /// stay under half their windows with it (a window is about twice what
    /// its link carries). Losses on a full link are congestion, which
    /// repairs would only feed: they take the room the flows leave, never
    /// theirs.
    pub fn has_spare(&self, len: usize) -> bool {
        let mut any = false;
        let (mut flight, mut window) = ((HEADER_LEN + len) as u64, 0u64);
        for s in self.paths.iter().flatten() {
            if !self.in_service(s, Class::Stripe) {
                continue;
            }
            if s.path.queue_delay_us() >= SPARE_QUEUE_US {
                return false;
            }
            any = true;
            flight = flight.saturating_add(s.path.bytes_in_flight());
            window = window.saturating_add(s.path.cwnd() / 2);
        }
        any && flight <= window
    }

    /// A striped payload of `len` bytes found no path. Only the paths that
    /// refused it for want of window or of pace were limited by their
    /// link (BBRv3 §4.1.2 marks a flow application-limited when it "has
    /// no data to send" although the window and the pace would allow it).
    /// A path that had room and was passed over, because a faster one
    /// will be free sooner (ECF) or because it is out of service, carried
    /// what the scheduler gave it: its sample measures that choice, not
    /// its link.
    fn note_stripe_held(&mut self, now: Instant, len: usize) {
        let record = self.trace.wants(kind::SCHED_REFUSE)
            && self
                .trace_refused
                .is_none_or(|t| now.saturating_since(t) >= Duration::from_millis(1));
        let mut why = 0u32;
        for i in 0..P {
            let Some(s) = self.paths.get(i).and_then(|s| s.as_ref()) else {
                continue;
            };
            let p = &s.path;
            let window = p.bytes_in_flight().saturating_add(len as u64) <= p.stripe_window();
            let reason = if !self.in_service(s, Class::Stripe) {
                refuse::NOT_IN_SERVICE
            } else if !window {
                refuse::WINDOW
            } else if !p.stripe_queue_clear(now) {
                refuse::QUEUE_GUARD
            } else if !p.pacing_ready(now) {
                refuse::PACE
            } else {
                refuse::ECF_WAIT
            };
            if i < 8 {
                why |= reason << (4 * i);
            }
            let held = !(p.has_stripe_room(now, len) && p.pacing_ready(now));
            if held && let Some(s) = self.paths.get_mut(i).and_then(|s| s.as_mut()) {
                s.path.note_limited(now);
            }
        }
        if record {
            self.trace_refused = Some(now);
            let backlog = u16::try_from(self.stripe_backlog >> 10).unwrap_or(u16::MAX);
            let len = u32::try_from(len).unwrap_or(u32::MAX);
            self.trace
                .push(now, kind::SCHED_REFUSE, NO_PATH, backlog, why, len);
        }
    }

    fn note_congested(&mut self, now: Instant) {
        for s in self.paths.iter_mut().flatten() {
            s.path.note_limited(now);
        }
        self.tagged_waiting = true;
    }

    /// Next fate of a tagged payload. Collect them after every call into the
    /// session: a path slot reused for a new path drops what was not
    /// collected.
    pub fn poll_outcome(&mut self) -> Option<Outcome> {
        self.paths
            .iter_mut()
            .flatten()
            .find_map(|s| s.path.poll_outcome())
    }

    /// Tell the paths that the session carries data (see
    /// `Path::note_session_data`), at most once a millisecond.
    fn note_data(&mut self, now: Instant) {
        if self
            .data_noted
            .is_some_and(|t| now.saturating_since(t) < Duration::from_millis(1))
        {
            return;
        }
        self.data_noted = Some(now);
        for s in self.paths.iter_mut().flatten() {
            s.path.note_session_data(now);
        }
    }

    /// A suspect path keeps what it carried in case it was only a pause
    /// (`Path::give_back`): once another path can carry bulk, waiting is no
    /// longer the cheaper choice, and it is given back to be sent there.
    fn give_back(&mut self, now: Instant) {
        let suspect = |s: &Slot<H, R>| s.path.state() == PathState::Suspect;
        if !self.paths.iter().flatten().any(suspect) {
            return;
        }
        let silent = self.paths.iter().flatten().filter(|s| suspect(s));
        let shortest = silent.map(|s| s.path.silence_judged(now)).min();
        if !self.witness(now, shortest.unwrap_or_default()) {
            // Most likely the peer, not the paths: nothing to learn of them.
            self.all_down = true;
            for s in self.paths.iter_mut().flatten() {
                s.path.note_common_silence();
            }
            return;
        }
        if core::mem::take(&mut self.all_down) {
            self.regroup_until = Some(now + self.cfg.regroup);
        }
        if self.regroup_until.is_some_and(|t| now < t) {
            return;
        }
        self.regroup_until = None;
        let queue = &mut self.reinject;
        for s in self.paths.iter_mut().flatten() {
            if s.path.state() == PathState::Suspect {
                s.path.give_back(now, self.cfg.reinject_max_age, |h| {
                    queue.push(h);
                });
            }
        }
    }

    /// Whether a path fit for bulk was silent for half of `silence` at
    /// most, both counted in reports each path expects: the peer is there,
    /// so a path silent that long is at fault, not the peer. Half, whatever
    /// each path learnt of its own silences.
    fn witness(&self, now: Instant, silence: u64) -> bool {
        self.paths.iter().flatten().any(|s| {
            s.path.usable_for(Class::Bulk)
                && s.path.heard()
                && s.path.silence_in_reports(now) <= silence / 2
        })
    }

    /// Send again, on the paths still in service, the unreliable payloads a
    /// failed path had in flight (ADR 0013) and the interactive ones a path
    /// in service lost (ADR 0034). The copy keeps its
    /// `global_seq`: whichever arrives first is delivered, the other dropped
    /// as a duplicate. A payload that finds no room is dropped: the
    /// sender's own transport will resend it, as it would have without
    /// reinjection.
    fn reinject(&mut self, now: Instant, tx: &mut impl Transmit) {
        if self.reinject.is_empty() {
            return;
        }
        let mut buf = [0u8; MAX_DATAGRAM];
        while let Some(h) = self.reinject.pop() {
            let Some((meta, payload)) = self.stash.get(h) else {
                continue; // overwritten since
            };
            // Each loss sends it again: the age since the first sending is
            // what ends it.
            let age = now.wire_us().wrapping_sub(meta.sent_us);
            if Duration::from_micros(age.into()) > self.cfg.reinject_max_age {
                continue;
            }
            let len = payload.len();
            let Some(dst) = buf.get_mut(..len) else {
                continue;
            };
            dst.copy_from_slice(payload);
            let path = if meta.class == Class::Rt {
                self.best_with_fallback(Class::Rt)
            } else {
                self.pick_bulk(now, meta.flow_label, len).first
            };
            let Some(path_id) = path else {
                continue;
            };
            let sent = self.emit(
                now,
                path_id,
                PacketKind::Data,
                meta.class,
                Flags::default().with(Flags::DUPLICATE),
                meta.flow_label,
                meta.payload_type,
                meta.global_seq,
                Payload::Bytes(buf.get(..len).unwrap_or(&[])),
                Mark::Stash(h),
                tx,
            );
            if sent {
                self.reinjected += 1;
            }
        }
    }

    /// Send whatever control frames the paths need.
    fn flush(&mut self, now: Instant, tx: &mut impl Transmit) {
        self.give_back(now);
        for s in self.paths.iter_mut().flatten() {
            while let Some(h) = s.path.poll_resend() {
                self.reinject.push(h);
            }
        }
        self.reinject(now, tx);
        for i in 0..P {
            let Some(Some(slot)) = self.paths.get_mut(i) else {
                continue;
            };
            let path_id = slot.path.id();
            let mut len = 0usize;
            let mut probe = None;
            while let Some(need) = slot.path.poll_transmit(now) {
                let frame = match need {
                    Need::Challenge(d) => Frame::PathChallenge(d),
                    Need::Response(d) => Frame::PathResponse(d),
                    Need::Status(s) => Frame::PathStatus(s),
                    Need::MtuAck { id, size } => Frame::MtuAck { id, size },
                    // Alone in its datagram, after the others (below).
                    Need::MtuProbe(p) => {
                        probe = Some(p);
                        break;
                    }
                };
                let Some(dst) = self.frames.get_mut(len..CONTROL_MAX - HEADER_LEN) else {
                    break;
                };
                match encode_all(&[frame], dst) {
                    Ok(n) => len += n,
                    Err(_) => break,
                }
            }
            // Once per path: how many paths this end accepts (ADR 0015).
            if len > 0 && !slot.credit_sent {
                let credit = Frame::PathCredit {
                    paths: u8::try_from(P).unwrap_or(u8::MAX),
                };
                if let Some(dst) = self.frames.get_mut(len..CONTROL_MAX - HEADER_LEN)
                    && let Ok(n) = encode_all(&[credit], dst)
                {
                    len += n;
                    slot.credit_sent = true;
                }
            }
            if len > 0 {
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
                    Mark::None,
                    tx,
                );
            }
            // The probe: one frame whose padding brings the datagram to
            // the size on trial.
            let Some(p) = probe else {
                continue;
            };
            let padding = usize::from(p.size).saturating_sub(HEADER_LEN + PROBE_FRAME);
            let frame = Frame::MtuProbe {
                id: p.id,
                padding: u16::try_from(padding).unwrap_or(0),
            };
            let Ok(len) = encode_all(&[frame], &mut self.frames) else {
                continue;
            };
            let global_seq = self.global_seq;
            self.global_seq = self.global_seq.wrapping_add(1);
            self.emit_one(
                now,
                path_id,
                PacketKind::Control,
                Class::Ctrl,
                Flags::default(),
                0,
                PayloadType::NONE,
                global_seq,
                Payload::Frames(len),
                Mark::Probe,
                Frag::NONE,
                tx,
            );
        }
        self.flush_announcements(now, tx);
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
        self.enter(now);
        // The header key depends on the path and the generation of its id
        // (ADR 0015).
        let path_id = peek_path_id(bytes).map_err(Dropped::Malformed)?;
        let current = self.slot_index(path_id);
        let (generation, key) = match current
            .and_then(|i| self.paths.get(i))
            .and_then(|s| s.as_ref())
        {
            Some(s) => (s.generation, s.rx.clone()),
            None => {
                let g = self
                    .generations
                    .get(usize::from(path_id))
                    .copied()
                    .unwrap_or(0);
                (g, path_key(&self.keys.rx, path_id, g))
            }
        };
        let (pkt, reopened) = match authenticate(&key, bytes) {
            Ok(p) => (p, false),
            // The peer opened the id again under the next generation
            // before this end retired it.
            Err(Dropped::BadMac) if self.role == Role::Responder && current.is_some() => {
                let next = path_key(&self.keys.rx, path_id, generation.wrapping_add(1));
                (authenticate(&next, bytes)?, true)
            }
            Err(e) => return Err(e),
        };
        if pkt.session_id() != self.id {
            return Err(Dropped::BadMac);
        }
        if reopened && let Some(i) = current {
            self.free_slot(i);
        }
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
        if verdict == RxVerdict::Closed && slot.retire_at.is_some() {
            // Still news of an abandoned path: its retirement waits.
            let at = now + self.retire_delay();
            if let Some(Some(s)) = self.paths.get_mut(i) {
                s.retire_at = Some(at);
            }
        }
        self.note(t);
        match verdict {
            RxVerdict::Accept { .. } => {}
            RxVerdict::Replay | RxVerdict::Closed => return Err(Dropped::BadMac),
        }

        if pkt.is_control() {
            let sent_at = match pkt.header() {
                AnyHeader::Full(h) => Some(h.ts_tx_us),
                AnyHeader::Compact(_) => None,
            };
            for frame in Frames::new(pkt.payload()).flatten() {
                self.on_frame(now, path_id, sent_at, bytes.len(), &frame);
            }
            self.flush(now, tx);
            return Ok(path_id);
        }

        let (class, flow_label, payload_type, global_seq, frag) = match pkt.header() {
            AnyHeader::Full(h) => (h.class, h.flow_label, h.payload_type, h.global_seq, h.frag),
            AnyHeader::Compact(h) => {
                let reference = self.dedup.highest().unwrap_or(0);
                let g = seq::expand(reference, u32::from(h.global_seq16), 16);
                (h.class, h.flow_label, h.payload_type, g, Frag::NONE)
            }
        };
        if frag != Frag::NONE {
            // Half a payload (ADR 0032): kept until the other half comes,
            // unless the payload already came whole by another path.
            if let Some(i) = self.on_fragment(global_seq, frag, pkt.payload()) {
                let fresh = self.dedup.first_time(global_seq);
                if fresh {
                    self.note_data(now);
                    self.reassembled = self.reassembled.saturating_add(1);
                }
                if let Some(r) = self.reassembly.get_mut(i) {
                    let [a, b] = r.len;
                    // The slot is free again; its bytes go out now.
                    r.len = [0; 2];
                    if fresh {
                        deliver.deliver(Delivery {
                            path_id,
                            class,
                            flow_label,
                            payload_type,
                            global_seq,
                            payload: r
                                .bytes
                                .get(..usize::from(a) + usize::from(b))
                                .unwrap_or(&[]),
                        });
                    }
                }
            }
            self.flush(now, tx);
            return Ok(path_id);
        }
        if self.dedup.first_time(global_seq) {
            self.note_data(now);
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

    /// Keep one half of a payload; returns its slot once both are there,
    /// the second moved to follow the first.
    fn on_fragment(&mut self, global_seq: u32, frag: Frag, half: &[u8]) -> Option<usize> {
        let part = match (frag.index(), frag.more()) {
            (0, true) => 0,
            (1, false) => 1,
            // Only payloads cut in two exist.
            _ => return None,
        };
        let len = u16::try_from(half.len()).ok().filter(|l| *l > 0)?;
        if half.len() > FRAGMENT_MAX || self.dedup.seen(global_seq) {
            return None;
        }
        let known = self
            .reassembly
            .iter()
            .position(|r| r.len != [0; 2] && r.global_seq == global_seq);
        let i = match known {
            Some(i) => i,
            None => {
                // The oldest slot gives way: its other half is taken for
                // lost.
                let i = self.reassembly_next % REASSEMBLY_SLOTS;
                self.reassembly_next = (i + 1) % REASSEMBLY_SLOTS;
                let r = self.reassembly.get_mut(i)?;
                r.global_seq = global_seq;
                r.len = [0; 2];
                i
            }
        };
        let r = self.reassembly.get_mut(i)?;
        let at = part * FRAGMENT_MAX;
        r.bytes.get_mut(at..at + half.len())?.copy_from_slice(half);
        *r.len.get_mut(part)? = len;
        let [a, b] = r.len;
        if a == 0 || b == 0 {
            return None;
        }
        let (a, b) = (usize::from(a), usize::from(b));
        r.bytes.copy_within(FRAGMENT_MAX..FRAGMENT_MAX + b, a);
        Some(i)
    }

    fn on_frame(
        &mut self,
        now: Instant,
        arrived_on: u8,
        sent_at: Option<u32>,
        datagram_len: usize,
        frame: &Frame<'_>,
    ) {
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
                let before = self.path(st.path_id).map(Path::mtu);
                // A status names the path it describes; it may arrive on any path.
                let t = self
                    .slot_index(st.path_id)
                    .and_then(|i| self.paths.get_mut(i))
                    .and_then(|s| s.as_mut())
                    .and_then(|s| s.path.on_status(now, st));
                self.note(t);
                self.note_mtu(now, st.path_id, before);
                // A status that came back on the path it describes is an
                // exchange of four timestamps: the peer's clock (ADR 0029).
                let fresh = self.path(arrived_on).is_some_and(|p| !p.rx_backlog());
                if let Some(t3) =
                    sent_at.filter(|_| fresh && st.path_id == arrived_on && st.received > 0)
                    && self
                        .peer_clock
                        .on_exchange(now, st.echo_ts_us, st.echo_delay_us, t3)
                    && self.trace.wants(kind::CLOCK)
                {
                    self.trace.push(
                        now,
                        kind::CLOCK,
                        arrived_on,
                        u16::from(self.peer_clock.skew_ppb().is_some()),
                        self.peer_clock.offset_us().unwrap_or(0),
                        self.peer_clock.skew_ppb().unwrap_or(0) as u32,
                    );
                }
            }
            Frame::MtuProbe { id, .. } => {
                if let Some(Some(s)) = self
                    .slot_index(arrived_on)
                    .and_then(|i| self.paths.get_mut(i))
                {
                    s.path.on_mtu_probe(id, datagram_len);
                }
            }
            Frame::MtuAck { id, size } => {
                if let Some(Some(s)) = self
                    .slot_index(arrived_on)
                    .and_then(|i| self.paths.get_mut(i))
                {
                    let before = s.path.mtu();
                    s.path.on_mtu_ack(now, id, size);
                    self.note_mtu(now, arrived_on, Some(before));
                }
            }
            Frame::PathAbandon { path_id, code } => self.on_abandon(now, path_id, code),
            Frame::PathCredit { paths } => self.peer_credit = Some(paths),
            Frame::PathPreference {
                path_id,
                status,
                status_seq,
            } => {
                if let Some(Some(s)) = self.slot_index(path_id).and_then(|i| self.paths.get_mut(i))
                {
                    // Reordered across paths, an older preference must not
                    // undo a newer one.
                    let newer = s
                        .pref
                        .peer_seq
                        .is_none_or(|p| (status_seq.wrapping_sub(p) as i32) > 0);
                    if newer {
                        s.pref.peer_seq = Some(status_seq);
                        // Unknown statuses are taken as available.
                        s.pref.peer_backup = status == 1;
                        self.flows.unpin_path(path_id);
                        self.note_backups();
                    }
                }
            }
            _ => {}
        }
    }

    /// Trace a change of the size `path_id` is given (ADR 0032).
    fn note_mtu(&mut self, now: Instant, path_id: u8, before: Option<usize>) {
        let Some((limit, holes)) = self
            .path(path_id)
            .map(|p| (p.mtu(), p.pmtu().black_holes()))
        else {
            return;
        };
        if before.is_some_and(|b| b != limit) && self.trace.wants(kind::PATH_MTU) {
            self.trace.push(
                now,
                kind::PATH_MTU,
                path_id,
                u16::try_from(limit).unwrap_or(u16::MAX),
                holes,
                u32::try_from(before.unwrap_or(0)).unwrap_or(u32::MAX),
            );
        }
    }

    /// The peer closed `path_id`. Close it here too and answer, so the
    /// peer stops telling; an answer to our own `PATH_ABANDON` ends ours.
    fn on_abandon(&mut self, now: Instant, path_id: u8, code: u16) {
        let at = now + self.retire_delay();
        let Some(Some(s)) = self.slot_index(path_id).and_then(|i| self.paths.get_mut(i)) else {
            return;
        };
        // Still news of the path: its retirement waits.
        s.retire_at = Some(at);
        let t = s.path.close(now);
        s.abandon = match s.abandon {
            Abandon::Telling { .. } | Abandon::Told if t.is_none() => Abandon::Told,
            _ => Abandon::ByPeer { answer: true },
        };
        if t.is_some() {
            self.events
                .push(Some(Event::PathAbandoned { path_id, code }));
        }
        self.announcing = true;
        self.note(t);
    }

    /// Wait before telling the peer again: a little more than one round
    /// trip on the best path still in service.
    fn abandon_wait(&self) -> Duration {
        self.best(Class::Ctrl, None, None)
            .and_then(|id| self.path(id))
            .map_or(ABANDON_MIN_WAIT, |p| {
                Duration::from_micros(Self::score(p).saturating_mul(2)).max(ABANDON_MIN_WAIT)
            })
    }

    /// Send the `PATH_ABANDON` and `PATH_PREFERENCE` frames that are due,
    /// on the two best paths in service (control traffic is duplicated);
    /// a preference also goes on the path it names, whose first packet
    /// opens it at the peer.
    fn flush_announcements(&mut self, now: Instant, tx: &mut impl Transmit) {
        if !self.announcing {
            return;
        }
        let pending = self.paths.iter().flatten().any(|s| {
            s.pref.sends > 0
                || matches!(
                    s.abandon,
                    Abandon::Telling { .. } | Abandon::ByPeer { answer: true }
                )
        });
        if !pending {
            self.announcing = false;
            return;
        }
        let Some(first) = self.best(Class::Ctrl, None, None) else {
            return;
        };
        let second = self.best(Class::Ctrl, Some(first), None);
        let wait = self.abandon_wait();
        let mut len = 0usize;
        // Paths named by a preference sent now, as a bit set of path ids.
        let mut named = [0u64; 4];
        for s in self.paths.iter_mut().flatten() {
            let path_id = s.path.id();
            let due = s.pref.sends > 0
                && s.pref.next.is_none_or(|t| t <= now)
                && s.path.state() != PathState::Closed;
            if !due {
                continue;
            }
            let frame = Frame::PathPreference {
                path_id,
                status: u8::from(s.meta.backup),
                status_seq: s.pref.seq,
            };
            let Some(dst) = self.frames.get_mut(len..MAX_DATAGRAM - HEADER_LEN) else {
                break;
            };
            let Ok(n) = encode_all(&[frame], dst) else {
                break;
            };
            len += n;
            s.pref.sends -= 1;
            s.pref.next = Some(now + wait);
            if let Some(w) = named.get_mut(usize::from(path_id / 64)) {
                *w |= 1 << (path_id % 64);
            }
        }
        for s in self.paths.iter_mut().flatten() {
            let path_id = s.path.id();
            let code = match s.abandon {
                Abandon::Telling { next: Some(t), .. } if t > now => continue,
                Abandon::Telling { sends, .. } if sends >= ABANDON_SENDS => {
                    s.abandon = Abandon::Told;
                    continue;
                }
                Abandon::Telling { code, .. } => code,
                Abandon::ByPeer { answer: true } => abandon::NO_ERROR,
                _ => continue,
            };
            let frame = Frame::PathAbandon { path_id, code };
            let Some(dst) = self.frames.get_mut(len..MAX_DATAGRAM - HEADER_LEN) else {
                break;
            };
            let Ok(n) = encode_all(&[frame], dst) else {
                break;
            };
            len += n;
            s.abandon = match s.abandon {
                Abandon::Telling { code, sends, .. } => Abandon::Telling {
                    code,
                    sends: sends.saturating_add(1),
                    next: Some(now + wait),
                },
                _ => Abandon::ByPeer { answer: false },
            };
        }
        if len == 0 {
            return;
        }
        let is_named = |id: u8| {
            named
                .get(usize::from(id / 64))
                .is_some_and(|w| w & (1 << (id % 64)) != 0)
        };
        let own = (0..P).map(|i| {
            self.paths
                .get(i)
                .and_then(|s| s.as_ref())
                .map(|s| s.path.id())
                .filter(|&id| is_named(id) && id != first && Some(id) != second)
        });
        let mut targets = [None; P];
        for (t, id) in targets.iter_mut().zip(own) {
            *t = id;
        }
        let targets = [Some(first), second].into_iter().chain(targets);
        for path_id in targets.flatten() {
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
                Mark::None,
                tx,
            );
        }
    }

    /// Next retirement of an abandoned path, once its peer was told and its
    /// outcomes polled.
    fn retire_timeout(&self) -> Option<Instant> {
        self.paths
            .iter()
            .flatten()
            .filter(|s| !matches!(s.abandon, Abandon::Telling { .. }) && !s.path.has_outcomes())
            .filter_map(|s| s.retire_at)
            .min()
    }

    /// Next instant a `PATH_ABANDON` or `PATH_PREFERENCE` is due, if a
    /// path can carry it.
    fn announce_timeout(&self, now: Instant) -> Option<Instant> {
        if !self.announcing {
            return None;
        }
        self.best(Class::Ctrl, None, None)?;
        self.paths
            .iter()
            .flatten()
            .filter_map(|s| match s.abandon {
                Abandon::Telling { next, .. } => Some(next.unwrap_or(now)),
                Abandon::ByPeer { answer: true } => Some(now),
                _ => None,
            })
            .chain(
                self.paths
                    .iter()
                    .flatten()
                    .filter(|s| s.pref.sends > 0 && s.path.state() != PathState::Closed)
                    .map(|s| s.pref.next.unwrap_or(now)),
            )
            .min()
    }

    // ----- time -----

    /// Every call that lets time pass goes through here first. Nothing
    /// changed since the previous call, so `poll_timeout` from then gives
    /// the instant the host was asked to call back: much later means the
    /// host was paused, and the paths learn it before judging anything.
    fn enter(&mut self, now: Instant) {
        // A deadline already past at the previous call meant "call back at
        // once": the host is late only from that call on.
        // The lateness is at most the time since the previous call: under
        // traffic the calls are close together, and the deadline is not
        // computed at all.
        if let Some(prev) = self.last_entry
            && now.saturating_since(prev) > self.cfg.host_late
            && let Some(due) = self.poll_timeout(prev).map(|d| d.max(prev))
            && now.saturating_since(due) > self.cfg.host_late
        {
            for s in self.paths.iter_mut().flatten() {
                s.path.on_host_resume(due, now);
            }
            let pause = u32::try_from(micros(now.saturating_since(due))).unwrap_or(u32::MAX);
            self.trace.push(now, kind::HOST_PAUSE, NO_PATH, 0, pause, 0);
        }
        self.trace_samples(now);
        self.last_entry = Some(self.last_entry.map_or(now, |p| p.max(now)));
    }

    /// Earliest instant at which [`Session::on_timeout`] has work.
    /// After a refused tagged payload, this includes the next pace release.
    pub fn poll_timeout(&self, now: Instant) -> Option<Instant> {
        let paced = self
            .paths
            .iter()
            .flatten()
            .filter(|_| self.tagged_waiting)
            .filter_map(|s| s.path.pacing_release(now));
        self.paths
            .iter()
            .flatten()
            .filter_map(|s| s.path.poll_timeout(now))
            .chain(paced)
            .chain(self.regroup_until.filter(|&t| t > now))
            .chain(self.announce_timeout(now))
            .chain(self.retire_timeout())
            .min()
    }

    /// Let time pass: update path states and send due control frames.
    pub fn on_timeout(&mut self, now: Instant, tx: &mut impl Transmit) {
        self.enter(now);
        self.retire(now);
        self.tagged_waiting = false;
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
