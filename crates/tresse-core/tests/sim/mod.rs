//! Deterministic network simulator for two sessions (client and PoP) joined
//! by several paths, each with its own one-way delay, loss and up/down state.
//! Time advances in fixed steps; no thread, no clock, fully reproducible.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

pub mod mobile;
pub use mobile::Mobile;

use tresse_core::path::Role;
use tresse_core::{
    Deliver, Delivery, Instant, PathConfig, PathMeta, Session, SessionConfig, SessionKeys, Transmit,
};
use tresse_proto::mac::MacKey;
use tresse_proto::{Class, PayloadType};

pub fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[derive(Debug, Clone)]
pub struct Link {
    pub delay: Duration,
    pub up: bool,
    /// Loss in parts per thousand, applied deterministically.
    pub loss_permille: u32,
    /// Extra delay drawn per packet in `[0, jitter]`: packets reorder, as
    /// under netem with jitter.
    pub jitter: Duration,
    /// Bottleneck rate, kbit/s (0: unlimited), with a FIFO buffer of
    /// `buffer` worth of queueing; packets beyond it are dropped.
    pub rate_kbps: u64,
    pub buffer: Duration,
    pub carrier: u32,
}

impl Link {
    pub fn new(delay_ms: u64, carrier: u32) -> Self {
        Self {
            delay: ms(delay_ms),
            up: true,
            loss_permille: 0,
            jitter: Duration::ZERO,
            rate_kbps: 0,
            buffer: Duration::from_millis(100),
            carrier,
        }
    }
}

#[derive(Default)]
struct Out(Vec<(u8, Vec<u8>)>);

impl Transmit for Out {
    fn transmit(&mut self, path_id: u8, datagram: &[u8]) {
        self.0.push((path_id, datagram.to_vec()));
    }
}

/// A delivered payload, as recorded by the receiver.
#[derive(Debug, Clone)]
pub struct Rx {
    pub at: Instant,
    pub path_id: u8,
    pub class: Class,
    pub flow_label: u16,
    pub global_seq: u32,
    pub payload: Vec<u8>,
}

#[derive(Default)]
struct In {
    now: Option<Instant>,
    got: Vec<Rx>,
}

impl Deliver for In {
    fn deliver(&mut self, d: Delivery<'_>) {
        self.got.push(Rx {
            at: self.now.unwrap(),
            path_id: d.path_id,
            class: d.class,
            flow_label: d.flow_label,
            global_seq: d.global_seq,
            payload: d.payload.to_vec(),
        });
    }
}

/// With a stash for reinjection, as `tresse-io` uses.
pub type Sess = Session<8, 1024, 32, Box<[u8]>>;

fn stash() -> Box<[u8]> {
    vec![0u8; tresse_core::HOST_STASH].into_boxed_slice()
}

pub struct World {
    pub now: Instant,
    pub client: Box<Sess>,
    pub pop: Box<Sess>,
    pub links: Vec<Link>,
    queue: Vec<(Instant, u8, bool, Vec<u8>)>, // (arrival, path, to_pop, bytes)
    client_in: In,
    pop_in: In,
    loss_counter: u64,
    /// Per link and direction (to the PoP, to the client): when the
    /// bottleneck is free again.
    busy_until: Vec<[Instant; 2]>,
    pub sent_by_client: Vec<(Instant, u32)>, // (time, sequence number in payload)
    next_payload: u32,
    /// Per link, an optional mobile model driving it every millisecond.
    pub mobile: Vec<Option<Mobile>>,
    /// Common blackouts (tunnels): every link down from `.0` for `.1`.
    pub blackouts: Vec<(Instant, Duration)>,
    /// Sum of the links' capacities, kbit/s, at each millisecond step.
    pub capacity_log: Vec<u64>,
    /// Per link, the sum over steps of its capacity (kbit/s × ms).
    pub link_capacity_sum: Vec<u64>,
    taken: [usize; 2],
    /// Host pauses, client then PoP: until when the end processes nothing
    /// (a descheduled process), and whether on resuming it runs its timers
    /// before reading what queued up meanwhile (the worst order).
    pub paused: [Option<(Instant, bool)>; 2],
    /// Datagrams dropped by a full bottleneck queue.
    pub tail_drops: u64,
    /// The same per direction: towards the PoP, towards the client.
    pub tail_drops_dir: [u64; 2],
    /// Tail drops of packets under 300 bytes (feedback, control, calls),
    /// towards the PoP and towards the client.
    pub tail_drops_small: [u64; 2],
    /// When set, every datagram sent towards the PoP is copied here, with
    /// its path (an observer on the links).
    pub capture: Option<Vec<(u8, Vec<u8>)>>,
    /// Link that carries each path id; by default the link of the same
    /// index.
    link_of: Vec<u8>,
}

