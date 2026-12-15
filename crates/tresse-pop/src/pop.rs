//! Dispatcher, handshakes and session lifecycle. See the crate documentation.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tresse_adapt::Policy;
use tresse_core::{PathConfig, Role, SessionConfig};
use tresse_crypto::StreamCipher;
use tresse_crypto::{
    AnyModule, Established, HANDSHAKE_MAX, HandshakePacket, NullModule, Responder, STAGE_INIT,
    STAGE_RESPONSE, StaticKeypair, WgEmbedded, decode_handshake, encode_handshake, from_hex,
    handshake_mac_key, random,
};
use tresse_io::{Driver, DriverConfig, DriverHandle, PacketDevice, Stats, StreamSetup};
use tresse_proto::mac::MacKey;
use tresse_proto::peek_session_id;
use tresse_proxy::{Egress, EgressPolicy, UdpEgress};
use tresse_stream::Side;

use crate::config::{CryptoChoice, PopConfig};
use crate::device::{SESSION_QUEUE, SessionDevice, ip_dst};

/// Handshakes answered per second, at most: each costs Diffie-Hellman
/// operations. A cookie mechanism (WireGuard's) can replace this cap later.
const HANDSHAKES_PER_SECOND: u32 = 200;

/// What the PoP knows of a running session.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub device: String,
    pub session_id: u32,
    pub address: Ipv4Addr,
    pub address6: Option<Ipv6Addr>,
    pub stats: Stats,
}

#[derive(Debug)]
struct DeviceState {
    name: String,
    address: Ipv4Addr,
    address6: Option<Ipv6Addr>,
    session_id: Option<u32>,
    /// Timestamp of the last accepted handshake.
    last_ts: u64,
}

#[derive(Debug, Default)]
struct Shared {
    /// Session id → (device index, driver).
    sessions: HashMap<u32, (usize, DriverHandle)>,
    /// Inner address → the session's packet queue.
    routes: HashMap<IpAddr, mpsc::Sender<Vec<u8>>>,
}

/// Handle to a running PoP.
#[derive(Debug, Clone)]
pub struct PopHandle {
    shared: Arc<Mutex<Shared>>,
    devices: Arc<Vec<(String, Ipv4Addr, Option<Ipv6Addr>)>>,
    local: SocketAddr,
}

impl PopHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Running sessions and their counters.
    pub async fn sessions(&self) -> Vec<SessionInfo> {
        let list: Vec<(u32, usize, DriverHandle)> = match self.shared.lock() {
            Ok(s) => s
                .sessions
                .iter()
                .map(|(id, (d, h))| (*id, *d, h.clone()))
                .collect(),
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for (session_id, d, h) in list {
            let Ok(stats) = h.stats().await else { continue };
            let Some((device, address, address6)) = self.devices.get(d).cloned() else {
                continue;
            };
            out.push(SessionInfo {
                device,
                session_id,
                address,
                address6,
                stats,
            });
        }
        out.sort_by_key(|s| s.session_id);
        out
    }
}

/// The PoP. Build with [`Pop::new`], run with [`Pop::run`].
pub struct Pop<T: PacketDevice> {
    keypair: StaticKeypair,
    hs_key: MacKey,
    crypto: CryptoChoice,
    /// `None`: streams are refused.
    egress: Option<Arc<EgressPolicy>>,
    socket: Arc<UdpSocket>,
    tun: Arc<T>,
    devices: Vec<DeviceState>,
    by_key: HashMap<[u8; 32], usize>,
    shared: Arc<Mutex<Shared>>,
    window: (Instant, u32),
}

impl<T: PacketDevice> std::fmt::Debug for Pop<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pop")
            .field("devices", &self.devices.len())
            .finish_non_exhaustive()
    }
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

