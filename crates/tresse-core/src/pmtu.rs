//! The largest datagram a path carries, found by probing (RFC 8899,
//! "Packetization Layer Path MTU Discovery for Datagram Transports", as
//! QUIC applies it in RFC 9000 section 14). ADR 0032.
//!
//! A path starts at [`BASE`], which every path must carry, and tries
//! larger datagrams: a control packet padded to the size on trial, which
//! the peer answers with the size it received. Probes are not data: one
//! that is lost says the size does not pass, never that the path is
//! congested. Sizes are of the whole datagram as the session builds it
//! (the UDP payload).
//!
//! The search tries the ceiling first, since most paths carry it, then
//! halves the interval between the largest size that passed and the
//! smallest that did not. Later, a larger size is tried again now and
//! then (routes change), and a run of losses of large datagrams sends the
//! path back to [`BASE`] (a black hole: the route's MTU shrank and no
//! ICMP message says so).

use core::time::Duration;

use crate::time::Instant;

/// What every path is taken to carry: QUIC's minimum (RFC 9000 section
/// 14.1), under IPv6's 1280-byte links once IP and UDP headers are off.
pub const BASE: u16 = 1200;
/// Largest size tried by default: a 1500-byte link under IPv6 and UDP.
pub const CEILING: u16 = 1452;
/// Probes of one size before it is given up (RFC 8899 `MAX_PROBES`).
pub const MAX_PROBES: u8 = 3;
/// The same on a path that loses packets: three probes lost in a row
/// there say little about the size (at 10 % of loss, once in a thousand
/// searches; six, once in a million).
pub const MAX_PROBES_LOSSY: u8 = 6;
/// The search stops when the interval is this narrow.
const STEP: u16 = 8;
/// A found size is tried upwards again after this long (RFC 8899
/// `PMTU_RAISE_TIMER`).
pub const RAISE: Duration = Duration::from_secs(600);
/// Large datagrams lost in a row, none acknowledged, before the path is
/// taken for a black hole.
pub const BLACK_HOLE: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Not searching: the path is not in service yet.
    Off,
    Search {
        target: u16,
        tries: u8,
        /// When the next probe of this size is due (or the size given up).
        due: Instant,
    },
    /// Settled; `again` is when a larger size is tried once more.
    Done { again: Option<Instant> },
}

/// The search of one path.
#[derive(Debug, Clone, Copy)]
pub struct Pmtu {
    /// Largest size known to pass.
    limit: u16,
    /// Smallest size known not to pass (one above the ceiling at first).
    failed: u16,
    ceiling: u16,
    state: State,
    /// Number of the last probe sent; the `tries` before it are still
    /// accepted.
    id: u16,
    big_lost: u8,
    /// A datagram of at most [`BASE`] passed since the first of them.
    small_passed: bool,
    black_holes: u32,
}

/// A probe to send now: its number and the datagram's whole size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub id: u16,
    pub size: u16,
}

impl Pmtu {
    pub const fn new(ceiling: u16) -> Self {
        let ceiling = if ceiling < BASE { BASE } else { ceiling };
        Self {
            limit: BASE,
            failed: ceiling + 1,
            ceiling,
            state: State::Off,
            id: 0,
            big_lost: 0,
            small_passed: false,
            black_holes: 0,
        }
    }

    /// Largest datagram the path may be given.
    pub const fn limit(&self) -> usize {
        self.limit as usize
    }

    /// Whether the search has settled.
    pub const fn settled(&self) -> bool {
        matches!(self.state, State::Done { .. })
    }

    /// Times the path was sent back to [`BASE`].
    pub const fn black_holes(&self) -> u32 {
        self.black_holes
    }

    /// The path came into service: search from what is known.
    pub fn start(&mut self, now: Instant) {
        if self.state == State::Off {
            self.aim(now);
        }
    }

    /// Whether [`Pmtu::poll`] has something to do at `now`: one
    /// comparison, for the path asks at every packet.
    #[inline]
    pub fn due(&self, now: Instant) -> bool {
        match self.state {
            State::Off => true,
            State::Search { due, .. } => now >= due,
            State::Done { again } => again.is_some_and(|t| now >= t),
        }
    }

    /// The path left service, or its route may have changed: forget.
    pub fn reset(&mut self) {
        *self = Self {
            id: self.id,
            black_holes: self.black_holes,
            ..Self::new(self.ceiling)
        };
    }

    /// Choose the next size to try, or settle.
    fn aim(&mut self, now: Instant) {
        let top = self.failed - 1;
        let target = if self.limit >= top {
            None
        } else if top == self.ceiling {
            // Nothing failed yet: most paths carry the ceiling.
            Some(top)
        } else if top - self.limit <= STEP {
            None
        } else {
            Some(self.limit + (top - self.limit) / 2)
        };
        self.state = match target {
            Some(target) => State::Search {
                target,
                tries: 0,
                due: now,
            },
            // Routes change: a larger size is tried again later.
            None => State::Done {
                again: (self.limit < self.ceiling).then(|| now + RAISE),
            },
        };
    }

