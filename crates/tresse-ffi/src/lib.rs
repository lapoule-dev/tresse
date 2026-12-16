//! tresse C interface (`include/tresse.h`): the client tunnel for the iOS
//! and Android shells.
//!
//! The shell owns the platform tunnel and its packets; this crate runs the
//! portable client ([`tresse_client::tunnel`]) on its own Tokio runtime,
//! over an in-memory device fed by [`tresse_packet_in`] and drained into
//! the shell's write callback. Sockets are opened and bound per interface
//! here, in Rust.
//!
//! This is the one portable crate that uses `unsafe`: it dereferences the
//! pointers C hands it. Each block states the contract it relies on, which
//! the header documents for the caller.
#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_void};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tresse_client::config::{ClientConfig, PathConfig};
use tresse_client::tunnel;
use tresse_core::PathMeta;
use tresse_core::trace::Record;
use tresse_io::{DriverHandle, MemDevice, Stats};

/// Packets queued in each direction between the shell and the driver:
/// 256 packets of 1380 bytes are 350 KiB, and 28 ms at 100 Mbit/s. A
/// longer queue would only hold packets the paths cannot take.
const QUEUE: usize = 256;
/// Pause between two attempts to reach the PoP.
const RETRY: Duration = Duration::from_secs(1);

/// How long a path's id is waited for after its removal, before the path
/// is opened again under it.
const RETIRE_POLL: Duration = Duration::from_millis(50);
const RETIRE_POLLS: usize = 100;

/// `tresse_write_fn` of the header.
pub type TresseWrite = unsafe extern "C" fn(
    ctx: *mut c_void,
    packets: *const *const u8,
    lens: *const usize,
    count: usize,
);

/// Most packets handed to the shell in one call: what has queued while
/// the previous call ran, so that the shell writes them to the system at
/// once (one `writePackets` on Apple platforms).
const WRITE_BATCH: usize = 64;

struct Sink {
    write: TresseWrite,
    ctx: *mut c_void,
}

impl Sink {
    fn call(&self, batch: &[Vec<u8>]) {
        let mut packets = [std::ptr::null::<u8>(); WRITE_BATCH];
        let mut lens = [0usize; WRITE_BATCH];
        let mut count = 0;
        for ((p, slot), len) in batch.iter().zip(&mut packets).zip(&mut lens) {
            *slot = p.as_ptr();
            *len = p.len();
            count += 1;
        }
        // SAFETY: the header's contract: `write` accepts `ctx` and
        // `count` packets valid for the call, from a tresse thread, one
        // call at a time (one task owns the sink). The two arrays hold
        // `count` entries read from `batch`, which outlives the call.
        unsafe { (self.write)(self.ctx, packets.as_ptr(), lens.as_ptr(), count) };
    }
}

// SAFETY: the header's contract for `tresse_start`: `write` may be called
// with `ctx` from a tresse thread. `Sink` is only ever used by one task.
unsafe impl Send for Sink {}

#[derive(Debug)]
enum State {
    Connecting {
        error: Option<String>,
    },
    Up {
        session_id: u32,
        handle: DriverHandle,
    },
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    /// The configuration, with the paths as the shell last described them.
    cfg: Mutex<ClientConfig>,
    /// The paths of the configuration as given, by which
    /// `tresse_interface_changed` finds those of an interface.
    configured: Vec<PathConfig>,
    /// The trace kinds the shell asked for: set again on each new session.
    trace_mask: AtomicU32,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn handle(&self) -> Option<DriverHandle> {
        match &*lock(&self.state) {
            State::Up { handle, .. } => Some(handle.clone()),
            State::Connecting { .. } => None,
        }
    }
}

/// A running tunnel (`tresse_tunnel` of the header).
#[derive(Debug)]
pub struct TresseTunnel {
    rt: Runtime,
    to_driver: mpsc::Sender<Vec<u8>>,
    shared: Arc<Shared>,
    /// Largest packet the tunnel interface carries.
    mtu: usize,
}

impl TresseTunnel {
    /// Run `f` on the runtime and wait for its result, `limit` at most.
    /// The calling thread only waits on a channel: it may be any thread,
    /// one of another runtime included.
    fn wait<T: Send + 'static>(
        &self,
        limit: Duration,
        f: impl Future<Output = T> + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.rt.spawn(async move {
            let _ = tx.send(f.await);
        });
        rx.recv_timeout(limit).ok()
    }
}

