//! Dispatcher, handshakes and session lifecycle. See the crate documentation.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::runtime::Handle as Runtime;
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

/// Stack of a shard's thread: sessions are large plain values (ADR 0003).
const SHARD_STACK: usize = 8 << 20;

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
    /// Cap on the datagrams its session sends per second; 0: none.
    max_pps: u32,
    session_id: Option<u32>,
    /// Timestamp of the last accepted handshake.
    last_ts: u64,
}

/// The sessions of one shard. Read by that shard's thread only, written
/// when a session starts: its lock is not contended.
#[derive(Debug, Default)]
struct Table {
    /// Session id → (device index, driver).
    sessions: HashMap<u32, (usize, DriverHandle)>,
    /// Inner address → the session's packet queue.
    routes: HashMap<IpAddr, mpsc::Sender<Vec<u8>>>,
}

/// The tables of every shard; a session lives in table `id % len`.
type Tables = Arc<Vec<Mutex<Table>>>;

/// Datagrams and TUN packets a shard handed to a session of another shard:
/// a cross-thread hop that steering should make rare.
#[derive(Debug, Default)]
struct Crossings {
    datagrams: AtomicU64,
    packets: AtomicU64,
}

/// Counts of cross-shard hops since start (ADR 0019).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CrossShard {
    /// Session datagrams read by a shard other than the session's.
    pub datagrams: u64,
    /// TUN packets read by a shard other than their session's.
    pub packets: u64,
}

fn shard_of(id: u32, shards: usize) -> usize {
    usize::try_from(id).unwrap_or(0) % shards.max(1)
}

/// What handshakes read and change: one for the whole PoP.
struct Control {
    keypair: StaticKeypair,
    hs_key: MacKey,
    crypto: CryptoChoice,
    /// `None`: streams are refused.
    egress: Option<Arc<EgressPolicy>>,
    devices: Vec<DeviceState>,
    by_key: HashMap<[u8; 32], usize>,
    window: (Instant, u32),
}

/// Handle to a running PoP.
#[derive(Debug, Clone)]
pub struct PopHandle {
    tables: Tables,
    crossings: Arc<Crossings>,
    devices: Arc<Vec<(String, Ipv4Addr, Option<Ipv6Addr>)>>,
    local: SocketAddr,
}

