//! tresse crypto: modules that protect payloads **off the data path**
//! (BRIEF section 3), and the establishment of a session with its PoP
//! (ADR 0002).
//!
//! `tresse` carries opaque payloads. A crypto module turns an inner frame
//! (an IP packet) into a payload and back; the transport never sees inside.
//! A duplicated payload is byte-for-byte identical on every path, so the
//! layer introduces no nonce reuse.
//!
//! Modules:
//! - [`NullModule`]: no protection; bench and trusted networks only.
//! - [`WgEmbedded`]: an embedded user-space WireGuard (boringtun, ADR 0004),
//!   for platforms with no kernel WireGuard available to apps. The MVP uses it.

mod any;
mod handshake;
mod keys;
mod null;
mod stream;
mod wg;
mod wire;

pub use any::AnyModule;
pub use handshake::{Established, HANDSHAKE_MAX, HandshakeError, Initiator, Responder};
pub use keys::{StaticKeypair, StreamKeys, from_hex, handshake_mac_key, random, to_hex};
pub use null::NullModule;
pub use stream::{STREAM_OVERHEAD, StreamCipher};
pub use wg::WgEmbedded;
pub use wire::{HandshakePacket, STAGE_INIT, STAGE_RESPONSE, decode_handshake, encode_handshake};

use tresse_proto::PayloadType;

/// Result of protecting one inner frame.
#[derive(Debug, PartialEq, Eq)]
pub enum Sealed {
    /// Send these bytes as a payload of the given type.
    Payload(usize),
    /// The frame was queued (for example until a handshake completes);
    /// send these module bytes (a handshake message) instead.
    Handshake(usize),
    /// Nothing to send now.
    Nothing,
}

/// Result of opening one received payload.
#[derive(Debug, PartialEq, Eq)]
pub enum Opened {
    /// An inner frame of this many bytes is in the output buffer.
    Frame(usize),
    /// The module wants these bytes sent back (handshake, cookie).
    Reply(usize),
    /// Consumed; nothing to deliver.
    Nothing,
}

/// Errors of crypto modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CryptoError {
    /// The output buffer is too small.
    BufferTooSmall,
    /// The payload failed authentication or was malformed: drop it silently.
    Rejected,
}

/// Common interface of crypto modules (BRIEF section 3:
/// `seal(frame) -> payload`, `open(payload) -> frame`).
pub trait CryptoModule {
    /// Payload type the module produces, carried in the `tresse` header.
    fn payload_type(&self) -> PayloadType;

    /// Protect `frame` into `out`.
    fn seal(&mut self, frame: &[u8], out: &mut [u8]) -> Result<Sealed, CryptoError>;

    /// Open `payload` into `out`.
    fn open(&mut self, payload: &[u8], out: &mut [u8]) -> Result<Opened, CryptoError>;

    /// After an `open` that completed a handshake, frames queued meanwhile
    /// come out here, one per call, until `Nothing`.
    fn drain(&mut self, out: &mut [u8]) -> Result<Sealed, CryptoError>;

    /// Timers (keepalive, rekey). Call periodically, about every 100 ms.
    fn tick(&mut self, out: &mut [u8]) -> Result<Sealed, CryptoError>;
}
