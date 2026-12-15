//! The user-space stack between an application and the drivers.
//!
//! A second smoltcp interface plays the application's kernel: it connects
//! through an in-memory device that the client driver reads through a
//! [`SplitDevice`]. At the PoP, the test answers the streams itself.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as SInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, Ipv4Address};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tresse_adapt::Policy;
use tresse_core::{PathConfig, PathMeta, PathState, Role, SessionConfig, SessionKeys};
use tresse_crypto::{NullModule, StreamCipher, StreamKeys};
use tresse_io::{
    Accepted, BindSpec, Driver, DriverConfig, DriverHandle, FromStream, MemDevice, MemPeer,
    PathBinding, StreamSetup, bind_udp,
};
use tresse_proto::mac::MacKey;
use tresse_proxy::ProxyRules;
use tresse_stream::Side;
use tresse_usertcp::{Config, SplitDevice, Stack, serve};

const LOCAL: &str = "127.0.0.1:0";
const SERVER: [u8; 4] = [192, 0, 2, 10];

fn config(role: Role) -> DriverConfig {
    let (a, b) = (MacKey([1; 16]), MacKey([2; 16]));
    let keys = if role == Role::Initiator {
        SessionKeys { tx: a, rx: b }
    } else {
        SessionKeys { tx: b, rx: a }
    };
    DriverConfig {
        role,
        session_id: 9,
        keys,
        seed: [role as u8 + 3; 16],
        label_key: [5; 16],
        policy: Policy::Rules,
        path: PathConfig::default(),
        session: SessionConfig::default(),
        crypto_tick: Duration::from_millis(100),
    }
}

fn cipher(initiator: bool) -> StreamCipher {
    let (a, b) = ([7u8; 32], [8u8; 32]);
    let keys = if initiator {
        StreamKeys { seal: a, open: b }
    } else {
        StreamKeys { seal: b, open: a }
    };
    StreamCipher::new(&keys)
}

struct Setup {
    /// The application's side of the client's packet device.
    app: MemPeer,
    /// What reached the PoP through the tunnel, as IP.
    pop_ip: MemPeer,
    accepted: mpsc::Receiver<Accepted>,
    stack: Stack,
    /// The two drivers, kept for their statistics when a test times out.
    client: DriverHandle,
    pop: DriverHandle,
}

/// What both ends and the stack report: printed when a transfer stalls.
async fn dump(stack: &Stack, client: &DriverHandle, pop: &DriverHandle) -> String {
    format!(
        "stack {:?}\nclient {:#?}\npop {:#?}",
        stack.stats(),
        client.stats().await.ok(),
        pop.stats().await.ok()
    )
}

async fn setup(rules: ProxyRules) -> Setup {
    let pop_sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let pop_addr = pop_sock.local_addr().unwrap();
    let (pop_dev, pop_ip) = MemDevice::pair(256);
    let (pop_driver, pop) = Driver::new(config(Role::Responder), Arc::new(pop_dev), NullModule);
    let (pop_driver, accepted) = pop_driver
        .with_streams(StreamSetup::new(cipher(false), Side::Responder))
        .unwrap();
    tokio::spawn(pop_driver.run());
    pop.add_socket(pop_sock).await.unwrap();
    let pop_handle = pop.clone();
    std::mem::forget(pop);

    let (dev, app) = MemDevice::pair(256);
    let dev = Arc::new(dev);
    let stack = Stack::new(Config {
        rules,
        ..Config::default()
    });
    let (new_tx, new_rx) = mpsc::channel(16);
    let split = SplitDevice::new(Arc::clone(&dev), stack.clone(), new_tx);
    tokio::spawn(stack.clone().run(dev));
    let (driver, client) = Driver::new(config(Role::Initiator), Arc::new(split), NullModule);
    let (driver, none) = driver
        .with_streams(StreamSetup::new(cipher(true), Side::Initiator))
        .unwrap();
    tokio::spawn(driver.run());
    std::mem::forget(none);
    tokio::spawn(serve(new_rx, client.clone()));
    let sock = Arc::new(bind_udp(&BindSpec::any(LOCAL.parse().unwrap())).unwrap());
    let socket = client.add_socket(sock).await.unwrap();
    let binding = PathBinding {
        socket,
        remote: Some(pop_addr),
        learn: false,
    };
    client
        .add_path(
            0,
            binding,
            PathMeta {
                carrier: 208_001,
                backup: false,
            },
        )
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            let s = client.stats().await.unwrap();
            if s.paths.iter().any(|p| p.state == PathState::Active) {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("path did not become active");
    let client_handle = client.clone();
    std::mem::forget(client);
    Setup {
        app,
        pop_ip,
        accepted,
        stack,
        client: client_handle,
        pop: pop_handle,
    }
}

/// The application's kernel: a smoltcp interface over queues.
struct Queues {
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
}
struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut VecDeque<Vec<u8>>);
impl smoltcp::phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl smoltcp::phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut p = vec![0u8; len];
        let r = f(&mut p);
        self.0.push_back(p);
        r
    }
}
impl Device for Queues {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;
    fn receive(&mut self, _: SInstant) -> Option<(Rx, Tx<'_>)> {
        let p = self.rx.pop_front()?;
        Some((Rx(p), Tx(&mut self.tx)))
    }
    fn transmit(&mut self, _: SInstant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.tx))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = 1380;
        c
    }
}

struct App {
    iface: Interface,
    sockets: SocketSet<'static>,
    dev: Queues,
    start: Instant,
}

