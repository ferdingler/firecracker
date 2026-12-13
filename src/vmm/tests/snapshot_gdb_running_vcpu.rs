// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil fc-dev-conc, group g10 (snapshot-prepare-save-net-vsock-pmem, cex_10).
//!
//! The API Pause leaves the microVM `Paused`, and while it is paused the API loop does not
//! poll device fds. The GDB target can resume a single vCPU without changing the instance
//! state (`FirecrackerTarget::resume_vcpu`). `Vmm::can_snapshot` checks only the instance
//! state, so a snapshot request is accepted, `save_state` quiesces the devices
//! (`device_manager.save()`), and only then `save_vcpu_states` fails because a vCPU runs.
//!
//! Intended: a snapshot request is refused up front (by `can_snapshot`) while a vCPU runs,
//! before any device was touched.
//!
//! Run with `--features gdb`.

#![cfg(feature = "gdb")]
#![allow(clippy::tests_outside_test_module)]

use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use vmm::gdb::target::{FirecrackerTarget, vcpuid_to_tid};
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::test_utils::dirty_tracking_vmm;
use vmm::vmm_config::instance_info::VmState;
use vmm::vmm_config::snapshot::{CreateSnapshotParams, SnapshotType};
use vmm::vstate::memory::GuestAddress;
use vmm::{EventManager, FcExitCode, Vmm};

fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) -> Result<VmmData, String> {
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();
    controller
        .handle_request(action, &mut event_manager)
        .map_err(|e| format!("{e:?}"))
}

#[test]
fn test_snapshot_refused_before_device_save_while_gdb_vcpu_runs() {
    let (vmm, _evmgr) = dirty_tracking_vmm(None);
    act(&vmm, VmmAction::Pause).unwrap();

    // The debugger resumes vCPU 0; the instance state stays Paused.
    let (_tx, rx) = channel();
    let mut target = FirecrackerTarget::new(vmm.clone(), rx, GuestAddress(0));
    target.resume_vcpu(vcpuid_to_tid(0).unwrap()).unwrap();
    thread::sleep(Duration::from_millis(50));
    let (state, all_paused, can_snapshot) = {
        let guard = vmm.lock().unwrap();
        (
            guard.instance_info().state,
            guard.vm.as_kvm().unwrap().all_vcpus_paused(),
            guard.can_snapshot(SnapshotType::Full),
        )
    };
    assert_eq!(state, VmState::Paused);
    assert!(!all_paused, "setup: the vCPU should be running");

    let dir = std::env::temp_dir().join(format!("g10-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let snap = act(
        &vmm,
        VmmAction::CreateSnapshot(CreateSnapshotParams {
            snapshot_type: SnapshotType::Full,
            snapshot_path: dir.join("state"),
            mem_file_path: dir.join("mem"),
            sync_snapshot_files: false,
            drive_outputs: vec![],
        }),
    );
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    let _ = std::fs::remove_dir_all(&dir);

    // The failure must come from the precondition check, not from the vCPU save that runs
    // after the devices were saved (quiesced).
    let msg = format!("{snap:?}");
    assert!(
        can_snapshot.is_err() && !msg.contains("unavailable while running"),
        "a vCPU runs (all_vcpus_paused={all_paused}, state {state:?}) but can_snapshot returned \
         {can_snapshot:?}; the snapshot request got past device save and failed in the vCPU \
         save: {msg}"
    );
}
