//! A trace of what the session decided and measured (ADR 0025).
//!
//! Fixed 16-byte records in a ring the session owns, off by default. The
//! caller chooses the kinds it wants ([`Trace::set_mask`]) and drains the
//! ring when it likes; what it does not drain in time is overwritten and
//! counted. Recording reads no clock and formats nothing: the time is the
//! `now` the caller passed in, and a record is three integers.

use crate::ring::Ring;
use crate::time::Instant;

/// One event. `a`, `b` and `c` mean what the record's kind says (see the
/// constants of [`kind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Record {
    /// Low 32 bits of the recording host's clock, microseconds.
    pub t_us: u32,
    pub kind: u8,
    /// Path id, or [`NO_PATH`] for an event of the session.
    pub path: u8,
    pub a: u16,
    pub b: u32,
    pub c: u32,
}

/// `Record::path` of an event that belongs to no path.
pub const NO_PATH: u8 = 0xFF;

impl Record {
    /// Size of a stored record.
    pub const LEN: usize = 16;

    /// The stored form, little-endian.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let [t0, t1, t2, t3] = self.t_us.to_le_bytes();
        let [a0, a1] = self.a.to_le_bytes();
        let [b0, b1, b2, b3] = self.b.to_le_bytes();
        let [c0, c1, c2, c3] = self.c.to_le_bytes();
        [
            t0, t1, t2, t3, self.kind, self.path, a0, a1, b0, b1, b2, b3, c0, c1, c2, c3,
        ]
    }

    /// Read a stored record.
    pub fn from_bytes(b: &[u8; Self::LEN]) -> Self {
        let [
            t0,
            t1,
            t2,
            t3,
            kind,
            path,
            a0,
            a1,
            b0,
            b1,
            b2,
            b3,
            c0,
            c1,
            c2,
            c3,
        ] = *b;
        Record {
            t_us: u32::from_le_bytes([t0, t1, t2, t3]),
            kind,
            path,
            a: u16::from_le_bytes([a0, a1]),
            b: u32::from_le_bytes([b0, b1, b2, b3]),
            c: u32::from_le_bytes([c0, c1, c2, c3]),
        }
    }
}

/// Record kinds. The numbers are part of the stored format.
pub mod kind {
    /// A path changed state. `a`: from (low 4 bits), to (next 4 bits), in
    /// the order of `PathState`. `b`: its queue delay, µs. `c`: the
    /// threshold it is judged against, µs.
    pub const PATH_STATE: u8 = 1;
    /// Periodic, per path. `a`: [`super::flags`]. `b`: bandwidth
    /// estimate, kbit/s. `c`: bytes in flight.
    pub const PATH_SAMPLE: u8 = 2;
    /// Same instant. `a`: loss, per 4096. `b`: smoothed RTT, µs. `c`: RTT
    /// variance, µs.
    pub const PATH_RTT: u8 = 3;
    /// Same instant. `b`: our queue delay towards the peer's reading
    /// (µs, signed). `c`: the peer's relative delay (µs, signed).
    pub const PATH_DELAY: u8 = 4;
    /// Same instant. `b`: stripe window, bytes. `c`: pacing rate, kbit/s.
    pub const PATH_PACE: u8 = 5;
    /// A striped payload found no path (at most one record a
    /// millisecond). `a`: backlog, KiB. `b`: why, 4 bits per path slot
    /// ([`super::refuse`]). `c`: bytes of the payload.
    pub const SCHED_REFUSE: u8 = 8;
    /// The scheduler waited for the fast path rather than use this one
    /// (ECF; at most one record a millisecond). `a`: the fast path. `b`: backlog, bytes. `c`: difference of
    /// smoothed RTT, µs.
    pub const ECF_WAIT: u8 = 9;
    /// A period of the peer clock filter closed (every 10 s; ADR 0029).
    /// `path`: the path of the last exchange. `a`: 1 when `c` is known.
    /// `b`: the peer's clock minus ours, µs, modulo 2^32. `c`: how much
    /// faster the peer's clock runs, parts per billion (signed).
    pub const CLOCK: u8 = 10;
    /// The largest datagram a path is given changed (ADR 0032). `a`: the
    /// new limit, bytes. `b`: times the path was sent back to the base
    /// size. `c`: the limit before.
    pub const PATH_MTU: u8 = 11;
    /// The host was paused. `b`: for how long, µs.
    pub const HOST_PAUSE: u8 = 15;

