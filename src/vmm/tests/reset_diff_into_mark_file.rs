// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Repro (fc-reset-2, reset-mark-transactions g7 / c10): a microVM restored
//! from a snapshot with the File backend is marked; pages it has not written
//! are taken back at reset from a read-only mapping of the snapshot memory
//! file. A Diff snapshot written into that same file (a supported API call)
//! changes those pages, so the next reset restores post-mark contents (R1).

#![allow(clippy::tests_outside_test_module, clippy::cast_possible_truncation)]

use std::sync::{Arc, Mutex};

use vm_memory::GuestMemoryBackend;
use vmm::resources::VmResources;
use vmm::rpc_interface::{PrebootApiController, RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::dirty_tracking_vmm;
use vmm::vmm_config::instance_info::InstanceInfo;
use vmm::vmm_config::machine_config::HugePageConfig;
use vmm::vmm_config::snapshot::{
    CreateSnapshotParams, LoadSnapshotParams, MarkParams, MemBackendConfig, MemBackendType,
    ResetParams, SnapshotLoadHugePageConfig, SnapshotType,
};
use vmm::vstate::memory::{Bytes, GuestMemoryRegion};
use vmm::{EventManager, FcExitCode, Vmm};
use vmm_sys_util::tempfile::TempFile;

fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) -> Result<VmmData, String> {
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();
    controller
        .handle_request(action, &mut event_manager)
        .map_err(|e| format!("{e:?}"))
}

fn memory(vmm: &Arc<Mutex<Vmm>>) -> Vec<Vec<u8>> {
    let vmm = vmm.lock().unwrap();
    let mem = vmm.vm.as_kvm().unwrap().guest_memory();
    mem.iter()
        .map(|region| {
            let mut bytes = vec![0; region.len() as usize];
            mem.read_slice(&mut bytes, region.start_addr()).unwrap();
            bytes
        })
        .collect()
}

/// Host writes into guest memory (as a device would), at pages the restored
/// guest has not touched.
fn scribble(vmm: &Arc<Mutex<Vmm>>, byte: u8) {
    let vmm = vmm.lock().unwrap();
    let mem = vmm.vm.as_kvm().unwrap().guest_memory();
    let region = mem.iter().next().unwrap();
    let (start, len) = (region.start_addr(), region.len());
    for k in 1..8u64 {
        let off = (len / 8 * k + 4096 * k + 100).min(len - 16);
        mem.write_slice(
            &[byte; 16],
            vmm::vstate::memory::GuestAddress(start.0 + off),
        )
        .unwrap();
    }
}

#[test]
fn test_diff_snapshot_into_loaded_file_keeps_reset_at_mark() {
    // 1. A source microVM and a Full snapshot of it.
    let snapshot_file = TempFile::new().unwrap();
    let memory_file = TempFile::new().unwrap();
    let (src, _evmgr) = dirty_tracking_vmm(None);
    std::thread::sleep(std::time::Duration::from_millis(200));
    act(&src, VmmAction::Pause).unwrap();
    act(
        &src,
        VmmAction::CreateSnapshot(CreateSnapshotParams {
            drive_outputs: Vec::new(),
            snapshot_type: SnapshotType::Full,
            snapshot_path: snapshot_file.as_path().to_path_buf(),
            mem_file_path: memory_file.as_path().to_path_buf(),
            sync_snapshot_files: true,
        }),
    )
    .unwrap();
    src.lock().unwrap().stop(FcExitCode::Ok);

    // 2. Restore it with the File backend (paused, dirty tracking on).
    let mut event_manager = EventManager::new().unwrap();
    let seccomp = get_empty_filters();
    let mut resources = VmResources::default();
    let mut preboot = PrebootApiController::new(
        &seccomp,
        InstanceInfo::default(),
        &mut resources,
        &mut event_manager,
    );
    preboot
        .handle_preboot_request(VmmAction::LoadSnapshot(LoadSnapshotParams {
            snapshot_path: snapshot_file.as_path().to_path_buf(),
            mem_backend: MemBackendConfig {
                backend_path: memory_file.as_path().to_path_buf(),
                backend_type: MemBackendType::File,
            },
            track_dirty_pages: true,
            resume_vm: false,
            network_overrides: vec![],
            vsock_override: None,
            drive_overrides: vec![],
            pmem_overrides: vec![],
            clock_realtime: false,
            huge_pages: SnapshotLoadHugePageConfig::Snapshot,
        }))
        .unwrap();
    let vmm = preboot.built_vmm.take().unwrap();
    let _ = HugePageConfig::None;

    // 3. Mark, then change pages the guest has not written, then a Diff
    //    snapshot into the very file the VM was restored from.
    act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap();
    let marked = memory(&vmm);
    scribble(&vmm, 0xc3);
    assert!(memory(&vmm) != marked, "scribble changed nothing");

    let diff = if std::env::var("CONTROL_NO_DIFF").is_ok() {
        Ok(VmmData::Empty)
    } else {
        act(
            &vmm,
            VmmAction::CreateSnapshot(CreateSnapshotParams {
                drive_outputs: Vec::new(),
                snapshot_type: SnapshotType::Diff,
                snapshot_path: TempFile::new().unwrap().as_path().to_path_buf(),
                mem_file_path: memory_file.as_path().to_path_buf(),
                sync_snapshot_files: true,
            }),
        )
    };
    // Intended behavior: either the Diff into the marked file is refused
    // (the mark depends on the file), or the reset still restores the mark.
    if let Err(e) = diff {
        eprintln!("diff snapshot refused: {e}");
        vmm.lock().unwrap().stop(FcExitCode::Ok);
        return;
    }

    // 4. Reset: guest memory must equal the mark (R1).
    act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap();
    let after = memory(&vmm);
    let differing: usize = after
        .iter()
        .zip(&marked)
        .map(|(a, b)| {
            a.chunks(4096)
                .zip(b.chunks(4096))
                .filter(|(x, y)| x != y)
                .count()
        })
        .sum();
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert_eq!(
        differing, 0,
        "after reset {differing} pages differ from the mark: a Diff snapshot into the loaded \
         memory file changed what the reset restores"
    );
}