impl App {
    fn new() -> Self {
        let mut dev = Queues {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
        };
        let mut iface = Interface::new(
            IfaceConfig::new(HardwareAddress::Ip),
            &mut dev,
            SInstant::from_micros(0),
        );
        let me = Ipv4Address::new(10, 77, 0, 2);
        iface.update_ip_addrs(|a| {
            a.push(IpCidr::new(IpAddress::Ipv4(me), 24)).unwrap();
        });
        iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(10, 77, 0, 1))
            .unwrap();
        Self {
            iface,
            sockets: SocketSet::new(Vec::new()),
            dev,
            start: Instant::now(),
        }
    }

    fn connect(&mut self, port: u16, local: u16) -> smoltcp::iface::SocketHandle {
        let s = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 256 * 1024]),
            tcp::SocketBuffer::new(vec![0; 256 * 1024]),
        );
        let h = self.sockets.add(s);
        let cx = self.iface.context();
        self.sockets
            .get_mut::<tcp::Socket>(h)
            .connect(cx, (IpAddress::Ipv4(SERVER.into()), port), local)
            .unwrap();
        h
    }

    /// Exchange packets with the device until `step` returns true.
    async fn drive(
        &mut self,
        peer: &mut MemPeer,
        mut step: impl FnMut(&mut tcp::Socket<'static>) -> bool,
        h: smoltcp::iface::SocketHandle,
    ) {
        loop {
            let now = SInstant::from_micros(self.start.elapsed().as_micros() as i64);
            self.iface.poll(now, &mut self.dev, &mut self.sockets);
            for p in self.dev.tx.drain(..) {
                peer.tx.send(p).await.unwrap();
            }
            if step(self.sockets.get_mut::<tcp::Socket>(h)) {
                return;
            }
            if let Ok(Some(p)) = timeout(Duration::from_millis(2), peer.rx.recv()).await {
                self.dev.rx.push_back(p);
                while let Ok(p) = peer.rx.try_recv() {
                    self.dev.rx.push_back(p);
                }
            }
        }
    }
}

/// At the PoP: answer each stream with its input reversed, then finish.
fn reverse_server(mut accepted: mpsc::Receiver<Accepted>) -> mpsc::Receiver<SocketAddr> {
    let (seen_tx, seen) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(a) = accepted.recv().await {
            let seen_tx = seen_tx.clone();
            tokio::spawn(async move {
                let _ = seen_tx.send(tresse_proxy::to_socket_addr(&a.dst)).await;
                let (mut tx, mut rx) = (a.tx, a.rx);
                let mut all = Vec::new();
                while let Some(FromStream::Data(d)) = rx.recv().await {
                    all.extend_from_slice(&d);
                }
                all.reverse();
                for c in all.chunks(16 * 1024) {
                    tx.send(c.to_vec()).await.unwrap();
                }
                tx.finish();
            });
        }
    });
    seen
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_is_terminated_in_user_space() {
    let mut s = setup(ProxyRules {
        ports: vec![80],
        ..ProxyRules::default()
    })
    .await;
    let mut seen = reverse_server(s.accepted);
    let mut app = App::new();
    let h = app.connect(80, 40_000);
    let data = pattern(1 << 20);
    let mut sent = 0;
    let mut closed = false;
    let mut got = Vec::new();
    let mut buf = vec![0u8; 65536];
    let done = timeout(
        Duration::from_secs(20),
        app.drive(
            &mut s.app,
            |sock| {
                if sock.can_send() && sent < data.len() {
                    sent += sock.send_slice(&data[sent..]).unwrap();
                }
                if sent == data.len() && !closed {
                    sock.close();
                    closed = true;
                }
                while sock.can_recv() {
                    let n = sock.recv_slice(&mut buf).unwrap();
                    got.extend_from_slice(&buf[..n]);
                }
                closed && !sock.may_recv() && got.len() == data.len()
            },
            h,
        ),
    )
    .await;
    if done.is_err() {
        let sock = app.sockets.get::<tcp::Socket>(h);
        panic!(
            "transfer timed out: sent {sent}, got {}, app socket {:?} send queue {} \
             recv queue {}\n{}",
            got.len(),
            sock.state(),
            sock.send_queue(),
            sock.recv_queue(),
            dump(&s.stack, &s.client, &s.pop).await
        );
    }
    let mut expect = data;
    expect.reverse();
    assert!(got == expect, "bytes differ");
    let dst = seen.recv().await.unwrap();
    assert_eq!(dst, SocketAddr::from((SERVER, 80)));
    assert_eq!(s.stack.stats().taken, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_traffic_stays_in_the_tunnel() {
    let mut s = setup(ProxyRules {
        ports: vec![80],
        ..ProxyRules::default()
    })
    .await;
    let mut app = App::new();
    let h = app.connect(81, 40_001);
    // One SYN out, then look at the PoP's TUN side.
    app.drive(&mut s.app, |_| true, h).await;
    let p = timeout(Duration::from_secs(3), s.pop_ip.rx.recv())
        .await
        .expect("nothing reached the PoP")
        .unwrap();
    assert_eq!(p[0] >> 4, 4);
    assert_eq!(&p[16..20], &SERVER, "the SYN went through the tunnel");
    assert_eq!(s.stack.stats().taken, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_at_the_pop_resets_the_application() {
    let mut s = setup(ProxyRules::default()).await;
    let mut accepted = s.accepted;
    tokio::spawn(async move {
        while let Some(a) = accepted.recv().await {
            a.tx.reset(16);
        }
    });
    let mut app = App::new();
    let h = app.connect(443, 40_002);
    timeout(
        Duration::from_secs(5),
        app.drive(&mut s.app, |sock| sock.state() == tcp::State::Closed, h),
    )
    .await
    .expect("the application was not reset");
    // The socket is released once closed.
    timeout(Duration::from_secs(2), async {
        while s.stack.stats().open != 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the connection was not released");
}
