//! Streams in the driver (ADR 0009, ADR 0010): the driver hosts a
//! [`tresse_stream::Streams`] next to its session and hands applications a
//! pair of handles per stream.
//!
//! ```text
//!  StreamTx ─chunk + permit─▶ driver ─write─▶ Streams ─poll_transmit─▶ seal ─▶ send_tagged
//!  StreamRx ◀─bounded channel─ driver ◀─read── Streams ◀─on_payload── open ◀─ session delivery
//! ```
//!
//! Memory is bounded both ways:
//! - Sending: a chunk travels with a semaphore permit that the driver
//!   keeps until the chunk is written into the stream. At most [`CHUNKS`]
//!   chunks wait per stream.
//! - Receiving: the driver reads a stream only into free room of its
//!   bounded channel. Unread bytes stay in the stream's window, which
//!   holds back the peer's credit: back-pressure reaches the sender.
//!
//! Ending a stream: [`StreamTx::finish`] after the last byte. Dropping a
//! `StreamTx` without it resets the stream: a crashed writer must not look
//! like a complete transfer to the peer.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::Arc;

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tresse_crypto::StreamCipher;
use tresse_stream::{Addr, Config, Event, Provider, Side, StreamError, Streams};

/// Chunks waiting per stream, each way.
pub const CHUNKS: usize = 16;
/// Largest chunk a [`StreamTx`] should send (larger ones are accepted, and
/// bound memory less tightly).
pub const CHUNK: usize = 16 * 1024;
pub use tresse_relay::MAX_FRAMES;
/// Streams opened by the peer waiting to be accepted.
const ACCEPT_QUEUE: usize = 64;
/// Reset code: the local application went away.
pub const ABORTED: u16 = 2;

/// Stream buffers from the heap; only open streams hold any.
#[derive(Debug, Default)]
pub struct Heap;

impl Provider for Heap {
    type Buf = Box<[u8]>;
    fn get(&mut self, len: usize) -> Option<Box<[u8]>> {
        Some(vec![0u8; len].into_boxed_slice())
    }
    fn put(&mut self, _buf: Box<[u8]>) {}
}

type Table = Streams<Heap, 64, 8192>;

/// How a driver carries streams.
#[derive(Debug)]
pub struct StreamSetup {
    pub cipher: StreamCipher,
    /// `Initiator` on the device, `Responder` on the PoP.
    pub side: Side,
    pub config: Config,
}

impl StreamSetup {
    /// Defaults for a proxy: 512 KiB per stream each way, payloads sized to
    /// the tunnel's datagrams. 2 MiB was tried to cover the bandwidth-delay
    /// product of both capped links with their queues: it measured lower on
    /// the bench and made CI runs stall (`docs/reports/tcp-proxy.md`).
    pub fn new(cipher: StreamCipher, side: Side) -> Self {
        Self {
            cipher,
            side,
            config: Config {
                window: 512 * 1024,
                max_payload: MAX_FRAMES,
            },
        }
    }
}

/// What a [`StreamRx`] receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromStream {
    Data(Vec<u8>),
    /// The peer finished: no more data.
    Fin,
    /// The peer reset the stream.
    Reset(u16),
}

#[derive(Debug)]
pub(crate) enum ToStream {
    Data(Vec<u8>, OwnedSemaphorePermit),
    Finish,
    Reset(u16),
}

pub(crate) type AppMsg = (u32, ToStream);

/// Writing half of a stream.
#[derive(Debug)]
pub struct StreamTx {
    id: u32,
    tx: mpsc::UnboundedSender<AppMsg>,
    permits: Arc<Semaphore>,
    done: bool,
}

impl StreamTx {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Queue `data`, waiting while [`CHUNKS`] chunks of this stream are
    /// still unwritten.
    pub async fn send(&mut self, data: Vec<u8>) -> io::Result<()> {
        if self.done {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        self.tx
            .send((self.id, ToStream::Data(data, permit)))
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    /// Queue `data` if there is room now; gives it back otherwise.
    pub fn try_send(&mut self, data: Vec<u8>) -> Result<(), Vec<u8>> {
        if self.done {
            return Err(data);
        }
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            return Err(data);
        };
        self.tx
            .send((self.id, ToStream::Data(data, permit)))
            .map_err(|e| match e.0.1 {
                ToStream::Data(d, _) => d,
                _ => Vec::new(),
            })
    }

    /// Whether [`StreamTx::try_send`] would take a chunk now.
    pub fn has_room(&self) -> bool {
        !self.done && self.permits.available_permits() > 0
    }

    /// No more data: the peer reads a clean end after the last byte.
    pub fn finish(mut self) {
        self.done = true;
        let _ = self.tx.send((self.id, ToStream::Finish));
    }

    /// Abort both directions.
    pub fn reset(mut self, code: u16) {
        self.done = true;
        let _ = self.tx.send((self.id, ToStream::Reset(code)));
    }
}

impl Drop for StreamTx {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.tx.send((self.id, ToStream::Reset(ABORTED)));
        }
    }
}

