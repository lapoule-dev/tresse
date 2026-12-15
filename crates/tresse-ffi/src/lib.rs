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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tresse_client::config::{ClientConfig, PathConfig};
use tresse_client::tunnel;
use tresse_core::PathMeta;
use tresse_io::{DriverHandle, MemDevice, Stats};

/// Packets queued in each direction between the shell and the driver.
const QUEUE: usize = 1024;
/// Largest IP packet accepted.
const MAX_PACKET: usize = 65_535;
/// Pause between two attempts to reach the PoP.
const RETRY: Duration = Duration::from_secs(1);

/// `tresse_write_fn` of the header.
pub type TresseWrite = unsafe extern "C" fn(ctx: *mut c_void, packet: *const u8, len: usize);

struct Sink {
    write: TresseWrite,
    ctx: *mut c_void,
}

impl Sink {
    fn call(&self, p: &[u8]) {
        // SAFETY: the header's contract: `write` accepts `ctx` and a
        // packet valid for the call, from a tresse thread, one call at a
        // time (one task owns the sink).
        unsafe { (self.write)(self.ctx, p.as_ptr(), p.len()) };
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
        .thread_name("tresse")
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let (dev, mut peer) = MemDevice::pair(QUEUE);
    let shared = Arc::new(Shared {
        state: Mutex::new(State::Connecting { error: None }),
        cfg: Mutex::new(cfg),
    });
    rt.spawn(async move {
        while let Some(p) = peer.rx.recv().await {
            sink.call(&p);
        }
    });
    rt.spawn(supervise(Arc::clone(&shared), Arc::new(dev)));
    Ok(Box::new(TresseTunnel {
        rt,
        to_driver: peer.tx,
        shared,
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
    if packet.is_null() || len == 0 || len > MAX_PACKET {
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
    {
        let mut cfg = lock(&t.shared.cfg);
        cfg.paths.retain(|q| q.id != p.id);
        cfg.paths.push(p.clone());
    }
    if let Some(handle) = t.shared.handle() {
        t.rt.spawn(async move { apply_path(&handle, &p).await });
    }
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
    lock(&t.shared.cfg).paths.retain(|q| q.id != path_id);
    if let Some(handle) = t.shared.handle() {
        t.rt.spawn(async move {
            let _ = handle.remove_path(path_id).await;
        });
    }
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
    out.push_str(",\"paths\":[");
    for (i, p) in s.paths.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"id\":{},\"state\":\"{:?}\",\"srtt_us\":{},\"loss_pct\":{},\"acked\":{},\
             \"lost\":{},\"bandwidth_kbps\":{}}}",
            p.path_id,
            p.state,
            p.srtt.as_micros(),
            u64::from(p.loss_q16) * 100 / 65_536,
            p.acked,
            p.lost,
            p.bandwidth_kbps,
        );
    }
    let _ = write!(
        out,
        "],\"device_rx\":{},\"device_tx\":{},\"udp_rx\":{},\"udp_tx\":{},\"dropped\":{}}}",
        s.device_rx,
        s.device_tx,
        s.udp_rx,
        s.udp_tx,
        s.send_dropped + s.udp_dropped,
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
