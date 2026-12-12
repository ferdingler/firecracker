// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro (fc-reset-3, reset-snapshot-orchestration, group
//! g-mark-stale-dirty-accounting, cex mk-3): a re-mark that fails after it
//! dropped the earlier mark (here: writing the old overlay into the drive's
//! backing file fails) leaves `dirty_since_mark` as the dropped mark had it.
//! `VmCommon::dirty_since_mark` is documented as "`None` with no reset
//! point", and the failed mark's own comment says it "leaves no mark".
//!
//! The guest side is real: the test brings the virtio-block device up through
//! the MMIO bus and queues a whole-chunk write, which the device handles in
//! the event loop. The write failure is made with `RLIMIT_FSIZE`
//! (`EFBIG`; a full host filesystem, `ENOSPC`, does the same).

#![cfg(target_arch = "aarch64")]
#![allow(clippy::tests_outside_test_module, clippy::cast_possible_truncation)]

use std::sync::{Arc, Mutex};

use vmm::builder::build_microvm_for_boot;
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::drive::BlockDeviceConfig;
use vmm::vmm_config::instance_info::InstanceInfo;
use vmm::vmm_config::machine_config::MachineConfig;
use vmm::vmm_config::snapshot::MarkParams;
use vmm::vstate::memory::{Bytes, GuestAddress};
use vmm::{EventManager, Vmm};
use vmm_sys_util::tempfile::TempFile;

const VIRTIO_ID_BLOCK: u32 = 2;
const MMIO_START: u64 = 1 << 30;
const MMIO_LEN: u64 = 0x1000;
/// Guest memory for the queue and the request.
const RING: u64 = 0x8100_0000;
const AVAIL: u64 = RING + 0x4000;
const USED: u64 = RING + 0x8000;
const HEADER: u64 = RING + 0xc000;
const STATUS: u64 = RING + 0xc100;
const DATA: u64 = RING + 0xd000;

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

struct Driver {
    vmm: Arc<Mutex<Vmm>>,
    base: u64,
}