impl PopHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Hops between shards so far.
    pub fn cross_shard(&self) -> CrossShard {
        CrossShard {
            datagrams: self.crossings.datagrams.load(Ordering::Relaxed),
            packets: self.crossings.packets.load(Ordering::Relaxed),
        }
    }

    /// Running sessions and their counters.
    pub async fn sessions(&self) -> Vec<SessionInfo> {
        let list: Vec<(u32, usize, DriverHandle)> = self
            .tables
            .iter()
            .filter_map(|t| t.lock().ok())
            .flat_map(|t| {
                t.sessions
                    .iter()
                    .map(|(id, (d, h))| (*id, *d, h.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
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

/// How a shard gets its socket and its TUN queue.
enum ShardSpec<T> {
    /// Already registered with the runtime [`Pop::run`] is called on.
    Here { socket: UdpSocket, tun: Arc<T> },
    /// Registered in the shard's own thread.
    Thread {
        socket: std::net::UdpSocket,
        tun: Box<dyn FnOnce() -> io::Result<T> + Send>,
    },
}

/// One shard at run time: its socket, its TUN queue, and the runtime its
/// sessions run on.
struct ShardIo<T> {
    socket: Arc<UdpSocket>,
    tun: Arc<T>,
    rt: Runtime,
}

/// What every shard shares.
struct Core<T> {
    control: tokio::sync::Mutex<Control>,
    tables: Tables,
    crossings: Arc<Crossings>,
    io: Vec<ShardIo<T>>,
}

/// The PoP. Build with [`Pop::new`] or [`Pop::sharded`], run with
/// [`Pop::run`].
pub struct Pop<T: PacketDevice> {
    control: Control,
    tables: Tables,
    crossings: Arc<Crossings>,
    shards: Vec<ShardSpec<T>>,
}

impl<T: PacketDevice> std::fmt::Debug for Pop<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pop")
            .field("devices", &self.control.devices.len())
            .field("shards", &self.shards.len())
            .finish_non_exhaustive()
    }
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

impl<T: PacketDevice> Pop<T> {
    /// A PoP on one bound socket and one TUN-like device, run on the
    /// caller's runtime.
    pub fn new(cfg: &PopConfig, socket: UdpSocket, tun: Arc<T>) -> io::Result<(Self, PopHandle)> {
        let local = socket.local_addr()?;
        Self::build(cfg, local, vec![ShardSpec::Here { socket, tun }])
    }

    /// A PoP sharded per core (ADR 0019): one thread per shard, each with
    /// its socket (from [`tresse_io::bind_udp_shards`], in that order) and
    /// a function opening its TUN queue in that thread.
    pub fn sharded<F>(
        cfg: &PopConfig,
        shards: Vec<(std::net::UdpSocket, F)>,
    ) -> io::Result<(Self, PopHandle)>
    where
        F: FnOnce() -> io::Result<T> + Send + 'static,
    {
        let local = shards
            .first()
            .ok_or_else(|| bad("no shard"))?
            .0
            .local_addr()?;
        let specs = shards
            .into_iter()
            .map(|(socket, tun)| ShardSpec::Thread {
                socket,
                tun: Box::new(tun),
            })
            .collect();
        Self::build(cfg, local, specs)
    }

    fn build(
        cfg: &PopConfig,
        local: SocketAddr,
        shards: Vec<ShardSpec<T>>,
    ) -> io::Result<(Self, PopHandle)> {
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
                max_pps: cfg.max_pps_of(d),
                session_id: None,
                last_ts: 0,
            });
        }
        let tables: Tables = Arc::new((0..shards.len()).map(|_| Mutex::default()).collect());
        let crossings = Arc::new(Crossings::default());
        let handle = PopHandle {
            tables: Arc::clone(&tables),
            crossings: Arc::clone(&crossings),
            devices: Arc::new(
                devices
                    .iter()
                    .map(|d| (d.name.clone(), d.address, d.address6))
                    .collect(),
            ),
            local,
        };
        let control = Control {
            hs_key: handshake_mac_key(&keypair.public),
            keypair,
            crypto: cfg.crypto,
            egress: match cfg.egress.enabled {
                true => Some(Arc::new(cfg.egress.policy().map_err(bad)?)),
                false => None,
            },
            devices,
            by_key,
            window: (Instant::now(), 0),
        };
        let pop = Self {
            control,
            tables,
            crossings,
            shards,
        };
        Ok((pop, handle))
    }

    /// Run until a socket or a TUN fails.
    pub async fn run(self) -> io::Result<()> {
        let Self {
            control,
            tables,
            crossings,
            shards,
        } = self;
        let control = tokio::sync::Mutex::new(control);
        let mut here = Vec::new();
        let mut threads = Vec::new();
        for spec in shards {
            match spec {
                ShardSpec::Here { socket, tun } => here.push(ShardIo {
                    socket: Arc::new(socket),
                    tun,
                    rt: Runtime::current(),
                }),
                ShardSpec::Thread { socket, tun } => threads.push((socket, tun)),
            }
        }
        if !here.is_empty() {
            // One shard on the caller's runtime (tests, one core).
            let core = Arc::new(Core {
                control,
                tables,
                crossings,
                io: here,
            });
            return shard(core, 0).await;
        }

        // A thread per shard. Each registers its socket and TUN queue with
        // its own runtime and reports back; once all have, each runs its
        // shard on the shared core.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, mut done_rx) = mpsc::channel::<io::Result<()>>(threads.len());
        let mut starts = Vec::new();
        for (k, (socket, tun)) in threads.into_iter().enumerate() {
            let ready = ready_tx.clone();
            let done = done_tx.clone();
            let (start_tx, start_rx) = std::sync::mpsc::channel::<Arc<Core<T>>>();
            starts.push(start_tx);
            std::thread::Builder::new()
                .name(format!("pop-shard-{k}"))
                .stack_size(SHARD_STACK)
                .spawn(move || {
                    let r = run_thread(k, socket, tun, &ready, &start_rx);
                    let _ = done.blocking_send(r);
                })?;
        }
        drop(ready_tx);
        let mut io = Vec::new();
        for _ in 0..starts.len() {
            match ready_rx.recv() {
                Ok((k, Ok(s))) => io.push((k, s)),
                Ok((_, Err(e))) => return Err(e),
                Err(_) => return Err(io::Error::other("a shard did not start")),
            }
        }
        io.sort_by_key(|(k, _)| *k);
        let core = Arc::new(Core {
            control,
            tables,
            crossings,
            io: io.into_iter().map(|(_, s)| s).collect(),
        });
        for s in &starts {
            let _ = s.send(Arc::clone(&core));
        }
        done_rx
            .recv()
            .await
            .unwrap_or_else(|| Err(io::Error::other("shards stopped")))
    }
}

type Ready<T> = std::sync::mpsc::Sender<(usize, io::Result<ShardIo<T>>)>;

/// The body of a shard's thread.
fn run_thread<T: PacketDevice>(
    k: usize,
    socket: std::net::UdpSocket,
    tun: Box<dyn FnOnce() -> io::Result<T> + Send>,
    ready: &Ready<T>,
    start: &std::sync::mpsc::Receiver<Arc<Core<T>>>,
) -> io::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let io = rt.block_on(async {
        Ok(ShardIo {
            socket: Arc::new(UdpSocket::from_std(socket)?),
            tun: Arc::new(tun()?),
            rt: Runtime::current(),
        })
    });
    let failed = io.is_err();
    let _ = ready.send((k, io));
    if failed {
        return Ok(());
    }
    let core = start
        .recv()
        .map_err(|_| io::Error::other("PoP not started"))?;
    rt.block_on(shard(core, k))
}

