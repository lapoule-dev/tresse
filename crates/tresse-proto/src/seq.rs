//! Serial-number arithmetic for 32-bit counters (RFC 1982) and expansion of
//! truncated counters carried by the compact header.

/// `a` precedes `b` in serial order (wrap-around aware).
#[inline]
pub fn lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// Signed distance from `b` to `a` (`a - b`), wrap-around aware.
#[inline]
pub fn diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

/// Rebuild a full 32-bit value from its `bits` low bits, choosing the value
/// closest to `reference`. Correct as long as the true value lies within
/// `2^(bits-1)` of the reference. `bits` must be in `1..=31`.
#[inline]
pub fn expand(reference: u32, wire: u32, bits: u32) -> u32 {
    debug_assert!((1..32).contains(&bits));
    let window = 1u32 << bits;
    let mask = window - 1;
    let delta = wire.wrapping_sub(reference) & mask;
    if delta < window / 2 {
        reference.wrapping_add(delta)
    } else {
        reference.wrapping_sub(window - delta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordering_across_wrap() {
        assert!(lt(u32::MAX, 0));
        assert!(lt(u32::MAX - 5, 3));
        assert!(!lt(3, u32::MAX - 5));
        assert_eq!(diff(2, u32::MAX), 3);
    }

    #[test]
    fn expand_across_wrap() {
        assert_eq!(expand(0xFFFF_FFF0, 0x0005, 16), 0x0000_0005);
        assert_eq!(expand(0x0000_0005, 0xFFF0, 16), 0xFFFF_FFF0);
        assert_eq!(expand(0x1234_5678, 0x5678, 16), 0x1234_5678);
    }
}
