//! Captures for Wireshark (ADR 0027): tresse datagrams and trace records
//! written as pcapng.
//!
//! Each datagram is written as the UDP datagram it is on the wire, between
//! made-up addresses that say which path and which direction: the client
//! is `10.<path>.0.1`, the PoP `10.<path>.0.2`, both on port 51820. A
//! capture taken on a real interface (`tcpdump udp port 51820`) has the
//! same content, so one dissector (`tools/wireshark/tresse.lua`) reads
//! both.
//!
//! No user data is written. A data packet is cut after its tresse header;
//! its length on the wire is kept in the record. Control packets, which
//! carry only tresse's own frames, are written whole.
//!
//! Trace records ([`tresse_core::trace::Record`]) are written as 16-byte
//! UDP payloads from the recording host to port 51821, on path 255.

use std::io::{self, Write};

use tresse_core::trace::Record;
use tresse_proto::{COMPACT_HEADER_LEN, HEADER_LEN};

/// UDP port of tresse datagrams in a capture written here.
pub const PORT: u16 = 51820;
/// UDP port of trace records.
pub const TRACE_PORT: u16 = 51821;
/// The path number that stands for "no path" in the addresses of trace
/// records.
const TRACE_NET: u8 = 255;

/// Which end sent a datagram or recorded an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Client,
    Pop,
}

impl End {
    fn host(self) -> u8 {
        match self {
            End::Client => 1,
            End::Pop => 2,
        }
    }

    fn peer(self) -> End {
        match self {
            End::Client => End::Pop,
            End::Pop => End::Client,
        }
    }
}

/// Bytes of a tresse datagram that may be written: its header for a data
/// packet, all of it for a control packet.
pub fn safe_len(datagram: &[u8]) -> usize {
    let keep = match datagram.first().map(|b| b & 0x0F) {
        // Control: frames of the protocol only.
        Some(1) => datagram.len(),
        // Compact data.
        Some(2) => COMPACT_HEADER_LEN,
        // Data, a hop envelope, anything unknown: the full header at most.
        _ => HEADER_LEN,
    };
    keep.min(datagram.len())
}

/// A pcapng file: one section, one interface (raw IPv4, microseconds).
#[derive(Debug)]
pub struct Writer<W: Write> {
    out: W,
}

const LINKTYPE_RAW: u16 = 101;

fn block(out: &mut impl Write, kind: u32, body: &[u8]) -> io::Result<()> {
    let pad = (4 - body.len() % 4) % 4;
    let total = (12 + body.len() + pad) as u32;
    out.write_all(&kind.to_le_bytes())?;
    out.write_all(&total.to_le_bytes())?;
    out.write_all(body)?;
    out.write_all(&[0u8; 3][..pad])?;
    out.write_all(&total.to_le_bytes())
}

impl<W: Write> Writer<W> {
    /// Write the file's headers.
    pub fn new(mut out: W) -> io::Result<Self> {
        // Section header: byte-order magic, version 1.0, unknown length.
        let mut shb = Vec::new();
        shb.extend_from_slice(&0x1A2B_3C4Du32.to_le_bytes());
        shb.extend_from_slice(&1u16.to_le_bytes());
        shb.extend_from_slice(&0u16.to_le_bytes());
        shb.extend_from_slice(&u64::MAX.to_le_bytes());
        block(&mut out, 0x0A0D_0D0A, &shb)?;
        // Interface description: raw IP, no snap length, name "tresse".
        let mut idb = Vec::new();
        idb.extend_from_slice(&LINKTYPE_RAW.to_le_bytes());
        idb.extend_from_slice(&0u16.to_le_bytes());
        idb.extend_from_slice(&0u32.to_le_bytes());
        let name = b"tresse";
        idb.extend_from_slice(&2u16.to_le_bytes());
        idb.extend_from_slice(&(name.len() as u16).to_le_bytes());
        idb.extend_from_slice(name);
        idb.extend_from_slice(&[0u8; 2]);
        idb.extend_from_slice(&0u32.to_le_bytes());
        block(&mut out, 1, &idb)?;
        Ok(Writer { out })
    }

    /// Go on writing a file whose headers are already in `out`.
    pub fn resume(out: W) -> Self {
        Writer { out }
    }