impl<T: PacketDevice> Pop<T> {
    /// Build a PoP on a bound socket and a TUN-like device.
    pub fn new(cfg: &PopConfig, socket: UdpSocket, tun: Arc<T>) -> io::Result<(Self, PopHandle)> {
        let private =
            from_hex(&cfg.private_key).ok_or_else(|| bad("private_key: 64 hex digits"))?;
        let keypair = StaticKeypair::from_private(private);
        let mut devices = Vec::new();
        let mut by_key = HashMap::new();
        for (i, d) in cfg.devices.iter().enumerate() {
            let key = from_hex(&d.public_key)
                .ok_or_else(|| bad(format!("device {}: public_key: 64 hex digits", d.name)))?;
            if by_key.insert(key, i).is_some() {
                return Err(bad(format!("device {}: duplicate public key", d.name)));
            }
            if devices.iter().any(|x: &DeviceState| x.address == d.address) {
                return Err(bad(format!("device {}: duplicate address", d.name)));
            }
            if d.address6.is_some()
                && devices
                    .iter()
                    .any(|x: &DeviceState| x.address6 == d.address6)
            {
                return Err(bad(format!("device {}: duplicate IPv6 address", d.name)));
            }
            devices.push(DeviceState {
                name: d.name.clone(),
                address: d.address,
                address6: d.address6,
                session_id: None,
                last_ts: 0,
            });
        }
        let local = socket.local_addr()?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let handle = PopHandle {
            shared: Arc::clone(&shared),
            devices: Arc::new(
                devices
                    .iter()
                    .map(|d| (d.name.clone(), d.address, d.address6))
                    .collect(),
            ),
            local,
        };
        let pop = Self {
            hs_key: handshake_mac_key(&keypair.public),
            keypair,
            crypto: cfg.crypto,
            egress: match cfg.egress.enabled {
                true => Some(Arc::new(cfg.egress.policy().map_err(bad)?)),
                false => None,
            },
            socket: Arc::new(socket),
            tun,
            devices,
            by_key,
            shared,
            window: (Instant::now(), 0),
        };
        Ok((pop, handle))
    }

