//! One host's session and everything above it that is not I/O (ADR 0020).
//!
//! ```text
//!  inner packet ─▶ classify ─▶ crypto.seal ─▶ session.send ─▶ transmits
//!  datagram ─────▶ session.on_datagram ─▶ crypto.open ─▶ frames
//!                                       ├▶ stream cipher ─▶ datagrams (FEC)
//!                                       └▶ stream payloads
//!  now ──────────▶ session.on_timeout, crypto.tick, FEC tail repairs
//! ```
//!
//! The engine never blocks and never reads a clock: every call takes `now`.
//! What a call produces waits in the engine until the host takes it:
//! [`Engine::transmits`] (datagrams for the paths), [`Engine::take_frames`]
//! (inner packets), [`Engine::take_datagrams`] (relayed datagrams) and
//! [`Engine::take_stream_payloads`]. Every queue is bounded; what does not
//! fit is dropped and counted, as a full socket buffer would.

use std::fmt;

use tresse_adapt::udp::{FecFrame, Frame, Mode, decode_fec, decode_frame, encode_frame};
use tresse_adapt::{Classifier, Policy};
use tresse_core::{
    Deliver, Delivery, Dropped, Event, HOST_STASH, Instant, PathConfig, PathMeta, Role, Session,
    SessionConfig, SessionError, SessionKeys, Transmit,
};
use tresse_crypto::{CryptoError, CryptoModule, Opened, Sealed, StreamCipher};
use tresse_proto::{Class, PayloadType};

use crate::fec::FecFlows;
use crate::fq_codel::{FqCodel, FqCodelConfig};
use crate::{Datagram, MAX_FRAMES, MAX_PIECE};

/// Largest inner packet or datagram handled.
const BUF: usize = 2048;
/// Datagrams waiting for the host to send them: what one call can produce
/// (a crypto module releasing its queue after a handshake: up to 256), and
/// more. The host sends them after each call, or in batches.
pub const TRANSMIT_ITEMS: usize = 1024;
/// Deliveries one datagram may produce (one, in practice).
const INBOX_ITEMS: usize = 8;
/// Inner packets, relayed datagrams and stream payloads waiting for the
/// host, each.
const OUTPUT_ITEMS: usize = 1024;
/// Bytes a repair adds over the frame it follows: FEC headers, and room for
/// the stream AEAD.
const FEC_SPARE_OVERHEAD: usize = 64;

/// The session a host runs: with a stash for reinjection (ADR 0013).
pub type HostSession = Session<8, 1024, 32, Box<[u8]>>;

/// Static configuration of one engine (one session).
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub role: Role,
    pub session_id: u32,
    pub keys: SessionKeys,
    /// Secret randomness for path challenges.
    pub seed: [u8; 16],
    /// Key of flow labels, secret per session.
    pub label_key: [u8; 16],
    pub policy: Policy,
    pub path: PathConfig,
    pub session: SessionConfig,
}

/// Counters of one engine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineStats {
    pub device_rx: u64,
    /// Datagrams the session rejected (bad MAC, replay, malformed).
    pub rejected: u64,
    /// Inner packets dropped: no usable path, too large, crypto refusal.
    pub send_dropped: u64,
    /// Bulk packets dropped because every usable path's window was full
    /// (ADR 0007): the sender's congestion control sees them as losses.
    pub congested: u64,
    /// Payloads the crypto module or the stream cipher refused.
    pub open_rejected: u64,
    /// Relayed datagrams sent (ADR 0014).
    pub datagrams_tx: u64,
    /// Relayed datagrams dropped here: relay off, too large, no path,
    /// congested window, or a full output queue.
    pub datagrams_dropped: u64,
    /// Datagrams for the paths dropped on a full transmit queue.
    pub transmit_dropped: u64,
    /// Inner packets or stream payloads dropped on a full delivery queue:
    /// the host did not take them in time.
    pub deliver_dropped: u64,
    /// Times the session's timers ran.
    pub timer_runs: u64,
}

