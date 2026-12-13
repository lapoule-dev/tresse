//! Random link histories: every transition is an edge of the state machine
//! (checked by the harness on each one), and a responder never exceeds the
//! amplification cap.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::*;
use proptest::prelude::*;
use tresse_core::path::PathState;

#[derive(Debug, Clone)]
enum Event {
    Run { ms: u16, data_every: Option<u8> },
    Cut,
    Restore,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        6 => (1u16..400, prop::option::of(1u8..50))
            .prop_map(|(ms, data_every)| Event::Run { ms, data_every }),
        1 => Just(Event::Cut),
        1 => Just(Event::Restore),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn random_histories_keep_the_invariants(
        delay in 1u64..80,
        events in prop::collection::vec(event(), 1..30),
    ) {
        let mut pair = Pair::new(ms(delay));
        for e in events {
            match e {
                Event::Cut => pair.up = false,
                Event::Restore => pair.up = true,
                Event::Run { ms: n, data_every } => {
                    pair.run(ms(u64::from(n)), data_every.map(|d| ms(u64::from(d))));
                }
            }
            // Responder: what it sent before validation is bounded by 3× what it received.
            let (sent, received) = pair.pop.path.unvalidated_bytes();
            prop_assert!(sent <= received.saturating_mul(3), "sent {} received {}", sent, received);
        }
        // The state reported last is the current state.
        for end in [&pair.client, &pair.pop] {
            if let Some(t) = end.transitions.last() {
                prop_assert_eq!(t.to, end.state());
            } else {
                prop_assert!(matches!(end.state(), PathState::Probing));
            }
        }
    }
}
