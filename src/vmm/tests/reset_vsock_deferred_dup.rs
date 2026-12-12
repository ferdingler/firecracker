// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! R4/R6: one TRANSPORT_RESET per reset epoch. A reset that finds no free
//! vsock event buffer owes the guest the event (`transport_reset_deferred`),
//! sent when the guest next posts a buffer. If a mark runs in between, it
//! publishes the event itself (`pending_event_ack`), but leaves the deferred
//! flag set; the guest's pending evq kick then lands in the deferred branch
//! of `handle_evq_event` and publishes a second event.
//!
//! Driven through the API (`VmmAction`) on a real microVM; the guest side of
//! the vsock device is played over the MMIO bus as in `reset_vsock_precheck.rs`.

#![cfg(target_arch = "aarch64")]
#![allow(clippy::tests_outside_test_module, clippy::cast_possible_truncation)]

use std::sync::{Arc, Mutex};

use vmm::builder::build_microvm_for_boot;
use vmm::devices::virtio::device::VirtioDevice;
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
/// Guest memory used for the (empty) rings of the queues the "driver" sets up.
const RINGS: u64 = 0x8100_0000;

fn act(vmm: &Arc<Mutex<Vmm>>, em: &mut EventManager, action: VmmAction) -> Result<VmmData, String> {
    RuntimeApiController::new(vmm.clone())
        .handle_request(action, em)
        .map_err(|e| format!("{e:?}"))
}

/// The guest side of the virtio-mmio handshake, as the guest's vCPU does it:
/// 32-bit stores to the device's registers on the MMIO bus.
struct Driver {
    vmm: Arc<Mutex<Vmm>>,
    base: u64,
}

impl Driver {
    fn find(vmm: &Arc<Mutex<Vmm>>) -> Driver {
        let bus = bus(vmm);
        for slot in 0..32 {
            let base = MMIO_START + slot * MMIO_LEN;
            let mut id = [0u8; 4];
            if bus.read(base + 0x8, &mut id).is_ok() && u32::from_le_bytes(id) == VIRTIO_ID_VSOCK {
                return Driver {
                    vmm: vmm.clone(),
                    base,
                };
            }
        }
        panic!("no vsock device on the MMIO bus");
    }

    fn w(&self, off: u64, v: u32) {
        bus(&self.vmm)
            .write(self.base + off, &v.to_le_bytes())
            .unwrap();
    }

    fn r(&self, off: u64) -> u32 {
        let mut b = [0u8; 4];
        bus(&self.vmm).read(self.base + off, &mut b).unwrap();
        u32::from_le_bytes(b)
    }

