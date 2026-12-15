//! Bitmaps over a ring of `w` positions, one bit per byte of a stream
//! window, stored in caller memory. Offsets are absolute stream offsets;
//! position = offset mod `w`. `w` is a multiple of 8.

/// Set or clear the bits of `len` offsets from `from`.
pub(crate) fn fill(bits: &mut [u8], w: u64, from: u64, len: u64, value: bool) {
    if w == 0 {
        return;
    }
    let len = len.min(w);
    let start = from % w;
    let first = len.min(w - start);
    fill_linear(bits, start, first, value);
    if len > first {
        fill_linear(bits, 0, len - first, value);
    }
}

fn fill_linear(bits: &mut [u8], start: u64, len: u64, value: bool) {
    let mut i = start;
    let end = start.saturating_add(len);
    while i < end {
        let byte = (i / 8) as usize;
        let bit = (i % 8) as u32;
        let Some(b) = bits.get_mut(byte) else {
            return;
        };
        if bit == 0 && end - i >= 8 {
            *b = if value { 0xFF } else { 0 };
            i += 8;
            continue;
        }
        let mask = 1u8 << bit;
        if value {
            *b |= mask;
        } else {
            *b &= !mask;
        }
        i += 1;
    }
}

/// Number of consecutive offsets from `from`, at most `max`, whose bit is
/// `value`.
pub(crate) fn run(bits: &[u8], w: u64, from: u64, max: u64, value: bool) -> u64 {
    if w == 0 {
        return 0;
    }
    let full = if value { 0xFF } else { 0 };
    let mut n = 0u64;
    while n < max {
        let pos = (from.wrapping_add(n)) % w;
        let byte = (pos / 8) as usize;
        let bit = (pos % 8) as u32;
        let Some(&b) = bits.get(byte) else {
            return n;
        };
        if bit == 0 && max - n >= 8 && b == full {
            n += 8;
            continue;
        }
        if ((b >> bit) & 1 == 1) != value {
            return n;
        }
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_and_runs_across_the_wrap() {
        let mut b = [0u8; 4]; // 32 positions
        fill(&mut b, 32, 60, 10, true); // positions 28..32 and 0..6
        assert_eq!(run(&b, 32, 60, 100, true), 10);
        assert_eq!(run(&b, 32, 70, 100, false), 22);
        assert_eq!(run(&b, 32, 59, 100, true), 0);
        fill(&mut b, 32, 62, 3, false);
        assert_eq!(run(&b, 32, 60, 100, true), 2);
        assert_eq!(run(&b, 32, 65, 100, true), 5);
    }

    #[test]
    fn whole_bytes() {
        let mut b = [0u8; 8];
        fill(&mut b, 64, 3, 50, true);
        assert_eq!(run(&b, 64, 3, 64, true), 50);
        assert_eq!(run(&b, 64, 0, 64, false), 3);
        assert_eq!(b[1], 0xFF);
    }
}