/// Reading half of a stream.
#[derive(Debug)]
pub struct StreamRx {
    id: u32,
    rx: mpsc::Receiver<FromStream>,
    wake: Arc<Notify>,
}

impl StreamRx {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Next chunk, the end, or `None` once the stream is gone.
    pub async fn recv(&mut self) -> Option<FromStream> {
        let r = self.rx.recv().await;
        // Room in the channel: the driver may read more.
        self.wake.notify_one();
        r
    }

    /// Next chunk if one is ready.
    pub fn try_recv(&mut self) -> Result<FromStream, mpsc::error::TryRecvError> {
        let r = self.rx.try_recv();
        if r.is_ok() {
            self.wake.notify_one();
        }
        r
    }
}

/// A stream the peer opened.
#[derive(Debug)]
pub struct Accepted {
    pub dst: Addr,
    pub tx: StreamTx,
    pub rx: StreamRx,
}

/// Counters of the stream layer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub opened: u64,
    pub accepted: u64,
    /// Peer streams refused: no acceptor, or its queue full.
    pub refused: u64,
    pub payloads_sent: u64,
    /// Payloads that failed to open (bad tag, wrong type): dropped.
    pub open_rejected: u64,
    /// Open streams, at the time of the snapshot: id, where it stands, and
    /// application chunks waiting to enter it.
    pub live: Vec<(u32, tresse_stream::StreamState, usize)>,
    /// Whether the stream layer had something to send.
    pub wants_to_send: bool,
    /// Payloads the session refused after the stream layer built them.
    pub send_refused: u64,
}

#[derive(Debug)]
struct Pump {
    from: mpsc::Sender<FromStream>,
    /// Chunks received from the application, with the offset written.
    pending: VecDeque<(Vec<u8>, usize, OwnedSemaphorePermit)>,
    finish: bool,
    finished: bool,
    /// End to deliver once the channel has room.
    end: Option<FromStream>,
    end_sent: bool,
    /// The stream is gone from the table; the pump stays only to deliver
    /// its end, then goes.
    closed: bool,
}

/// The driver's side.
pub(crate) struct StreamHost {
    table: Box<Table>,
    pumps: HashMap<u32, Pump>,
    accept: Option<mpsc::Sender<Accepted>>,
    app_tx: mpsc::UnboundedSender<AppMsg>,
    wake: Arc<Notify>,
    scratch: Vec<u8>,
    pub(crate) stats: StreamStats,
}

impl std::fmt::Debug for StreamHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamHost")
            .field("streams", &self.pumps.len())
            .finish_non_exhaustive()
    }
}

fn io_err(e: StreamError) -> io::Error {
    io::Error::other(format!("stream: {e:?}"))
}

impl StreamHost {
    /// The setup's cipher goes to the relay engine: stream payloads and
    /// relayed datagrams share its nonce counter (ADR 0020).
    pub(crate) fn new(
        side: Side,
        config: Config,
        app_tx: mpsc::UnboundedSender<AppMsg>,
        wake: Arc<Notify>,
    ) -> io::Result<(Self, mpsc::Receiver<Accepted>)> {
        let table = Box::new(Table::new(side, config, Heap).map_err(io_err)?);
        let (accept_tx, accept_rx) = mpsc::channel(ACCEPT_QUEUE);
        Ok((
            Self {
                table,
                pumps: HashMap::new(),
                accept: Some(accept_tx),
                app_tx,
                wake,
                scratch: vec![0u8; CHUNK],
                stats: StreamStats::default(),
            },
            accept_rx,
        ))
    }

    fn handles(&mut self, id: u32) -> (StreamTx, StreamRx) {
        let (from_tx, from_rx) = mpsc::channel(CHUNKS);
        self.pumps.insert(
            id,
            Pump {
                from: from_tx,
                pending: VecDeque::new(),
                finish: false,
                finished: false,
                end: None,
                end_sent: false,
                closed: false,
            },
        );
        (
            StreamTx {
                id,
                tx: self.app_tx.clone(),
                permits: Arc::new(Semaphore::new(CHUNKS)),
                done: false,
            },
            StreamRx {
                id,
                rx: from_rx,
                wake: Arc::clone(&self.wake),
            },
        )
    }

    pub(crate) fn open(&mut self, dst: Addr) -> io::Result<(StreamTx, StreamRx)> {
        let id = self.table.open(dst).map_err(io_err)?;
        self.stats.opened += 1;
        Ok(self.handles(id))
    }

    pub(crate) fn on_app(&mut self, id: u32, msg: ToStream) {
        let Some(p) = self.pumps.get_mut(&id) else {
            return; // closed meanwhile; the permit goes back with the chunk
        };
        match msg {
            ToStream::Data(d, permit) => p.pending.push_back((d, 0, permit)),
            ToStream::Finish => p.finish = true,
            ToStream::Reset(code) => {
                p.pending.clear();
                let _ = self.table.reset(id, code);
                return;
            }
        }
        self.service_write(id);
    }

