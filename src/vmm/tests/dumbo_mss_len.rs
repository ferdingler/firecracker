// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A guest SYN whose MSS option (kind 2) carries a length byte other than 4 must be rejected as
//! a malformed option, as RFC 9293 requires the MSS option length to be 4. Driven through the
//! public `TcpIPv4Handler::receive_packet`, the entry point for every guest packet the MMDS
//! network stack sees.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

use std::net::Ipv4Addr;
use std::num::NonZeroUsize;

use vmm::dumbo::pdu::tcp::{Flags, TcpSegment};
use vmm::dumbo::tcp::handler::{RecvEvent, TcpIPv4Handler};
use vmm::dumbo::{IPv4Packet, PROTOCOL_TCP};

const LOCAL: Ipv4Addr = Ipv4Addr::new(169, 254, 169, 254);
const REMOTE: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

/// Sends a SYN with an MSS option (value 1460) whose length byte is `opt_len`, returns the event.
fn syn_with_mss_len(opt_len: u8) -> RecvEvent {
    let mut h = TcpIPv4Handler::new(
        LOCAL,
        80,
        NonZeroUsize::new(2).unwrap(),
        NonZeroUsize::new(2).unwrap(),
    );
    let mut buf = [0u8; 100];
    let mut p = IPv4Packet::write_header(buf.as_mut(), PROTOCOL_TCP, REMOTE, LOCAL).unwrap();
    let s_len = TcpSegment::write_segment::<[u8]>(
        p.inner_mut().payload_mut(),
        1012,
        80,
        123,
        0,
        Flags::SYN,
        10000,
        Some(1460),
        1500,
        None,
        None,
    )
    .unwrap()
    .len();
    // The option starts at offset 20 of the TCP header: kind, length, value (2 bytes).
    let payload = p.inner_mut().payload_mut();
    assert_eq!(&payload[20..24], &[2, 4, 0x05, 0xb4]);
    payload[21] = opt_len;
    let p = p.with_payload_len_unchecked(s_len, false);
    h.receive_packet(&p, |_| panic!("no request expected"))
        .unwrap()
}

#[test]
fn well_formed_mss_option_is_accepted() {
    assert_eq!(syn_with_mss_len(4), RecvEvent::NewConnectionSuccessful);
}

#[test]
fn mss_option_with_bad_length_is_rejected() {
    for opt_len in [0u8, 1, 2, 3, 5, 6, 255] {
        assert_eq!(
            syn_with_mss_len(opt_len),
            RecvEvent::FailedNewConnection,
            "MSS option with length byte {opt_len} was accepted"
        );
    }
}