/// Bind `p` and hand it to the session, replacing a path of the same id.
async fn apply_path(handle: &DriverHandle, p: &PathConfig) {
    let _ = handle.remove_path(p.id).await;
    // An abandoned id is free again once the peer was told and it retired
    // (ADR 0015): a few round trips.
    for _ in 0..RETIRE_POLLS {
        match handle.stats().await {
            Ok(s) if s.paths.iter().any(|q| q.path_id == p.id) => {
                tokio::time::sleep(RETIRE_POLL).await;
            }
            _ => break,
        }
    }
    let socket = match tunnel::bind_path(p) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::warn!(path = p.id, error = %e, "bind failed");
            return;
        }
    };
    let meta = PathMeta {
        carrier: p.carrier,
        backup: p.metered,
    };
    if let Err(e) = tunnel::add_path(handle, p.id, socket, p.pop, meta).await {
        tracing::warn!(path = p.id, error = %e, "path not added");
    }
}

/// Keep a session up until the runtime is dropped: connect, run, and
/// start again if the driver ends.
async fn supervise(shared: Arc<Shared>, dev: Arc<MemDevice>) {
    loop {
        let cfg = lock(&shared.cfg).clone();
        let error = match tunnel::open(&cfg, Arc::clone(&dev)).await {
            Ok(t) => {
                *lock(&shared.state) = State::Up {
                    session_id: t.session_id,
                    handle: t.handle.clone(),
                };
                let mask = shared.trace_mask.load(Ordering::Relaxed);
                if mask != 0 {
                    let _ = t.handle.trace(mask).await;
                }
                // Paths the shell changed while the handshake ran.
                let now = lock(&shared.cfg).paths.clone();
                for p in cfg
                    .paths
                    .iter()
                    .filter(|p| !now.iter().any(|n| n.id == p.id))
                {
                    let _ = t.handle.remove_path(p.id).await;
                }
                for p in now.iter().filter(|p| !cfg.paths.contains(p)) {
                    apply_path(&t.handle, p).await;
                }
                match t.driver.await {
                    Ok(Ok(())) => "session closed".to_owned(),
                    Ok(Err(e)) => e.to_string(),
                    Err(e) => e.to_string(),
                }
            }
            Err(e) => e.to_string(),
        };
        *lock(&shared.state) = State::Connecting { error: Some(error) };
        tokio::time::sleep(RETRY).await;
    }
}

/// Copy `s` to `buf` as a C string, truncated to `cap`. Returns `s.len()`.
///
/// # Safety
/// `buf` is null or valid for writes of `cap` bytes.
unsafe fn write_c(buf: *mut c_char, cap: usize, s: &str) -> usize {
    if buf.is_null() || cap == 0 {
        return s.len();
    }
    let n = s.len().min(cap - 1);
    // SAFETY: `buf` is valid for `cap` bytes and `n + 1 <= cap`; `s` is a
    // Rust string, which cannot overlap a caller's buffer being written.
    unsafe {
        std::ptr::copy_nonoverlapping(s.as_ptr(), buf.cast::<u8>(), n);
        *buf.add(n) = 0;
    }
    s.len()
}

/// Borrow a C string as UTF-8.
///
/// # Safety
/// `s` is null or a NUL-terminated string valid for `'a`.
unsafe fn str_of<'a>(s: *const c_char) -> Option<&'a str> {
    if s.is_null() {
        return None;
    }
    // SAFETY: non-null and NUL-terminated, by this function's contract.
    unsafe { CStr::from_ptr(s) }.to_str().ok()
}

/// Borrow the tunnel behind a handle.
///
/// # Safety
/// `t` is null or a handle from `tresse_start` not yet passed to
/// `tresse_stop`.
unsafe fn tunnel_of<'a>(t: *mut TresseTunnel) -> Option<&'a TresseTunnel> {
    // SAFETY: by this function's contract the pointer is null or points
    // to a live `TresseTunnel`; only shared references are ever made.
    unsafe { t.as_ref() }
}

