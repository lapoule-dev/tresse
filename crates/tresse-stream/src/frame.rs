//! Stream frames, carried inside the session's tagged payloads (ADR 0009).
//! A payload holds the frames of one stream, in this order: `RESET` alone,
//! or `OPEN`, `CREDIT`, `DATA`, each at most once. Integers are big-endian.
//!
//! | Type | Frame | Fields |
//! |---|---|---|
//! | 0x01 | `OPEN` | stream u32, family u8 (4 or 6), address 4 or 16, port u16 |
//! | 0x02 | `DATA` | stream u32, offset u64, length u16, bytes |
//! | 0x03 | `DATA` with `FIN` | as `DATA`; the stream ends after these bytes |
//! | 0x04 | `CREDIT` | stream u32, maximum offset u64 |
//! | 0x05 | `RESET` | stream u32, code u16 |

/// Where a stream goes: the destination its opener asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Addr {
    /// IPv4 in the first four bytes when `v6` is false.
    pub ip: [u8; 16],
    pub v6: bool,
    pub port: u16,
}

impl Addr {
    pub fn v4(ip: [u8; 4], port: u16) -> Self {
        let mut a = [0u8; 16];
        if let Some(d) = a.get_mut(..4) {
            d.copy_from_slice(&ip);
        }
        Self {
            ip: a,
            v6: false,
            port,
        }
    }

    pub fn v6(ip: [u8; 16], port: u16) -> Self {
        Self { ip, v6: true, port }
    }
}

const OPEN: u8 = 0x01;
const DATA: u8 = 0x02;
const DATA_FIN: u8 = 0x03;
const CREDIT: u8 = 0x04;
const RESET: u8 = 0x05;

/// Bytes of a `DATA` frame before its bytes.
pub const DATA_OVERHEAD: usize = 1 + 4 + 8 + 2;
/// Largest `OPEN` frame.
pub const OPEN_MAX: usize = 1 + 4 + 1 + 16 + 2;
/// `CREDIT` frame.
pub const CREDIT_LEN: usize = 1 + 4 + 8;
/// `RESET` frame.
pub const RESET_LEN: usize = 1 + 4 + 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame<'a> {
    Open {
        stream: u32,
        dst: Addr,
    },
    Data {
        stream: u32,
        offset: u64,
        fin: bool,
        bytes: &'a [u8],
    },
    Credit {
        stream: u32,
        max: u64,
    },
    Reset {
        stream: u32,
        code: u16,
    },
}

/// Too short, unknown type, or bad field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed;

struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if self.0.len() < n {
            return Err(Malformed);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn arr<const N: usize>(&mut self) -> Result<[u8; N], Malformed> {
        self.take(N)?.try_into().map_err(|_| Malformed)
    }
    fn u8(&mut self) -> Result<u8, Malformed> {
        Ok(u8::from_be_bytes(self.arr()?))
    }
    fn u16(&mut self) -> Result<u16, Malformed> {
        Ok(u16::from_be_bytes(self.arr()?))
    }
    fn u32(&mut self) -> Result<u32, Malformed> {
        Ok(u32::from_be_bytes(self.arr()?))
    }
    fn u64(&mut self) -> Result<u64, Malformed> {
        Ok(u64::from_be_bytes(self.arr()?))
    }
}