/// One shard: its TUN router and its dispatcher, until a failure.
async fn shard<T: PacketDevice>(core: Arc<Core<T>>, k: usize) -> io::Result<()> {
    let io = core.io.get(k).ok_or_else(|| bad("shard"))?;
    let router = tokio::spawn(route_from_tun(
        Arc::clone(&io.tun),
        Arc::clone(&core.tables),
        Arc::clone(&core.crossings),
        k,
    ));
    let mut rx = tresse_io::RecvBatch::new()?;
    let socket = Arc::clone(&io.socket);
    let shards = core.io.len();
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
            if let Ok(id) = peek_session_id(data) {
                let owner = shard_of(id, shards);
                let handle = core
                    .tables
                    .get(owner)
                    .and_then(|t| t.lock().ok())
                    .and_then(|t| t.sessions.get(&id).map(|(_, h)| h.clone()));
                if let Some(h) = handle {
                    if owner != k {
                        core.crossings.datagrams.fetch_add(1, Ordering::Relaxed);
                    }
                    // The driver verifies the MAC before anything else.
                    h.inject(0, from, data.to_vec());
                    continue;
                }
            }
            on_handshake(&core, k, data, from).await;
        }
    };
    router.abort();
    result
}

/// A datagram of no known session: maybe the first message of a handshake.
async fn on_handshake<T: PacketDevice>(core: &Core<T>, k: usize, data: &[u8], from: SocketAddr) {
    let mut control = core.control.lock().await;
    let Some(p) = decode_handshake(&control.hs_key, data) else {
        return; // Silent towards junk.
    };
    if p.stage != STAGE_INIT || !control.admit_handshake() {
        return;
    }
    let mut answer = [0u8; HANDSHAKE_MAX];
    let fresh = control.fresh_session_id(&core.tables, k);
    let mut device = None;
    let Control {
        keypair,
        devices,
        by_key,
        ..
    } = &*control;
    let r = Responder::respond(
        keypair,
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
    let Some(d) = control.devices.get_mut(i) else {
        return;
    };
    d.last_ts = est.timestamp;
    d.session_id = Some(est.session_id);
    let session = SessionSpec {
        device: i,
        name: d.name.clone(),
        address: d.address,
        address6: d.address6,
        max_pps: d.max_pps,
        crypto: control.crypto,
        private: control.keypair.private,
        egress: control.egress.clone(),
    };
    let hs_key = control.hs_key.clone();
    drop(control);

    if let Err(e) = start_session(core, &session, &est).await {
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
    if let (Some(len), Some(io)) = (encode_handshake(&hs_key, &reply, &mut pkt), core.io.get(k)) {
        let _ = io
            .socket
            .send_to(pkt.get(..len).unwrap_or_default(), from)
            .await;
    }
}

impl Control {
    fn admit_handshake(&mut self) -> bool {
        let now = Instant::now();
        if now.duration_since(self.window.0) >= Duration::from_secs(1) {
            self.window = (now, 0);
        }
        self.window.1 += 1;
        self.window.1 <= HANDSHAKES_PER_SECOND
    }

    /// A new session id, on shard `k`: the kernel steers the session's
    /// datagrams to the shard `id % shards`, the one that answered.
    fn fresh_session_id(&self, tables: &Tables, k: usize) -> Option<u32> {
        let shards = u32::try_from(tables.len()).ok()?.max(1);
        let k = u32::try_from(k).ok()?;
        for _ in 0..16 {
            let r = u32::from_be_bytes(random()?);
            let id = r - r % shards + k;
            let taken = tables
                .get(shard_of(id, tables.len()))
                .and_then(|t| t.lock().ok())
                .is_none_or(|t| t.sessions.contains_key(&id))
                || self.devices.iter().any(|d| d.session_id == Some(id));
            if id != 0 && !taken {
                return Some(id);
            }
        }
        None
    }
}

/// What a session needs from the handshake that made it.
struct SessionSpec {
    device: usize,
    name: String,
    address: Ipv4Addr,
    address6: Option<Ipv6Addr>,
    max_pps: u32,
    crypto: CryptoChoice,
    private: [u8; 32],
    egress: Option<Arc<EgressPolicy>>,
}

/// Start the session on the shard its id belongs to, in place of the
/// device's previous one.
async fn start_session<T: PacketDevice>(
    core: &Core<T>,
    s: &SessionSpec,
    est: &Established,
) -> io::Result<()> {
    let owner = shard_of(est.session_id, core.io.len());
    let io = core.io.get(owner).ok_or_else(|| bad("shard"))?;
    let table = core.tables.get(owner).ok_or_else(|| bad("shard"))?;

    let (tx, rx) = mpsc::channel(SESSION_QUEUE);
    let device = Arc::new(SessionDevice {
        rx: tokio::sync::Mutex::new(rx),
        tun: Arc::clone(&io.tun),
        address: s.address,
        address6: s.address6,
    });
    let crypto = match s.crypto {
        CryptoChoice::Null => AnyModule::Null(NullModule),
        CryptoChoice::Wireguard => AnyModule::Wg(Box::new(WgEmbedded::new(
            s.private,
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
    let driver = driver.with_send_limit(s.max_pps);
    let streams = StreamSetup::new(StreamCipher::new(&est.stream_keys), Side::Responder);
    let (driver, accepted) = driver.with_streams(streams)?;
    // Everything of the session runs on its shard's thread.
    let driver = match &s.egress {
        Some(policy) => {
            let egress = Egress {
                policy: Arc::clone(policy),
                ..Egress::new(EgressPolicy::default())
            };
            io.rt.spawn(egress.run(accepted));
            let (driver, datagrams) = driver.with_datagrams()?;
            let udp = UdpEgress::new(Arc::clone(policy));
            io.rt.spawn(udp.run(datagrams, handle.clone()));
            driver
        }
        None => driver,
    };
    io.rt.spawn(driver.run());
    let index = handle.add_shared_socket(Arc::clone(&io.socket)).await?;
    debug_assert_eq!(index, 0);

    let old = {
        let mut t = table.lock().map_err(|_| io::Error::other("poisoned"))?;
        if let Some(a) = s.address6 {
            t.routes.insert(IpAddr::V6(a), tx.clone());
        }
        t.routes.insert(IpAddr::V4(s.address), tx);
        t.sessions.insert(est.session_id, (s.device, handle))
    };
    if let Some((_, old)) = old {
        old.shutdown().await;
    }
    // The device's previous session may have lived on another shard.
    for (j, other) in core.tables.iter().enumerate() {
        if j == owner {
            continue;
        }
        let stale = other.lock().ok().and_then(|mut t| {
            let id = t
                .sessions
                .iter()
                .find(|(_, (d, _))| *d == s.device)
                .map(|(id, _)| *id)?;
            t.routes.retain(|a, _| {
                *a != IpAddr::V4(s.address) && s.address6.is_none_or(|v6| *a != IpAddr::V6(v6))
            });
            t.sessions.remove(&id)
        });
        if let Some((_, h)) = stale {
            h.shutdown().await;
        }
    }
    tracing::info!(device = %s.name, session = est.session_id, address = %s.address, shard = owner, "session up");
    Ok(())
}

/// Route packets from shard `k`'s TUN queue to the session owning their
/// destination. The kernel sends a flow's packets to the queue its last
/// packet was written on, the session's own shard, so the lookup is local;
/// other shards are looked at when it is not.
async fn route_from_tun<T: PacketDevice>(
    tun: Arc<T>,
    tables: Tables,
    crossings: Arc<Crossings>,
    k: usize,
) {
    let mut buf = vec![0u8; 2048];
    loop {
        let Ok(n) = tun.recv(&mut buf).await else {
            return;
        };
        let Some(pkt) = buf.get(..n) else { continue };
        let Some(dst) = ip_dst(pkt) else { continue };
        let lookup = |j: usize| {
            tables
                .get(j)
                .and_then(|t| t.lock().ok())
                .and_then(|t| t.routes.get(&dst).cloned())
        };
        let tx = lookup(k).or_else(|| {
            let tx = (0..tables.len()).filter(|&j| j != k).find_map(lookup);
            if tx.is_some() {
                crossings.packets.fetch_add(1, Ordering::Relaxed);
            }
            tx
        });
        if let Some(tx) = tx {
            // Full queue: drop, as an overloaded link would.
            let _ = tx.try_send(pkt.to_vec());
        }
    }
}
