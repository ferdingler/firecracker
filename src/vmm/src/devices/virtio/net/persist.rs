// Copyright 2020 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Defines the structures needed for saving/restoring net devices.

use std::io;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::device::Net;
use super::{NET_NUM_QUEUES, NET_QUEUE_MAX_SIZE, TapError};
use crate::devices::virtio::device::{VirtioDevice, VirtioDeviceType};
use crate::devices::virtio::persist::{PersistError as VirtioStateError, VirtioDeviceState};
use crate::mmds::data_store::Mmds;
use crate::mmds::ns::MmdsNetworkStack;
use crate::mmds::persist::MmdsNetworkStackState;
use crate::rate_limiter::RateLimiter;
use crate::rate_limiter::persist::RateLimiterState;
use crate::snapshot::Persist;
use crate::utils::net::mac::MacAddr;
use crate::vstate::memory::GuestMemoryMmap;

/// Information about the network config's that are saved
/// at snapshot.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct NetConfigSpaceState {
    guest_mac: Option<MacAddr>,
    #[serde(default)]
    mtu: Option<u16>,
}

/// Information about the network device that are saved
/// at snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetState {
    pub id: String,
    pub tap_if_name: String,
    rx_rate_limiter_state: RateLimiterState,
    tx_rate_limiter_state: RateLimiterState,
    /// The associated MMDS network stack.
    pub mmds_ns: Option<MmdsNetworkStackState>,
    config_space: NetConfigSpaceState,
    pub virtio_state: VirtioDeviceState,
}

/// Auxiliary structure for creating a device when resuming from a snapshot.
#[derive(Debug)]
pub struct NetConstructorArgs {
    /// Pointer to guest memory.
    pub mem: GuestMemoryMmap,
    /// Pointer to the MMDS data store.
    pub mmds: Option<Arc<Mutex<Mmds>>>,
}