impl Driver {
    fn find(vmm: &Arc<Mutex<Vmm>>) -> Driver {
        for slot in 0..32 {
            let base = MMIO_START + slot * MMIO_LEN;
            let mut id = [0u8; 4];
            if bus(vmm).read(base + 0x8, &mut id).is_ok()
                && u32::from_le_bytes(id) == VIRTIO_ID_BLOCK
            {
                return Driver {
                    vmm: vmm.clone(),
                    base,
                };
            }
        }
        panic!("no block device on the MMIO bus");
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

    /// Probe the device like the Linux driver: status, features, queue 0,
    /// DRIVER_OK.
    fn bring_up(&self) {
        self.w(0x70, 1);
        self.w(0x70, 1 | 2);
        // VIRTIO_F_VERSION_1 (feature bit 32 = page 1, bit 0).
        self.w(0x24, 1);
        self.w(0x20, 1);
        self.w(0x70, 1 | 2 | 8);
        self.w(0x30, 0);
        let size = self.r(0x34).min(256);
        self.w(0x38, size);
        self.w(0x80, RING as u32);
        self.w(0x84, (RING >> 32) as u32);
        self.w(0x90, AVAIL as u32);
        self.w(0x94, (AVAIL >> 32) as u32);
        self.w(0xa0, USED as u32);
        self.w(0xa4, (USED >> 32) as u32);
        self.w(0x44, 1);
        self.w(0x70, 1 | 2 | 8 | 4);
        assert_eq!(self.r(0x70), 1 | 2 | 8 | 4, "device did not come up");
    }

    /// Queue one 4 KiB write at offset 0 and notify the device.
    fn write_chunk(&self, em: &mut EventManager) {
        let vmm = self.vmm.lock().unwrap();
        let mem = vmm.vm.as_kvm().unwrap().guest_memory();
        let desc = |i: u64, addr: u64, len: u32, flags: u16, next: u16| {
            let at = RING + i * 16;
            mem.write_obj(addr, GuestAddress(at)).unwrap();
            mem.write_obj(len, GuestAddress(at + 8)).unwrap();
            mem.write_obj(flags, GuestAddress(at + 12)).unwrap();
            mem.write_obj(next, GuestAddress(at + 14)).unwrap();
        };
        mem.write_obj(1u32, GuestAddress(HEADER)).unwrap(); // VIRTIO_BLK_T_OUT
        mem.write_obj(0u32, GuestAddress(HEADER + 4)).unwrap();
        mem.write_obj(0u64, GuestAddress(HEADER + 8)).unwrap(); // sector 0
        mem.write_slice(&[0xee; 4096], GuestAddress(DATA)).unwrap();
        mem.write_obj(0xffu8, GuestAddress(STATUS)).unwrap();
        desc(0, HEADER, 16, 1, 1); // NEXT
        desc(1, DATA, 4096, 1, 2); // NEXT, device reads
        desc(2, STATUS, 1, 2, 0); // WRITE
        mem.write_obj(0u16, GuestAddress(AVAIL + 4)).unwrap(); // ring[0] = head 0
        mem.write_obj(1u16, GuestAddress(AVAIL + 2)).unwrap(); // idx
        drop(vmm);
        self.w(0x50, 0); // QueueNotify
        for _ in 0..20 {
            em.run_with_timeout(50).unwrap();
        }
        let vmm = self.vmm.lock().unwrap();
        let mem = vmm.vm.as_kvm().unwrap().guest_memory();
        assert_eq!(mem.read_obj::<u16>(GuestAddress(USED + 2)).unwrap(), 1);
        assert_eq!(mem.read_obj::<u8>(GuestAddress(STATUS)).unwrap(), 0);
    }
}

fn since_is_some(vmm: &Arc<Mutex<Vmm>>) -> bool {
    vmm.lock()
        .unwrap()
        .vm
        .as_kvm()
        .unwrap()
        .common
        .dirty_since_mark
        .lock()
        .unwrap()
        .is_some()
}

#[test]
fn test_failed_remark_leaves_no_dirty_since_mark() {
    let mut em = EventManager::new().unwrap();
    let boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let cfg: MachineConfig = MockVmConfig::new().with_dirty_page_tracking().into();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(cfg)
        .into();
    let disk = TempFile::new().unwrap();
    disk.as_file().set_len(64 * 1024).unwrap();
    resources
        .set_block_device(BlockDeviceConfig {
            drive_id: "scratch".to_string(),
            path_on_host: Some(disk.as_path().to_str().unwrap().to_string()),
            is_read_only: Some(false),
            ..Default::default()
        })
        .unwrap();
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut em,
        &get_empty_filters(),
    )
    .unwrap();

    // The guest brings its drive up; a first mark succeeds.
    let driver = Driver::find(&vmm);
    driver.bring_up();
    act(
        &vmm,
        &mut em,
        VmmAction::MarkResetPoint(MarkParams::default()),
    )
    .unwrap();
    assert!(vmm.lock().unwrap().reset_point.is_some());
    assert!(since_is_some(&vmm), "a mark counts pages written since it");

    // The guest writes the drive (into the overlay), then the host's file
    // system refuses writes to the backing file.
    driver.write_chunk(&mut em);
    // SAFETY: plain libc calls with valid arguments.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: libc::RLIM_INFINITY,
        };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &lim), 0);
    }
    let remark = act(
        &vmm,
        &mut em,
        VmmAction::MarkResetPoint(MarkParams::default()),
    );
    // SAFETY: as above.
    unsafe {
        let lim = libc::rlimit {
            rlim_cur: libc::RLIM_INFINITY,
            rlim_max: libc::RLIM_INFINITY,
        };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &lim), 0);
    }
    let e = remark.expect_err("the re-mark was expected to fail");
    println!("re-mark failed: {e}");

    let no_point = vmm.lock().unwrap().reset_point.is_none();
    let stale = since_is_some(&vmm);
    assert!(
        no_point,
        "the failed mark was expected to drop the reset point"
    );
    // With no reset point, no pages are counted since a mark.
    assert!(
        !stale,
        "failed re-mark left dirty_since_mark = Some(..) with reset_point = None"
    );
    vmm.lock().unwrap().stop(vmm::FcExitCode::Ok);
}