/// Datagrams for the paths, in one buffer: `(path id, bytes)` in order.
pub struct Transmits {
    buf: Vec<u8>,
    items: Vec<(u8, usize, usize)>,
    dropped: u64,
}

impl Transmits {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128 * BUF),
            items: Vec::with_capacity(TRANSMIT_ITEMS),
            dropped: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The `i`-th datagram: its path and bytes.
    pub fn get(&self, i: usize) -> Option<(u8, &[u8])> {
        let &(path, start, len) = self.items.get(i)?;
        Some((path, self.buf.get(start..start + len)?))
    }

    pub fn iter(&self) -> impl Iterator<Item = (u8, &[u8])> + '_ {
        (0..self.items.len()).filter_map(|i| self.get(i))
    }

    /// Forget what was sent; returns how many were dropped on a full queue
    /// since the last clear.
    pub fn clear(&mut self) -> u64 {
        self.buf.clear();
        self.items.clear();
        std::mem::take(&mut self.dropped)
    }
}

impl fmt::Debug for Transmits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transmits")
            .field("items", &self.items.len())
            .finish_non_exhaustive()
    }
}

impl Transmit for Transmits {
    fn transmit(&mut self, path_id: u8, datagram: &[u8]) {
        if self.items.len() >= TRANSMIT_ITEMS {
            self.dropped += 1;
            return;
        }
        let start = self.buf.len();
        self.buf.extend_from_slice(datagram);
        self.items.push((path_id, start, datagram.len()));
    }
}

/// Payloads delivered by one session call.
struct Inbox {
    buf: Vec<u8>,
    items: Vec<(PayloadType, usize, usize)>,
}

impl Deliver for Inbox {
    fn deliver(&mut self, d: Delivery<'_>) {
        if self.items.len() >= INBOX_ITEMS {
            return;
        }
        let start = self.buf.len();
        self.buf.extend_from_slice(d.payload);
        self.items.push((d.payload_type, start, d.payload.len()));
    }
}

/// One host's relay engine.
pub struct Engine<C: CryptoModule> {
    session: Box<HostSession>,
    crypto: C,
    classifier: Classifier,
    /// Stream AEAD (ADR 0010): stream payloads and relayed datagrams share
    /// it, and its nonce counter, so there is one, here.
    cipher: Option<StreamCipher>,
    /// Relayed datagrams are taken by the host (ADR 0014).
    relay: bool,
    fec: FecFlows,
    /// Striped frames waiting for room in a path's window (ADR 0021).
    ingress: FqCodel,
    /// When to try the ingress queue again without an event: one feedback
    /// interval, when room comes back.
    ingress_retry: std::time::Duration,
    transmits: Transmits,
    inbox: Inbox,
    frames: Vec<Vec<u8>>,
    datagrams: Vec<Datagram>,
    stream_payloads: Vec<(PayloadType, Vec<u8>)>,
    scratch: Vec<u8>,
    stats: EngineStats,
}

impl<C: CryptoModule> fmt::Debug for Engine<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("session", &self.session.id())
            .field("relay", &self.relay)
            .finish_non_exhaustive()
    }
}

impl<C: CryptoModule> Engine<C> {
    pub fn new(cfg: EngineConfig, crypto: C) -> Self {
        let ingress = FqCodel::new(FqCodelConfig {
            target: cfg
                .path
                .feedback_interval
                .max(std::time::Duration::from_millis(5)),
            ..FqCodelConfig::default()
        });
        let ingress_retry = cfg.path.feedback_interval;
        let session = Box::new(
            Session::new(
                cfg.role,
                cfg.session_id,
                cfg.keys,
                cfg.seed,
                cfg.path,
                cfg.session,
            )
            .with_stash(vec![0u8; HOST_STASH].into_boxed_slice()),
        );
        Self {
            session,
            crypto,
            classifier: Classifier::new(cfg.label_key, cfg.policy),
            cipher: None,
            relay: false,
            fec: FecFlows::default(),
            ingress,
            ingress_retry,
            transmits: Transmits::new(),
            inbox: Inbox {
                buf: Vec::with_capacity(BUF),
                items: Vec::new(),
            },
            frames: Vec::new(),
            datagrams: Vec::new(),
            stream_payloads: Vec::new(),
            scratch: vec![0u8; BUF],
            stats: EngineStats::default(),
        }
    }

