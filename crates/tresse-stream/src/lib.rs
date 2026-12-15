//! tresse streams (BRIEF section 4c, ADR 0009): reliable byte streams
//! between a device and its PoP, multiplexed over the session's tagged
//! payloads.
//!
//! The session sends each payload on the path where it arrives first and
//! reports it acknowledged or lost ([`tresse_core`'s `send_tagged` and
//! `poll_outcome`]); this crate decides what goes in each payload and
//! repairs losses. So:
//! - one stream uses every path at once, and order is restored here by
//!   stream offset, with no reordering timer;
//! - a loss is repaired on whichever path is best now, and is not taken as
//!   congestion: the session's per-path pacing is the rate control;
//! - with no usable path the stream simply waits (freezes) and resumes on
//!   the first payload the session accepts;
//! - streams do not block one another: a retransmission concerns its stream.
//!
//! A stream opens with no round trip: `OPEN` travels with the first bytes,
//! and in every payload of the stream until acknowledged, so the receiver
//! learns the stream from whichever payload arrives first.
//!
//! I/O-free, `no_std` without `alloc`, no floating point, no panicking path
//! (ADR 0003). Stream buffers come from the caller through [`Provider`];
//! the window of a stream is fixed by [`Config::window`]. Exact bitmaps (one
//! bit per byte of window) track what was acknowledged, what must be sent
//! again and what was received, so no amount of reordering or loss can
//! make a stream forget a byte.
#![no_std]
#![deny(
    clippy::indexing_slicing,
    clippy::float_arithmetic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]
#![cfg_attr(
    test,
    allow(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic
    )
)]

#[cfg(test)]
extern crate std;

mod bits;
pub mod frame;

use frame::{CREDIT_LEN, DATA_OVERHEAD, Frame, Frames, OPEN_MAX, Writer};

pub use frame::Addr;

/// Credit every receiver grants a new stream before it says more: senders
/// may send this much with the `OPEN`. Every window is at least this.
pub const INITIAL_CREDIT: u64 = 64 * 1024;

/// Reset code: the receiver had no room for a new stream.
pub const REFUSED: u16 = 1;

/// Which side of the session: streams opened by the initiator (the device)
/// have even ids, those of the responder (the PoP) odd ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Initiator,
    Responder,
}

/// Memory for streams, owned by the caller: a growable buffer on a server,
/// a static pool on an embedded target.
pub trait Provider {
    type Buf: AsRef<[u8]> + AsMut<[u8]>;
    /// A buffer of exactly `len` bytes, zeroed; `None` when out of memory.
    fn get(&mut self, len: usize) -> Option<Self::Buf>;
    /// Take back a buffer of a closed stream.
    fn put(&mut self, buf: Self::Buf);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Bytes a stream buffers each way, a multiple of 8, at least
    /// [`INITIAL_CREDIT`]. The rate of one stream is at most
    /// window / round-trip time.
    pub window: u64,
    /// Largest payload handed to the session.
    pub max_payload: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            window: 1024 * 1024,
            max_payload: 1400,
        }
    }
}