impl World {
    pub fn new(links: Vec<Link>, path_cfg: PathConfig) -> Self {
        let k1 = MacKey([1; 16]);
        let k2 = MacKey([2; 16]);
        let now = Instant::from_micros(10_000_000);
        let mut client = Box::new(
            Sess::new(
                Role::Initiator,
                42,
                SessionKeys {
                    tx: k1.clone(),
                    rx: k2.clone(),
                },
                [7; 16],
                path_cfg.clone(),
                SessionConfig::default(),
            )
            .with_stash(stash()),
        );
        let pop = Box::new(
            Sess::new(
                Role::Responder,
                42,
                SessionKeys { tx: k2, rx: k1 },
                [8; 16],
                path_cfg,
                SessionConfig::default(),
            )
            .with_stash(stash()),
        );
        for (i, l) in links.iter().enumerate() {
            client
                .add_path(
                    now,
                    i as u8,
                    PathMeta {
                        carrier: l.carrier,
                        backup: false,
                    },
                )
                .unwrap();
        }
        Self {
            now,
            client,
            pop,
            links,
            queue: Vec::new(),
            client_in: In::default(),
            pop_in: In::default(),
            loss_counter: 0,
            busy_until: Vec::new(),
            sent_by_client: Vec::new(),
            next_payload: 0,
            mobile: Vec::new(),
            blackouts: Vec::new(),
            capacity_log: Vec::new(),
            link_capacity_sum: Vec::new(),
            taken: [0, 0],
            paused: [None, None],
            tail_drops: 0,
            tail_drops_dir: [0; 2],
            tail_drops_small: [0; 2],
            capture: None,
            link_of: (0..=u8::MAX).collect(),
        }
    }

    /// Carry the path `path` over the link `link` from now on.
    pub fn relink(&mut self, path: u8, link: u8) {
        self.link_of[usize::from(path)] = link;
    }

    /// Deliver `bytes` to the PoP now, as an attacker on the path would.
    pub fn inject_to_pop(&mut self, bytes: &[u8]) -> Result<u8, tresse_core::Dropped> {
        let mut out = Out::default();
        let r = self
            .pop
            .on_datagram(self.now, bytes, &mut out, &mut self.pop_in);
        self.enqueue(false, out);
        r
    }

    fn enqueue(&mut self, to_pop: bool, out: Out) {
        if to_pop && let Some(c) = self.capture.as_mut() {
            c.extend(out.0.iter().map(|(p, b)| (*p, b.clone())));
        }
        for (path, bytes) in out.0 {
            let li = usize::from(self.link_of.get(usize::from(path)).copied().unwrap_or(path));
            let Some(link) = self.links.get(li) else {
                continue;
            };
            if !link.up {
                continue;
            }
            self.loss_counter += 1;
            // Deterministic spread of losses: a multiplicative hash of the counter.
            let h = self.loss_counter.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54;
            if (h % 1000) < u64::from(link.loss_permille) {
                continue;
            }
            let mut queued = Duration::ZERO;
            if let Some(tx_us) = (bytes.len() as u64 * 8_000).checked_div(link.rate_kbps) {
                let i = li;
                if self.busy_until.len() <= i {
                    self.busy_until.resize(i + 1, [self.now; 2]);
                }
                let dir = usize::from(!to_pop);
                let start = self.busy_until[i][dir].max(self.now);
                queued = start - self.now;
                if queued > link.buffer {
                    self.tail_drops += 1;
                    self.tail_drops_dir[dir] += 1;
                    if bytes.len() < 300 {
                        self.tail_drops_small[dir] += 1;
                    }
                    continue; // tail drop
                }
                self.busy_until[i][dir] = start + Duration::from_micros(tx_us);
                queued += Duration::from_micros(tx_us);
            }
            let jitter_us = link.jitter.as_micros() as u64;
            let extra = if jitter_us == 0 {
                0
            } else {
                (self.loss_counter.wrapping_mul(0xD6E8_FEB8_6659_FD93) >> 32) % (jitter_us + 1)
            };
            self.queue.push((
                self.now + queued + link.delay + Duration::from_micros(extra),
                path,
                to_pop,
                bytes,
            ));
        }
    }

