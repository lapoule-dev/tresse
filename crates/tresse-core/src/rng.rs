//! Deterministic randomness from a caller-provided seed (the core reads no
//! entropy source itself): SipHash-2-4 in counter mode.

use core::hash::Hasher;

use siphasher::sip::SipHasher24;

/// Keyed counter-mode generator. Not for long-term secrets: only for path
/// challenges and similar unpredictable-to-outsiders values.
#[derive(Debug, Clone)]
pub struct SeededRng {
    key: [u8; 16],
    counter: u64,
}

impl SeededRng {
    pub fn new(seed: [u8; 16]) -> Self {
        Self {
            key: seed,
            counter: 0,
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut h = SipHasher24::new_with_key(&self.key);
        h.write_u64(self.counter);
        self.counter = self.counter.wrapping_add(1);
        h.finish()
    }

    pub fn bytes8(&mut self) -> [u8; 8] {
        self.next_u64().to_be_bytes()
    }
}