/// Writes frames into a buffer; every method fails without writing when
/// the frame does not fit.
#[derive(Debug)]
pub struct Writer<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> Writer<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn room(&self) -> usize {
        self.buf.len().saturating_sub(self.len)
    }

    fn put(&mut self, parts: &[&[u8]]) -> Result<(), Malformed> {
        let n: usize = parts.iter().map(|p| p.len()).sum();
        let dst = self
            .buf
            .get_mut(self.len..self.len.saturating_add(n))
            .ok_or(Malformed)?;
        let mut at = 0;
        for p in parts {
            if let Some(d) = dst.get_mut(at..at + p.len()) {
                d.copy_from_slice(p);
            }
            at += p.len();
        }
        self.len += n;
        Ok(())
    }

    pub fn open(&mut self, stream: u32, dst: &Addr) -> Result<(), Malformed> {
        let (family, ip): (u8, &[u8]) = if dst.v6 {
            (6, &dst.ip)
        } else {
            (4, dst.ip.get(..4).ok_or(Malformed)?)
        };
        self.put(&[
            &[OPEN],
            &stream.to_be_bytes(),
            &[family],
            ip,
            &dst.port.to_be_bytes(),
        ])
    }

    /// A `DATA` frame whose bytes the caller then writes into the slice
    /// returned, of exactly `len` bytes.
    pub fn data(
        &mut self,
        stream: u32,
        offset: u64,
        len: u16,
        fin: bool,
    ) -> Result<&mut [u8], Malformed> {
        let kind = if fin { DATA_FIN } else { DATA };
        let total = DATA_OVERHEAD + usize::from(len);
        if self.room() < total {
            return Err(Malformed);
        }
        self.put(&[
            &[kind],
            &stream.to_be_bytes(),
            &offset.to_be_bytes(),
            &len.to_be_bytes(),
        ])?;
        let start = self.len;
        self.len += usize::from(len);
        self.buf.get_mut(start..self.len).ok_or(Malformed)
    }

    pub fn credit(&mut self, stream: u32, max: u64) -> Result<(), Malformed> {
        self.put(&[&[CREDIT], &stream.to_be_bytes(), &max.to_be_bytes()])
    }

    pub fn reset(&mut self, stream: u32, code: u16) -> Result<(), Malformed> {
        self.put(&[&[RESET], &stream.to_be_bytes(), &code.to_be_bytes()])
    }
}

/// The frames of a payload, in order; stops at the first malformed one.
#[derive(Debug, Clone)]
pub struct Frames<'a> {
    rest: &'a [u8],
}

impl<'a> Frames<'a> {
    pub fn new(payload: &'a [u8]) -> Self {
        Self { rest: payload }
    }

    /// Whether every frame of the payload decodes.
    pub fn valid(payload: &'a [u8]) -> bool {
        let mut f = Self::new(payload);
        loop {
            match f.next() {
                None => return f.rest.is_empty(),
                Some(Err(_)) => return false,
                Some(Ok(_)) => {}
            }
        }
    }

    fn decode(&mut self) -> Result<Frame<'a>, Malformed> {
        let mut r = Rd(self.rest);
        let kind = r.u8()?;
        let stream = r.u32()?;
        let frame = match kind {
            OPEN => {
                let family = r.u8()?;
                let dst = match family {
                    4 => Addr::v4(r.arr()?, r.u16()?),
                    6 => Addr::v6(r.arr()?, r.u16()?),
                    _ => return Err(Malformed),
                };
                Frame::Open { stream, dst }
            }
            DATA | DATA_FIN => {
                let offset = r.u64()?;
                let len = r.u16()?;
                let bytes = r.take(usize::from(len))?;
                Frame::Data {
                    stream,
                    offset,
                    fin: kind == DATA_FIN,
                    bytes,
                }
            }
            CREDIT => Frame::Credit {
                stream,
                max: r.u64()?,
            },
            RESET => Frame::Reset {
                stream,
                code: r.u16()?,
            },
            _ => return Err(Malformed),
        };
        self.rest = r.0;
        Ok(frame)
    }
}

impl<'a> Iterator for Frames<'a> {
    type Item = Result<Frame<'a>, Malformed>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let r = self.decode();
        if r.is_err() {
            self.rest = &[];
        }
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn round_trip() {
        let mut buf = [0u8; 200];
        let mut w = Writer::new(&mut buf);
        let dst = Addr::v4([192, 0, 2, 1], 443);
        w.open(4, &dst).unwrap();
        w.credit(4, 1 << 40).unwrap();
        w.data(4, 99, 3, true).unwrap().copy_from_slice(b"abc");
        let n = w.len();
        let frames: Vec<_> = Frames::new(&buf[..n]).collect();
        assert_eq!(
            frames,
            vec![
                Ok(Frame::Open { stream: 4, dst }),
                Ok(Frame::Credit {
                    stream: 4,
                    max: 1 << 40
                }),
                Ok(Frame::Data {
                    stream: 4,
                    offset: 99,
                    fin: true,
                    bytes: b"abc"
                }),
            ]
        );
        assert!(Frames::valid(&buf[..n]));
        assert!(!Frames::valid(&buf[..n - 1]));
    }

    #[test]
    fn a_full_buffer_writes_nothing() {
        let mut buf = [0u8; 20];
        let mut w = Writer::new(&mut buf);
        assert!(w.data(1, 0, 10, false).is_err());
        assert_eq!(w.len(), 0);
        w.reset(1, 7).unwrap();
        assert_eq!(w.len(), RESET_LEN);
    }
}