impl Config {
    fn send_buf_len(&self) -> usize {
        // Data, then the acknowledged and the to-resend bitmaps.
        (self.window + self.window / 4) as usize
    }
    fn recv_buf_len(&self) -> usize {
        // Data, then the received bitmap.
        (self.window + self.window / 8) as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamError {
    /// No such stream (never opened, or closed).
    Unknown,
    /// No free stream slot, or the provider had no memory.
    NoRoom,
    /// The stream was reset; no more data either way.
    Reset,
    /// Writing after `finish`.
    Finished,
    /// Bad configuration.
    Config,
}

/// Something the application should look at. Flags are kept per stream, so
/// events cannot overflow; each is reported once until it happens again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The peer opened a stream towards `dst`.
    Opened { stream: u32, dst: Addr },
    /// Bytes are ready to read.
    Readable(u32),
    /// Room to write again.
    Writable(u32),
    /// Everything the peer sent was read: it finished.
    Finished(u32),
    /// The peer reset the stream.
    Reset { stream: u32, code: u16 },
    /// Both directions are over; the stream id is now free. Reported last.
    Closed(u32),
}

/// One payload to hand to the session's `send_tagged`, then report back
/// through [`Streams::on_outcome`] (also when the session refused it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transmit {
    pub tag: u32,
    pub len: usize,
    pub stream: u32,
    /// The payload resends the head of its stream: the receiver is blocked
    /// on it. Worth a copy on a second path (`Session::send_tagged_urgent`).
    pub urgent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ResetTx {
    #[default]
    None,
    Pending(u16),
    InFlight(u16),
    Acked,
}

#[derive(Debug)]
struct Stream<B> {
    id: u32,
    send_buf: B,
    recv_buf: B,
    // Send side.
    written: u64,
    acked: u64,
    next_new: u64,
    retx_hint: u64,
    peer_credit: u64,
    fin_at: Option<u64>,
    fin_in_flight: bool,
    fin_acked: bool,
    /// Destination, while our `OPEN` is not acknowledged.
    open: Option<Addr>,
    open_in_flight: u32,
    reset_tx: ResetTx,
    // Receive side.
    read: u64,
    contig: u64,
    credit_sent: u64,
    credit_dirty: bool,
    peer_fin: Option<u64>,
    reset_rx: Option<u16>,
    // Events.
    ev_opened: Option<Addr>,
    ev_readable: bool,
    ev_writable: bool,
    ev_finished: bool,
    ev_reset: bool,
    finished_reported: bool,
    closed_reported: bool,
}

impl<B: AsRef<[u8]> + AsMut<[u8]>> Stream<B> {
    fn new(id: u32, send_buf: B, recv_buf: B, window: u64) -> Self {
        Self {
            id,
            send_buf,
            recv_buf,
            written: 0,
            acked: 0,
            next_new: 0,
            retx_hint: 0,
            peer_credit: INITIAL_CREDIT,
            fin_at: None,
            fin_in_flight: false,
            fin_acked: false,
            open: None,
            open_in_flight: 0,
            reset_tx: ResetTx::None,
            read: 0,
            contig: 0,
            credit_sent: window.min(INITIAL_CREDIT),
            credit_dirty: false,
            peer_fin: None,
            reset_rx: None,
            ev_opened: None,
            ev_readable: false,
            ev_writable: false,
            ev_finished: false,
            ev_reset: false,
            finished_reported: false,
            closed_reported: false,
        }
    }

    fn is_reset(&self) -> bool {
        self.reset_rx.is_some() || self.reset_tx != ResetTx::None
    }

    fn send_done(&self) -> bool {
        self.reset_rx.is_some()
            || self.reset_tx == ResetTx::Acked
            || (self.fin_acked && self.fin_at.is_some_and(|f| self.acked >= f))
    }

    fn recv_done(&self) -> bool {
        self.reset_rx.is_some()
            || self.reset_tx == ResetTx::Acked
            || self.peer_fin.is_some_and(|f| self.read >= f)
    }

    /// Split the send buffer: data, acknowledged bitmap, to-resend bitmap.
    fn send_parts(&mut self, w: u64) -> (&mut [u8], &mut [u8], &mut [u8]) {
        let buf = self.send_buf.as_mut();
        let (data, rest) = buf.split_at_mut((w as usize).min(buf.len()));
        let (acked, retx) = rest.split_at_mut(((w / 8) as usize).min(rest.len()));
        (data, acked, retx)
    }

    fn recv_parts(&mut self, w: u64) -> (&mut [u8], &mut [u8]) {
        let buf = self.recv_buf.as_mut();
        buf.split_at_mut((w as usize).min(buf.len()))
    }

    /// Mark `[off, off + len)` acknowledged and move `acked` forward.
    fn on_acked_range(&mut self, w: u64, off: u64, len: u64) {
        let from = off.max(self.acked);
        let to = off.saturating_add(len).min(self.next_new);
        let before = self.acked;
        {
            let (_, acked_bits, _) = self.send_parts(w);
            if to > from {
                bits::fill(acked_bits, w, from, to - from, true);
            }
        }
        let advance = {
            let acked = self.acked;
            let limit = self.next_new - acked;
            let (_, acked_bits, _) = self.send_parts(w);
            bits::run(acked_bits, w, acked, limit, true)
        };
        if advance > 0 {
            let acked = self.acked;
            let (_, acked_bits, retx_bits) = self.send_parts(w);
            bits::fill(acked_bits, w, acked, advance, false);
            bits::fill(retx_bits, w, acked, advance, false);
            self.acked += advance;
        }
        if self.acked > before && self.fin_at.is_none() {
            self.ev_writable = true;
        }
    }

