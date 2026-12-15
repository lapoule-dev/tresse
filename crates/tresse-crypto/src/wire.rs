//! Handshake packets on the wire (ADR 0002).
//!
//! A handshake message travels in a `tresse` control packet holding one
//! `HANDSHAKE` frame. Before session keys exist the header MAC uses
//! [`crate::handshake_mac_key`], derived from the PoP's static public key.
//! The header carries the initiator's temporary session id in both
//! directions, so the device can match the answer; the real id travels
//! inside the encrypted Noise payload.
//!
//! The header MAC covers the header only (BRIEF section 3): it lets the PoP
//! discard junk before any Diffie-Hellman. The Noise message authenticates
//! itself; a tampered message fails in `Responder::respond` or
//! `Initiator::finish`.

use tresse_proto::frame::{Frame, Frames, encode_all};
use tresse_proto::mac::{MacKey, seal, verify};
use tresse_proto::{Class, Flags, Frag, HEADER_LEN, Header, PacketKind, PayloadType};

/// Stage of the device's first message.
pub const STAGE_INIT: u8 = 1;
/// Stage of the PoP's answer.
pub const STAGE_RESPONSE: u8 = 2;

/// A decoded handshake packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakePacket<'a> {
    /// The initiator's temporary session id.
    pub temp_id: u32,
    pub path_id: u8,
    pub stage: u8,
    pub message: &'a [u8],
}

/// Encode a handshake packet into `out`; returns its length.
pub fn encode_handshake(key: &MacKey, p: &HandshakePacket<'_>, out: &mut [u8]) -> Option<usize> {
    let header = Header {
        kind: PacketKind::Control,
        flags: Flags::default(),
        path_id: p.path_id,
        class: Class::Ctrl,
        session_id: p.temp_id,
        path_seq: 0,
        global_seq: 0,
        ts_tx_us: 0,
        flow_label: 0,
        frag: Frag::default(),
        payload_type: PayloadType::NONE,
        mac: 0,
    };
    header.encode(out).ok()?;
    let body = out.get_mut(HEADER_LEN..)?;
    let n = encode_all(
        &[Frame::Handshake {
            stage: p.stage,
            message: p.message,
        }],
        body,
    )
    .ok()?;
    let total = HEADER_LEN + n;
    seal(key, out.get_mut(..total)?).ok()?;
    Some(total)
}

/// Decode a handshake packet: `None` unless the MAC verifies with `key` and
/// the packet holds exactly one `HANDSHAKE` frame.
pub fn decode_handshake<'a>(key: &MacKey, bytes: &'a [u8]) -> Option<HandshakePacket<'a>> {
    if !verify(key, bytes).ok()? {
        return None;
    }
    let (h, payload) = Header::decode(bytes).ok()?;
    if h.kind != PacketKind::Control {
        return None;
    }
    let mut frames = Frames::new(payload);
    let Some(Ok(Frame::Handshake { stage, message })) = frames.next() else {
        return None;
    };
    if frames.next().is_some() {
        return None;
    }
    Some(HandshakePacket {
        temp_id: h.session_id,
        path_id: h.path_id,
        stage,
        message,
    })
}