    /// Run until the socket or the TUN fails.
    pub async fn run(mut self) -> io::Result<()> {
        let router = tokio::spawn(route_from_tun(
            Arc::clone(&self.tun),
            Arc::clone(&self.shared),
        ));
        let mut rx = tresse_io::RecvBatch::new()?;
        let socket = Arc::clone(&self.socket);
        let result = loop {
            match std::future::poll_fn(|cx| rx.poll_recv(&socket, cx)).await {
                Ok(_) => {}
                // ICMP port unreachable and the like surface here: keep going.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    continue;
                }
                Err(e) => break Err(e),
            }
            for (from, data) in rx.datagrams() {
                self.on_datagram(data, from).await;
            }
        };
        router.abort();
        result
    }

    async fn on_datagram(&mut self, data: &[u8], from: SocketAddr) {
        if let Ok(id) = peek_session_id(data) {
            let handle = self
                .shared
                .lock()
                .ok()
                .and_then(|s| s.sessions.get(&id).map(|(_, h)| h.clone()));
            if let Some(h) = handle {
                // The driver verifies the MAC before anything else.
                h.inject(0, from, data.to_vec());
                return;
            }
        }
        let Some(p) = decode_handshake(&self.hs_key, data) else {
            return; // Silent towards junk.
        };
        if p.stage == STAGE_INIT && self.admit_handshake() {
            self.on_handshake(&p, from).await;
        }
    }

    fn admit_handshake(&mut self) -> bool {
        let now = Instant::now();
        if now.duration_since(self.window.0) >= Duration::from_secs(1) {
            self.window = (now, 0);
        }
        self.window.1 += 1;
        self.window.1 <= HANDSHAKES_PER_SECOND
    }

    fn fresh_session_id(&self) -> Option<u32> {
        let shared = self.shared.lock().ok()?;
        for _ in 0..16 {
            let id = u32::from_be_bytes(random()?);
            let taken = shared.sessions.contains_key(&id)
                || self.devices.iter().any(|d| d.session_id == Some(id));
            if id != 0 && !taken {
                return Some(id);
            }
        }
        None
    }

    async fn on_handshake(&mut self, p: &HandshakePacket<'_>, from: SocketAddr) {
        let mut answer = [0u8; HANDSHAKE_MAX];
        let fresh = self.fresh_session_id();
        let mut device = None;
        let by_key = &self.by_key;
        let devices = &self.devices;
        let r = Responder::respond(
            &self.keypair,
            p.message,
            |key, ts| {
                let &i = by_key.get(key)?;
                let d = devices.get(i)?;
                if ts <= d.last_ts {
                    return None; // Replayed or older first message.
                }
                device = Some(i);
                d.session_id.or(fresh)
            },
            &mut answer,
        );
        let (Ok((est, n)), Some(i)) = (r, device) else {
            return;
        };
        if let Err(e) = self.start_session(i, &est).await {
            tracing::warn!(error = %e, "session start failed");
            return;
        }
        let reply = HandshakePacket {
            temp_id: p.temp_id,
            path_id: p.path_id,
            stage: STAGE_RESPONSE,
            message: answer.get(..n).unwrap_or_default(),
        };
        let mut pkt = [0u8; HANDSHAKE_MAX + 64];
        if let Some(len) = encode_handshake(&self.hs_key, &reply, &mut pkt) {
            let _ = self
                .socket
                .send_to(pkt.get(..len).unwrap_or_default(), from)
                .await;
        }
    }

    async fn start_session(&mut self, i: usize, est: &Established) -> io::Result<()> {
        let d = self.devices.get_mut(i).ok_or_else(|| bad("device"))?;
        d.last_ts = est.timestamp;
        d.session_id = Some(est.session_id);
        let address = d.address;
        let address6 = d.address6;
        let name = d.name.clone();

        let (tx, rx) = mpsc::channel(SESSION_QUEUE);
        let device = Arc::new(SessionDevice {
            rx: tokio::sync::Mutex::new(rx),
            tun: Arc::clone(&self.tun),
            address,
            address6,
        });
        let crypto = match self.crypto {
            CryptoChoice::Null => AnyModule::Null(NullModule),
            CryptoChoice::Wireguard => AnyModule::Wg(Box::new(WgEmbedded::new(
                self.keypair.private,
                est.peer_static,
                None,
                None,
                est.session_id & 0x00ff_ffff,
            ))),
        };
        let entropy = || random::<16>().ok_or_else(|| io::Error::other("no entropy"));
        let cfg = DriverConfig {
            role: Role::Responder,
            session_id: est.session_id,
            keys: est.keys.clone(),
            seed: entropy()?,
            label_key: entropy()?,
            policy: Policy::Rules,
            path: PathConfig::default(),
            session: SessionConfig::default(),
            crypto_tick: Duration::from_millis(100),
        };
        let (driver, handle) = Driver::new(cfg, device, crypto);
        let streams = StreamSetup::new(StreamCipher::new(&est.stream_keys), Side::Responder);
        let (driver, accepted) = driver.with_streams(streams)?;
        let driver = match &self.egress {
            Some(policy) => {
                let egress = Egress {
                    policy: Arc::clone(policy),
                    ..Egress::new(EgressPolicy::default())
                };
                tokio::spawn(egress.run(accepted));
                let (driver, datagrams) = driver.with_datagrams()?;
                let udp = UdpEgress::new(Arc::clone(policy));
                tokio::spawn(udp.run(datagrams, handle.clone()));
                driver
            }
            None => driver,
        };
        tokio::spawn(driver.run());
        let index = handle.add_shared_socket(Arc::clone(&self.socket)).await?;
        debug_assert_eq!(index, 0);

        let old = {
            let mut s = self
                .shared
                .lock()
                .map_err(|_| io::Error::other("poisoned"))?;
            if let Some(a) = address6 {
                s.routes.insert(IpAddr::V6(a), tx.clone());
            }
            s.routes.insert(IpAddr::V4(address), tx);
            s.sessions.insert(est.session_id, (i, handle))
        };
        if let Some((_, old)) = old {
            old.shutdown().await;
        }
        tracing::info!(device = %name, session = est.session_id, %address, "session up");
        Ok(())
    }
}

/// Route packets from the TUN to the session owning their destination.
async fn route_from_tun<T: PacketDevice>(tun: Arc<T>, shared: Arc<Mutex<Shared>>) {
    let mut buf = vec![0u8; 2048];
    loop {
        let Ok(n) = tun.recv(&mut buf).await else {
            return;
        };
        let Some(pkt) = buf.get(..n) else { continue };
        let Some(dst) = ip_dst(pkt) else { continue };
        let tx = shared.lock().ok().and_then(|s| s.routes.get(&dst).cloned());
        if let Some(tx) = tx {
            // Full queue: drop, as an overloaded link would.
            let _ = tx.try_send(pkt.to_vec());
        }
    }
}
