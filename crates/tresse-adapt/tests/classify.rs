#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use proptest::prelude::*;
use tresse_adapt::{Classifier, Policy};
use tresse_proto::Class;

fn v4(proto: u8, dscp: u8, src: [u8; 4], dst: [u8; 4], sport: u16, dport: u16) -> Vec<u8> {
    let mut p = vec![0u8; 28];
    p[0] = 0x45;
    p[1] = dscp << 2;
    p[2..4].copy_from_slice(&28u16.to_be_bytes());
    p[8] = 64;
    p[9] = proto;
    p[12..16].copy_from_slice(&src);
    p[16..20].copy_from_slice(&dst);
    p[20..22].copy_from_slice(&sport.to_be_bytes());
    p[22..24].copy_from_slice(&dport.to_be_bytes());
    p
}

fn v6(next: u8, tc: u8, sport: u16, dport: u16) -> Vec<u8> {
    let mut p = vec![0u8; 48];
    p[0] = 0x60 | (tc >> 4);
    p[1] = tc << 4;
    p[6] = next;
    p[7] = 64;
    p[8] = 0xfe;
    p[24] = 0xfe;
    p[39] = 1;
    p[40..42].copy_from_slice(&sport.to_be_bytes());
    p[42..44].copy_from_slice(&dport.to_be_bytes());
    p
}

const A: [u8; 4] = [10, 0, 0, 1];
const B: [u8; 4] = [192, 0, 2, 7];

fn c() -> Classifier {
    Classifier::new([7; 16], Policy::Rules)
}

#[test]
fn tcp_is_bulk_and_flows_get_distinct_labels() {
    let a = c().classify(&v4(6, 0, A, B, 40000, 443));
    let b = c().classify(&v4(6, 0, A, B, 40001, 443));
    assert_eq!(a.class, Class::Bulk);
    assert_ne!(a.flow_label, b.flow_label);
    assert_eq!(a, c().classify(&v4(6, 0, A, B, 40000, 443)));
}

#[test]
fn dscp_ef_is_interactive_even_over_tcp() {
    assert_eq!(c().classify(&v4(6, 46, A, B, 1, 2)).class, Class::Rt);
    assert_eq!(c().classify(&v6(6, 46 << 2, 1, 2)).class, Class::Rt);
}

#[test]
fn dns_icmp_and_rtc_ports_are_interactive() {
    assert_eq!(c().classify(&v4(17, 0, A, B, 50000, 53)).class, Class::Rt);
    assert_eq!(c().classify(&v4(1, 0, A, B, 0, 0)).class, Class::Rt);
    assert_eq!(c().classify(&v6(58, 0, 0, 0)).class, Class::Rt);
    assert_eq!(c().classify(&v4(17, 0, A, B, 3479, 61000)).class, Class::Rt);
    assert_eq!(c().classify(&v4(17, 0, A, B, 61000, 8801)).class, Class::Rt);
    // QUIC is bulk.
    assert_eq!(
        c().classify(&v4(17, 0, A, B, 61000, 443)).class,
        Class::Bulk
    );
}

#[test]
fn labels_depend_on_the_session_key() {
    let p = v4(6, 0, A, B, 40000, 443);
    let a = Classifier::new([1; 16], Policy::Rules).classify(&p);
    let b = Classifier::new([2; 16], Policy::Rules).classify(&p);
    assert_ne!(a.flow_label, b.flow_label);
}

#[test]
fn uniform_policy_hides_everything() {
    let u = Classifier::new([7; 16], Policy::Uniform(Class::Bulk));
    let r = u.classify(&v4(17, 46, A, B, 1, 53));
    assert_eq!((r.class, r.flow_label), (Class::Bulk, 0));
}

#[test]
fn non_first_fragment_has_no_ports() {
    let mut p = v4(17, 0, A, B, 50000, 53);
    p[6] = 0x00;
    p[7] = 0x10; // offset 16 bytes
    assert_eq!(c().classify(&p).class, Class::Bulk);
}

proptest! {
    #[test]
    fn never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..80)) {
        let _ = c().classify(&bytes);
    }
}