/// Errors triggered when trying to construct a network device at resume time.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum NetPersistError {
    /// Failed to create a network device: {0}
    CreateNet(#[from] super::NetError),
    /// Failed to create a rate limiter: {0}
    CreateRateLimiter(#[from] io::Error),
    /// Failed to re-create the virtio state (i.e queues etc): {0}
    VirtioState(#[from] VirtioStateError),
    /// Indicator that no MMDS is associated with this device.
    NoMmdsDataStore,
    /// Setting tap interface offload flags failed: {0}
    TapSetOffload(TapError),
}

impl Persist<'_> for Net {
    type State = NetState;
    type ConstructorArgs = NetConstructorArgs;
    type Error = NetPersistError;

    fn save(&self) -> Self::State {
        NetState {
            id: self.id.clone(),
            tap_if_name: self.iface_name(),
            rx_rate_limiter_state: self.rx_rate_limiter.save(),
            tx_rate_limiter_state: self.tx_rate_limiter.save(),
            mmds_ns: self.mmds_ns.as_ref().map(|mmds| mmds.save()),
            config_space: NetConfigSpaceState {
                guest_mac: self.guest_mac,
                mtu: self.mtu(),
            },
            virtio_state: VirtioDeviceState::from_device(self, &self.queues),
        }
    }

    fn restore(
        constructor_args: Self::ConstructorArgs,
        state: &Self::State,
    ) -> Result<Self, Self::Error> {
        // RateLimiter::restore() can fail at creating a timerfd.
        let rx_rate_limiter = RateLimiter::restore((), &state.rx_rate_limiter_state)?;
        let tx_rate_limiter = RateLimiter::restore((), &state.tx_rate_limiter_state)?;
        let mut net = Net::new(
            state.id.clone(),
            &state.tap_if_name,
            state.config_space.guest_mac,
            rx_rate_limiter,
            tx_rate_limiter,
            state.config_space.mtu,
        )?;

        // We trust the MMIOVirtioDevices::restore to pass us an MMDS data store reference if
        // there is at least one net device having the MMDS NS present and/or the mmds version was
        // persisted in the snapshot.
        if let Some(mmds_ns) = &state.mmds_ns {
            // We're safe calling unwrap() to discard the error, as MmdsNetworkStack::restore()
            // always returns Ok.
            net.mmds_ns = Some(
                MmdsNetworkStack::restore(
                    constructor_args
                        .mmds
                        .map_or_else(|| Err(NetPersistError::NoMmdsDataStore), Ok)?,
                    mmds_ns,
                )
                .unwrap(),
            );
        }

        net.queues = state.virtio_state.build_queues_checked(
            &constructor_args.mem,
            VirtioDeviceType::Net,
            NET_NUM_QUEUES,
            NET_QUEUE_MAX_SIZE,
        )?;
        net.avail_features = state.virtio_state.avail_features;
        net.acked_features = state.virtio_state.acked_features;

        Ok(net)
    }
}

impl Net {
    /// Whether `reset_to_state(state)` would be accepted, changing nothing.
    pub fn check_reset_to(
        &self,
        state: &NetState,
    ) -> Result<(), crate::devices::virtio::persist::PersistError> {
        if state.config_space.guest_mac != self.guest_mac {
            return Err(crate::devices::virtio::persist::PersistError::InvalidInput);
        }
        // The MMDS stack is rebuilt around the data store the device holds.
        if state.mmds_ns.is_some() && self.mmds_ns.is_none() {
            return Err(crate::devices::virtio::persist::PersistError::InvalidInput);
        }
        state.virtio_state.check_reset_queues(
            VirtioDeviceType::Net,
            self.is_activated(),
            self.queues.len(),
        )
    }

    /// Put this live device back to `state` in place, for an in-place reset
    /// (`crate::reset`). RX buffers already taken from the guest are given
    /// back (the queue rewinds past them), the MMDS network stack and both rate
    /// limiters go back to the mark, and every frame waiting in the
    /// backend is dropped: it was sent to a guest timeline that the reset
    /// discards. Returns how many frames were dropped.
    pub fn reset_to_state(
        &mut self,
        state: &NetState,
        mem: &GuestMemoryMmap,
    ) -> Result<usize, crate::devices::virtio::persist::PersistError> {
        if state.config_space.guest_mac != self.guest_mac {
            return Err(crate::devices::virtio::persist::PersistError::InvalidInput);
        }
        let activated = self.is_activated();
        // Every field is named, so a new `Net` field fails to compile here
        // until it is decided what the reset does with it.
        let Net {
            // Config, not state: fixed when the device was created.
            id: _,
            dmb_size_mib: _,
            avail_features: _,
            config_space: _,
            guest_mac: _,
            // Kept: the tap stays open and registered; its queued frames are
            // drained below.
            tap,
            // Restored from the mark.
            acked_features,
            queues,
            mmds_ns,
            rx_rate_limiter,
            tx_rate_limiter,
            // Cleared: a frame deferred for lack of RX buffers, as in
            // `prepare_save` minus handing it to the guest (the restored
            // queue's `next_avail` already points before it).
            rx_buffer,
            // Kept: the eventfds stay registered with the event manager.
            // The queue kicks are drained by `reset_queues`.
            queue_evts,
            activate_evt: _,
            // Kept: the device stays activated, with the same memory and
            // interrupt.
            device_state: _,
            // Kept: scratch buffers, rewritten in full before each use.
            rx_frame_buf: _,
            tx_frame_headers: _,
            tx_buffer: _,
            // Kept: metrics are cumulative.
            metrics: _,
        } = self;
        rx_buffer.iovec.clear();
        rx_buffer.used_bytes = 0;
        rx_buffer.used_descriptors = 0;
        let mut queues: Vec<&mut _> = queues.iter_mut().collect();
        let events: Vec<&_> = queue_evts.iter().collect();
        state.virtio_state.reset_queues(
            VirtioDeviceType::Net,
            activated,
            &mut queues,
            &events,
            mem,
        )?;
        *acked_features = state.virtio_state.acked_features;
        // The MMDS TCP connections and pending replies belong to the discarded
        // timeline: rebuild the stack as at the mark, keeping the data store.
        *mmds_ns = match (&state.mmds_ns, mmds_ns.take()) {
            (Some(saved), Some(current)) => Some(
                MmdsNetworkStack::restore(current.mmds, saved)
                    .expect("MmdsNetworkStack::restore always returns Ok"),
            ),
            _ => None,
        };
        // Token buckets go back to the mark, as for the block device. Only
        // timerfd handling can fail here, which has no better error.
        rx_rate_limiter
            .restore_in_place(&state.rx_rate_limiter_state)
            .and_then(|()| tx_rate_limiter.restore_in_place(&state.tx_rate_limiter_state))
            .map_err(|_| crate::devices::virtio::persist::PersistError::InvalidInput)?;
        let dropped = tap.drain();
        // Derived from the acked features at activation (`activate`): the
        // guest may have negotiated others since the mark.
        if activated {
            self.rx_buffer.min_buffer_size = self.minimum_rx_buffer_size();
            self.tap
                .set_offload(Net::build_tap_offload_features(self.acked_features))
                .map_err(|_| crate::devices::virtio::persist::PersistError::InvalidInput)?;
        }
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::devices::virtio::device::VirtioDevice;
    use crate::devices::virtio::net::test_utils::{default_net, default_net_no_mmds};
    use crate::devices::virtio::test_utils::default_mem;

    fn validate_save_and_restore(net: Net, mmds_ds: Option<Arc<Mutex<Mmds>>>) {
        let guest_mem = default_mem();

        let id;
        let tap_if_name;
        let has_mmds_ns;
        let allow_mmds_requests;
        let virtio_state;
        let serialized_data;

        // Create and save the net device.
        {
            let net_state = net.save();
            serialized_data = bitcode::serialize(&net_state).unwrap();

            // Save some fields that we want to check later.
            id = net.id.clone();
            tap_if_name = net.iface_name();
            has_mmds_ns = net.mmds_ns.is_some();
            allow_mmds_requests = has_mmds_ns && mmds_ds.is_some();
            virtio_state = VirtioDeviceState::from_device(&net, &net.queues);
        }

        // Drop the initial net device so that we don't get an error when trying to recreate the
        // TAP device.
        drop(net);
        {
            // Deserialize and restore the net device.
            let restored_state = bitcode::deserialize(&serialized_data).unwrap();
            match Net::restore(
                NetConstructorArgs {
                    mem: guest_mem,
                    mmds: mmds_ds,
                },
                &restored_state,
            ) {
                Ok(restored_net) => {
                    // Test that virtio specific fields are the same.
                    assert_eq!(restored_net.device_type(), VirtioDeviceType::Net);
                    assert_eq!(restored_net.avail_features(), virtio_state.avail_features);
                    assert_eq!(restored_net.acked_features(), virtio_state.acked_features);
                    assert_eq!(restored_net.is_activated(), virtio_state.activated);

                    // Test that net specific fields are the same.
                    assert_eq!(&restored_net.id, &id);
                    assert_eq!(&restored_net.iface_name(), &tap_if_name);
                    assert_eq!(restored_net.mmds_ns.is_some(), allow_mmds_requests);
                    assert_eq!(restored_net.rx_rate_limiter, RateLimiter::default());
                    assert_eq!(restored_net.tx_rate_limiter, RateLimiter::default());
                }
                Err(NetPersistError::NoMmdsDataStore) => {
                    assert!(has_mmds_ns && !allow_mmds_requests)
                }
                _ => unreachable!(),
            }
        }
    }

    /// `Net::reset_to_state` must put the
    /// rx/tx rate limiters back to the mark (R6), as the block device does.
    #[test]
    fn test_reset_restores_rate_limiters() {
        use crate::devices::virtio::net::test_utils::default_guest_mac;
        use crate::rate_limiter::TokenType;

        let mem = default_mem();
        let mut net = Net::new_with_tap(
            "g4".to_string(),
            crate::devices::virtio::net::tap::Tap::for_test_without_tun(),
            Some(default_guest_mac()),
            RateLimiter::new(1000, 0, 100_000, 10, 0, 100_000),
            RateLimiter::new(1000, 0, 100_000, 10, 0, 100_000),
            None,
        )
        .unwrap();
        let tx_budget = |n: &Net| n.tx_rate_limiter.bandwidth().unwrap().budget();
        let rx_budget = |n: &Net| n.rx_rate_limiter.bandwidth().unwrap().budget();

        // Mark: full buckets.
        let state = net.save();
        assert_eq!(tx_budget(&net), 1000);

        // After the mark the guest transmits / receives (what the tx and rx paths do).
        assert!(net.tx_rate_limiter.consume(1, TokenType::Ops));
        assert!(net.tx_rate_limiter.consume(900, TokenType::Bytes));
        assert!(net.rx_rate_limiter.consume(900, TokenType::Bytes));
        assert!(tx_budget(&net) < 1000);

        net.reset_to_state(&state, &mem).unwrap();

        assert_eq!(
            tx_budget(&net),
            1000,
            "tx limiter keeps the discarded timeline's spent tokens"
        );
        assert_eq!(
            rx_budget(&net),
            1000,
            "rx limiter keeps the discarded timeline's spent tokens"
        );
    }

    /// The minimum RX buffer size follows the acked features, and the guest may
    /// have negotiated others since the mark: reset must recompute it.
    #[test]
    fn test_reset_recomputes_rx_buffer_size_from_acked_features() {
        use crate::devices::virtio::device::{ActiveState, DeviceState};
        use crate::devices::virtio::generated::virtio_net::VIRTIO_NET_F_MRG_RXBUF;
        use crate::devices::virtio::net::test_utils::default_guest_mac;
        use crate::devices::virtio::test_utils::default_interrupt;

        let mem = default_mem();
        let mut net = Net::new_with_tap(
            "feat-reset".to_string(),
            crate::devices::virtio::net::tap::Tap::for_test_without_tun(),
            Some(default_guest_mac()),
            RateLimiter::default(),
            RateLimiter::default(),
            None,
        )
        .unwrap();
        net.device_state = DeviceState::Activated(ActiveState {
            mem: mem.clone(),
            interrupt: default_interrupt(),
        });
        // Mark: MRG_RXBUF acked, so any buffer at least a header is enough.
        net.acked_features = 1 << VIRTIO_NET_F_MRG_RXBUF;
        net.rx_buffer.min_buffer_size = net.minimum_rx_buffer_size();
        let marked = net.rx_buffer.min_buffer_size;
        let state = net.save();

        // After the mark the guest renegotiates without it (a driver reload).
        net.acked_features = 0;
        net.rx_buffer.min_buffer_size = net.minimum_rx_buffer_size();
        assert_ne!(net.rx_buffer.min_buffer_size, marked);

        // The tap here is /dev/null, so setting its offloads fails after the
        // part under test.
        let _ = net.reset_to_state(&state, &mem);

        assert_eq!(net.acked_features, state.virtio_state.acked_features);
        assert_eq!(net.rx_buffer.min_buffer_size, marked);
    }

    #[test]
    fn test_persistence() {
        let mmds = Some(Arc::new(Mutex::new(Mmds::default())));
        validate_save_and_restore(default_net(), mmds.as_ref().cloned());
        validate_save_and_restore(default_net_no_mmds(), None);

        // Check what happens if MMIOVirtioDevices::restore gives us the reference to the MMDS
        // data store even if this device does not have mmds ns configured.
        // The restore should be conservative and not configure the mmds ns.
        validate_save_and_restore(default_net_no_mmds(), mmds);

        // Check what happens if MMIOVirtioDevices::restore does not give us the reference to the
        // MMDS data store. This will return an error.
        validate_save_and_restore(default_net(), None);
    }

    /// An MMDS TCP connection the guest opened after the mark must not survive a
    /// reset to the mark: the guest is back at a point where it never sent the SYN.
    #[test]
    fn test_reset_drops_mmds_connection_opened_after_mark() {
        use std::net::Ipv4Addr;

        use crate::dumbo::pdu::ethernet::{ETHERTYPE_IPV4, EthernetFrame};
        use crate::dumbo::pdu::ipv4::{IPv4Packet, PROTOCOL_TCP};
        use crate::dumbo::pdu::tcp::{Flags, TcpSegment};

        let mem = default_mem();
        let mut net = Net::new_with_tap(
            "mmds-reset".to_string(),
            crate::devices::virtio::net::tap::Tap::for_test_without_tun(),
            Some(crate::devices::virtio::net::test_utils::default_guest_mac()),
            RateLimiter::default(),
            RateLimiter::default(),
            None,
        )
        .unwrap();
        net.configure_mmds_network_stack(
            MmdsNetworkStack::default_ipv4_addr(),
            Arc::new(Mutex::new(Mmds::default())),
        );
        let mark = net.save();

        // After the mark the guest opens a connection to the MMDS address.
        let guest = Ipv4Addr::new(10, 0, 0, 2);
        let ns = net.mmds_ns.as_mut().unwrap();
        let mmds_addr = ns.ipv4_addr();
        let mut buf = [0u8; 2000];
        let len = {
            let mut eth = EthernetFrame::write_incomplete(
                &mut buf[..],
                ns.mac_addr,
                MacAddr::from_bytes_unchecked(&[0x11, 0x11, 0x11, 0x22, 0x22, 0x22]),
                ETHERTYPE_IPV4,
            )
            .unwrap();
            let plen = {
                let mut ip = IPv4Packet::write_header(
                    eth.inner_mut().payload_mut(),
                    PROTOCOL_TCP,
                    guest,
                    mmds_addr,
                )
                .unwrap();
                let slen = TcpSegment::write_incomplete_segment::<[u8]>(
                    ip.inner_mut().payload_mut(),
                    123,
                    0,
                    Flags::SYN,
                    10000,
                    None,
                    0,
                    None,
                )
                .unwrap()
                .finalize(1235, 80, Some((guest, mmds_addr)))
                .len();
                ip.with_payload_len_unchecked(slen, true).len()
            };
            eth.with_payload_len_unchecked(plen).len()
        };
        assert!(ns.detour_frame(&buf[..len]));
        // The SYN-ACK for it is waiting to be sent to the guest.
        assert_ne!(
            ns.tcp_handler.next_segment_status(),
            crate::dumbo::tcp::NextSegmentStatus::Nothing
        );

        net.reset_to_state(&mark, &mem).unwrap();

        // At the mark the MMDS had no connection and nothing to send.
        let ns = net.mmds_ns.as_mut().unwrap();
        let mut out = [0u8; 2000];
        let leaked = ns.write_next_frame(&mut out);
        assert!(
            leaked.is_none(),
            "after reset the MMDS still emits a frame ({leaked:?}) for a connection opened after the mark"
        );
        assert_eq!(
            ns.tcp_handler.next_segment_status(),
            crate::dumbo::tcp::NextSegmentStatus::Nothing
        );
    }
}
