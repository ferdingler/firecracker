// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro (fc-reset-3, reset-snapshot-orchestration, g-output-path-unvalidated):
//! `create_snapshot` only compares `mem_file_path` with the file a mark reads
//! pages from. A `drive_outputs` entry whose path is the drive's own backing
//! file (`path_on_host`) is opened with truncate, so the backing file the mark
//! relies on (R2: the pristine disk) is emptied before its chunks are copied.
//! Intended: the snapshot is refused, or the backing file keeps its contents.

#![cfg(target_arch = "aarch64")]
#![allow(clippy::tests_outside_test_module, clippy::cast_possible_truncation)]

use std::io::Write;
use std::sync::{Arc, Mutex};

use vmm::builder::build_microvm_for_boot;
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::drive::BlockDeviceConfig;
use vmm::vmm_config::instance_info::InstanceInfo;
use vmm::vmm_config::machine_config::MachineConfig;
use vmm::vmm_config::snapshot::{CreateSnapshotParams, DriveOutput, MarkParams, SnapshotType};
use vmm::{EventManager, Vmm};
use vmm_sys_util::tempfile::TempFile;

const DISK: usize = 64 * 1024;
const VIRTIO_ID_BLOCK: u32 = 2;
const MMIO_START: u64 = 1 << 30;
const MMIO_LEN: u64 = 0x1000;
const RINGS: u64 = 0x8100_0000;

/// The guest's virtio-mmio handshake for the block device (one queue), as
/// the guest's driver does it with 32-bit stores on the MMIO bus.
fn bring_up_block(vmm: &Arc<Mutex<Vmm>>) {
    let bus = vmm
        .lock()
        .unwrap()
        .vm
        .as_kvm()
        .unwrap()
        .common
        .mmio_bus
        .clone();
    let base = (0..32u64)
        .map(|slot| MMIO_START + slot * MMIO_LEN)
        .find(|base| {
            let mut id = [0u8; 4];
            bus.read(base + 0x8, &mut id).is_ok() && u32::from_le_bytes(id) == VIRTIO_ID_BLOCK
        })
        .expect("no block device on the MMIO bus");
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
    w(0x30, 0);
    let size = r(0x34).min(256);
    w(0x38, size);
    let ring = RINGS;
    w(0x80, ring as u32);
    w(0x84, (ring >> 32) as u32);
    w(0x90, (ring + 0x4000) as u32);
    w(0x94, ((ring + 0x4000) >> 32) as u32);
    w(0xa0, (ring + 0x8000) as u32);
    w(0xa4, ((ring + 0x8000) >> 32) as u32);
    w(0x44, 1);
    w(0x70, 1 | 2 | 8 | 4);
    assert_eq!(r(0x70), 1 | 2 | 8 | 4, "device did not come up");
}

fn act(vmm: &Arc<Mutex<Vmm>>, em: &mut EventManager, action: VmmAction) -> Result<VmmData, String> {
    RuntimeApiController::new(vmm.clone())
        .handle_request(action, em)
        .map_err(|e| format!("{e:?}"))
}

#[test]
fn test_drive_output_to_own_backing_file_keeps_backing_file() {
    let base: Vec<u8> = (0..DISK).map(|i| (i * 7 % 251) as u8 | 1).collect();
    let disk = TempFile::new().unwrap();
    disk.as_file().write_all(&base).unwrap();
    let disk_path = disk.as_path().to_str().unwrap().to_string();

    let mut em = EventManager::new().unwrap();
    let boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let cfg: MachineConfig = MockVmConfig::new().with_dirty_page_tracking().into();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(cfg)
        .into();
    resources
        .set_block_device(BlockDeviceConfig {
            drive_id: "drv0".into(),
            is_root_device: false,
            is_read_only: Some(false),
            path_on_host: Some(disk_path.clone()),
            file_engine_type: Some(FileEngineType::Sync),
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

    // The guest's driver brings the drive up, then the VM is marked while
    // paused (the drive gets an overlay).
    bring_up_block(&vmm);
    act(
        &vmm,
        &mut em,
        VmmAction::MarkResetPoint(MarkParams::default()),
    )
    .unwrap();

    let state_file = TempFile::new().unwrap();
    let mem_file = TempFile::new().unwrap();
    let res = act(
        &vmm,
        &mut em,
        VmmAction::CreateSnapshot(CreateSnapshotParams {
            snapshot_type: SnapshotType::Full,
            snapshot_path: state_file.as_path().to_path_buf(),
            mem_file_path: mem_file.as_path().to_path_buf(),
            sync_snapshot_files: true,
            drive_outputs: vec![DriveOutput {
                drive_id: "drv0".into(),
                path: disk_path.clone().into(),
            }],
        }),
    );
    println!("create_snapshot: {res:?}");

    let after = std::fs::read(&disk_path).unwrap();
    let intact = after == base;
    let zeros = after.iter().filter(|b| **b == 0).count();
    vmm.lock().unwrap().stop(vmm::FcExitCode::Ok);
    // Intended: refused (backing file untouched) or the contents preserved.
    assert!(
        res.is_err() || intact,
        "snapshot returned {res:?} and the drive's backing file changed: len {} (was {}), \
         {zeros} zero bytes",
        after.len(),
        base.len()
    );
    assert!(
        intact,
        "backing file changed although the snapshot was refused: {res:?}"
    );
}