fn start(config: &str, sink: Sink) -> Result<Box<TresseTunnel>, String> {
    let cfg = ClientConfig::from_toml(config)?;
    tunnel::keys(&cfg).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        // Nothing here blocks for long; without a cap the pool may grow
        // to 512 threads, each with its stack (ADR 0031).
        .max_blocking_threads(2)
        .thread_name("tresse")
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let mtu = usize::from(cfg.tun.mtu);
    let (dev, mut peer) = MemDevice::pair(QUEUE);
    let shared = Arc::new(Shared {
        state: Mutex::new(State::Connecting { error: None }),
        configured: cfg.paths.clone(),
        cfg: Mutex::new(cfg),
        trace_mask: AtomicU32::new(0),
    });
    rt.spawn(async move {
        let mut batch = Vec::with_capacity(WRITE_BATCH);
        while peer.rx.recv_many(&mut batch, WRITE_BATCH).await > 0 {
            sink.call(&batch);
            batch.clear();
        }
    });
    rt.spawn(supervise(Arc::clone(&shared), Arc::new(dev)));
    Ok(Box::new(TresseTunnel {
        rt,
        to_driver: peer.tx,
        shared,
        mtu,
    }))
}

/// See `tresse_start` in the header.
///
/// # Safety
/// `config_toml` is a NUL-terminated string; `write` may be called with
/// `ctx` from another thread until `tresse_stop` returns; `err` is null or
/// valid for writes of `err_cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_start(
    config_toml: *const c_char,
    write: Option<TresseWrite>,
    ctx: *mut c_void,
    err: *mut c_char,
    err_cap: usize,
) -> *mut TresseTunnel {
    // SAFETY: `config_toml` as this function's contract says.
    let config = unsafe { str_of(config_toml) };
    let r = match (config, write) {
        (Some(c), Some(write)) => start(c, Sink { write, ctx }),
        (None, _) => Err("config: not a UTF-8 string".to_owned()),
        (_, None) => Err("write: null".to_owned()),
    };
    match r {
        Ok(t) => Box::into_raw(t),
        Err(e) => {
            // SAFETY: `err` as this function's contract says.
            unsafe { write_c(err, err_cap, &e) };
            std::ptr::null_mut()
        }
    }
}

/// See `tresse_packet_in` in the header.
///
/// # Safety
/// `t` is a live handle; `packet` is valid for reads of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_packet_in(
    t: *mut TresseTunnel,
    packet: *const u8,
    len: usize,
) -> bool {
    // SAFETY: `t` as this function's contract says.
    let Some(t) = (unsafe { tunnel_of(t) }) else {
        return false;
    };
    // A packet above the interface's MTU cannot come from it; taking one
    // would let the queue hold 64 KiB a slot (ADR 0031).
    if packet.is_null() || len == 0 || len > t.mtu {
        return false;
    }
    // SAFETY: `packet` is non-null and valid for `len` bytes, by this
    // function's contract; the bytes are copied before returning.
    let bytes = unsafe { std::slice::from_raw_parts(packet, len) }.to_vec();
    t.to_driver.try_send(bytes).is_ok()
}

/// See `tresse_path_up` in the header.
///
/// # Safety
/// `t` is a live handle; `path_toml` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_path_up(t: *mut TresseTunnel, path_toml: *const c_char) -> bool {
    // SAFETY: both as this function's contract says.
    let (Some(t), Some(s)) = (unsafe { tunnel_of(t) }, unsafe { str_of(path_toml) }) else {
        return false;
    };
    let Ok(p) = PathConfig::from_toml(s) else {
        return false;
    };
    t.path_up(p);
    true
}

/// See `tresse_path_down` in the header.
///
/// # Safety
/// `t` is a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_path_down(t: *mut TresseTunnel, path_id: u8) {
    // SAFETY: `t` as this function's contract says.
    let Some(t) = (unsafe { tunnel_of(t) }) else {
        return;
    };
    t.path_down(path_id);
}

impl TresseTunnel {
    fn path_up(&self, p: PathConfig) {
        {
            let mut cfg = lock(&self.shared.cfg);
            cfg.paths.retain(|q| q.id != p.id);
            cfg.paths.push(p.clone());
        }
        if let Some(handle) = self.shared.handle() {
            self.rt.spawn(async move { apply_path(&handle, &p).await });
        }
    }

