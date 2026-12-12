// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Repro (fc-reset-3, reset-snapshot-orchestration g-diff-after-snapshot-reset / di-1):
//! mark; a page is written; a Full snapshot into F2 holds the written value; a
//! reset puts the mark value back; a Diff snapshot into F2 must make F2 equal
//! to the guest's memory, but the reset pages the Full snapshot already took
//! are not pending for that Diff, so F2 keeps the pre-reset value.

#![allow(clippy::tests_outside_test_module, clippy::cast_possible_truncation)]

use std::sync::{Arc, Mutex};

use vm_memory::GuestMemoryBackend;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::test_utils::dirty_tracking_vmm;
use vmm::vmm_config::snapshot::{CreateSnapshotParams, MarkParams, ResetParams, SnapshotType};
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

fn memory(vmm: &Arc<Mutex<Vmm>>) -> Vec<u8> {
    let vmm = vmm.lock().unwrap();
    let mem = vmm.vm.as_kvm().unwrap().guest_memory();
    let region = mem.iter().next().unwrap();
    let mut bytes = vec![0; region.len() as usize];
    mem.read_slice(&mut bytes, region.start_addr()).unwrap();
    bytes
}

/// Host write into one guest page (as a device would).
fn scribble(vmm: &Arc<Mutex<Vmm>>, byte: u8) {
    let vmm = vmm.lock().unwrap();
    let mem = vmm.vm.as_kvm().unwrap().guest_memory();
    let region = mem.iter().next().unwrap();
    let off = region.len() / 2 + 100;
    mem.write_slice(
        &[byte; 16],
        vmm::vstate::memory::GuestAddress(region.start_addr().0 + off),
    )
    .unwrap();
}

fn snapshot(vmm: &Arc<Mutex<Vmm>>, ty: SnapshotType, state: &TempFile, mem: &TempFile) {
    act(
        vmm,
        VmmAction::CreateSnapshot(CreateSnapshotParams {
            drive_outputs: Vec::new(),
            snapshot_type: ty,
            snapshot_path: state.as_path().to_path_buf(),
            mem_file_path: mem.as_path().to_path_buf(),
            sync_snapshot_files: true,
        }),
    )
    .unwrap();
}

#[test]
fn test_diff_after_snapshot_and_reset_matches_guest_memory() {
    let (vmm, _evmgr) = dirty_tracking_vmm(None);
    std::thread::sleep(std::time::Duration::from_millis(200));
    act(&vmm, VmmAction::Pause).unwrap();

    act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap();
    let marked = memory(&vmm);

    // A page is written after the mark; a Full snapshot into F2 takes it.
    scribble(&vmm, 0xc3);
    assert!(memory(&vmm) != marked, "scribble changed nothing");
    let (state2, f2) = (TempFile::new().unwrap(), TempFile::new().unwrap());
    snapshot(&vmm, SnapshotType::Full, &state2, &f2);

    // Reset: the page goes back to the mark value.
    let control = std::env::var("CONTROL_NO_RESET").is_ok();
    if !control {
        act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap();
    }
    let live = memory(&vmm);
    assert!(control || live == marked, "reset did not restore the mark");

    // Diff into F2: F2 must now equal the guest's memory.
    let state3 = TempFile::new().unwrap();
    snapshot(&vmm, SnapshotType::Diff, &state3, &f2);
    let file = std::fs::read(f2.as_path()).unwrap();
    vmm.lock().unwrap().stop(FcExitCode::Ok);

    assert_eq!(file.len(), live.len(), "F2 size");
    let differing = file
        .chunks(4096)
        .zip(live.chunks(4096))
        .filter(|(x, y)| x != y)
        .count();
    assert_eq!(
        differing, 0,
        "after Full + reset + Diff, {differing} pages of F2 differ from guest memory: the \
         Diff omitted pages the reset reverted"
    );
}
