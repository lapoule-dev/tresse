//! Deterministic network simulator for two sessions (client and PoP) joined
//! by several paths, each with its own one-way delay, loss and up/down state.
//! Time advances in fixed steps; no thread, no clock, fully reproducible.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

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

pub type Sess = Session<8, 1024, 32>;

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
}

impl World {
    pub fn new(links: Vec<Link>, path_cfg: PathConfig) -> Self {
        let k1 = MacKey([1; 16]);
        let k2 = MacKey([2; 16]);
        let now = Instant::from_micros(10_000_000);
        let mut client = Box::new(Sess::new(
            Role::Initiator,
            42,
            SessionKeys {
                tx: k1.clone(),
                rx: k2.clone(),
            },
            [7; 16],
            path_cfg.clone(),
            SessionConfig::default(),
        ));
        let pop = Box::new(Sess::new(
            Role::Responder,
            42,
            SessionKeys { tx: k2, rx: k1 },
            [8; 16],
            path_cfg,
            SessionConfig::default(),
        ));
        for (i, l) in links.iter().enumerate() {
            client
                .add_path(now, i as u8, PathMeta { carrier: l.carrier })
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
        }
    }

    fn enqueue(&mut self, to_pop: bool, out: Out) {
        for (path, bytes) in out.0 {
            let Some(link) = self.links.get(usize::from(path)) else {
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
                let i = usize::from(path);
                if self.busy_until.len() <= i {
                    self.busy_until.resize(i + 1, [self.now; 2]);
                }
                let dir = usize::from(!to_pop);
                let start = self.busy_until[i][dir].max(self.now);
                queued = start - self.now;
                if queued > link.buffer {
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

    /// Advance time by `step`: deliver due datagrams, then run timers.
    pub fn step(&mut self, step: Duration) {
        self.now = self.now + step;
        let now = self.now;
        self.client_in.now = Some(now);
        self.pop_in.now = Some(now);
        let (mut due, rest): (Vec<_>, Vec<_>) =
            self.queue.drain(..).partition(|(at, ..)| *at <= now);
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
        let mut out = Out::default();
        self.client.on_timeout(now, &mut out);
        self.enqueue(true, out);
        let mut out = Out::default();
        self.pop.on_timeout(now, &mut out);
        self.enqueue(false, out);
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