    fn path_down(&self, path_id: u8) {
        lock(&self.shared.cfg).paths.retain(|q| q.id != path_id);
        if let Some(handle) = self.shared.handle() {
            self.rt.spawn(async move {
                let _ = handle.remove_path(path_id).await;
            });
        }
    }
}

/// See `tresse_interface_changed` in the header.
///
/// # Safety
/// `t` is a live handle; `name` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_interface_changed(
    t: *mut TresseTunnel,
    name: *const c_char,
    up: bool,
) {
    // SAFETY: both as this function's contract says.
    let (Some(t), Some(name)) = (unsafe { tunnel_of(t) }, unsafe { str_of(name) }) else {
        return;
    };
    let paths = t.shared.configured.iter();
    for p in paths.filter(|p| p.interface.as_deref() == Some(name)) {
        match up {
            true => t.path_up(p.clone()),
            false => t.path_down(p.id),
        }
    }
}

/// See `tresse_config_json` in the header.
///
/// # Safety
/// `config_toml` is a NUL-terminated string; `buf` is null or valid for
/// writes of `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_config_json(
    config_toml: *const c_char,
    buf: *mut c_char,
    cap: usize,
) -> usize {
    // SAFETY: `config_toml` as this function's contract says.
    let Some(Ok(cfg)) = (unsafe { str_of(config_toml) }).map(ClientConfig::from_toml) else {
        return 0;
    };
    let mut out = String::new();
    let _ = write!(
        out,
        "{{\"address\":\"{}\",\"prefix\":{}",
        cfg.tun.address, cfg.tun.prefix
    );
    if let Some(a) = cfg.tun.address6 {
        let _ = write!(out, ",\"address6\":\"{a}\",\"prefix6\":{}", cfg.tun.prefix6);
    }
    let _ = write!(out, ",\"mtu\":{},\"dns\":[", cfg.tun.mtu);
    for (i, d) in cfg.tun.dns.iter().enumerate() {
        let _ = write!(out, "{}\"{d}\"", if i > 0 { "," } else { "" });
    }
    out.push_str("],\"interfaces\":[");
    let names = cfg.paths.iter().filter_map(|p| p.interface.as_deref());
    for (i, n) in names.enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_string(&mut out, n);
    }
    let pop = cfg.paths.first().map(|p| p.pop.ip().to_string());
    let _ = write!(out, "],\"pop\":\"{}\"}}", pop.unwrap_or_default());
    // SAFETY: `buf` as this function's contract says.
    unsafe { write_c(buf, cap, &out) }
}

fn json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn status_json(state: &str, session: Option<u32>, error: Option<&str>, s: &Stats) -> String {
    let mut out = String::new();
    let _ = write!(out, "{{\"state\":\"{state}\"");
    if let Some(id) = session {
        let _ = write!(out, ",\"session\":\"{id:08x}\"");
    }
    if let Some(e) = error {
        out.push_str(",\"error\":");
        json_string(&mut out, e);
    }
    if let Some(ppb) = s.clock_skew_ppb {
        let _ = write!(out, ",\"clock_skew_ppb\":{ppb}");
    }
    out.push_str(",\"paths\":[");
    for (i, p) in s.paths.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"id\":{},\"state\":\"{:?}\",\"srtt_us\":{},\"loss_pct\":{},\"acked\":{},\
             \"lost\":{},\"bandwidth_kbps\":{},\"pacing_kbps\":{},\"rttvar_us\":{},\
             \"queue_us\":{},\"in_flight\":{},\"stripe_window\":{},\"mtu\":{}}}",
            p.path_id,
            p.state,
            p.srtt.as_micros(),
            u64::from(p.loss_q16) * 100 / 65_536,
            p.acked,
            p.lost,
            p.bandwidth_kbps,
            p.pacing_kbps,
            p.rttvar.as_micros(),
            p.queue_delay_us,
            p.in_flight,
            p.stripe_window,
            p.mtu,
        );
    }
    let _ = write!(
        out,
        "],\"device_rx\":{},\"device_tx\":{},\"udp_rx\":{},\"udp_tx\":{},\"dropped\":{}}}",
        s.device_rx,
        s.device_tx,
        s.udp_rx,
        s.udp_tx,
        s.send_dropped + s.udp_dropped + s.udp_limited,
    );
    out
}