    fn service_write(&mut self, id: u32) {
        let Some(p) = self.pumps.get_mut(&id) else {
            return;
        };
        while let Some((chunk, off, _)) = p.pending.front_mut() {
            let rest = chunk.get(*off..).unwrap_or_default();
            match self.table.write(id, rest) {
                Ok(n) if n == rest.len() => {
                    p.pending.pop_front(); // the permit goes back
                }
                Ok(n) => {
                    *off += n;
                    return; // window full: wait for Writable
                }
                Err(_) => {
                    p.pending.clear();
                    return;
                }
            }
        }
        if p.finish && !p.finished {
            p.finished = true;
            let _ = self.table.finish(id);
        }
    }

    fn service_read(&mut self, id: u32) {
        self.deliver(id);
        if self
            .pumps
            .get(&id)
            .is_some_and(|p| p.closed && (p.end_sent || p.end.is_none()))
        {
            self.pumps.remove(&id);
        }
    }

    fn deliver(&mut self, id: u32) {
        let Some(p) = self.pumps.get_mut(&id) else {
            return;
        };
        loop {
            let permit = match p.from.try_reserve() {
                Ok(permit) => permit,
                Err(mpsc::error::TrySendError::Full(())) => return,
                Err(mpsc::error::TrySendError::Closed(())) => {
                    // Nobody reads any more: abort the stream.
                    if !p.end_sent {
                        tracing::debug!(id, "stream: reader gone, aborting");
                        p.end_sent = true;
                        p.pending.clear();
                        let _ = self.table.reset(id, ABORTED);
                    }
                    return;
                }
            };
            let n = self.table.read(id, &mut self.scratch).unwrap_or(0);
            if n > 0 {
                permit.send(FromStream::Data(
                    self.scratch.get(..n).unwrap_or_default().to_vec(),
                ));
                continue;
            }
            if let Some(end) = p.end.take() {
                p.end_sent = true;
                permit.send(end);
            }
            return;
        }
    }

    /// The application read something: streams blocked on a full channel
    /// may go on.
    pub(crate) fn on_wake(&mut self) {
        let ids: Vec<u32> = self.pumps.keys().copied().collect();
        for id in ids {
            self.service_read(id);
        }
    }

    pub(crate) fn on_payload(
        &mut self,
        cipher: &StreamCipher,
        ty: tresse_proto::PayloadType,
        payload: &[u8],
    ) {
        let mut frames = [0u8; 2048];
        match cipher.open(ty, payload, &mut frames) {
            Ok(n) => self.table.on_payload(frames.get(..n).unwrap_or_default()),
            Err(_) => self.stats.open_rejected += 1,
        }
    }

    pub(crate) fn on_outcome(&mut self, tag: u32, acked: bool) {
        self.table.on_outcome(tag, acked);
    }

    pub(crate) fn on_events(&mut self) {
        while let Some(e) = self.table.poll_event() {
            match e {
                Event::Opened { stream, dst } => {
                    let (tx, rx) = self.handles(stream);
                    let refused = match &self.accept {
                        Some(a) => a.try_send(Accepted { dst, tx, rx }).is_err(),
                        None => true,
                    };
                    if refused {
                        // The handles came back and were dropped: that
                        // resets the stream.
                        self.stats.refused += 1;
                    } else {
                        self.stats.accepted += 1;
                    }
                }
                Event::Readable(id) => self.service_read(id),
                Event::Writable(id) => self.service_write(id),
                Event::Finished(id) => {
                    if let Some(p) = self.pumps.get_mut(&id) {
                        p.end = Some(FromStream::Fin);
                    }
                    self.service_read(id);
                }
                Event::Reset { stream, code } => {
                    tracing::debug!(stream, code, "stream: reset by the peer");
                    if let Some(p) = self.pumps.get_mut(&stream) {
                        p.pending.clear();
                        p.end = Some(FromStream::Reset(code));
                    }
                    self.service_read(stream);
                }
                Event::Closed(id) => {
                    // The end may wait for room in the channel: the pump
                    // stays until it is delivered (`service_read`), or the
                    // application would read a closed channel, which means
                    // a reset.
                    if let Some(p) = self.pumps.get_mut(&id) {
                        p.closed = true;
                    }
                    self.service_read(id);
                }
            }
        }
    }

    pub(crate) fn wants_to_send(&self) -> bool {
        self.table.wants_to_send()
    }

    /// Counters, with the state of every open stream.
    pub(crate) fn snapshot(&self) -> StreamStats {
        let mut s = self.stats.clone();
        s.live = self
            .pumps
            .iter()
            .filter_map(|(id, p)| Some((*id, self.table.state(*id)?, p.pending.len())))
            .collect();
        s.live.sort_by_key(|l| l.0);
        s.wants_to_send = self.table.wants_to_send();
        s
    }

    /// Build the next payload's frames into `out`.
    pub(crate) fn poll_transmit(&mut self, out: &mut [u8]) -> Option<tresse_stream::Transmit> {
        let t = self.table.poll_transmit(out);
        if t.is_some() {
            self.stats.payloads_sent += 1;
        }
        t
    }
}
