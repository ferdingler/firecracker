// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The reset pre-check (R5): a reset that is going to be refused must be
//! refused before it changes anything. A guest that brings its vsock device
//! up after the mark (the device was not activated at the mark) makes the
//! device-level reset fail, after memory and drives were already reset.

#![cfg(target_arch = "aarch64")]
#![allow(clippy::tests_outside_test_module, clippy::cast_possible_truncation)]

use std::sync::{Arc, Mutex};

use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};
use vmm::builder::build_microvm_for_boot;
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::{InstanceInfo, VmState};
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

fn memory(vmm: &Arc<Mutex<Vmm>>) -> Vec<u8> {
    let vmm = vmm.lock().unwrap();
    let mem = vmm.vm.as_kvm().unwrap().guest_memory();
    let region = mem.iter().next().unwrap();
    let mut bytes = vec![0; region.len() as usize];
    mem.read_slice(&mut bytes, region.start_addr()).unwrap();
    bytes
}

/// The microVM has a vsock device the guest has not brought up yet. The user
/// marks it, lets the guest run (the guest's driver probes the device), and
/// resets. Whatever the reset answers, it must not answer Err after having
/// already put memory back: a refused reset changes nothing (R5, R7), and a
/// reset that can run must succeed. Here the reset is refused only after
/// guest memory was reset, and every retry is refused the same way.
#[test]
fn test_reset_refused_by_vsock_changes_nothing() {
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

    // Paused after build: mark while the vsock device is not activated.
    act(
        &vmm,
        &mut em,
        VmmAction::MarkResetPoint(MarkParams::default()),
    )
    .unwrap();
    let marked = memory(&vmm);

    // The guest's driver probes the vsock device, and the guest writes memory.
    Driver::find(&vmm).bring_up();
    vmm.lock()
        .unwrap()
        .vm
        .as_kvm()
        .unwrap()
        .guest_memory()
        .write_slice(&[0xa5; 64], GuestAddress(0x8200_0000))
        .unwrap();
    assert!(memory(&vmm) != marked, "guest write changed nothing");

    let first = act(
        &vmm,
        &mut em,
        VmmAction::ResetToMark(ResetParams::default()),
    );
    let mem_after_first = memory(&vmm);
    let retry = act(
        &vmm,
        &mut em,
        VmmAction::ResetToMark(ResetParams::default()),
    );
    let state = vmm.lock().unwrap().instance_info().state;
    let resume = act(&vmm, &mut em, VmmAction::Resume);
    println!("first reset: {first:?}");
    println!("retry:       {retry:?}");
    println!("resume:      {resume:?}, state before {state:?}");

    // Intended: the reset either works, or is refused before changing anything.
    let refused_untouched = first.is_err() && mem_after_first != marked;
    assert!(
        first.is_ok() || refused_untouched,
        "reset refused ({first:?}) after guest memory was already put back \
         (memory equals the mark: {}); retry: {retry:?}; resume: {resume:?}",
        mem_after_first == marked
    );
    // A refusal leaves the microVM resumable (it was not partly reset).
    assert!(
        resume.is_ok() && state == VmState::Paused,
        "VM stuck: retry {retry:?}, resume {resume:?}"
    );
    vmm.lock().unwrap().stop(vmm::FcExitCode::Ok);
}