    /// Probe the device like the Linux driver: status, features, 3 queues,
    /// DRIVER_OK.
    fn bring_up(&self) {
        self.w(0x70, 1); // ACKNOWLEDGE
        self.w(0x70, 1 | 2); // DRIVER
        // Accept VIRTIO_F_VERSION_1 (feature bit 32 = page 1, bit 0).
        self.w(0x24, 1);
        self.w(0x20, 1);
        self.w(0x70, 1 | 2 | 8); // FEATURES_OK
        for q in 0..3u32 {
            self.w(0x30, q);
            let size = self.r(0x34).min(256);
            self.w(0x38, size);
            let ring = RINGS + u64::from(q) * 0x10000;
            self.w(0x80, ring as u32);
            self.w(0x84, (ring >> 32) as u32);
            self.w(0x90, (ring + 0x4000) as u32);
            self.w(0x94, ((ring + 0x4000) >> 32) as u32);
            self.w(0xa0, (ring + 0x8000) as u32);
            self.w(0xa4, ((ring + 0x8000) >> 32) as u32);
            self.w(0x44, 1);
        }
        self.w(0x70, 1 | 2 | 8 | 4); // DRIVER_OK
        assert_eq!(self.r(0x70), 1 | 2 | 8 | 4, "device did not come up");
    }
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

const EVQ: u64 = 2;
const EVENT_BUFS: u64 = 0x8300_0000;

/// The guest posts `n` writable 4-byte buffers on the event queue (the
/// first `already` are posted) and kicks the queue.
fn post_evq_buffers(vmm: &Arc<Mutex<Vmm>>, resources: &VmResources, already: u16, n: u16) {
    let ring = RINGS + EVQ * 0x10000;
    let (desc, avail) = (ring, ring + 0x4000);
    {
        let vmm = vmm.lock().unwrap();
        let mem = vmm.vm.as_kvm().unwrap().guest_memory();
        for i in already..n {
            let d = desc + u64::from(i) * 16;
            mem.write_obj::<u64>(EVENT_BUFS + u64::from(i) * 16, GuestAddress(d))
                .unwrap();
            mem.write_obj::<u32>(4, GuestAddress(d + 8)).unwrap();
            mem.write_obj::<u16>(2, GuestAddress(d + 12)).unwrap(); // WRITE
            mem.write_obj::<u16>(0, GuestAddress(d + 14)).unwrap();
            mem.write_obj::<u16>(i, GuestAddress(avail + 4 + u64::from(i) * 2))
                .unwrap();
            mem.write_obj::<u32>(0xdead_beef, GuestAddress(EVENT_BUFS + u64::from(i) * 16))
                .unwrap();
        }
        mem.write_obj::<u16>(n, GuestAddress(avail + 2)).unwrap();
    }
    // QueueNotify: on a real VM KVM's ioeventfd signals the queue's eventfd
    // when the guest writes the notify register; signal it the same way.
    let device = resources.vsock.get().unwrap();
    let device = device.lock().unwrap();
    device.queue_event(EVQ as usize).unwrap().write(1).unwrap();
}

fn evq_used(vmm: &Arc<Mutex<Vmm>>) -> u16 {
    let vmm = vmm.lock().unwrap();
    let mem = vmm.vm.as_kvm().unwrap().guest_memory();
    mem.read_obj::<u16>(GuestAddress(RINGS + EVQ * 0x10000 + 0x8000 + 2))
        .unwrap()
}

#[test]
fn test_mark_during_deferred_transport_reset_sends_one_event() {
    let mut em = EventManager::new().unwrap();
    let boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let cfg: MachineConfig = MockVmConfig::new().with_dirty_page_tracking().into();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(cfg)
        .into();
    let dir = vmm_sys_util::tempdir::TempDir::new().unwrap();
    resources
        .set_vsock_device(VsockDeviceConfig {
            vsock_id: None,
            guest_cid: 3,
            uds_path: format!("{}/v.sock", dir.as_path().to_str().unwrap()),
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

    // The guest brings the device up with an empty event queue (paused VM).
    let driver = Driver::find(&vmm);
    driver.bring_up();
    em.run_with_timeout(100).unwrap();

    // Mark with no free event buffer: nothing published. Reset to it: the
    // connections are closed and the event is owed (deferred).
    act(
        &vmm,
        &mut em,
        VmmAction::MarkResetPoint(MarkParams::default()),
    )
    .unwrap();
    act(
        &vmm,
        &mut em,
        VmmAction::ResetToMark(ResetParams::default()),
    )
    .unwrap();
    assert_eq!(evq_used(&vmm), 0, "no buffer, so no event yet");

    // The guest posts two buffers and kicks the evq; the VM is paused and
    // marked again before the device handles the kick.
    post_evq_buffers(&vmm, &resources, 0, 2);
    act(
        &vmm,
        &mut em,
        VmmAction::MarkResetPoint(MarkParams::default()),
    )
    .unwrap();
    let after_mark = evq_used(&vmm);
    // Now the device handles the guest's kick.
    for _ in 0..5 {
        em.run_with_timeout(100).unwrap();
    }
    let after_kick = evq_used(&vmm);
    vmm.lock().unwrap().stop(vmm::FcExitCode::Ok);

    // Intended: the guest was told once (by the mark) that its connections
    // are gone; handling its buffer-post kick must not tell it again.
    assert_eq!(
        (after_mark, after_kick),
        (1, 1),
        "TRANSPORT_RESET published twice for one reset: evq used.idx {after_mark} after \
         the mark, {after_kick} after the guest's kick was handled"
    );
}