    fn on_lost_range(&mut self, w: u64, off: u64, len: u64) {
        let from = off.max(self.acked);
        let to = off.saturating_add(len).min(self.next_new);
        if to > from {
            let (_, _, retx_bits) = self.send_parts(w);
            bits::fill(retx_bits, w, from, to - from, true);
            self.retx_hint = self.retx_hint.saturating_add(to - from);
        }
    }

    /// First run of bytes to resend: `(offset, len)`, at most `max`.
    fn next_retx(&mut self, w: u64, max: u64) -> Option<(u64, u64)> {
        if self.retx_hint == 0 {
            return None;
        }
        let acked = self.acked;
        let span = self.next_new - acked;
        let (_, acked_bits, retx_bits) = self.send_parts(w);
        let mut at = acked;
        let end = acked + span;
        while at < end {
            let skip = bits::run(retx_bits, w, at, end - at, false);
            at += skip;
            if at >= end {
                break;
            }
            let n = bits::run(retx_bits, w, at, (end - at).min(max), true);
            // Skip bytes acknowledged meanwhile (by an earlier copy).
            let done = bits::run(acked_bits, w, at, n, true);
            if done > 0 {
                bits::fill(retx_bits, w, at, done, false);
                at += done;
                continue;
            }
            let n = bits::run(acked_bits, w, at, n, false).min(n);
            return Some((at, n));
        }
        self.retx_hint = 0;
        None
    }

    fn has_work(&self, w: u64) -> bool {
        match self.reset_tx {
            ResetTx::Pending(_) => return true,
            ResetTx::None => {}
            _ => return false,
        }
        if self.reset_rx.is_some() {
            return false;
        }
        let open_alone = self.open.is_some() && self.open_in_flight == 0;
        let credit = self.credit_dirty || self.credit_due(w);
        let new = self.next_new < self.written.min(self.peer_credit);
        let fin = self
            .fin_at
            .is_some_and(|f| self.next_new == f && !self.fin_acked && !self.fin_in_flight);
        open_alone || credit || new || fin || self.retx_hint > 0
    }

