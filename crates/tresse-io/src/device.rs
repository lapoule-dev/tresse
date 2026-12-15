//! Sources and sinks of inner packets.

use std::future::Future;
use std::io;

use tokio::sync::{Mutex, mpsc};

/// A device that carries whole IP packets: a TUN interface on Linux and
/// macOS, `packetFlow` on iOS (PR 12), an in-memory channel in tests.
pub trait PacketDevice: Send + Sync + 'static {
    /// Receive one packet into `buf`; returns its length.
    fn recv(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;
    /// Send one packet.
    fn send(&self, packet: &[u8]) -> impl Future<Output = io::Result<usize>> + Send;
    /// Receive one packet if one is already queued, without waiting
    /// (`WouldBlock` otherwise). Lets the driver handle a batch of packets
    /// per wake-up; the default never has one.
    fn try_recv(&self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::WouldBlock.into())
    }
    /// Send every packet of `packets`, draining it; returns how many were
    /// accepted. A device that can coalesce them (TUN with offload) writes
    /// them in fewer, larger writes; the default sends one at a time.
    fn send_many(
        &self,
        packets: &mut Vec<Vec<u8>>,
    ) -> impl Future<Output = io::Result<usize>> + Send {
        async move {
            let mut sent = 0;
            let mut first_err = None;
            for p in packets.drain(..) {
                match self.send(&p).await {
                    Ok(_) => sent += 1,
                    Err(e) => {
                        first_err.get_or_insert(e);
                    }
                }
            }
            match first_err {
                Some(e) if sent == 0 => Err(e),
                _ => Ok(sent),
            }
        }
    }
}

/// A shared device is a device (the shards of a PoP share one in tests).
impl<D: PacketDevice> PacketDevice for std::sync::Arc<D> {
    fn recv(&self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send {
        (**self).recv(buf)
    }
    fn send(&self, packet: &[u8]) -> impl Future<Output = io::Result<usize>> + Send {
        (**self).send(packet)
    }
    fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        (**self).try_recv(buf)
    }
    fn send_many(
        &self,
        packets: &mut Vec<Vec<u8>>,
    ) -> impl Future<Output = io::Result<usize>> + Send {
        (**self).send_many(packets)
    }
}

/// In-memory device: the driver side. Bounded both ways.
#[derive(Debug)]
pub struct MemDevice {
    from_peer: Mutex<mpsc::Receiver<Vec<u8>>>,
    to_peer: mpsc::Sender<Vec<u8>>,
}

/// In-memory device: the test side.
#[derive(Debug)]
pub struct MemPeer {
    pub tx: mpsc::Sender<Vec<u8>>,
    pub rx: mpsc::Receiver<Vec<u8>>,
}

impl MemDevice {
    /// A device and its peer, each direction holding up to `cap` packets.
    pub fn pair(cap: usize) -> (MemDevice, MemPeer) {
        let (to_dev, from_peer) = mpsc::channel(cap);
        let (to_peer, from_dev) = mpsc::channel(cap);
        (
            MemDevice {
                from_peer: Mutex::new(from_peer),
                to_peer,
            },
            MemPeer {
                tx: to_dev,
                rx: from_dev,
            },
        )
    }
}

