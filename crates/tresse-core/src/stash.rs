//! Copies of recently sent data payloads, for reinjection (ADR 0013).
//!
//! A byte ring over storage the host provides (`S`: a fixed array, or a
//! boxed slice where there is an allocator), of a power-of-two size (any
//! other size, zero included, keeps nothing). Each entry is a short header followed by the
//! payload, contiguous in the ring; an entry that would straddle the end
//! starts again at the beginning. A handle is the entry's position in an
//! unbounded `u32` byte count: it stays valid until the writer has moved
//! more than `B` bytes past it, after which `get` refuses it. Nothing is
//! freed: old entries are overwritten.

use tresse_proto::{Class, PayloadType};

/// What is needed to send a stashed payload again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub class: Class,
    pub flow_label: u16,
    pub payload_type: PayloadType,
    pub global_seq: u32,
    /// When it was first sent, on the wire clock (`Instant::wire_us`): a
    /// payload sent again keeps its age.
    pub sent_us: u32,
}

const ENTRY_HEADER: usize = 14;

/// Storage for a [`Stash`].
pub trait StashBuf: AsRef<[u8]> + AsMut<[u8]> {}
impl<T: AsRef<[u8]> + AsMut<[u8]>> StashBuf for T {}

/// No storage: nothing is kept.
pub type NoStash = [u8; 0];

/// Ring of recently sent payloads.
#[derive(Debug, Clone, Default)]
pub struct Stash<S: StashBuf = NoStash> {
    buf: S,
    /// Bytes written since the start, wrapping.
    write: u32,
}

impl<S: StashBuf> Stash<S> {
    /// A stash over `buf`; it keeps something only if `buf`'s length is a
    /// power of two of at most 1 GiB.
    pub fn new(buf: S) -> Self {
        Self { buf, write: 0 }
    }

    fn size(&self) -> usize {
        let n = self.buf.as_ref().len();
        if n.is_power_of_two() && n <= (1 << 30) {
            n
        } else {
            0
        }
    }

    /// Keep a copy of `payload`; return its handle, or `None` if the stash
    /// is off or the payload does not fit.
    pub fn push(&mut self, meta: Meta, payload: &[u8]) -> Option<u32> {
        let size = self.size();
        let total = ENTRY_HEADER + payload.len();
        if size == 0 || total > size || payload.len() > usize::from(u16::MAX) {
            return None;
        }
        let mut off = self.write as usize & (size - 1);
        if off + total > size {
            // Skip the tail: entries are contiguous.
            self.write = self.write.wrapping_add((size - off) as u32);
            off = 0;
        }
        let l = (payload.len() as u16).to_le_bytes();
        let f = meta.flow_label.to_le_bytes();
        let g = meta.global_seq.to_le_bytes();
        let t = meta.sent_us.to_le_bytes();
        let head: [u8; ENTRY_HEADER] = [
            l[0],
            l[1],
            meta.class as u8,
            meta.payload_type.0,
            f[0],
            f[1],
            g[0],
            g[1],
            g[2],
            g[3],
            t[0],
            t[1],
            t[2],
            t[3],
        ];
        let entry = self.buf.as_mut().get_mut(off..off + total)?;
        let (h, body) = entry.split_at_mut(ENTRY_HEADER);
        h.copy_from_slice(&head);
        body.copy_from_slice(payload);
        let handle = self.write;
        self.write = self.write.wrapping_add(total as u32);
        Some(handle)
    }

    /// The payload behind `handle`, if it has not been overwritten.
    pub fn get(&self, handle: u32) -> Option<(Meta, &[u8])> {
        let size = self.size();
        let behind = self.write.wrapping_sub(handle) as usize;
        if size == 0 || behind > size || behind < ENTRY_HEADER {
            return None;
        }
        let off = handle as usize & (size - 1);
        let buf = self.buf.as_ref();
        let head = buf.get(off..off + ENTRY_HEADER)?;
        let len = usize::from(u16::from_le_bytes([*head.first()?, *head.get(1)?]));
        // The whole entry must lie within what is still kept.
        if ENTRY_HEADER + len > behind {
            return None;
        }
        let class = Class::try_from(*head.get(2)?).ok()?;
        let meta = Meta {
            class,
            payload_type: PayloadType(*head.get(3)?),
            flow_label: u16::from_le_bytes([*head.get(4)?, *head.get(5)?]),
            global_seq: u32::from_le_bytes([
                *head.get(6)?,
                *head.get(7)?,
                *head.get(8)?,
                *head.get(9)?,
            ]),
            sent_us: u32::from_le_bytes([
                *head.get(10)?,
                *head.get(11)?,
                *head.get(12)?,
                *head.get(13)?,
            ]),
        };
        let body = buf.get(off + ENTRY_HEADER..off + ENTRY_HEADER + len)?;
        Some((meta, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(n: u32) -> Meta {
        Meta {
            class: Class::Bulk,
            flow_label: 7,
            payload_type: PayloadType(1),
            global_seq: n,
            sent_us: n.wrapping_mul(1000),
        }
    }

    #[test]
    fn keeps_until_overwritten() {
        let mut s = Stash::new([0u8; 256]);
        let a = s.push(meta(1), &[1; 100]).unwrap();
        let b = s.push(meta(2), &[2; 100]).unwrap();
        assert_eq!(s.get(a).unwrap(), (meta(1), &[1u8; 100][..]));
        // Does not fit after b: wraps to the start and overwrites a.
        let c = s.push(meta(3), &[3; 100]).unwrap();
        assert!(s.get(a).is_none());
        assert_eq!(s.get(b).unwrap().0, meta(2));
        assert_eq!(s.get(c).unwrap(), (meta(3), &[3u8; 100][..]));
    }

    #[test]
    fn off_unless_a_power_of_two() {
        let mut s = Stash::new([0u8; 300]);
        assert!(s.push(meta(1), &[0; 10]).is_none());
        let mut z = Stash::<NoStash>::default();
        assert!(z.push(meta(1), &[]).is_none());
        assert!(z.get(0).is_none());
    }

    #[test]
    fn refuses_what_does_not_fit_and_stale_handles() {
        let mut s = Stash::new([0u8; 64]);
        assert!(s.push(meta(1), &[0; 60]).is_none());
        let h = s.push(meta(1), &[0; 20]).unwrap();
        for i in 0..20 {
            s.push(meta(i), &[0; 20]);
        }
        assert!(s.get(h).is_none());
        assert!(s.get(h.wrapping_add(5)).is_none());
    }

    #[test]
    fn survives_the_wrap_of_the_counter() {
        let mut s = Stash {
            buf: [0u8; 1024],
            write: u32::MAX - 50,
        };
        let h = s.push(meta(9), &[9; 200]).unwrap();
        let k = s.push(meta(10), &[10; 200]).unwrap();
        assert_eq!(s.get(h).unwrap().0, meta(9));
        assert_eq!(s.get(k).unwrap().1, &[10u8; 200][..]);
    }
}