    /// The probe to send at `now`, if one is due. `timeout` is how long
    /// an answer is waited for (a few round trips); `lossy` says the path
    /// loses packets of any size.
    pub fn poll(&mut self, now: Instant, timeout: Duration, lossy: bool) -> Option<Probe> {
        let max_probes = if lossy { MAX_PROBES_LOSSY } else { MAX_PROBES };
        loop {
            match self.state {
                State::Off => return None,
                State::Done { again } => {
                    if again.is_none_or(|t| now < t) {
                        return None;
                    }
                    // What failed may pass now.
                    self.failed = self.ceiling + 1;
                    self.aim(now);
                }
                State::Search { target, tries, due } => {
                    // The comparison `deadline` promises: a deadline
                    // reached is one acted on.
                    if now < due {
                        return None;
                    }
                    if tries >= max_probes {
                        self.failed = target;
                        self.aim(now);
                        continue;
                    }
                    self.id = self.id.wrapping_add(1);
                    self.state = State::Search {
                        target,
                        tries: tries + 1,
                        due: now + timeout,
                    };
                    return Some(Probe {
                        id: self.id,
                        size: target,
                    });
                }
            }
        }
    }

    /// When [`Pmtu::poll`] next has something to do.
    pub fn deadline(&self) -> Option<Instant> {
        match self.state {
            State::Off => None,
            State::Done { again } => again,
            State::Search { due, .. } => Some(due),
        }
    }

    /// The peer received probe `id` in a datagram of `size` bytes.
    pub fn on_ack(&mut self, now: Instant, id: u16, size: u16) {
        let State::Search { target, tries, .. } = self.state else {
            return;
        };
        // One of the probes of this size, and the size it was sent at: a
        // datagram cut or padded on the way proves nothing.
        let age = self.id.wrapping_sub(id);
        if size != target || age >= u16::from(tries) {
            return;
        }
        self.limit = target;
        self.big_lost = 0;
        self.small_passed = false;
        self.aim(now);
    }

