//! Every decoder of `tresse-proto` on arbitrary bytes: errors are fine, panics are not.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tresse_proto::mac::{self, MacKey};
use tresse_proto::{CompactHeader, Frames, Header, HopEnvelope, peek_kind};

fuzz_target!(|data: &[u8]| {
    let _ = peek_kind(data);
    if let Ok((_, payload)) = Header::decode(data) {
        for frame in Frames::new(payload) {
            if let Ok(frame) = frame {
                let mut buf = vec![0u8; frame.encoded_len()];
                let _ = frame.encode(&mut buf);
            }
        }
    }
    let _ = CompactHeader::decode(data);
    if let Ok((_, inner)) = HopEnvelope::decode(data) {
        let _ = Header::decode(inner);
    }
    for frame in Frames::new(data) {
        let _ = frame;
    }
    let _ = mac::verify(&MacKey([0; 16]), data);
});