impl PacketDevice for MemDevice {
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let pkt = self
            .from_peer
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let dst = buf
            .get_mut(..pkt.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        dst.copy_from_slice(&pkt);
        Ok(pkt.len())
    }

    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        // Full means the reader is slow: drop, as a NIC would.
        match self.to_peer.try_send(packet.to_vec()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(packet.len()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod tun {
    use std::io;
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::PacketDevice;

    /// How to create a TUN interface.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TunSpec {
        /// Interface name (Linux); macOS assigns `utunN`.
        pub name: Option<String>,
        /// Address and prefix length of the tunnel interface.
        pub ipv4: (Ipv4Addr, u8),
        /// IPv6 address and prefix length, if the tunnel carries IPv6.
        pub ipv6: Option<(Ipv6Addr, u8)>,
        pub mtu: u16,
    }

    /// A TUN interface. On Linux it is opened with offload (ADR 0019): the
    /// kernel hands over TCP and UDP super-packets of up to 64 KiB, split
    /// here into packets of the tunnel's MTU, and packets written in a batch
    /// are coalesced back into super-packets. One read or write then moves
    /// tens of packets, and the kernel's stack is crossed once for them.
    pub struct Tun {
        dev: tun_rs::AsyncDevice,
        #[cfg(target_os = "linux")]
        offload: offload::State,
    }

    fn builder(spec: &TunSpec) -> tun_rs::DeviceBuilder {
        let mut b = tun_rs::DeviceBuilder::new()
            .ipv4(spec.ipv4.0, spec.ipv4.1, None)
            .mtu(spec.mtu);
        if let Some((a, p)) = spec.ipv6 {
            b = b.ipv6(a, p);
        }
        if let Some(name) = &spec.name {
            b = b.name(name.clone());
        }
        #[cfg(target_os = "linux")]
        {
            b = b.offload(offload::wanted());
        }
        b
    }

    /// Create the interface and bring it up. Needs `CAP_NET_ADMIN` on Linux.
    pub fn open_tun(spec: &TunSpec) -> io::Result<Tun> {
        Tun::new(builder(spec).build_async()?)
    }

    /// One queue of a TUN interface, not tied to an async runtime yet:
    /// [`TunQueue::into_tun`] it inside the runtime that reads it, so its
    /// wake-ups stay on that thread.
    pub struct TunQueue(tun_rs::SyncDevice);

    impl std::fmt::Debug for TunQueue {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("TunQueue").finish_non_exhaustive()
        }
    }

    impl TunQueue {
        /// Register the queue with the current runtime.
        pub fn into_tun(self) -> io::Result<Tun> {
            Tun::new(tun_rs::AsyncDevice::new(self.0)?)
        }
    }

    /// Create the interface with `queues` queues (Linux multiqueue TUN; one
    /// elsewhere). The kernel sends the packets of a flow to the queue its
    /// last packet was written on, so a flow's replies come back to the
    /// thread that serves it.
    pub fn open_tun_queues(spec: &TunSpec, queues: usize) -> io::Result<Vec<TunQueue>> {
        let queues = queues.max(1);
        #[cfg(target_os = "linux")]
        let b = builder(spec).multi_queue(queues > 1);
        #[cfg(not(target_os = "linux"))]
        let b = {
            if queues > 1 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "multiqueue TUN needs Linux",
                ));
            }
            builder(spec)
        };
        let first = b.build_sync()?;
        let mut out = Vec::with_capacity(queues);
        #[cfg(target_os = "linux")]
        for _ in 1..queues {
            out.push(TunQueue(first.try_clone()?));
        }
        out.insert(0, TunQueue(first));
        Ok(out)
    }

    impl std::fmt::Debug for Tun {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Tun")
                .field("offload", &self.offload())
                .finish()
        }
    }

    impl Tun {
        fn new(dev: tun_rs::AsyncDevice) -> io::Result<Self> {
            Ok(Self {
                #[cfg(target_os = "linux")]
                offload: offload::State::new(&dev),
                dev,
            })
        }

        /// Name of the interface.
        pub fn name(&self) -> io::Result<String> {
            self.dev.name()
        }

        /// Whether the kernel hands over and takes super-packets.
        pub fn offload(&self) -> bool {
            #[cfg(target_os = "linux")]
            {
                self.offload.on
            }
            #[cfg(not(target_os = "linux"))]
            {
                false
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    impl PacketDevice for Tun {
        async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
            self.dev.recv(buf).await
        }
        async fn send(&self, packet: &[u8]) -> io::Result<usize> {
            self.dev.send(packet).await
        }
        fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
            self.dev.try_recv(buf)
        }
    }

    #[cfg(target_os = "linux")]
    mod offload {
        use std::collections::VecDeque;
        use std::io;
        use std::sync::Mutex;

        use tun_rs::{AsyncDevice, GROTable, IDEAL_BATCH_SIZE, VIRTIO_NET_HDR_LEN};

        use super::{PacketDevice, Tun};

        /// Largest packet the kernel hands over: a 64 KiB super-packet and
        /// its header.
        const SUPER: usize = VIRTIO_NET_HDR_LEN + 65_535;
        /// Room for one split packet. Larger than any tunnel MTU.
        const SEGMENT: usize = 9_216;
        /// Segments one super-packet can give: 64 KiB at the smallest MSS
        /// the tunnel allows (IPv6 minimum MTU).
        const SEGMENTS: usize = 65_535 / 1_220 + 1;

        /// Offload unless `TRESSE_TUN_OFFLOAD=0` (to measure without it).
        pub(super) fn wanted() -> bool {
            std::env::var("TRESSE_TUN_OFFLOAD").map_or(true, |v| v != "0")
        }

        pub(super) struct State {
            pub(super) on: bool,
            rx: Mutex<Rx>,
            tx: tokio::sync::Mutex<Tx>,
        }

        /// What one read gave and the caller has not taken yet.
        struct Rx {
            raw: Vec<u8>,
            segments: Vec<Vec<u8>>,
            sizes: Vec<usize>,
            ready: VecDeque<(usize, usize)>,
        }

        struct Tx {
            gro: GROTable,
            bufs: Vec<Vec<u8>>,
        }

        impl State {
            pub(super) fn new(dev: &AsyncDevice) -> Self {
                let on = dev.tcp_gso();
                let (raw, segments, sizes) = if on {
                    (
                        vec![0; SUPER],
                        vec![vec![0; SEGMENT]; SEGMENTS],
                        vec![0; SEGMENTS],
                    )
                } else {
                    (Vec::new(), Vec::new(), Vec::new())
                };
                Self {
                    on,
                    rx: Mutex::new(Rx {
                        raw,
                        segments,
                        sizes,
                        ready: VecDeque::with_capacity(SEGMENTS),
                    }),
                    tx: tokio::sync::Mutex::new(Tx {
                        gro: GROTable::new(),
                        bufs: Vec::new(),
                    }),
                }
            }
        }

        impl Rx {
            /// Copy out the next packet of the last read; one larger than
            /// `buf` is dropped.
            fn take(&mut self, buf: &mut [u8]) -> Option<usize> {
                while let Some((i, n)) = self.ready.pop_front() {
                    let src = self.segments.get(i).and_then(|s| s.get(..n));
                    if let (Some(src), Some(dst)) = (src, buf.get_mut(..n)) {
                        dst.copy_from_slice(src);
                        return Some(n);
                    }
                }
                None
            }

            /// One read from the device, split into packets.
            fn fill(&mut self, dev: &AsyncDevice) -> io::Result<()> {
                let Rx {
                    raw,
                    segments,
                    sizes,
                    ready,
                } = self;
                let count = dev.try_recv_multiple(raw, segments, sizes, 0)?;
                ready.extend(sizes.iter().take(count).copied().enumerate());
                Ok(())
            }
        }

        fn poisoned() -> io::Error {
            io::Error::other("TUN state poisoned")
        }

        impl PacketDevice for Tun {
            async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.offload.on {
                    return self.dev.recv(buf).await;
                }
                loop {
                    match self.try_recv(buf) {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            self.dev.readable().await?;
                        }
                        r => return r,
                    }
                }
            }

            fn try_recv(&self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.offload.on {
                    return self.dev.try_recv(buf);
                }
                let mut rx = self.offload.rx.lock().map_err(|_| poisoned())?;
                loop {
                    if let Some(n) = rx.take(buf) {
                        return Ok(n);
                    }
                    match rx.fill(&self.dev) {
                        // A read the kernel could not split (bad header):
                        // skip it, as a NIC drops a bad frame.
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Err(e),
                        Err(e) => tracing::debug!(error = %e, "TUN read dropped"),
                        Ok(()) => {}
                    }
                }
            }

            async fn send(&self, packet: &[u8]) -> io::Result<usize> {
                if !self.offload.on {
                    return self.dev.send(packet).await;
                }
                let mut one = vec![packet.to_vec()];
                self.send_many(&mut one).await.map(|_| packet.len())
            }

            async fn send_many(&self, packets: &mut Vec<Vec<u8>>) -> io::Result<usize> {
                if !self.offload.on {
                    let mut sent = 0;
                    for p in packets.drain(..) {
                        if self.dev.send(&p).await.is_ok() {
                            sent += 1;
                        }
                    }
                    return Ok(sent);
                }
                let mut tx = self.offload.tx.lock().await;
                let Tx { gro, bufs } = &mut *tx;
                let mut sent = 0;
                while !packets.is_empty() {
                    let n = packets.len().min(IDEAL_BATCH_SIZE);
                    if bufs.len() < n {
                        // GRO coalesces only into a buffer that can hold
                        // the super-packet. Untouched capacity costs no
                        // physical memory.
                        bufs.resize_with(n, || Vec::with_capacity(SUPER));
                    }
                    for (b, p) in bufs.iter_mut().zip(packets.drain(..n)) {
                        // The virtio header goes in front of each packet.
                        b.clear();
                        b.resize(VIRTIO_NET_HDR_LEN, 0);
                        b.extend_from_slice(&p);
                    }
                    let batch = bufs.get_mut(..n).unwrap_or_default();
                    match self.dev.send_multiple(gro, batch, VIRTIO_NET_HDR_LEN).await {
                        Ok(_) => sent += n,
                        Err(e) => tracing::debug!(error = %e, "TUN write failed"),
                    }
                }
                Ok(sent)
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use tun::{Tun, TunQueue, TunSpec, open_tun, open_tun_queues};
