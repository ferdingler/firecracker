// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! vcpu-gic-fanout bug3: `FirecrackerTarget.vcpu_state[i].paused` is set by gdb's
//! `pause_vcpu` but never cleared when the API `Resume` (`Vmm::resume_vm`) starts the vCPUs.
//! A later gdb interrupt (`pause_vcpu`) then returns `Ok` without pausing anything, so gdb
//! believes the vCPU is stopped while the guest keeps running.
//!
//! Sequence (all public paths): API Pause, gdb pause of vCPU 1, API Resume, gdb pause of
//! vCPU 1 (what a gdb client's Ctrl-C does). The vCPU must be parked afterwards.
#![cfg(all(feature = "gdb", target_arch = "aarch64"))]
#![allow(clippy::tests_outside_test_module)]

use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};

use vmm::gdb::target::{FirecrackerTarget, vcpuid_to_tid};
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::test_utils::dirty_tracking_vmm;
use vmm::vstate::memory::GuestAddress;
use vmm::{EventManager, FcExitCode, Vmm};

fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) -> Result<VmmData, String> {
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();
    controller
        .handle_request(action, &mut event_manager)
        .map_err(|e| format!("{e:?}"))
}

fn vcpu0_paused(vmm: &Arc<Mutex<Vmm>>) -> bool {
    let vmm = vmm.lock().unwrap();
    vmm.vm.as_kvm().unwrap().all_vcpus_paused()
}

#[test]
fn test_gdb_pause_after_api_resume_pauses_vcpu() {
    let (vmm, _evmgr) = dirty_tracking_vmm(None);
    let (_tx, rx) = channel::<usize>();
    let mut target = FirecrackerTarget::new(vmm.clone(), rx, GuestAddress(0x8000_0000));
    let tid = vcpuid_to_tid(0).unwrap();

    // dirty_tracking_vmm leaves the VM running.
    act(&vmm, VmmAction::Pause).unwrap();
    target.pause_vcpu(tid).unwrap();
    assert!(vcpu0_paused(&vmm));

    act(&vmm, VmmAction::Resume).unwrap();
    assert!(!vcpu0_paused(&vmm), "API Resume must run the vCPU");

    // gdb interrupts the running guest.
    target.pause_vcpu(tid).unwrap();
    let paused = vcpu0_paused(&vmm);
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert!(
        paused,
        "gdb pause_vcpu returned Ok but the vCPU still runs: stale GdbTarget paused flag"
    );
}
