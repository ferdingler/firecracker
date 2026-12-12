// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Regression test: a reset that fails part way leaves the microVM
//! partly reset, and `Vmm::resume_vm` refuses to resume it. The GDB target
//! (`FirecrackerTarget::resume_vcpu`) sends `VcpuEvent::Resume` to a vCPU through its handle
//! without looking at `reset_incomplete`, so a debugger can run a vCPU of a partly reset guest
//! while the instance state still says Paused.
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
use vmm::vmm_config::snapshot::{MarkParams, ResetParams};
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
fn test_gdb_resume_refused_after_failed_reset() {
    let (vmm, _evmgr) = dirty_tracking_vmm(None);
    act(&vmm, VmmAction::Pause).unwrap();
    act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap();
    act(&vmm, VmmAction::Resume).unwrap();
    thread::sleep(Duration::from_millis(20));
    act(&vmm, VmmAction::Pause).unwrap();

    // A reset that fails after the VM was changed: the bitmap path opens (so the
    // pre-open check passes) but every write to it fails with ENOSPC.
    act(
        &vmm,
        VmmAction::ResetToMark(ResetParams {
            dirty_bitmap_path: Some("/dev/full".into()),
            ..Default::default()
        }),
    )
    .unwrap_err();
    // The API refuses to resume the partly reset VM.
    let api_resume = act(&vmm, VmmAction::Resume);
    assert!(api_resume.is_err(), "API resume accepted: {api_resume:?}");

    // The GDB target resumes vCPU 1 (tid 1; GdbTarget starts with vCPU 0 marked paused).
    let (_tx, rx) = channel();
    let mut target = FirecrackerTarget::new(vmm.clone(), rx, GuestAddress(0));
    let gdb_resume = target.resume_vcpu(vcpuid_to_tid(0).unwrap());

    let (state, all_paused) = {
        let guard = vmm.lock().unwrap();
        (
            guard.instance_info().state,
            guard.vm.as_kvm().unwrap().all_vcpus_paused(),
        )
    };
    // Let the vCPU actually run before stopping.
    thread::sleep(Duration::from_millis(50));
    vmm.lock().unwrap().stop(FcExitCode::Ok);

    // Intended: while the reset is incomplete no vCPU may run (R5/R7), as for the API Resume.
    assert!(
        gdb_resume.is_err() && all_paused,
        "GDB resume_vcpu returned {gdb_resume:?}; a vCPU of the partly reset guest now runs \
         (all_vcpus_paused={all_paused}, instance state {state:?}) although API Resume is refused"
    );
    assert_eq!(state, VmState::Paused);
}
