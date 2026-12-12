// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! R5: after a reset the guest starts with no connections. When the mark found
//! no free event-queue buffer, the reset closes the host-side connections but
//! cannot tell the guest yet (`transport_reset_deferred`). Until the guest has
//! been told, no host traffic may reach it: here a host client connects and the
//! device must not hand its OP_REQUEST to the guest's RX queue before the
//! TRANSPORT_RESET event was published.

#![cfg(target_arch = "aarch64")]
#![allow(clippy::tests_outside_test_module, clippy::cast_possible_truncation)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

use vmm::builder::build_microvm_for_boot;
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::InstanceInfo;
use vmm::vmm_config::machine_config::MachineConfig;
use vmm::vmm_config::snapshot::{MarkParams, ResetParams};
use vmm::vmm_config::vsock::VsockDeviceConfig;
use vmm::vstate::memory::{Bytes, GuestAddress};
use vmm::{EventManager, Vmm};

const VIRTIO_ID_VSOCK: u32 = 19;
const MMIO_START: u64 = 1 << 30;
const MMIO_LEN: u64 = 0x1000;
const RINGS: u64 = 0x8100_0000;
const RX_BUF: u64 = 0x8200_0000;

fn act(vmm: &Arc<Mutex<Vmm>>, em: &mut EventManager, action: VmmAction) -> Result<VmmData, String> {
    RuntimeApiController::new(vmm.clone())
        .handle_request(action, em)
        .map_err(|e| format!("{e:?}"))
}

fn bus(vmm: &Arc<Mutex<Vmm>>) -> Arc<vmm::vstate::bus::Bus> {
    vmm.lock()
        .unwrap()
        .vm
        .as_kvm()
        .unwrap()
        .common
        .mmio_bus
        .clone()
}

fn find(vmm: &Arc<Mutex<Vmm>>) -> u64 {
    let bus = bus(vmm);
    for slot in 0..32 {
        let base = MMIO_START + slot * MMIO_LEN;
        let mut id = [0u8; 4];
        if bus.read(base + 0x8, &mut id).is_ok() && u32::from_le_bytes(id) == VIRTIO_ID_VSOCK {
            return base;
        }
    }
    panic!("no vsock device");
}

fn ring(q: u32) -> u64 {
    RINGS + u64::from(q) * 0x10000
}

/// Guest driver: bring the device up, with one RX buffer posted and NO event
/// queue buffer.
fn bring_up(vmm: &Arc<Mutex<Vmm>>, base: u64) {
    let bus = bus(vmm);
    let w = |off: u64, v: u32| bus.write(base + off, &v.to_le_bytes()).unwrap();
    let r = |off: u64| {
        let mut b = [0u8; 4];
        bus.read(base + off, &mut b).unwrap();
        u32::from_le_bytes(b)
    };
    w(0x70, 1);
    w(0x70, 1 | 2);
    w(0x24, 1);
    w(0x20, 1);
    w(0x70, 1 | 2 | 8);
    for q in 0..3u32 {
        w(0x30, q);
        let size = r(0x34).min(256);
        w(0x38, size);
        let rg = ring(q);
        w(0x80, rg as u32);
        w(0x84, (rg >> 32) as u32);
        w(0x90, (rg + 0x4000) as u32);
        w(0x94, ((rg + 0x4000) >> 32) as u32);
        w(0xa0, (rg + 0x8000) as u32);
        w(0xa4, ((rg + 0x8000) >> 32) as u32);
        w(0x44, 1);
    }
    w(0x70, 1 | 2 | 8 | 4);
    assert_eq!(r(0x70), 1 | 2 | 8 | 4, "device did not come up");

    // Post one 4 KiB device-writable RX buffer: descriptor 0, avail idx 1.
    let v = vmm.lock().unwrap();
    let mem = v.vm.as_kvm().unwrap().guest_memory();
    let desc = ring(0);
    mem.write_obj(RX_BUF, GuestAddress(desc)).unwrap();
    mem.write_obj(4096u32, GuestAddress(desc + 8)).unwrap();
    mem.write_obj(2u16, GuestAddress(desc + 12)).unwrap(); // VIRTQ_DESC_F_WRITE
    mem.write_obj(0u16, GuestAddress(desc + 12 + 2)).unwrap();
    let avail = desc + 0x4000;
    mem.write_obj(0u16, GuestAddress(avail + 4)).unwrap(); // ring[0] = 0
    mem.write_obj(1u16, GuestAddress(avail + 2)).unwrap(); // idx = 1
}

fn used_idx(vmm: &Arc<Mutex<Vmm>>, q: u32) -> u16 {
    let v = vmm.lock().unwrap();
    let mem = v.vm.as_kvm().unwrap().guest_memory();
    mem.read_obj::<u16>(GuestAddress(ring(q) + 0x8000 + 2))
        .unwrap()
}

#[test]
fn test_no_host_rx_before_deferred_transport_reset() {
    let mut em = EventManager::new().unwrap();
    let boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let cfg: MachineConfig = MockVmConfig::new().with_dirty_page_tracking().into();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(cfg)
        .into();
    let dir = vmm_sys_util::tempdir::TempDir::new().unwrap();
    let uds = format!("{}/v.sock", dir.as_path().to_str().unwrap());
    resources
        .set_vsock_device(VsockDeviceConfig {
            vsock_id: None,
            guest_cid: 3,
            uds_path: uds.clone(),
            dmb_size_mib: None,
        })
        .unwrap();
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut em,
        &get_empty_filters(),
    )
    .unwrap();

    let base = find(&vmm);
    bring_up(&vmm, base);
    // Let the event manager register the activated device's queue and backend events.
    for _ in 0..4 {
        em.run_with_timeout(10).unwrap();
    }

    // Mark with no free event buffer: no TRANSPORT_RESET is published.
    act(
        &vmm,
        &mut em,
        VmmAction::MarkResetPoint(MarkParams::default()),
    )
    .unwrap();
    assert_eq!(used_idx(&vmm, 2), 0, "mark published an event unexpectedly");
    // Reset to it: connections are closed, the event is owed (deferred).
    act(
        &vmm,
        &mut em,
        VmmAction::ResetToMark(ResetParams::default()),
    )
    .unwrap();
    assert_eq!(used_idx(&vmm, 2), 0, "no evq buffer, so no event yet");
    let rx_before = used_idx(&vmm, 0);

    // A host client connects to the guest's vsock port.
    let mut host = UnixStream::connect(&uds).unwrap();
    host.write_all(b"CONNECT 1234\n").unwrap();
    for _ in 0..10 {
        em.run_with_timeout(20).unwrap();
    }

    let rx_after = used_idx(&vmm, 0);
    let evq = used_idx(&vmm, 2);
    vmm.lock().unwrap().stop(vmm::FcExitCode::Ok);
    // Intended (R5): the guest has not been told its connections are gone
    // (evq unused), so it must not receive host traffic yet.
    assert!(
        rx_after == rx_before || evq > 0,
        "host OP_REQUEST delivered to a guest not yet told of the reset: \
         rx used idx {rx_before} -> {rx_after}, evq used idx {evq}"
    );
}