/// See `tresse_status` in the header.
///
/// # Safety
/// `t` is a live handle; `buf` is null or valid for writes of `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_status(
    t: *mut TresseTunnel,
    buf: *mut c_char,
    cap: usize,
) -> usize {
    // SAFETY: `t` as this function's contract says.
    let Some(t) = (unsafe { tunnel_of(t) }) else {
        return 0;
    };
    let up = match &*lock(&t.shared.state) {
        State::Up { session_id, handle } => Ok((*session_id, handle.clone())),
        State::Connecting { error } => Err(error.clone()),
    };
    let json = match up {
        Ok((id, handle)) => {
            let stats = t.wait(Duration::from_millis(200), async move {
                handle.stats().await.ok()
            });
            match stats {
                Some(Some(s)) => status_json("up", Some(id), None, &s),
                _ => status_json("up", Some(id), Some("no answer"), &Stats::default()),
            }
        }
        Err(error) => status_json("connecting", None, error.as_deref(), &Stats::default()),
    };
    // SAFETY: `buf` as this function's contract says.
    unsafe { write_c(buf, cap, &json) }
}

/// See `tresse_trace` in the header.
///
/// # Safety
/// `t` is a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_trace(t: *mut TresseTunnel, mask: u32) {
    // SAFETY: `t` as this function's contract says.
    let Some(t) = (unsafe { tunnel_of(t) }) else {
        return;
    };
    t.shared.trace_mask.store(mask, Ordering::Relaxed);
    if let Some(handle) = t.shared.handle() {
        t.rt.spawn(async move {
            let _ = handle.trace(mask).await;
        });
    }
}

/// See `tresse_trace_drain` in the header.
///
/// # Safety
/// `t` is a live handle; `buf` is null or valid for writes of `cap`
/// bytes; `lost` is null or valid for one write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_trace_drain(
    t: *mut TresseTunnel,
    buf: *mut u8,
    cap: usize,
    lost: *mut u64,
) -> usize {
    // SAFETY: `t` as this function's contract says.
    let Some(t) = (unsafe { tunnel_of(t) }) else {
        return 0;
    };
    let Some(handle) = t.shared.handle() else {
        return 0;
    };
    let taken = t.wait(Duration::from_millis(200), async move {
        handle.take_trace().await.ok()
    });
    let Some(Some((records, dropped))) = taken else {
        return 0;
    };
    // What does not fit is lost: the shell is told, and sizes its buffer
    // for the driver's 4096 records.
    let fit = if buf.is_null() { 0 } else { cap / Record::LEN };
    let written = records.len().min(fit);
    for (i, r) in records.iter().take(written).enumerate() {
        // SAFETY: `i < written <= cap / LEN`, so the record lies within
        // the `cap` bytes the caller vouches for.
        unsafe {
            std::ptr::copy_nonoverlapping(
                r.to_bytes().as_ptr(),
                buf.add(i * Record::LEN),
                Record::LEN,
            );
        }
    }
    if !lost.is_null() {
        // SAFETY: `lost` as this function's contract says.
        unsafe { *lost = dropped + (records.len() - written) as u64 };
    }
    written * Record::LEN
}

/// See `tresse_stop` in the header.
///
/// # Safety
/// `t` is null or a handle from `tresse_start`, not used again after this
/// call nor concurrently with it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tresse_stop(t: *mut TresseTunnel) {
    if t.is_null() {
        return;
    }
    // SAFETY: `t` came from `Box::into_raw` in `tresse_start` and, by this
    // function's contract, is neither used again nor freed twice.
    let t = unsafe { Box::from_raw(t) };
    if let Some(handle) = t.shared.handle() {
        let _ = t.wait(Duration::from_millis(500), async move {
            handle.shutdown().await;
        });
    }
    let TresseTunnel { rt, .. } = *t;
    rt.shutdown_timeout(Duration::from_secs(1));
}

/// See `tresse_version` in the header.
#[unsafe(no_mangle)]
pub extern "C" fn tresse_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}
