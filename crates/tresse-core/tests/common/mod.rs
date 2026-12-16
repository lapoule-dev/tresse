//! A two-endpoint harness: real encoding, MAC sealing and authentication
//! between two paths, with time passed explicitly.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use tresse_core::path::{Need, Path, PathState, Role, Transition};
use tresse_core::{Instant, PathConfig, authenticate};
use tresse_proto::frame::encode_all;
use tresse_proto::mac::{MacKey, seal};
use tresse_proto::{Class, Flags, Frag, Frame, Frames, Header, PacketKind, PayloadType};

pub const KEY: MacKey = MacKey([9; 16]);

pub fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Encode and seal one packet.
pub fn packet(kind: PacketKind, class: Class, path_seq: u32, ts: u32, payload: &[u8]) -> Vec<u8> {
    let h = Header {
        kind,
        flags: Flags::default(),
        path_id: 0,
        class,
        session_id: 1,
        path_seq,
        global_seq: path_seq,
        ts_tx_us: ts,
        flow_label: 0,
        frag: Frag::NONE,
        payload_type: if kind == PacketKind::Control {
            PayloadType::NONE
        } else {
            PayloadType::IP
        },
        mac: 0,
    };
    let mut buf = vec![0u8; 32 + payload.len()];
    h.encode(&mut buf).unwrap();
    buf[32..].copy_from_slice(payload);
    seal(&KEY, &mut buf).unwrap();
    buf
}

/// One endpoint: a path plus the transitions it reported.
pub struct End {
    pub path: Path,
    pub transitions: Vec<Transition>,
}

impl End {
    pub fn new(role: Role, now: Instant) -> Self {
        Self {
            path: Path::new(0, role, PathConfig::default(), now, [role as u8 + 1; 8]),
            transitions: Vec::new(),
        }
    }

    fn note(&mut self, t: Option<Transition>) {
        if let Some(t) = t {
            assert!(t.from.can_go_to(t.to), "illegal transition {t:?}");
            self.transitions.push(t);
        }
    }

    pub fn state(&self) -> PathState {
        self.path.state()
    }

    /// Build a data packet if the path accepts it.
    pub fn send_data(&mut self, now: Instant, len: usize) -> Option<Vec<u8>> {
        let seq = self.path.on_sent(now, 32 + len, true).ok()?;
        Some(packet(
            PacketKind::Data,
            Class::Bulk,
            seq,
            now.wire_us(),
            &vec![0u8; len],
        ))
    }

    /// Build control packets for everything the path wants to send.
    pub fn flush_control(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(need) = self.path.poll_transmit(now) {
            let frame = match need {
                Need::Challenge(d) => Frame::PathChallenge(d),
                Need::Response(d) => Frame::PathResponse(d),
                Need::Status(s) => Frame::PathStatus(s),
                Need::MtuAck { id, size } => Frame::MtuAck { id, size },
                // The size of datagrams is the session's business
                // (tests/mtu.rs): here a probe is simply not sent.
                Need::MtuProbe(_) => continue,
            };
            let mut payload = vec![0u8; frame.encoded_len()];
            encode_all(&[frame], &mut payload).unwrap();
            let Ok(seq) = self.path.on_sent(now, 32 + payload.len(), false) else {
                break;
            };
            out.push(packet(
                PacketKind::Control,
                Class::Ctrl,
                seq,
                now.wire_us(),
                &payload,
            ));
        }
        out
    }

    /// Receive one datagram.
    pub fn receive(&mut self, now: Instant, bytes: &[u8]) {
        let Ok(pkt) = authenticate(&KEY, bytes) else {
            return;
        };
        let (_, t) = self.path.on_packet(now, &pkt);
        self.note(t);
        if pkt.is_control() {
            for frame in Frames::new(pkt.payload()).flatten() {
                match frame {
                    Frame::PathChallenge(d) => self.path.on_challenge(d),
                    Frame::PathResponse(d) => {
                        let (_, t) = self.path.on_response(now, d);
                        self.note(t);
                    }
                    Frame::PathStatus(s) => {
                        let t = self.path.on_status(now, &s);
                        self.note(t);
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn tick(&mut self, now: Instant) {
        let t = self.path.on_timeout(now);
        self.note(t);
    }
}

/// A client (initiator) and a PoP (responder) joined by a link with a fixed
/// one-way delay that can be cut.
pub struct Pair {
    pub now: Instant,
    pub client: End,
    pub pop: End,
    pub delay: Duration,
    pub up: bool,
    in_flight: Vec<(Instant, bool, Vec<u8>)>, // (arrival, to_pop, bytes)
}

impl Pair {
    pub fn new(delay: Duration) -> Self {
        let now = Instant::from_micros(1_000_000);
        Self {
            now,
            client: End::new(Role::Initiator, now),
            pop: End::new(Role::Responder, now),
            delay,
            up: true,
            in_flight: Vec::new(),
        }
    }

    pub fn send(&mut self, to_pop: bool, bytes: Vec<u8>) {
        if self.up {
            self.in_flight.push((self.now + self.delay, to_pop, bytes));
        }
    }

    /// Advance time by `step`, delivering packets and flushing control.
    pub fn step(&mut self, step: Duration) {
        self.now = self.now + step;
        let now = self.now;
        let (due, rest): (Vec<_>, Vec<_>) =
            self.in_flight.drain(..).partition(|(at, _, _)| *at <= now);
        self.in_flight = rest;
        for (_, to_pop, bytes) in due {
            if to_pop {
                self.pop.receive(now, &bytes);
            } else {
                self.client.receive(now, &bytes);
            }
        }
        self.client.tick(now);
        self.pop.tick(now);
        for b in self.client.flush_control(now) {
            self.send(true, b);
        }
        for b in self.pop.flush_control(now) {
            self.send(false, b);
        }
    }

    /// Run for `total`, in steps of 1 ms; optionally send client data every `every`.
    pub fn run(&mut self, total: Duration, data_every: Option<Duration>) {
        let steps = total.as_millis() as u64;
        for i in 0..steps {
            if let Some(every) = data_every
                && i % (every.as_millis() as u64).max(1) == 0
            {
                let now = self.now;
                if let Some(p) = self.client.send_data(now, 200) {
                    self.send(true, p);
                }
            }
            self.step(ms(1));
        }
    }

    /// Bring the path up: validation in both directions, then a little traffic.
    pub fn establish(&mut self) {
        // The client speaks first; the PoP answers once it has heard it.
        self.run(ms(200), Some(ms(10)));
        assert_eq!(self.client.state(), PathState::Active, "client not active");
        assert_eq!(self.pop.state(), PathState::Active, "pop not active");
    }
}