    /// The fate of a datagram of `bytes` on the path. A run of large ones
    /// lost while none passes sends the path back to [`BASE`]; returns
    /// true when that happens.
    pub fn on_fate(&mut self, bytes: usize, lost: bool) -> bool {
        if self.limit == BASE {
            return false;
        }
        if bytes <= usize::from(BASE) {
            // A small one passing while large ones are lost is what tells
            // a size limit from a link that carries nothing (RFC 8899
            // section 4.3 confirms with a probe of the base size).
            if !lost && self.big_lost > 0 {
                self.small_passed = true;
            }
            return false;
        }
        if !lost {
            self.big_lost = 0;
            self.small_passed = false;
            return false;
        }
        self.big_lost = self.big_lost.saturating_add(1);
        if self.big_lost < BLACK_HOLE || !self.small_passed {
            return false;
        }
        // What passed may no longer do: back to the base, and the size
        // just lost is tried first. A full queue also drops large
        // datagrams and lets small ones in; one probe then gives the
        // size back, where a search from below would take a dozen.
        let was = self.limit;
        self.limit = BASE;
        self.failed = was + 1;
        self.big_lost = 0;
        self.small_passed = false;
        self.black_holes = self.black_holes.saturating_add(1);
        self.state = State::Search {
            target: was,
            tries: 0,
            due: Instant::ZERO,
        };
        true
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const TIMEOUT: Duration = Duration::from_millis(100);

    /// Run the search over a path that carries datagrams up to `mtu`;
    /// returns the limit found, the probes sent and the time taken.
    fn search(p: &mut Pmtu, mtu: u16, from: Instant) -> (usize, u32, Duration) {
        let (mut now, mut probes) = (from, 0);
        p.start(from);
        while !p.settled() {
            if let Some(probe) = p.poll(now, TIMEOUT, false) {
                probes += 1;
                if probe.size <= mtu {
                    p.on_ack(now + Duration::from_millis(20), probe.id, probe.size);
                }
            }
            now = now + Duration::from_millis(10);
            assert!(now.saturating_since(from) < Duration::from_secs(60));
        }
        (p.limit(), probes, now.saturating_since(from))
    }

    #[test]
    fn a_path_that_carries_the_ceiling_needs_one_probe() {
        let mut p = Pmtu::new(CEILING);
        assert_eq!(p.limit(), 1200);
        let (limit, probes, took) = search(&mut p, 1500, Instant::from_micros(1));
        assert_eq!((limit, probes), (1452, 1));
        assert!(took < Duration::from_millis(100));
    }

    #[test]
    fn the_search_finds_any_mtu_within_a_step() {
        for mtu in [
            1200u16, 1201, 1232, 1252, 1280, 1332, 1400, 1420, 1444, 1451, 1452,
        ] {
            let mut p = Pmtu::new(CEILING);
            let (limit, probes, took) = search(&mut p, mtu, Instant::from_micros(1));
            assert!(limit <= usize::from(mtu), "{mtu}: {limit}");
            assert!(
                usize::from(mtu) - limit <= usize::from(STEP),
                "{mtu}: {limit}"
            );
            assert!(probes <= 20, "{mtu}: {probes} probes");
            assert!(took < Duration::from_secs(3), "{mtu}: {took:?}");
        }
    }

    #[test]
    fn nothing_is_probed_before_the_path_is_in_service() {
        let mut p = Pmtu::new(CEILING);
        assert_eq!(p.poll(Instant::from_micros(1), TIMEOUT, false), None);
        assert_eq!(p.deadline(), None);
    }

    #[test]
    fn an_answer_for_another_size_or_an_old_probe_is_ignored() {
        let mut p = Pmtu::new(CEILING);
        p.start(Instant::from_micros(1));
        let now = Instant::from_micros(1);
        let probe = p.poll(now, TIMEOUT, false).unwrap();
        p.on_ack(now, probe.id, probe.size - 1);
        p.on_ack(now, probe.id.wrapping_sub(1), probe.size);
        p.on_ack(now, probe.id.wrapping_add(1), probe.size);
        assert_eq!(p.limit(), 1200);
        p.on_ack(now, probe.id, probe.size);
        assert_eq!(p.limit(), 1452);
    }

    #[test]
    fn a_larger_size_is_tried_again_later() {
        let mut p = Pmtu::new(CEILING);
        let start = Instant::from_micros(1);
        let (limit, _, took) = search(&mut p, 1300, start);
        assert!(limit <= 1300);
        let found = start + took;
        // Quiet until the raise timer, then the ceiling is tried again.
        assert_eq!(
            p.poll(found + Duration::from_secs(599), TIMEOUT, false),
            None
        );
        let again = found + RAISE + Duration::from_secs(1);
        assert_eq!(p.poll(again, TIMEOUT, false).map(|x| x.size), Some(1452));
        // The route now carries it.
        let (limit, _, _) = search(&mut p, 1500, again);
        assert_eq!(limit, 1452);
    }

    #[test]
    fn a_run_of_large_losses_is_a_black_hole() {
        let mut p = Pmtu::new(CEILING);
        let start = Instant::from_micros(1);
        search(&mut p, 1500, start);
        // Small datagrams lost, or large ones mixed with successes: no.
        for _ in 0..50 {
            assert!(!p.on_fate(800, true));
            assert!(!p.on_fate(1400, true));
            assert!(!p.on_fate(1400, false));
        }
        assert_eq!(p.limit(), 1452);
        // A link that carries nothing at all is cut, not too narrow.
        for _ in 0..50 {
            assert!(!p.on_fate(1400, true));
            assert!(!p.on_fate(800, true));
        }
        assert!(!p.on_fate(1400, false));
        // Large ones lost while a small one passes: the size is the cause.
        let fell = (0..BLACK_HOLE)
            .filter(|_| {
                p.on_fate(800, false);
                p.on_fate(1400, true)
            })
            .count();
        assert_eq!((fell, p.limit(), p.black_holes()), (1, 1200, 1));
        // The search resumes below what used to pass.
        let (limit, _, _) = search(&mut p, 1300, start + Duration::from_secs(5));
        assert!((1292..=1300).contains(&limit), "{limit}");
        // A false alarm (a full queue drops large datagrams too): the
        // size is back with the first probe.
        let mut p = Pmtu::new(CEILING);
        search(&mut p, 1500, start);
        for _ in 0..BLACK_HOLE {
            p.on_fate(800, false);
            p.on_fate(1400, true);
        }
        assert_eq!(p.limit(), 1200);
        let (limit, probes, _) = search(&mut p, 1500, start + Duration::from_secs(5));
        assert_eq!((limit, probes), (1452, 1));
    }

    /// An instant counts microseconds and a timeout may not be a whole
    /// number of them: at the deadline, the probe is due.
    #[test]
    fn the_deadline_is_one_the_poll_acts_on() {
        let mut p = Pmtu::new(CEILING);
        let timeout = Duration::from_nanos(246_145_229);
        let mut now = Instant::from_micros(1_335_259);
        p.start(Instant::from_micros(1));
        for _ in 0..200 {
            if p.settled() {
                break;
            }
            let Some(at) = p.deadline() else {
                break;
            };
            now = now.max(at);
            p.poll(now, timeout, false);
            assert!(p.deadline().is_none_or(|t| t > now));
        }
        assert!(p.settled());
    }

    #[test]
    fn a_ceiling_below_the_base_is_the_base() {
        let mut p = Pmtu::new(900);
        p.start(Instant::from_micros(1));
        assert_eq!(p.poll(Instant::from_micros(1), TIMEOUT, false), None);
        assert_eq!(p.limit(), 1200);
    }
}
