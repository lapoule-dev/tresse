//! What the tunnel keeps on the heap, as an iOS packet tunnel extension
//! would hold it (ADR 0031): every allocation of this process is counted,
//! and the PoP runs in another process so that only the client side is.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::ffi::{CString, c_char, c_void};
use std::io::{BufRead, BufReader};
use std::net::Ipv4Addr;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tresse_crypto::{StaticKeypair, from_hex, to_hex};
use tresse_ffi::{TresseTunnel, tresse_packet_in, tresse_start, tresse_status, tresse_stop};
use tresse_io::{BindSpec, MemDevice, bind_udp};
use tresse_pop::{Pop, PopConfig};

static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);
/// Sizes of the large blocks asked for since the last reset.
static LARGE: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
static LARGE_NEXT: AtomicUsize = AtomicUsize::new(0);
const LARGE_FROM: usize = 16 * 1024;

struct Counting;

// SAFETY: every call is passed to the system allocator unchanged; the
// counters are atomics.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live =
            LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed) + layout.size() as isize;
        PEAK.fetch_max(live, Ordering::Relaxed);
        if layout.size() >= LARGE_FROM {
            let i = LARGE_NEXT.fetch_add(1, Ordering::Relaxed);
            if let Some(slot) = LARGE.get(i) {
                slot.store(layout.size(), Ordering::Relaxed);
            }
        }
        // SAFETY: the caller's contract, passed on.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: the caller's contract, passed on.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

fn kib(bytes: isize) -> isize {
    bytes / 1024
}

const DEVICE: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 2);
const FAR: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 9);
const LEN: usize = 1200;

fn packet(seq: u32) -> Vec<u8> {
    let mut p = vec![0u8; LEN];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&(LEN as u16).to_be_bytes());
    p[8] = 64;
    p[9] = 17;
    p[12..16].copy_from_slice(&DEVICE.octets());
    p[16..20].copy_from_slice(&FAR.octets());
    p[20..22].copy_from_slice(&40000u16.to_be_bytes());
    p[22..24].copy_from_slice(&9000u16.to_be_bytes());
    p[24..26].copy_from_slice(&((LEN - 20) as u16).to_be_bytes());
    p[28..32].copy_from_slice(&seq.to_be_bytes());
    p
}

/// The other process: a PoP that sends every packet back. Does nothing
/// unless the test below started it.
#[test]
fn pop_for_the_memory_test() {
    let (Ok(pop_key), Ok(device_public)) = (
        std::env::var("TRESSE_MEMORY_POP_KEY"),
        std::env::var("TRESSE_MEMORY_DEVICE"),
    ) else {
        return;
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let cfg = PopConfig::from_toml(&format!(
            r#"
listen = "127.0.0.1:0"
private_key = "{pop_key}"
[tun]
address = "10.77.0.1"
prefix = 24
[[device]]
name = "phone"
public_key = "{device_public}"
address = "{DEVICE}"
"#
        ))
        .unwrap();
        let (tun, mut far) = MemDevice::pair(4096);
        let socket = bind_udp(&BindSpec::any("127.0.0.1:0".parse().unwrap())).unwrap();
        let (pop, handle) = Pop::new(&cfg, socket, Arc::new(Arc::new(tun))).unwrap();
        tokio::spawn(pop.run());
        println!("\nADDR {}", handle.local_addr());
        while let Some(mut p) = far.rx.recv().await {
            // Back to the device: addresses swapped.
            let (src, dst) = (DEVICE.octets(), FAR.octets());
            p[12..16].copy_from_slice(&dst);
            p[16..20].copy_from_slice(&src);
            let _ = far.tx.try_send(p);
        }
    });
}

static WRITTEN: AtomicU64 = AtomicU64::new(0);

static CALLS: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn on_write(_: *mut c_void, _: *const *const u8, _: *const usize, n: usize) {
    WRITTEN.fetch_add(n as u64, Ordering::Relaxed);
    CALLS.fetch_add(1, Ordering::Relaxed);
}

struct Shell(*mut TresseTunnel);

impl Shell {
    fn status(&self) -> String {
        let mut buf = vec![0u8; 4096];
        // SAFETY: a live handle and a buffer of the stated size.
        let n = unsafe { tresse_status(self.0, buf.as_mut_ptr().cast::<c_char>(), buf.len()) };
        String::from_utf8(buf[..n].to_vec()).unwrap()
    }
}

/// Budgets, bytes of heap: what the tunnel holds once up and idle, and
/// the most it holds while packets flow both ways.
const IDLE_BUDGET: isize = 3 * 1024 * 1024;
const PEAK_BUDGET: isize = 4 * 1024 * 1024;