    /// Start the losses and jitter draws from `seed` instead of 0: the same
    /// scenario on another draw.
    pub fn seed(&mut self, seed: u64) {
        self.loss_counter = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    /// Send a client payload of `class`; the payload carries a sequence number.
    pub fn client_send(&mut self, class: Class, flow: u16, len: usize) {
        let _ = self.try_client_send(class, flow, len);
    }

    /// Like [`World::client_send`], returning the session's verdict.
    pub fn try_client_send(
        &mut self,
        class: Class,
        flow: u16,
        len: usize,
    ) -> Result<(), tresse_core::SessionError> {
        let mut payload = vec![0u8; len.max(4)];
        payload[..4].copy_from_slice(&self.next_payload.to_be_bytes());
        self.sent_by_client.push((self.now, self.next_payload));
        self.next_payload += 1;
        let mut out = Out::default();
        let now = self.now;
        let r = self
            .client
            .send(now, class, flow, PayloadType::IP, &payload, &mut out);
        self.enqueue(true, out);
        r.map(|_| ())
    }

    /// Send a tagged (reliable) client payload; the payload carries `tag`.
    pub fn client_send_tagged(
        &mut self,
        tag: u32,
        len: usize,
    ) -> Result<u8, tresse_core::SessionError> {
        let mut payload = vec![0u8; len.max(4)];
        payload[..4].copy_from_slice(&tag.to_be_bytes());
        let mut out = Out::default();
        let now = self.now;
        let r = self
            .client
            .send_tagged(now, 0, PayloadType::IP, &payload, tag, &mut out);
        self.enqueue(true, out);
        r
    }

    pub fn pop_send(&mut self, class: Class, flow: u16, len: usize) {
        let payload = vec![0u8; len];
        let mut out = Out::default();
        let now = self.now;
        let _ = self
            .pop
            .send(now, class, flow, PayloadType::IP, &payload, &mut out);
        self.enqueue(false, out);
    }

    /// Apply the mobile models and blackouts for the current millisecond.
    fn evolve(&mut self) {
        let now = self.now;
        let dark = self
            .blackouts
            .iter()
            .any(|&(at, d)| now >= at && now < at + d);
        let mut capacity = 0;
        for (i, link) in self.links.iter_mut().enumerate() {
            if let Some(Some(m)) = self.mobile.get_mut(i) {
                m.step(link);
            }
            if dark {
                link.up = false;
            }
            if self.link_capacity_sum.len() <= i {
                self.link_capacity_sum.resize(i + 1, 0);
            }
            if link.up {
                capacity += link.rate_kbps;
                self.link_capacity_sum[i] += link.rate_kbps;
            }
        }
        self.capacity_log.push(capacity);
    }

    /// Send a tagged payload from the client (`to_pop`) or the PoP.
    pub fn send_tagged(
        &mut self,
        to_pop: bool,
        payload: &[u8],
        tag: u32,
    ) -> Result<u8, tresse_core::SessionError> {
        self.send_tagged_with(to_pop, payload, tag, false)
    }

    /// As `send_tagged`; `urgent` sends a copy on a second path.
    pub fn send_tagged_with(
        &mut self,
        to_pop: bool,
        payload: &[u8],
        tag: u32,
        urgent: bool,
    ) -> Result<u8, tresse_core::SessionError> {
        let mut out = Out::default();
        let now = self.now;
        let s = if to_pop {
            &mut self.client
        } else {
            &mut self.pop
        };
        let r = if urgent {
            s.send_tagged_urgent(now, 0, PayloadType::STREAM_CLEAR, payload, tag, &mut out)
        } else {
            s.send_tagged(now, 0, PayloadType::STREAM_CLEAR, payload, tag, &mut out)
        };
        self.enqueue(to_pop, out);
        r
    }

    /// Payloads delivered since the last call, at the PoP (`at_pop`) or the
    /// client.
    pub fn take_received(&mut self, at_pop: bool) -> Vec<Rx> {
        let (got, i) = if at_pop {
            (&self.pop_in.got, 0)
        } else {
            (&self.client_in.got, 1)
        };
        let new = got[self.taken[i]..].to_vec();
        self.taken[i] = got.len();
        new
    }

    /// Advance time by `step`: deliver due datagrams, then run timers.
    /// Whether the client (`pop` false) or the PoP is paused now.
    pub fn is_paused(&self, pop: bool) -> bool {
        self.paused[usize::from(pop)].is_some_and(|(until, _)| self.now < until)
    }

    /// Pause one end for `d`: it neither reads, sends nor runs timers.
    pub fn pause(&mut self, pop: bool, d: Duration, timers_first: bool) {
        self.paused[usize::from(pop)] = Some((self.now + d, timers_first));
    }

    pub fn step(&mut self, step: Duration) {
        self.now = self.now + step;
        self.evolve();
        let now = self.now;
        self.client_in.now = Some(now);
        self.pop_in.now = Some(now);
        let held = [self.is_paused(false), self.is_paused(true)];
        // An end resuming now with timers first runs them before reading.
        for end in [false, true] {
            let i = usize::from(end);
            if let Some((until, timers_first)) = self.paused[i]
                && now >= until
            {
                self.paused[i] = None;
                if timers_first {
                    let mut out = Out::default();
                    if end {
                        self.pop.on_timeout(now, &mut out);
                    } else {
                        self.client.on_timeout(now, &mut out);
                    }
                    self.enqueue(!end, out);
                }
            }
        }
        let (mut due, rest): (Vec<_>, Vec<_>) = self
            .queue
            .drain(..)
            .partition(|(at, _, to_pop, _)| *at <= now && !held[usize::from(*to_pop)]);
        self.queue = rest;
        due.sort_by_key(|(at, ..)| *at);
        for (_, _, to_pop, bytes) in due {
            let mut out = Out::default();
            if to_pop {
                let _ = self
                    .pop
                    .on_datagram(now, &bytes, &mut out, &mut self.pop_in);
                self.enqueue(false, out);
            } else {
                let _ = self
                    .client
                    .on_datagram(now, &bytes, &mut out, &mut self.client_in);
                self.enqueue(true, out);
            }
        }
        if !held[0] {
            let mut out = Out::default();
            self.client.on_timeout(now, &mut out);
            self.enqueue(true, out);
        }
        if !held[1] {
            let mut out = Out::default();
            self.pop.on_timeout(now, &mut out);
            self.enqueue(false, out);
        }
    }

    /// Run for `total` in 1 ms steps, calling `each` before every step.
    pub fn run(&mut self, total: Duration, mut each: impl FnMut(&mut World, u64)) {
        for i in 0..total.as_millis() as u64 {
            each(self, i);
            self.step(ms(1));
        }
    }

    pub fn pop_received(&self) -> &[Rx] {
        &self.pop_in.got
    }

    pub fn client_received(&self) -> &[Rx] {
        &self.client_in.got
    }

    /// Largest gap between consecutive deliveries at the PoP of `class`
    /// within `[from, to]`.
    pub fn max_gap_at_pop(&self, class: Class, from: Instant, to: Instant) -> Duration {
        let times: Vec<Instant> = self
            .pop_in
            .got
            .iter()
            .filter(|r| r.class == class && r.at >= from && r.at <= to)
            .map(|r| r.at)
            .collect();
        times
            .windows(2)
            .map(|w| w[1] - w[0])
            .max()
            .unwrap_or(Duration::ZERO)
    }
}
