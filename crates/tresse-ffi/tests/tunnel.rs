//! Roadmap PR 11: the C interface carries packets both ways through a
//! session to a PoP, as a shell would drive it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char, c_void};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::{sleep, timeout};
use tresse_core::trace::{Record, kind};
use tresse_crypto::{StaticKeypair, to_hex};
use tresse_ffi::{
    TresseTunnel, tresse_config_json, tresse_interface_changed, tresse_packet_in, tresse_path_down,
    tresse_path_up, tresse_start, tresse_status, tresse_stop, tresse_trace, tresse_trace_drain,
    tresse_version,
};
use tresse_io::{BindSpec, MemDevice, MemPeer, bind_udp};
use tresse_pop::{Pop, PopConfig};

const DEVICE: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 2);
const FAR: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 9);

fn packet(src: Ipv4Addr, dst: Ipv4Addr, seq: u32) -> Vec<u8> {
    let mut p = vec![0u8; 40];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&40u16.to_be_bytes());
    p[8] = 64;
    p[9] = 17;
    p[12..16].copy_from_slice(&src.octets());
    p[16..20].copy_from_slice(&dst.octets());
    p[20..22].copy_from_slice(&40000u16.to_be_bytes());
    p[22..24].copy_from_slice(&9000u16.to_be_bytes());
    p[24..26].copy_from_slice(&20u16.to_be_bytes());
    p[28..32].copy_from_slice(&seq.to_be_bytes());
    p
}

fn seq_of(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[28..32].try_into().unwrap())
}

/// The loopback interface, by the name the platform gives it.
const LOOPBACK: &str = if cfg!(target_vendor = "apple") {
    "lo0"
} else {
    "lo"
};

type Written = Mutex<Vec<Vec<u8>>>;

/// The shell's write callback: `ctx` is a `Written`.
unsafe extern "C" fn on_write(
    ctx: *mut c_void,
    packets: *const *const u8,
    lens: *const usize,
    count: usize,
) {
    assert!((1..=64).contains(&count));
    // SAFETY: the test passes a `Written` that outlives the tunnel, and
    // tresse passes `count` packets valid for the call.
    let (out, packets, lens) = unsafe {
        (
            &*ctx.cast::<Written>(),
            std::slice::from_raw_parts(packets, count),
            std::slice::from_raw_parts(lens, count),
        )
    };
    for (p, len) in packets.iter().zip(lens) {
        // SAFETY: as above.
        let bytes = unsafe { std::slice::from_raw_parts(*p, *len) };
        out.lock().unwrap().push(bytes.to_vec());
    }
}

struct Shell(*mut TresseTunnel);
// SAFETY: the interface may be called from any thread.
unsafe impl Send for Shell {}
unsafe impl Sync for Shell {}

impl Shell {
    fn status(&self) -> String {
        let mut buf = vec![0u8; 4096];
        // SAFETY: a live handle and a buffer of the stated size.
        let n = unsafe { tresse_status(self.0, buf.as_mut_ptr().cast::<c_char>(), buf.len()) };
        assert!(n < buf.len());
        String::from_utf8(buf[..n].to_vec()).unwrap()
    }

    fn stop(self) {
        // SAFETY: the handle is not used again.
        unsafe { tresse_stop(self.0) }
    }

    fn send(&self, p: &[u8]) -> bool {
        // SAFETY: a live handle and a valid slice.
        unsafe { tresse_packet_in(self.0, p.as_ptr(), p.len()) }
    }

    async fn wait_for(&self, what: &str) -> String {
        let s = Arc::new(Shell(self.0));
        for _ in 0..200 {
            let t = Arc::clone(&s);
            let status = tokio::task::spawn_blocking(move || t.status())
                .await
                .unwrap();
            if status.contains(what) {
                return status;
            }
            sleep(Duration::from_millis(25)).await;
        }
        panic!("never saw {what}: {}", self.status());
    }
}