    /// One UDP datagram of `wire_len` bytes of payload, of which `payload`
    /// is written.
    fn udp(
        &mut self,
        t_us: u64,
        (src, dst): ([u8; 4], [u8; 4]),
        port: u16,
        payload: &[u8],
        wire_len: usize,
    ) -> io::Result<()> {
        let udp_len = u16::try_from(8 + wire_len).unwrap_or(u16::MAX);
        let ip_len = udp_len.saturating_add(20);
        let mut ip = [0u8; 20];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&ip_len.to_be_bytes());
        ip[8] = 64;
        ip[9] = 17;
        ip[12..16].copy_from_slice(&src);
        ip[16..20].copy_from_slice(&dst);
        let sum = ip
            .chunks(2)
            .map(|c| u32::from(u16::from_be_bytes([c[0], c[1]])))
            .sum::<u32>();
        let sum = (sum & 0xFFFF) + (sum >> 16);
        let sum = !(((sum & 0xFFFF) + (sum >> 16)) as u16);
        ip[10..12].copy_from_slice(&sum.to_be_bytes());
        let mut packet = Vec::with_capacity(28 + payload.len());
        packet.extend_from_slice(&ip);
        packet.extend_from_slice(&port.to_be_bytes());
        packet.extend_from_slice(&port.to_be_bytes());
        packet.extend_from_slice(&udp_len.to_be_bytes());
        packet.extend_from_slice(&[0u8; 2]);
        packet.extend_from_slice(payload);
        // Enhanced packet block: interface 0, timestamp, lengths, data.
        let mut epb = Vec::with_capacity(20 + packet.len());
        epb.extend_from_slice(&0u32.to_le_bytes());
        epb.extend_from_slice(&((t_us >> 32) as u32).to_le_bytes());
        epb.extend_from_slice(&(t_us as u32).to_le_bytes());
        epb.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        epb.extend_from_slice(&u32::from(ip_len).to_le_bytes());
        epb.extend_from_slice(&packet);
        block(&mut self.out, 6, &epb)
    }

    /// A tresse datagram `from` sent on `path` at `t_us` (microseconds on
    /// any clock common to the whole file).
    pub fn datagram(&mut self, t_us: u64, path: u8, from: End, datagram: &[u8]) -> io::Result<()> {
        let addr = |end: End| [10, path, 0, end.host()];
        let kept = datagram.get(..safe_len(datagram)).unwrap_or_default();
        self.udp(
            t_us,
            (addr(from), addr(from.peer())),
            PORT,
            kept,
            datagram.len(),
        )
    }

    /// A trace record of `by`'s session, at `t_us` on the file's clock
    /// (the record's own time is its host's, and wraps).
    pub fn record(&mut self, t_us: u64, by: End, record: &Record) -> io::Result<()> {
        let bytes = record.to_bytes();
        self.udp(
            t_us,
            ([10, TRACE_NET, 0, by.host()], [10, TRACE_NET, 0, 0]),
            TRACE_PORT,
            &bytes,
            bytes.len(),
        )
    }

    /// Flush and give the underlying writer back.
    pub fn finish(mut self) -> io::Result<W> {
        self.out.flush()?;
        Ok(self.out)
    }
}

/// The packets of a pcapng file written by [`Writer`]: for each, its
/// timestamp, the bytes captured (from the IP header on) and the length
/// it had on the wire. For tests and tools; not a general pcapng reader.
pub fn packets(file: &[u8]) -> Vec<(u64, &[u8], u32)> {
    let mut out = Vec::new();
    let mut rest = file;
    let u32_at = |b: &[u8], at: usize| {
        b.get(at..at + 4)
            .and_then(|s| s.try_into().ok())
            .map(u32::from_le_bytes)
    };
    while let (Some(kind), Some(total)) = (u32_at(rest, 0), u32_at(rest, 4)) {
        let total = total as usize;
        let Some(body) = rest.get(8..total.saturating_sub(4)) else {
            break;
        };
        if kind == 6
            && let (Some(hi), Some(lo), Some(cap), Some(orig)) = (
                u32_at(body, 4),
                u32_at(body, 8),
                u32_at(body, 12),
                u32_at(body, 16),
            )
            && let Some(data) = body.get(20..20 + cap as usize)
        {
            out.push(((u64::from(hi) << 32) | u64::from(lo), data, orig));
        }
        rest = rest.get(total..).unwrap_or_default();
        if total == 0 {
            break;
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn a_data_packet_is_cut_after_its_header_and_keeps_its_length() {
        let mut w = Writer::new(Vec::new()).unwrap();
        let mut data = vec![0xAAu8; 1200];
        data[0] = 0x10; // version 1, data
        let mut control = vec![0x55u8; 60];
        control[0] = 0x11; // version 1, control
        let mut compact = vec![0xBBu8; 200];
        compact[0] = 0x12;
        w.datagram(1_000_000, 0, End::Client, &data).unwrap();
        w.datagram(1_000_500, 3, End::Pop, &control).unwrap();
        w.datagram(1_001_000, 1, End::Client, &compact).unwrap();
        let file = w.finish().unwrap();
        assert_eq!(file.len() % 4, 0);
        let p = packets(&file);
        assert_eq!(p.len(), 3);
        // IP (20) + UDP (8) + tresse header (32), of 1228 on the wire.
        assert_eq!((p[0].0, p[0].1.len(), p[0].2), (1_000_000, 60, 1228));
        assert_eq!(p[0].1[12..20], [10, 0, 0, 1, 10, 0, 0, 2]);
        assert_eq!(p[1].1.len(), 28 + 60);
        assert_eq!(p[1].1[12..20], [10, 3, 0, 2, 10, 3, 0, 1]);
        assert_eq!(p[2].1.len(), 28 + COMPACT_HEADER_LEN);
        // Nothing past the header: no 0xAA beyond byte 60.
        assert!(!file.windows(40).any(|w| w.iter().all(|&b| b == 0xAA)));
    }

    #[test]
    fn a_trace_record_is_written_whole() {
        let mut w = Writer::new(Vec::new()).unwrap();
        let r = Record {
            t_us: 7,
            kind: 8,
            path: 0xFF,
            a: 1,
            b: 2,
            c: 3,
        };
        w.record(42, End::Pop, &r).unwrap();
        let file = w.finish().unwrap();
        let p = packets(&file);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].1[20..24], [0xCA, 0x6D, 0xCA, 0x6D]); // port 51821 twice
        assert_eq!(p[0].1[28..], r.to_bytes());
    }
}