    /// Carry stream payloads and, with `relay`, relayed datagrams, sealed
    /// by `cipher` (ADR 0010, 0014).
    pub fn set_stream_cipher(&mut self, cipher: StreamCipher) {
        self.cipher = Some(cipher);
    }

    /// Take the peer's relayed datagrams (needs the stream cipher): they are
    /// delivered through [`Engine::take_datagrams`]. Sending needs only the
    /// cipher.
    pub fn enable_datagrams(&mut self) -> bool {
        self.relay = self.cipher.is_some();
        self.relay
    }

    pub fn session(&self) -> &HostSession {
        &self.session
    }

    /// Record the trace kinds of `mask` (`tresse_core::trace::kind`); 0
    /// stops recording.
    pub fn set_trace_mask(&mut self, mask: u32) {
        self.session.set_trace_mask(mask);
    }

    /// The oldest trace record not yet taken. The session keeps
    /// `tresse_core::session::TRACE_RECORDS` of them: drain after each
    /// call that feeds the engine.
    pub fn poll_trace(&mut self) -> Option<tresse_core::trace::Record> {
        self.session.poll_trace()
    }

    /// Trace records overwritten before they were taken.
    pub fn trace_overwritten(&self) -> u64 {
        self.session.trace_overwritten()
    }

    pub fn stats(&self) -> &EngineStats {
        &self.stats
    }

    pub fn fec_stats(&self) -> crate::FecStats {
        self.fec.stats()
    }

    /// Counters of the ingress queue of striped frames (ADR 0021).
    pub fn ingress_stats(&self) -> crate::FqCodelStats {
        self.ingress.stats()
    }

    /// The session, the transmit queue and the stream cipher, for a stream
    /// layer above the engine that sends tagged payloads.
    pub fn parts(&mut self) -> (&mut HostSession, &mut Transmits, Option<&mut StreamCipher>) {
        (&mut self.session, &mut self.transmits, self.cipher.as_mut())
    }

    pub fn cipher(&self) -> Option<&StreamCipher> {
        self.cipher.as_ref()
    }

    /// Datagrams waiting to be sent on the paths.
    pub fn transmits(&self) -> &Transmits {
        &self.transmits
    }

    /// The host sent them: clear the queue.
    pub fn clear_transmits(&mut self) {
        self.stats.transmit_dropped += self.transmits.clear();
    }