async fn pop() -> (std::net::SocketAddr, MemPeer, StaticKeypair, StaticKeypair) {
    let pop_key = StaticKeypair::generate().unwrap();
    let device_key = StaticKeypair::generate().unwrap();
    let cfg = PopConfig::from_toml(&format!(
        r#"
listen = "127.0.0.1:0"
private_key = "{}"
[tun]
address = "10.77.0.1"
prefix = 24
[[device]]
name = "phone"
public_key = "{}"
address = "{DEVICE}"
"#,
        to_hex(&pop_key.private),
        to_hex(&device_key.public),
    ))
    .unwrap();
    let (tun, pop_tun) = MemDevice::pair(1024);
    let socket = bind_udp(&BindSpec::any("127.0.0.1:0".parse().unwrap())).unwrap();
    let (pop, handle) = Pop::new(&cfg, socket, Arc::new(Arc::new(tun))).unwrap();
    tokio::spawn(pop.run());
    (handle.local_addr(), pop_tun, pop_key, device_key)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn packets_cross_both_ways_and_paths_come_and_go() {
    let (addr, mut pop_tun, pop_key, device_key) = pop().await;
    let config = CString::new(format!(
        r#"
private_key = "{}"
pop_public_key = "{}"
[tun]
address = "{DEVICE}"
prefix = 24
dns = ["1.1.1.1"]
[[path]]
id = 0
pop = "{addr}"
[[path]]
id = 2
interface = "{LOOPBACK}"
pop = "{addr}"
"#,
        to_hex(&device_key.private),
        to_hex(&pop_key.public),
    ))
    .unwrap();
    let written: Box<Written> = Box::default();
    let ctx = (&raw const *written).cast_mut().cast::<c_void>();
    let mut err = [0 as c_char; 256];
    // SAFETY: valid strings and buffers; `written` outlives the tunnel.
    let shell = Shell(unsafe {
        tresse_start(
            config.as_ptr(),
            Some(on_write),
            ctx,
            err.as_mut_ptr(),
            err.len(),
        )
    });
    // Asked before the session exists: kept, and set when it comes up.
    // SAFETY: a live handle.
    unsafe { tresse_trace(shell.0, u32::MAX) };
    assert!(!shell.0.is_null());
    shell.wait_for("\"state\":\"Active\"").await;

    // Device to PoP.
    for seq in 0..5 {
        assert!(shell.send(&packet(DEVICE, FAR, seq)));
    }
    for seq in 0..5 {
        let p = timeout(Duration::from_secs(2), pop_tun.rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seq_of(&p), seq);
    }
    // PoP to device, through the write callback.
    for seq in 10..15 {
        pop_tun.tx.send(packet(FAR, DEVICE, seq)).await.unwrap();
    }
    for _ in 0..80 {
        if written.lock().unwrap().len() == 5 {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let got: Vec<u32> = written.lock().unwrap().iter().map(|p| seq_of(p)).collect();
    assert_eq!(got, [10, 11, 12, 13, 14]);

    // A second path comes up, the first goes away: the session lives on.
    let second = CString::new(format!("id = 1\npop = \"{addr}\"")).unwrap();
    // SAFETY: a live handle and a valid string.
    assert!(unsafe { tresse_path_up(shell.0, second.as_ptr()) });
    shell.wait_for("{\"id\":1,\"state\":\"Active\"").await;
    // SAFETY: a live handle.
    unsafe { tresse_path_down(shell.0, 0) };
    sleep(Duration::from_millis(100)).await;
    assert!(shell.send(&packet(DEVICE, FAR, 99)));
    let p = timeout(Duration::from_secs(2), pop_tun.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seq_of(&p), 99);
    // The shell's network monitor: an interface goes away and comes back.
    let lo = CString::new(LOOPBACK).unwrap();
    // SAFETY: a live handle and a valid string.
    unsafe { tresse_interface_changed(shell.0, lo.as_ptr(), false) };
    shell.wait_for("{\"id\":2,\"state\":\"Closed\"").await;
    // SAFETY: as above.
    unsafe { tresse_interface_changed(shell.0, lo.as_ptr(), true) };
    shell.wait_for("{\"id\":2,\"state\":\"Active\"").await;

    // What the shell reads to set the platform tunnel up.
    let mut buf = vec![0u8; 512];
    // SAFETY: a valid string and a buffer of the stated size.
    let n = unsafe { tresse_config_json(config.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    assert_eq!(
        std::str::from_utf8(&buf[..n]).unwrap(),
        format!(
            "{{\"address\":\"10.77.0.2\",\"prefix\":24,\"mtu\":1380,\"dns\":[\"1.1.1.1\"],\
             \"interfaces\":[\"{LOOPBACK}\"],\"pop\":\"127.0.0.1\"}}"
        )
    );

    // The trace asked for at the start: whole records, among them the
    // paths' changes of state and their periodic samples.
    let mut records = vec![0u8; 4096 * Record::LEN + 7];
    let mut lost = u64::MAX;
    let shell = tokio::task::spawn_blocking(move || {
        // SAFETY: a live handle, a buffer of the stated size, one u64.
        let n = unsafe {
            tresse_trace_drain(shell.0, records.as_mut_ptr(), records.len(), &raw mut lost)
        };
        records.truncate(n);
        (shell, records, lost)
    })
    .await
    .unwrap();
    let (shell, records, lost) = shell;
    assert_eq!(records.len() % Record::LEN, 0);
    assert_eq!(lost, 0);
    let kinds: Vec<u8> = records
        .chunks_exact(Record::LEN)
        .map(|c| Record::from_bytes(c.try_into().unwrap()).kind)
        .collect();
    assert!(kinds.contains(&kind::PATH_STATE), "{kinds:?}");
    assert!(kinds.contains(&kind::PATH_SAMPLE), "{kinds:?}");
    // A buffer too small for one record takes none and says what it lost.
    let mut small = [0u8; 8];
    sleep(Duration::from_millis(250)).await;
    let shell = tokio::task::spawn_blocking(move || {
        let mut lost = 0u64;
        // SAFETY: as above.
        let n =
            unsafe { tresse_trace_drain(shell.0, small.as_mut_ptr(), small.len(), &raw mut lost) };
        assert_eq!(n, 0);
        assert!(lost > 0);
        shell
    })
    .await
    .unwrap();

    let status = shell.status();
    assert!(
        status.starts_with("{\"state\":\"up\",\"session\":\""),
        "{status}"
    );
    assert!(status.contains("\"pacing_kbps\":"), "{status}");
    assert!(status.contains("\"rttvar_us\":"), "{status}");

    tokio::task::spawn_blocking(move || shell.stop())
        .await
        .unwrap();
}

#[test]
fn an_invalid_configuration_is_refused_with_its_reason() {
    unsafe extern "C" fn nowhere(_: *mut c_void, _: *const *const u8, _: *const usize, _: usize) {}
    let config = CString::new("private_key = 3").unwrap();
    let mut err = [0 as c_char; 64];
    // SAFETY: valid strings and buffers.
    let t = unsafe {
        tresse_start(
            config.as_ptr(),
            Some(nowhere),
            std::ptr::null_mut(),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    assert!(t.is_null());
    // SAFETY: `tresse_start` NUL-terminated what it wrote.
    let reason = unsafe { CStr::from_ptr(err.as_ptr()) }.to_str().unwrap();
    assert!(!reason.is_empty());
    // SAFETY: a static NUL-terminated string.
    let version = unsafe { CStr::from_ptr(tresse_version()) };
    assert_eq!(version.to_str().unwrap(), env!("CARGO_PKG_VERSION"));
}