#[test]
fn the_tunnel_s_heap_stays_within_its_budget() {
    if std::env::var("TRESSE_MEMORY_POP_KEY").is_ok() {
        return;
    }
    let pop_key = StaticKeypair::generate().unwrap();
    let device_key = StaticKeypair::generate().unwrap();
    let _ = from_hex(&to_hex(&pop_key.public));
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["pop_for_the_memory_test", "--exact", "--nocapture"])
        .env("TRESSE_MEMORY_POP_KEY", to_hex(&pop_key.private))
        .env("TRESSE_MEMORY_DEVICE", to_hex(&device_key.public))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let addr = loop {
        let line = lines.next().expect("the PoP process ended").unwrap();
        if let Some(a) = line.strip_prefix("ADDR ") {
            break a.to_string();
        }
    };
    let config = CString::new(format!(
        "private_key = \"{}\"\npop_public_key = \"{}\"\n[tun]\naddress = \"{DEVICE}\"\nprefix = 24\n\
         [[path]]\nid = 0\npop = \"{addr}\"\n[[path]]\nid = 1\npop = \"{addr}\"\n",
        to_hex(&device_key.private),
        to_hex(&pop_key.public),
    ))
    .unwrap();

    let before = live();
    let mut err = [0 as c_char; 256];
    // SAFETY: valid strings and buffers; the callback needs no context.
    let shell = Shell(unsafe {
        tresse_start(
            config.as_ptr(),
            Some(on_write),
            std::ptr::null_mut(),
            err.as_mut_ptr(),
            err.len(),
        )
    });
    assert!(!shell.0.is_null());
    let started = Instant::now();
    while !(shell.status().contains("{\"id\":0,\"state\":\"Active\"")
        && shell.status().contains("{\"id\":1,\"state\":\"Active\""))
    {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{}",
            shell.status()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    let idle = live() - before;
    let mut large: Vec<usize> = LARGE
        .iter()
        .map(|s| s.load(Ordering::Relaxed))
        .filter(|s| *s > 0)
        .collect();
    large.sort_unstable_by(|a, b| b.cmp(a));
    println!(
        "idle: {} KiB live; {} blocks of 16 KiB or more asked for, largest {:?}",
        kib(idle),
        LARGE_NEXT.load(Ordering::Relaxed),
        large.iter().take(12).map(|s| s / 1024).collect::<Vec<_>>(),
    );

    // Three seconds at 10 000 packets a second each way (96 Mbit/s).
    PEAK.store(live(), Ordering::Relaxed);
    let one = packet(0);
    let (mut sent, mut refused) = (0u64, 0u64);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        let due = start.elapsed().as_micros() as u64 / 100;
        while sent + refused < due {
            // SAFETY: a live handle and a valid slice.
            if unsafe { tresse_packet_in(shell.0, one.as_ptr(), one.len()) } {
                sent += 1;
            } else {
                refused += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(500));
    let peak = PEAK.load(Ordering::Relaxed) - before;
    let after = live() - before;
    let back = WRITTEN.load(Ordering::Relaxed);
    println!(
        "traffic: {sent} packets in ({refused} refused), {back} back in {} calls; peak {} KiB, then {} KiB live",
        CALLS.load(Ordering::Relaxed),
        kib(peak),
        kib(after),
    );
    println!("{}", shell.status());

    // The worst case: the PoP is gone and the apps keep sending, with
    // the largest packets the interface takes. Everything queued is
    // bounded.
    let _ = child.kill();
    let _ = child.wait();
    PEAK.store(live(), Ordering::Relaxed);
    let big = vec![0x45u8; 65_535];
    let (mut taken, mut turned_away) = (0u64, 0u64);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        for p in [&one, &big] {
            // SAFETY: a live handle and a valid slice.
            if unsafe { tresse_packet_in(shell.0, p.as_ptr(), p.len()) } {
                taken += 1;
            } else {
                turned_away += 1;
            }
        }
        if (taken + turned_away) % 64 == 0 {
            std::thread::sleep(Duration::from_micros(500));
        }
    }
    let stalled = PEAK.load(Ordering::Relaxed) - before;
    println!(
        "PoP gone: {taken} packets taken, {turned_away} turned away; peak {} KiB",
        kib(stalled)
    );
    println!("{}", shell.status());

    // SAFETY: the handle is not used again.
    unsafe { tresse_stop(shell.0) };
    let left = live() - before;
    println!("stopped: {} KiB live", kib(left));

    assert!(back * 10 >= sent * 9, "{back} of {sent} came back");
    assert!(idle < IDLE_BUDGET, "idle {} KiB", kib(idle));
    assert!(peak < PEAK_BUDGET, "peak {} KiB", kib(peak));
    assert!(stalled < PEAK_BUDGET, "PoP gone: peak {} KiB", kib(stalled));
}