    /// Inner packets for the device, in order.
    pub fn take_frames(&mut self) -> std::vec::Drain<'_, Vec<u8>> {
        self.frames.drain(..)
    }

    /// Inner packets waiting, to hand them to the device without copying.
    pub fn frames_mut(&mut self) -> &mut Vec<Vec<u8>> {
        &mut self.frames
    }

    /// Relayed datagrams for the host, in order.
    pub fn take_datagrams(&mut self) -> std::vec::Drain<'_, Datagram> {
        self.datagrams.drain(..)
    }

    /// Stream payloads, still sealed, for the stream layer, with the cipher
    /// that opens them.
    pub fn take_stream_payloads(
        &mut self,
    ) -> (
        std::vec::Drain<'_, (PayloadType, Vec<u8>)>,
        Option<&StreamCipher>,
    ) {
        (self.stream_payloads.drain(..), self.cipher.as_ref())
    }

    /// When the engine must be called again at the latest.
    pub fn poll_timeout(&mut self, now: Instant) -> Option<Instant> {
        let retry = (!self.ingress.is_empty()).then(|| {
            let next = now + self.ingress_retry;
            self.session
                .stripe_release(now)
                .map_or(next, |t| t.min(next))
        });
        self.session
            .poll_timeout(now)
            .into_iter()
            .chain(self.fec.deadline())
            .chain(retry)
            .min()
    }

    pub fn add_path(
        &mut self,
        now: Instant,
        path_id: u8,
        meta: PathMeta,
    ) -> Result<(), SessionError> {
        let r = self.session.add_path(now, path_id, meta);
        if r.is_ok() {
            // Start probing at once.
            self.on_timer(now);
        }
        r
    }

    /// Close a path at once and tell the peer (PATH_ABANDON, ADR 0015).
    pub fn close_path(&mut self, now: Instant, path_id: u8) {
        let _ = self.session.close_path(now, path_id);
        self.on_timer(now);
    }

    /// Whether the session's timers are due: hosts that run them only when
    /// woken check this after handling packets.
    pub fn session_due(&mut self, now: Instant) -> bool {
        self.session.poll_timeout(now).is_some_and(|t| t <= now)
    }

    /// Timers: the session's, then the FEC's tail repairs.
    pub fn on_timer(&mut self, now: Instant) {
        self.stats.timer_runs += 1;
        self.session.on_timeout(now, &mut self.transmits);
        while let Some(e) = self.session.poll_event() {
            match e {
                Event::PathAdded(id) => tracing::debug!(path = id, "path added"),
                Event::Path(t) => tracing::info!(?t, "path transition"),
                Event::PathAbandoned { path_id, code } => {
                    tracing::info!(path = path_id, code, "path abandoned by the peer")
                }
                Event::PathRetired(id) => tracing::debug!(path = id, "path retired"),
            }
        }
        self.send_tail_repairs(now);
        self.drain_ingress(now);
    }

    /// The crypto module's own timers (handshake retries, keepalives).
    pub fn crypto_tick(&mut self, now: Instant) {
        let mut sealed = std::mem::take(&mut self.scratch);
        let r = self.crypto.tick(&mut sealed);
        self.handle_sealed(now, r, &sealed, Class::Ctrl, 0);
        self.scratch = sealed;
    }

    /// One inner packet from the device.
    pub fn on_device_packet(&mut self, now: Instant, pkt: &[u8]) {
        self.stats.device_rx += 1;
        let c = self.classifier.classify(pkt);
        let mut sealed = std::mem::take(&mut self.scratch);
        let r = self.crypto.seal(pkt, &mut sealed);
        self.handle_sealed(now, r, &sealed, c.class, c.flow_label);
        self.scratch = sealed;
    }

    /// One datagram from a path's socket. Returns the path it was accepted
    /// on: the host learns the remote address from it (PoP side).
    pub fn on_datagram(&mut self, now: Instant, data: &[u8]) -> Result<u8, Dropped> {
        let accepted = self
            .session
            .on_datagram(now, data, &mut self.transmits, &mut self.inbox);
        if let Err(e) = &accepted {
            tracing::debug!(error = ?e, len = data.len(), head = ?data.get(..8), "datagram rejected");
            self.stats.rejected += 1;
        }
        let items = std::mem::take(&mut self.inbox.items);
        let buf = std::mem::take(&mut self.inbox.buf);
        let mut opened = vec![0u8; BUF];
        for &(ptype, start, len) in &items {
            let Some(payload) = buf.get(start..start + len) else {
                continue;
            };
            if ptype == PayloadType::STREAM || ptype == PayloadType::STREAM_CLEAR {
                // Stream payloads have their own AEAD (ADR 0010); never the
                // IP crypto module.
                if self.cipher.is_some() {
                    push_bounded(
                        &mut self.stream_payloads,
                        (ptype, payload.to_vec()),
                        &mut self.stats.deliver_dropped,
                    );
                }
                continue;
            }
            if ptype == PayloadType::DATAGRAM || ptype == PayloadType::DATAGRAM_CLEAR {
                self.on_datagram_payload(now, ptype, payload, &mut opened);
                continue;
            }
            match self.crypto.open(payload, &mut opened) {
                Ok(Opened::Frame(n)) => {
                    if let Some(f) = opened.get(..n) {
                        push_bounded(
                            &mut self.frames,
                            f.to_vec(),
                            &mut self.stats.deliver_dropped,
                        );
                    }
                }
                Ok(Opened::Reply(n)) => {
                    tracing::trace!(len = n, "crypto reply");
                    if let Some(reply) = opened.get(..n) {
                        let reply = reply.to_vec();
                        self.send_payload(now, Class::Ctrl, 0, &reply);
                    }
                    // A completed handshake may release queued packets.
                    self.drain_crypto(now);
                }
                Ok(Opened::Nothing) => self.drain_crypto(now),
                Err(e) => {
                    tracing::debug!(error = ?e, len, "crypto refused to open");
                    self.stats.open_rejected += 1;
                }
            }
        }
        let (mut items, mut buf) = (items, buf);
        items.clear();
        buf.clear();
        self.inbox.items = items;
        self.inbox.buf = buf;
        // Acknowledgements free room in the paths' windows.
        self.drain_ingress(now);
        accepted
    }

    /// Seal and send one relayed datagram. No retransmission: a loss is the
    /// application's to handle, as on any UDP path, or the forward error
    /// correction's for a protected flow (ADR 0018).
    pub fn send_datagram(&mut self, now: Instant, d: &Datagram) {
        if self.cipher.is_none() || d.payload.len() > MAX_PIECE {
            self.stats.datagrams_dropped += 1;
            return;
        }
        let f = Frame {
            flow: d.flow,
            remote: d.remote,
            mode: d.mode,
            seq: d.seq,
            ttl: d.ttl,
            part: d.part,
            fec: d.fec,
            payload: &d.payload,
        };
        let mut frame = [0u8; MAX_FRAMES];
        let Some(n) = encode_frame(&f, &mut frame) else {
            self.stats.datagrams_dropped += 1;
            return;
        };
        let class = match d.mode {
            Mode::Bulk => Class::Bulk,
            Mode::Stripe => Class::Stripe,
            Mode::Rt => Class::Rt,
        };
        let Some(bytes) = frame.get(..n) else {
            return;
        };
        let sent = self.send_frame(now, d.flow, class, bytes);
        if sent {
            self.stats.datagrams_tx += 1;
        } else {
            self.stats.datagrams_dropped += 1;
        }
        if !d.fec {
            return;
        }
        if !sent {
            self.fec.refused(d.flow, now);
        }
        let due = self.fec.sent(d.flow, d.seq, bytes, now);
        for _ in 0..due {
            // In spare room only: a repair never takes the place of the
            // frames it protects.
            if self.fec.held(now) {
                self.fec.skipped(d.flow, now, false);
                break;
            }
            if !self.session.has_spare(n + FEC_SPARE_OVERHEAD) {
                self.fec.skipped(d.flow, now, true);
                break;
            }
            let Some(r) = self.fec.repair(d.flow, now, &mut frame) else {
                break;
            };
            // Repairs spread over the paths: a repair on one path gives back
            // a frame lost on another.
            if let Some(r) = frame.get(..r) {
                self.send_frame(now, d.flow, Class::Stripe, r);
            }
        }
    }

    /// Repairs of the protected flows that stopped sending with frames not
    /// yet covered (ADR 0018), in spare room only.
    fn send_tail_repairs(&mut self, now: Instant) {
        if self.fec.deadline().is_none_or(|t| t > now) {
            return;
        }
        let mut flows = Vec::new();
        self.fec.tails_due(now, &mut flows);
        let mut frame = [0u8; MAX_FRAMES];
        for (flow, count) in flows {
            for _ in 0..count {
                if self.fec.held(now) || !self.session.has_spare(frame.len()) {
                    self.fec.skipped(flow, now, !self.fec.held(now));
                    break;
                }
                match self.fec.repair(flow, now, &mut frame) {
                    Some(n) => {
                        if let Some(r) = frame.get(..n) {
                            self.send_frame(now, flow, Class::Stripe, r);
                        }
                    }
                    // Not owed again: the deadline must move on.
                    None => {
                        self.fec.skipped(flow, now, false);
                        break;
                    }
                }
            }
        }
    }

    /// Hand one relay or FEC frame of `flow` to the session, through the
    /// ingress queue for striped frames (ADR 0021): a striped frame waits
    /// there while other frames do, or while no path has room. Returns
    /// whether it was sent or queued.
    fn send_frame(&mut self, now: Instant, flow: u32, class: Class, bytes: &[u8]) -> bool {
        if class == Class::Stripe {
            if self.ingress.is_empty() {
                self.session.set_stripe_backlog(0);
                if self
                    .session
                    .stripe_ready(now, bytes.len() + FEC_SPARE_OVERHEAD)
                {
                    return self.send_frame_now(now, flow, class, bytes);
                }
            }
            self.ingress.enqueue(now, flow, bytes.to_vec());
            self.drain_ingress(now);
            return true;
        }
        self.send_frame_now(now, flow, class, bytes)
    }

    /// Send what the ingress queue holds while the paths have room. ECF
    /// may decide to wait for the fastest path (`Session::pick_stripe`).
    /// With no path usable at all, nothing will carry it: the queue is
    /// emptied.
    fn drain_ingress(&mut self, now: Instant) {
        while !self.ingress.is_empty() {
            self.session.set_stripe_backlog(self.ingress.bytes() as u64);
            self.session.set_stripe_waited(self.ingress.oldest(now));
            if !self
                .session
                .stripe_ready(now, MAX_FRAMES + FEC_SPARE_OVERHEAD)
            {
                if !self
                    .session
                    .paths()
                    .any(|p| p.usable_for(Class::Stripe) || p.usable_for(Class::Bulk))
                {
                    self.ingress.flush();
                }
                break;
            }
            let Some(item) = self.ingress.dequeue(now) else {
                break;
            };
            if !self.send_frame_now(now, item.flow, Class::Stripe, &item.frame) {
                self.stats.datagrams_dropped += 1;
            }
        }
        self.session.set_stripe_backlog(self.ingress.bytes() as u64);
    }

    /// Seal one relay or FEC frame of `flow` and hand it to the session.
    /// Returns whether the session took it.
    fn send_frame_now(&mut self, now: Instant, flow: u32, class: Class, bytes: &[u8]) -> bool {
        let Some(cipher) = self.cipher.as_mut() else {
            return false;
        };
        let ptype = cipher.datagram_payload_type();
        let mut sealed = [0u8; MAX_FRAMES + FEC_SPARE_OVERHEAD];
        let Some(payload) = cipher
            .seal_datagram(bytes, &mut sealed)
            .ok()
            .and_then(|n| sealed.get(..n))
        else {
            return false;
        };
        // One label per flow: the scheduler keeps a flow on its path.
        let label = (flow ^ (flow >> 16)) as u16;
        match self
            .session
            .send(now, class, label, ptype, payload, &mut self.transmits)
        {
            Ok(_) => true,
            Err(e) => {
                tracing::trace!(error = ?e, flow, "datagram dropped");
                false
            }
        }
    }

    /// One relayed datagram from the peer, or an FEC frame of a flow.
    fn on_datagram_payload(
        &mut self,
        now: Instant,
        ptype: PayloadType,
        payload: &[u8],
        opened: &mut [u8],
    ) {
        let (Some(cipher), true) = (self.cipher.as_ref(), self.relay) else {
            self.stats.datagrams_dropped += 1;
            return;
        };
        let Some(bytes) = cipher
            .open_datagram(ptype, payload, opened)
            .ok()
            .and_then(|n| opened.get(..n))
        else {
            self.stats.open_rejected += 1;
            return;
        };
        if let Some((flow, f)) = decode_fec(bytes) {
            match f {
                FecFrame::Repair(body) => {
                    self.fec.on_repair(flow, body, now);
                    self.deliver_recovered(flow);
                }
                FecFrame::Report(r) => self.fec.on_report(flow, r),
            }
            return;
        }
        let Some(f) = decode_frame(bytes) else {
            self.stats.open_rejected += 1;
            return;
        };
        if f.fec && !self.fec.received(f.flow, f.seq, bytes, now) {
            // Already given back by a repair.
            return;
        }
        self.deliver_datagram(&f);
        if f.fec {
            let flow = f.flow;
            self.deliver_recovered(flow);
            let mut out = [0u8; 16];
            if let Some(n) = self.fec.report(flow, &mut out)
                && let Some(r) = out.get(..n)
            {
                self.send_frame(now, flow, Class::Rt, r);
            }
        }
    }

    fn deliver_datagram(&mut self, f: &Frame<'_>) {
        let d = Datagram {
            flow: f.flow,
            remote: f.remote,
            mode: f.mode,
            seq: f.seq,
            ttl: f.ttl,
            part: f.part,
            fec: f.fec,
            payload: f.payload.to_vec(),
        };
        push_bounded(&mut self.datagrams, d, &mut self.stats.datagrams_dropped);
    }

    /// Hand on the frames of `flow` that repairs gave back.
    fn deliver_recovered(&mut self, flow: u32) {
        let mut buf = [0u8; crate::fec::SYMBOL];
        while let Some(n) = self.fec.recovered(flow, &mut buf) {
            if let Some(f) = buf.get(..n).and_then(decode_frame) {
                self.deliver_datagram(&f);
            }
        }
    }

    /// Hand a sealed payload of the crypto module to the session.
    fn send_payload(&mut self, now: Instant, class: Class, flow_label: u16, payload: &[u8]) {
        let ptype = self.crypto.payload_type();
        match self
            .session
            .send(now, class, flow_label, ptype, payload, &mut self.transmits)
        {
            Ok(_) => {}
            Err(SessionError::Congested) => self.stats.congested += 1,
            Err(e) => {
                tracing::debug!(error = ?e, ?class, len = payload.len(), "send dropped");
                self.stats.send_dropped += 1;
            }
        }
    }

    fn handle_sealed(
        &mut self,
        now: Instant,
        r: Result<Sealed, CryptoError>,
        buf: &[u8],
        class: Class,
        label: u16,
    ) {
        match r {
            Ok(Sealed::Payload(n)) => {
                if let Some(p) = buf.get(..n) {
                    self.send_payload(now, class, label, p);
                }
            }
            // Handshake messages go everywhere, as control traffic.
            Ok(Sealed::Handshake(n)) => {
                if let Some(p) = buf.get(..n) {
                    self.send_payload(now, Class::Ctrl, 0, p);
                }
            }
            Ok(Sealed::Nothing) => {}
            Err(e) => {
                tracing::debug!(error = ?e, "crypto refused to seal");
                self.stats.send_dropped += 1;
            }
        }
    }

    fn drain_crypto(&mut self, now: Instant) {
        let mut scratch = vec![0u8; BUF];
        // Bounded: the crypto module's own queue is bounded.
        for _ in 0..256 {
            match self.crypto.drain(&mut scratch) {
                Ok(Sealed::Nothing) | Err(_) => return,
                // Packets queued during a handshake lost their class; they
                // are few and go as bulk.
                r => self.handle_sealed(now, r, &scratch, Class::Bulk, 0),
            }
        }
    }
}

/// Queue `item`, or count it in `dropped` if the queue is full.
fn push_bounded<T>(queue: &mut Vec<T>, item: T, dropped: &mut u64) {
    if queue.len() >= OUTPUT_ITEMS {
        *dropped += 1;
    } else {
        queue.push(item);
    }
}