    /// The window opened by a quarter since the last credit sent.
    fn credit_due(&self, w: u64) -> bool {
        self.peer_fin.is_none() && self.read + w >= self.credit_sent.saturating_add(w / 4)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TagEntry {
    live: bool,
    generation: u16,
    /// Stream slot, or `u16::MAX` for a refusal (`RESET` of a stream that
    /// got no slot).
    slot: u16,
    stream: u32,
    data_off: u64,
    data_len: u32,
    fin: bool,
    open: bool,
    credit: Option<u64>,
    reset: Option<u16>,
    /// Resends the head of the stream (see [`Transmit::urgent`]).
    urgent: bool,
}

const NO_SLOT: u16 = u16::MAX;

/// Window of peer stream ids already seen, so late or repeated payloads of
/// a closed stream do not open it again. Ids of each side grow by two.
#[derive(Debug, Clone)]
struct SeenIds {
    highest: u32,
    words: [u64; 16], // 1024 ids of the peer's parity
    started: bool,
}

impl SeenIds {
    fn new() -> Self {
        Self {
            highest: 0,
            words: [0; 16],
            started: false,
        }
    }

    fn slot(n: u32) -> (usize, u32) {
        let i = (n / 2) % 1024;
        ((i / 64) as usize, i % 64)
    }

    /// Records `id`; false if it was already seen or is too old.
    fn first_time(&mut self, id: u32) -> bool {
        let (w, b) = Self::slot(id);
        if !self.started {
            self.started = true;
            self.highest = id;
            if let Some(x) = self.words.get_mut(w) {
                *x |= 1 << b;
            }
            return true;
        }
        let ahead = id.wrapping_sub(self.highest) as i32 / 2;
        if ahead > 0 {
            let mut n = self.highest;
            for _ in 0..(ahead as u32).min(1024) {
                n = n.wrapping_add(2);
                let (w, b) = Self::slot(n);
                if let Some(x) = self.words.get_mut(w) {
                    *x &= !(1 << b);
                }
            }
            self.highest = id;
        } else if ahead.unsigned_abs() >= 1024 {
            return false;
        }
        let Some(x) = self.words.get_mut(w) else {
            return false;
        };
        if *x & (1 << b) != 0 {
            return false;
        }
        *x |= 1 << b;
        true
    }
}

/// Where a stream stands (see [`Streams::state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamState {
    pub written: u64,
    pub acked: u64,
    pub next_new: u64,
    pub peer_credit: u64,
    pub retx_hint: u64,
    pub payloads_in_flight: usize,
    pub read: u64,
    pub received_contiguous: u64,
    pub credit_sent: u64,
}

/// Statistics, for logs and reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    pub payloads_sent: u64,
    pub payloads_lost: u64,
    pub bytes_resent: u64,
    pub refused: u64,
}

/// Every stream of a session. See the crate documentation.
#[derive(Debug)]
pub struct Streams<P: Provider, const N: usize = 64, const T: usize = 8192> {
    side: Side,
    cfg: Config,
    provider: P,
    slots: [Option<Stream<P::Buf>>; N],
    tags: [TagEntry; T],
    free: [u16; T],
    free_len: usize,
    next_id: u32,
    seen: SeenIds,
    /// Round-robin cursors: transmit and events.
    rr_tx: usize,
    rr_ev: usize,
    /// Peer streams refused for lack of room: `RESET` to send.
    refusals: [Option<u32>; 16],
    stats: Stats,
}

impl<P: Provider, const N: usize, const T: usize> Streams<P, N, T> {
    pub fn new(side: Side, cfg: Config, provider: P) -> Result<Self, StreamError> {
        if cfg.window < INITIAL_CREDIT
            || !cfg.window.is_multiple_of(8)
            || T > usize::from(u16::MAX)
            || N > usize::from(u16::MAX)
            || cfg.max_payload < OPEN_MAX + CREDIT_LEN + DATA_OVERHEAD + 1
        {
            return Err(StreamError::Config);
        }
        let mut free = [0u16; T];
        for (i, f) in free.iter_mut().enumerate() {
            *f = (T - 1 - i) as u16;
        }
        Ok(Self {
            side,
            cfg,
            provider,
            slots: core::array::from_fn(|_| None),
            tags: [TagEntry::default(); T],
            free,
            free_len: T,
            next_id: match side {
                Side::Initiator => 0,
                Side::Responder => 1,
            },
            seen: SeenIds::new(),
            rr_tx: 0,
            rr_ev: 0,
            refusals: [None; 16],
            stats: Stats::default(),
        })
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn provider(&mut self) -> &mut P {
        &mut self.provider
    }

    fn find(&self, id: u32) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.id == id))
    }

    fn stream(&mut self, id: u32) -> Result<&mut Stream<P::Buf>, StreamError> {
        let i = self.find(id).ok_or(StreamError::Unknown)?;
        self.slots
            .get_mut(i)
            .and_then(|s| s.as_mut())
            .ok_or(StreamError::Unknown)
    }

    fn peer_parity(&self, id: u32) -> bool {
        match self.side {
            Side::Initiator => id % 2 == 1,
            Side::Responder => id.is_multiple_of(2),
        }
    }

    fn alloc(&mut self, id: u32) -> Option<usize> {
        let slot = self.slots.iter().position(Option::is_none)?;
        let send = self.provider.get(self.cfg.send_buf_len())?;
        let Some(recv) = self.provider.get(self.cfg.recv_buf_len()) else {
            self.provider.put(send);
            return None;
        };
        if send.as_ref().len() < self.cfg.send_buf_len()
            || recv.as_ref().len() < self.cfg.recv_buf_len()
        {
            self.provider.put(send);
            self.provider.put(recv);
            return None;
        }
        let s = Stream::new(id, send, recv, self.cfg.window);
        if let Some(x) = self.slots.get_mut(slot) {
            *x = Some(s);
        }
        Some(slot)
    }

    // ----- application side -----

    /// Open a stream towards `dst`. Data written at once travels with the
    /// `OPEN`.
    pub fn open(&mut self, dst: Addr) -> Result<u32, StreamError> {
        let id = self.next_id;
        let slot = self.alloc(id).ok_or(StreamError::NoRoom)?;
        self.next_id = self.next_id.wrapping_add(2);
        if let Some(Some(s)) = self.slots.get_mut(slot) {
            s.open = Some(dst);
        }
        Ok(id)
    }

    /// Queue bytes on a stream; returns how many fit in its window.
    pub fn write(&mut self, id: u32, data: &[u8]) -> Result<usize, StreamError> {
        let w = self.cfg.window;
        let s = self.stream(id)?;
        if s.is_reset() {
            return Err(StreamError::Reset);
        }
        if s.fin_at.is_some() {
            return Err(StreamError::Finished);
        }
        let room = (s.acked + w).saturating_sub(s.written);
        let n = (data.len() as u64).min(room) as usize;
        let mut at = s.written;
        let mut left = data.get(..n).unwrap_or_default();
        let (buf, _, _) = s.send_parts(w);
        while !left.is_empty() {
            let pos = (at % w) as usize;
            let chunk = left.len().min(w as usize - pos);
            let (head, tail) = left.split_at(chunk);
            if let Some(d) = buf.get_mut(pos..pos + chunk) {
                d.copy_from_slice(head);
            }
            left = tail;
            at += chunk as u64;
        }
        s.written += n as u64;
        if n < data.len() {
            s.ev_writable = false; // reported again when room frees up
        }
        Ok(n)
    }

    /// No more bytes from us on this stream.
    pub fn finish(&mut self, id: u32) -> Result<(), StreamError> {
        let s = self.stream(id)?;
        if s.is_reset() {
            return Err(StreamError::Reset);
        }
        if s.fin_at.is_none() {
            s.fin_at = Some(s.written);
        }
        Ok(())
    }

    /// Read bytes in order; 0 when nothing is ready (see [`Event`]).
    pub fn read(&mut self, id: u32, out: &mut [u8]) -> Result<usize, StreamError> {
        let w = self.cfg.window;
        let s = self.stream(id)?;
        if s.reset_rx.is_some() {
            return Err(StreamError::Reset);
        }
        let ready = s.contig - s.read;
        let n = (out.len() as u64).min(ready);
        let from = s.read;
        let (buf, rbits) = s.recv_parts(w);
        let mut done = 0u64;
        while done < n {
            let pos = ((from + done) % w) as usize;
            let chunk = ((n - done) as usize).min(w as usize - pos);
            if let (Some(src), Some(dst)) = (
                buf.get(pos..pos + chunk),
                out.get_mut(done as usize..done as usize + chunk),
            ) {
                dst.copy_from_slice(src);
            }
            done += chunk as u64;
        }
        bits::fill(rbits, w, from, n, false);
        s.read += n;
        if s.peer_fin.is_some_and(|f| s.read >= f) && !s.finished_reported {
            s.ev_finished = true;
        }
        Ok(n as usize)
    }

    /// Abort a stream both ways.
    pub fn reset(&mut self, id: u32, code: u16) -> Result<(), StreamError> {
        let s = self.stream(id)?;
        if s.reset_tx == ResetTx::None && s.reset_rx.is_none() {
            s.reset_tx = ResetTx::Pending(code);
        }
        Ok(())
    }

    /// Bytes written and not yet acknowledged by the peer.
    pub fn unacked(&mut self, id: u32) -> Result<u64, StreamError> {
        let s = self.stream(id)?;
        Ok(s.written - s.acked)
    }

    /// Where a stream stands, for logs and diagnostics.
    pub fn state(&self, id: u32) -> Option<StreamState> {
        let i = self.find(id)?;
        let s = self.slots.get(i)?.as_ref()?;
        let in_flight = self
            .tags
            .iter()
            .filter(|t| t.live && t.slot as usize == i && t.stream == id)
            .count();
        Some(StreamState {
            written: s.written,
            acked: s.acked,
            next_new: s.next_new,
            peer_credit: s.peer_credit,
            retx_hint: s.retx_hint,
            payloads_in_flight: in_flight,
            read: s.read,
            received_contiguous: s.contig,
            credit_sent: s.credit_sent,
        })
    }

    /// Next thing for the application. `Closed` frees the stream.
    pub fn poll_event(&mut self) -> Option<Event> {
        for k in 0..N {
            let i = (self.rr_ev + k) % N.max(1);
            let Some(Some(s)) = self.slots.get_mut(i) else {
                continue;
            };
            let id = s.id;
            let ev = if let Some(dst) = s.ev_opened.take() {
                Some(Event::Opened { stream: id, dst })
            } else if s.ev_reset {
                s.ev_reset = false;
                Some(Event::Reset {
                    stream: id,
                    code: s.reset_rx.unwrap_or(0),
                })
            } else if core::mem::take(&mut s.ev_readable) && s.contig > s.read {
                Some(Event::Readable(id))
            } else if core::mem::take(&mut s.ev_finished) && !s.finished_reported {
                s.finished_reported = true;
                Some(Event::Finished(id))
            } else if core::mem::take(&mut s.ev_writable) && !s.is_reset() {
                Some(Event::Writable(id))
            } else if s.send_done() && s.recv_done() && !s.closed_reported {
                s.closed_reported = true;
                if let Some(slot) = self.slots.get_mut(i).and_then(Option::take) {
                    self.provider.put(slot.send_buf);
                    self.provider.put(slot.recv_buf);
                }
                Some(Event::Closed(id))
            } else {
                None
            };
            if ev.is_some() {
                self.rr_ev = (i + 1) % N.max(1);
                return ev;
            }
        }
        None
    }

    // ----- session side -----

    /// Whether some stream has something to send.
    pub fn wants_to_send(&self) -> bool {
        let w = self.cfg.window;
        self.refusals.iter().any(Option::is_some)
            || self.slots.iter().flatten().any(|s| s.has_work(w))
    }

    fn take_tag(&mut self, e: TagEntry) -> Option<u32> {
        if self.free_len == 0 {
            return None;
        }
        self.free_len -= 1;
        let i = *self.free.get(self.free_len)?;
        let t = self.tags.get_mut(usize::from(i))?;
        let generation = t.generation.wrapping_add(1);
        *t = TagEntry {
            live: true,
            generation,
            ..e
        };
        Some((u32::from(generation) << 16) | u32::from(i))
    }

    /// Build the next payload into `out` (at most `Config::max_payload`).
    /// Hand it to the session's `send_tagged` with the tag, then report its
    /// fate with [`Streams::on_outcome`], at once with `acked: false` if the
    /// session refused it.
    pub fn poll_transmit(&mut self, out: &mut [u8]) -> Option<Transmit> {
        if self.free_len == 0 {
            return None;
        }
        let max = out.len().min(self.cfg.max_payload);
        let out = out.get_mut(..max)?;
        // Refusals first: tiny, and they release the peer's memory.
        if let Some(r) = self.refusals.iter_mut().find(|r| r.is_some()) {
            let id = r.take()?;
            let mut wr = Writer::new(out);
            wr.reset(id, REFUSED).ok()?;
            let len = wr.len();
            let tag = self.take_tag(TagEntry {
                slot: NO_SLOT,
                stream: id,
                reset: Some(REFUSED),
                ..TagEntry::default()
            })?;
            self.stats.payloads_sent += 1;
            return Some(Transmit {
                tag,
                len,
                stream: id,
                urgent: false,
            });
        }
        let w = self.cfg.window;
        for k in 0..N {
            let i = (self.rr_tx + k) % N.max(1);
            let Some(Some(s)) = self.slots.get_mut(i) else {
                continue;
            };
            if !s.has_work(w) {
                continue;
            }
            let Some((entry, len)) = Self::build(s, w, i as u16, out, &mut self.stats) else {
                continue;
            };
            let tag = self.take_tag(entry);
            let Some(tag) = tag else {
                // Unreachable: free_len checked above. Undo nothing: the
                // stream's state already counts this payload in flight, so
                // report it lost at once.
                return None;
            };
            self.rr_tx = (i + 1) % N.max(1);
            self.stats.payloads_sent += 1;
            return Some(Transmit {
                tag,
                len,
                stream: entry.stream,
                urgent: entry.urgent,
            });
        }
        None
    }

    fn build(
        s: &mut Stream<P::Buf>,
        w: u64,
        slot: u16,
        out: &mut [u8],
        stats: &mut Stats,
    ) -> Option<(TagEntry, usize)> {
        let mut e = TagEntry {
            slot,
            stream: s.id,
            ..TagEntry::default()
        };
        let mut wr = Writer::new(out);
        if let ResetTx::Pending(code) = s.reset_tx {
            wr.reset(s.id, code).ok()?;
            s.reset_tx = ResetTx::InFlight(code);
            e.reset = Some(code);
            return Some((e, wr.len()));
        }
        if let Some(dst) = s.open {
            wr.open(s.id, &dst).ok()?;
            e.open = true;
            s.open_in_flight += 1;
        }
        if s.credit_dirty || s.credit_due(w) {
            let max = s.read + w;
            wr.credit(s.id, max).ok()?;
            s.credit_sent = max;
            s.credit_dirty = false;
            e.credit = Some(max);
        }
        let room = wr.room().saturating_sub(DATA_OVERHEAD) as u64;
        let room = room.min(u64::from(u16::MAX));
        // Resend first, then new bytes within the peer's credit.
        let run = s.next_retx(w, room).map(|r| (r, true)).or_else(|| {
            let limit = s.written.min(s.peer_credit);
            let n = limit.saturating_sub(s.next_new).min(room);
            let fin_due = s
                .fin_at
                .is_some_and(|f| s.next_new == f && !s.fin_acked && !s.fin_in_flight);
            (n > 0 || fin_due).then_some(((s.next_new, n), false))
        });
        if let Some(((off, n), resend)) = run {
            let end = off + n;
            let fin = s.fin_at == Some(end) && !s.fin_acked && !s.fin_in_flight;
            let id = s.id;
            let head = off <= s.acked;
            let (buf, _, retx_bits) = s.send_parts(w);
            let dst = wr.data(id, off, n as u16, fin).ok()?;
            let mut done = 0u64;
            while done < n {
                let pos = ((off + done) % w) as usize;
                let chunk = ((n - done) as usize).min(w as usize - pos);
                if let (Some(src), Some(d)) = (
                    buf.get(pos..pos + chunk),
                    dst.get_mut(done as usize..done as usize + chunk),
                ) {
                    d.copy_from_slice(src);
                }
                done += chunk as u64;
            }
            if resend {
                e.urgent = head;
                bits::fill(retx_bits, w, off, n, false);
                s.retx_hint = s.retx_hint.saturating_sub(n);
                stats.bytes_resent += n;
            } else {
                s.next_new = end;
            }
            if fin {
                s.fin_in_flight = true;
            }
            e.data_off = off;
            e.data_len = n as u32;
            e.fin = fin;
        }
        if wr.is_empty() {
            return None;
        }
        // An OPEN alone is only worth a payload when none is in flight.
        if e.open && e.credit.is_none() && e.data_len == 0 && !e.fin && s.open_in_flight > 1 {
            s.open_in_flight -= 1;
            return None;
        }
        Some((e, wr.len()))
    }

    /// The session reported a payload's fate (or refused it: `acked` false).
    pub fn on_outcome(&mut self, tag: u32, acked: bool) {
        let i = (tag & 0xFFFF) as usize;
        let generation = (tag >> 16) as u16;
        let Some(t) = self.tags.get_mut(i) else {
            return;
        };
        if !t.live || t.generation != generation {
            return;
        }
        t.live = false;
        let e = *t;
        if self.free_len < T
            && let Some(f) = self.free.get_mut(self.free_len)
        {
            *f = i as u16;
            self.free_len += 1;
        }
        if !acked {
            self.stats.payloads_lost += 1;
        }
        if e.slot == NO_SLOT {
            if !acked && let Some(r) = self.refusals.iter_mut().find(|r| r.is_none()) {
                *r = Some(e.stream);
            }
            return;
        }
        let w = self.cfg.window;
        let Some(Some(s)) = self.slots.get_mut(usize::from(e.slot)) else {
            return;
        };
        if s.id != e.stream {
            return; // the stream closed meanwhile
        }
        if e.open {
            s.open_in_flight = s.open_in_flight.saturating_sub(1);
            if acked {
                s.open = None;
            }
        }
        if let Some(code) = e.reset {
            s.reset_tx = if acked {
                ResetTx::Acked
            } else {
                ResetTx::Pending(code)
            };
            return;
        }
        if let Some(c) = e.credit
            && !acked
            && c == s.credit_sent
        {
            s.credit_dirty = true;
        }
        if e.fin {
            s.fin_in_flight = false;
            if acked {
                s.fin_acked = true;
            }
        }
        if e.data_len > 0 {
            if acked {
                s.on_acked_range(w, e.data_off, u64::from(e.data_len));
            } else {
                s.on_lost_range(w, e.data_off, u64::from(e.data_len));
            }
        }
    }

    /// A tagged payload from the peer (delivered once by the session).
    /// Malformed payloads are ignored whole.
    pub fn on_payload(&mut self, payload: &[u8]) {
        if !Frames::valid(payload) {
            return;
        }
        for f in Frames::new(payload).flatten() {
            match f {
                Frame::Open { stream, dst } => self.on_open(stream, dst),
                Frame::Credit { stream, max } => {
                    if let Ok(s) = self.stream(stream)
                        && max > s.peer_credit
                    {
                        let blocked = s.next_new >= s.peer_credit && s.written > s.next_new;
                        s.peer_credit = max;
                        if blocked {
                            s.ev_writable = true;
                        }
                    }
                }
                Frame::Data {
                    stream,
                    offset,
                    fin,
                    bytes,
                } => self.on_data(stream, offset, fin, bytes),
                Frame::Reset { stream, code } => {
                    if let Ok(s) = self.stream(stream)
                        && s.reset_rx.is_none()
                    {
                        s.reset_rx = Some(code);
                        s.ev_reset = true;
                    }
                }
            }
        }
    }

    fn on_open(&mut self, id: u32, dst: Addr) {
        if !self.peer_parity(id) || self.find(id).is_some() {
            return;
        }
        if !self.seen.first_time(id) {
            return; // a late copy for a stream already closed
        }
        match self.alloc(id) {
            Some(slot) => {
                if let Some(Some(s)) = self.slots.get_mut(slot) {
                    s.ev_opened = Some(dst);
                    // Tell the opener our real window.
                    s.credit_dirty = self.cfg.window > INITIAL_CREDIT;
                }
            }
            None => {
                self.stats.refused += 1;
                if let Some(r) = self.refusals.iter_mut().find(|r| r.is_none()) {
                    *r = Some(id);
                }
            }
        }
    }

    fn on_data(&mut self, id: u32, offset: u64, fin: bool, bytes: &[u8]) {
        let w = self.cfg.window;
        let Ok(s) = self.stream(id) else {
            return;
        };
        if s.reset_rx.is_some() || s.reset_tx != ResetTx::None {
            return;
        }
        let end = offset.saturating_add(bytes.len() as u64);
        if fin {
            s.peer_fin = Some(end);
        }
        // Keep what falls in [contig, read + window): below is a repeat,
        // above breaks the credit we gave.
        let from = offset.max(s.contig);
        let to = end.min(s.read + w);
        if to > from {
            let skip = (from - offset) as usize;
            let src = bytes
                .get(skip..skip + (to - from) as usize)
                .unwrap_or_default();
            let (buf, rbits) = s.recv_parts(w);
            let mut done = 0u64;
            let n = to - from;
            while done < n {
                let pos = ((from + done) % w) as usize;
                let chunk = ((n - done) as usize).min(w as usize - pos);
                if let (Some(d), Some(sr)) = (
                    buf.get_mut(pos..pos + chunk),
                    src.get(done as usize..done as usize + chunk),
                ) {
                    d.copy_from_slice(sr);
                }
                done += chunk as u64;
            }
            bits::fill(rbits, w, from, n, true);
            let contig = s.contig;
            let limit = s.read + w - contig;
            let (_, rbits) = s.recv_parts(w);
            let advance = bits::run(rbits, w, contig, limit, true);
            s.contig += advance;
            if advance > 0 {
                s.ev_readable = true;
            }
        }
        if s.peer_fin.is_some_and(|f| s.read >= f && s.contig >= f) && !s.finished_reported {
            s.ev_finished = true;
        }
    }
}

#[cfg(test)]
mod tests;