    /// The mask bit of a kind.
    pub const fn bit(kind: u8) -> u32 {
        1u32 << (kind & 31)
    }
    /// Every kind.
    pub const ALL: u32 = u32::MAX;
    /// The four periodic records of a path.
    pub const SAMPLES: u32 = bit(PATH_SAMPLE) | bit(PATH_RTT) | bit(PATH_DELAY) | bit(PATH_PACE);
}

/// Bits of `a` in a [`kind::PATH_SAMPLE`] record.
pub mod flags {
    pub const STARTUP: u16 = 1;
    /// In service for striped traffic.
    pub const IN_SERVICE: u16 = 1 << 1;
    /// Room in the stripe window for a full payload.
    pub const WINDOW: u16 = 1 << 2;
    /// The queue guard lets striped traffic through.
    pub const QUEUE_CLEAR: u16 = 1 << 3;
    pub const PACE_READY: u16 = 1 << 4;
    /// The path state, in the order of `PathState`, in bits 8 to 11.
    pub const STATE_SHIFT: u16 = 8;
}

/// Why a path did not take a striped payload: 4 bits per slot in `b` of a
/// [`kind::SCHED_REFUSE`] record. An unused slot reads [`NONE`].
pub mod refuse {
    pub const NONE: u32 = 0;
    pub const NOT_IN_SERVICE: u32 = 1;
    pub const WINDOW: u32 = 2;
    pub const QUEUE_GUARD: u32 = 3;
    pub const PACE: u32 = 4;
    /// Free, and passed over to wait for a faster path.
    pub const ECF_WAIT: u32 = 5;
}

/// The ring. `N` records; 0 compiles the trace out.
#[derive(Debug)]
pub struct Trace<const N: usize> {
    ring: Ring<Record, N>,
    mask: u32,
    overwritten: u64,
}

impl<const N: usize> Default for Trace<N> {
    fn default() -> Self {
        Trace {
            ring: Ring::default(),
            mask: 0,
            overwritten: 0,
        }
    }
}

impl<const N: usize> Trace<N> {
    /// Record the kinds whose bit is set ([`kind::bit`]); 0 records
    /// nothing, which is the default.
    pub fn set_mask(&mut self, mask: u32) {
        self.mask = if N == 0 { 0 } else { mask };
    }

    /// Whether `kind` is recorded.
    pub fn wants(&self, kind: u8) -> bool {
        self.mask & kind::bit(kind) != 0
    }

    /// Whether any of the kinds of `mask` is recorded.
    pub fn wants_any(&self, mask: u32) -> bool {
        self.mask & mask != 0
    }

    pub fn push(&mut self, now: Instant, kind: u8, path: u8, a: u16, b: u32, c: u32) {
        if !self.wants(kind) {
            return;
        }
        let record = Record {
            t_us: now.wire_us(),
            kind,
            path,
            a,
            b,
            c,
        };
        if self.ring.push(record).is_some() {
            self.overwritten = self.overwritten.saturating_add(1);
        }
    }

    /// The oldest record not yet taken.
    pub fn pop(&mut self) -> Option<Record> {
        self.ring.pop()
    }

    /// Records lost because the ring was not drained in time.
    pub fn overwritten(&self) -> u64 {
        self.overwritten
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_survives_its_stored_form() {
        let r = Record {
            t_us: 0xDEAD_BEEF,
            kind: kind::SCHED_REFUSE,
            path: NO_PATH,
            a: 0x1234,
            b: 0x0102_0304,
            c: u32::MAX,
        };
        let bytes = r.to_bytes();
        assert_eq!(bytes.len(), Record::LEN);
        assert_eq!(bytes[..4], [0xEF, 0xBE, 0xAD, 0xDE]);
        assert_eq!(Record::from_bytes(&bytes), r);
    }

    #[test]
    fn nothing_is_recorded_until_asked_and_the_oldest_goes_first() {
        let mut t: Trace<2> = Trace::default();
        t.push(Instant::from_micros(1), kind::ECF_WAIT, 0, 0, 0, 0);
        assert_eq!(t.pop(), None);
        t.set_mask(kind::bit(kind::ECF_WAIT));
        for i in 1..=3 {
            t.push(Instant::from_micros(i), kind::ECF_WAIT, 0, 0, 0, 0);
            t.push(Instant::from_micros(i), kind::HOST_PAUSE, 0, 0, 0, 0);
        }
        assert_eq!(t.overwritten(), 1);
        assert_eq!(t.pop().map(|r| r.t_us), Some(2));
        assert_eq!(t.pop().map(|r| r.t_us), Some(3));
        assert_eq!(t.pop(), None);
    }
}
