//! Received packet numbers of one path as descending inclusive ranges,
//! with a fixed capacity, for `PATH_STATUS` acknowledgements.

use tresse_proto::frame::{AckRange, AckRanges, MAX_ACK_RANGES};
use tresse_proto::seq::diff;

/// Up to `R` disjoint ranges `(lo, hi)`, highest first. When full, the
/// lowest range is forgotten.
#[derive(Debug, Clone)]
pub struct RxRanges<const R: usize> {
    r: [(u32, u32); R],
    len: usize,
}

impl<const R: usize> Default for RxRanges<R> {
    fn default() -> Self {
        Self {
            r: [(0, 0); R],
            len: 0,
        }
    }
}

impl<const R: usize> RxRanges<R> {
    /// Ranges, highest first.
    pub fn as_slice(&self) -> &[(u32, u32)] {
        self.r.get(..self.len).unwrap_or(&[])
    }

    fn remove(&mut self, i: usize) {
        if i < self.len {
            self.r.copy_within(i + 1..self.len, i);
            self.len -= 1;
        }
    }

    fn insert_at(&mut self, i: usize, v: (u32, u32)) {
        if R == 0 {
            return;
        }
        if i >= R {
            return; // lower than everything kept, and no room
        }
        if self.len == R {
            self.len -= 1; // forget the lowest range
        }
        let i = i.min(self.len);
        self.r.copy_within(i..self.len, i + 1);
        if let Some(slot) = self.r.get_mut(i) {
            *slot = v;
            self.len += 1;
        }
    }

    /// Record `n` as received.
    pub fn insert(&mut self, n: u32) {
        let mut i = 0;
        while let Some(&(lo, hi)) = self.r.get(i).filter(|_| i < self.len) {
            let above = diff(n, hi);
            if above > 0 {
                if above == 1 {
                    // Extend upwards; merge with the range above if they touch.
                    let merge = i > 0
                        && self
                            .r
                            .get(i - 1)
                            .is_some_and(|&(up_lo, _)| diff(up_lo, n) == 1);
                    if merge {
                        if let Some(up) = self.r.get_mut(i - 1) {
                            up.0 = lo;
                        }
                        self.remove(i);
                    } else if let Some(cur) = self.r.get_mut(i) {
                        cur.1 = n;
                    }
                } else {
                    self.insert_at(i, (n, n));
                }
                return;
            }
            if diff(n, lo) >= 0 {
                return; // already inside
            }
            if diff(lo, n) == 1 {
                // Extend downwards; merge with the range below if they touch.
                let below = self.r.get(i + 1).filter(|_| i + 1 < self.len).copied();
                match below {
                    Some((b_lo, b_hi)) if diff(n, b_hi) == 1 => {
                        if let Some(cur) = self.r.get_mut(i) {
                            cur.0 = b_lo;
                        }
                        self.remove(i + 1);
                    }
                    _ => {
                        if let Some(cur) = self.r.get_mut(i) {
                            cur.0 = n;
                        }
                    }
                }
                return;
            }
            i += 1;
        }
        self.insert_at(self.len, (n, n));
    }

    /// Encode the highest ranges as acknowledgement ranges.
    pub fn to_ack(&self) -> Option<AckRanges> {
        let mut it = self.as_slice().iter();
        let &(lo, hi) = it.next()?;
        let mut acks = AckRanges::new(hi, hi.wrapping_sub(lo));
        let mut prev_lo = lo;
        for &(lo, hi) in it.take(MAX_ACK_RANGES) {
            let gap = prev_lo.wrapping_sub(hi).wrapping_sub(2);
            if acks
                .push(AckRange {
                    gap,
                    len: hi.wrapping_sub(lo),
                })
                .is_err()
            {
                break;
            }
            prev_lo = lo;
        }
        Some(acks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    #[test]
    fn merges_and_encodes() {
        let mut r: RxRanges<8> = RxRanges::default();
        for n in [1, 2, 3, 7, 8, 5, 10] {
            r.insert(n);
        }
        assert_eq!(r.as_slice(), &[(10, 10), (7, 8), (5, 5), (1, 3)]);
        r.insert(9);
        r.insert(6);
        r.insert(4);
        assert_eq!(r.as_slice(), &[(1, 10)]);
        let acks = r.to_ack().unwrap();
        assert_eq!(acks.iter().collect::<Vec<_>>(), [(1, 10)]);
    }

    #[test]
    fn ack_encoding_matches_ranges() {
        let mut r: RxRanges<32> = RxRanges::default();
        for n in (0..100u32).filter(|n| n % 7 != 3) {
            r.insert(n.wrapping_sub(50)); // crosses the wrap
        }
        let acks = r.to_ack().unwrap();
        let decoded: Vec<_> = acks.iter().collect();
        assert_eq!(&decoded[..], &r.as_slice()[..decoded.len()]);
    }

    #[test]
    fn full_table_forgets_lowest() {
        let mut r: RxRanges<2> = RxRanges::default();
        for n in [10, 20, 30] {
            r.insert(n);
        }
        assert_eq!(r.as_slice(), &[(30, 30), (20, 20)]);
        r.insert(5);
        assert_eq!(r.as_slice(), &[(30, 30), (20, 20)]);
    }
}
