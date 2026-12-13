//! Device side of the session handshake (ADR 0002) over a UDP socket.

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;
use tokio::time::timeout;
use tresse_crypto::{
    Established, HANDSHAKE_MAX, HandshakePacket, Initiator, STAGE_INIT, STAGE_RESPONSE,
    StaticKeypair, decode_handshake, encode_handshake, handshake_mac_key, random,
};

/// How hard to try.
#[derive(Debug, Clone, Copy)]
pub struct ConnectOptions {
    pub attempts: u32,
    pub per_attempt: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            attempts: 5,
            per_attempt: Duration::from_secs(1),
        }
    }
}

fn wall_clock_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Run the handshake with the PoP from `socket` (before the socket is given
/// to a driver). Each attempt is a fresh handshake with a fresh timestamp.
pub async fn connect(
    socket: &UdpSocket,
    pop: SocketAddr,
    local: &StaticKeypair,
    pop_public: &[u8; 32],
    path_id: u8,
    opts: ConnectOptions,
) -> io::Result<Established> {
    let key = handshake_mac_key(pop_public);
    let mut msg = [0u8; HANDSHAKE_MAX];
    let mut pkt = [0u8; HANDSHAKE_MAX + 64];
    let mut rx = [0u8; 2048];
    let mut last_ts = 0u64;
    for _ in 0..opts.attempts {
        let temp_id = u32::from_be_bytes(random().ok_or(io::ErrorKind::Other)?);
        let ts = wall_clock_us().max(last_ts + 1);
        last_ts = ts;
        let (init, n) = Initiator::start(local, pop_public, ts, &mut msg)
            .map_err(|e| io::Error::other(format!("{e:?}")))?;
        let p = HandshakePacket {
            temp_id,
            path_id,
            stage: STAGE_INIT,
            message: msg.get(..n).unwrap_or_default(),
        };
        let len = encode_handshake(&key, &p, &mut pkt).ok_or(io::ErrorKind::InvalidData)?;
        socket
            .send_to(pkt.get(..len).unwrap_or_default(), pop)
            .await?;

        let answer = timeout(opts.per_attempt, async {
            loop {
                let (n, from) = socket.recv_from(&mut rx).await?;
                if from != pop {
                    continue;
                }
                if let Some(r) = decode_handshake(&key, rx.get(..n).unwrap_or_default())
                    && r.temp_id == temp_id
                    && r.stage == STAGE_RESPONSE
                {
                    return io::Result::Ok(r.message.to_vec());
                }
            }
        })
        .await;
        if let Ok(answer) = answer {
            let answer = answer?;
            return init
                .finish(&answer)
                .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "bad answer"));
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}
