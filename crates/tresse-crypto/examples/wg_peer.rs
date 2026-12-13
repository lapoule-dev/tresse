//! A WireGuard peer made of the embedded module alone, over a plain UDP
//! socket: it answers ICMP echo requests sent to it through the tunnel.
//! Used by `tests/e2e/wg-interop.sh` to check interoperability with stock
//! WireGuard (kernel or wireguard-go).
//!
//! Usage: wg_peer <listen-addr> <private-hex> <peer-public-hex>
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use tresse_crypto::{CryptoModule, Opened, Sealed, WgEmbedded, from_hex};

/// Internet checksum.
fn checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    for c in data.chunks(2) {
        let w = u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)]);
        sum += u32::from(w);
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Turn an IPv4 ICMP echo request into its reply, in place.
fn echo_reply(p: &mut [u8]) -> bool {
    if p.len() < 28 || p[0] >> 4 != 4 || p[9] != 1 {
        return false;
    }
    let ihl = usize::from(p[0] & 0x0f) * 4;
    if p.len() < ihl + 8 || p[ihl] != 8 {
        return false;
    }
    let (src, dst) = ([p[12], p[13], p[14], p[15]], [p[16], p[17], p[18], p[19]]);
    p[12..16].copy_from_slice(&dst);
    p[16..20].copy_from_slice(&src);
    p[10..12].copy_from_slice(&[0, 0]);
    let c = checksum(&p[..ihl]);
    p[10..12].copy_from_slice(&c.to_be_bytes());
    p[ihl] = 0;
    p[ihl + 2..ihl + 4].copy_from_slice(&[0, 0]);
    let c = checksum(&p[ihl..]);
    p[ihl + 2..ihl + 4].copy_from_slice(&c.to_be_bytes());
    true
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let listen: SocketAddr = args[1].parse().expect("listen address");
    let private = from_hex(&args[2]).expect("private key");
    let peer = from_hex(&args[3]).expect("peer public key");
    let socket = UdpSocket::bind(listen).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut wg = WgEmbedded::new(private, peer, None, None, 7);
    let mut from: Option<SocketAddr> = None;
    let (mut rx, mut out, mut tx) = ([0u8; 2048], [0u8; 2048], [0u8; 2048]);
    let mut last_tick = Instant::now();
    let mut replies = 0u32;
    loop {
        if let Ok((n, src)) = socket.recv_from(&mut rx) {
            from = Some(src);
            match wg.open(&rx[..n], &mut out) {
                Ok(Opened::Reply(m)) => {
                    socket.send_to(&out[..m], src).unwrap();
                    while let Ok(Sealed::Payload(m)) = wg.drain(&mut tx) {
                        socket.send_to(&tx[..m], src).unwrap();
                    }
                }
                Ok(Opened::Frame(m)) => {
                    if echo_reply(&mut out[..m])
                        && let Ok(Sealed::Payload(k) | Sealed::Handshake(k)) =
                            wg.seal(&out[..m], &mut tx)
                    {
                        socket.send_to(&tx[..k], src).unwrap();
                        replies += 1;
                        eprintln!("echo replies: {replies}");
                    }
                }
                _ => {}
            }
        }
        if last_tick.elapsed() >= Duration::from_millis(100) {
            last_tick = Instant::now();
            if let (Ok(Sealed::Payload(m) | Sealed::Handshake(m)), Some(to)) =
                (wg.tick(&mut tx), from)
            {
                socket.send_to(&tx[..m], to).unwrap();
            }
        }
    }
}
