// Copyright 2025 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! vcpu-gic-fanout g2 (cex3): a failed `resume_vcpus` leaves the instance state `Paused`
//! while vCPUs run, and `ResetToMark` (which checks only the instance state) rewrites
//! guest memory under the running vCPU before the vCPU fan-out refuses.
//!
//! `resume_vcpus` fails in production when a vCPU does not answer within `RECV_TIMEOUT_SEC`
//! (30 s) or answers something other than `Resumed`; both come after every `Resume`
//! event was already sent. The test cannot make a vCPU thread stall, so it reaches the
//! state that failure leaves (instance Paused, vCPU running) by sending `Resume` to the
//! vCPU through its handle and reading the reply, as `resume_vcpus` does.

#![allow(clippy::tests_outside_test_module)]

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use vm_memory::GuestMemoryBackend;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::test_utils::dirty_tracking_vmm;
use vmm::vmm_config::instance_info::VmState;
use vmm::vmm_config::snapshot::{MarkParams, ResetParams};
use vmm::vstate::memory::{Bytes, GuestMemoryRegion};
use vmm::{EventManager, FcExitCode, VcpuEvent, VcpuResponse, Vmm};

fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) -> Result<VmmData, String> {
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();
    controller
        .handle_request(action, &mut event_manager)
        .map_err(|e| format!("{e:?}"))
}

const MARKER: [u8; 16] = [0xc3; 16];

fn marker_offset(vmm: &Arc<Mutex<Vmm>>) -> vmm::vstate::memory::GuestAddress {
    let vmm = vmm.lock().unwrap();
    let mem = vmm.vm.as_kvm().unwrap().guest_memory();
    let region = mem.iter().next().unwrap();
    // A page the guest does not use (far into the region).
    vmm::vstate::memory::GuestAddress(region.start_addr().0 + region.len() / 2 + 4096 * 7)
}

fn read_marker(vmm: &Arc<Mutex<Vmm>>, at: vmm::vstate::memory::GuestAddress) -> [u8; 16] {
    let vmm = vmm.lock().unwrap();
    let mem = vmm.vm.as_kvm().unwrap().guest_memory();
    let mut b = [0u8; 16];
    mem.read_slice(&mut b, at).unwrap();
    b
}

#[test]
fn test_reset_refused_while_vcpu_runs_after_failed_resume() {
    let (vmm, _evmgr) = dirty_tracking_vmm(None);
    act(&vmm, VmmAction::Pause).unwrap();
    act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap();
    act(&vmm, VmmAction::Resume).unwrap();
    thread::sleep(Duration::from_millis(20));
    act(&vmm, VmmAction::Pause).unwrap();

    // A write since the mark, which a reset would discard.
    let at = marker_offset(&vmm);
    {
        let guard = vmm.lock().unwrap();
        let mem = guard.vm.as_kvm().unwrap().guest_memory();
        mem.write_slice(&MARKER, at).unwrap();
    }

    // The state a failed resume_vcpus leaves: vCPU running, instance state Paused.
    {
        let guard = vmm.lock().unwrap();
        let kvm = guard.vm.as_kvm().unwrap();
        let mut handles = kvm.vcpus_handles();
        for h in handles.iter_mut() {
            h.send_event(VcpuEvent::Resume).unwrap();
            let r = h.recv_response(Duration::from_secs(10)).unwrap();
            assert!(matches!(r, VcpuResponse::Resumed), "{r:?}");
        }
    }
    assert_eq!(vmm.lock().unwrap().instance_info().state, VmState::Paused);

    let res = act(&vmm, VmmAction::ResetToMark(ResetParams::default()));
    let after = read_marker(&vmm, at);
    let rewritten = after != MARKER;
    let resume_blocked = act(&vmm, VmmAction::Resume).is_err();

    // Intended: with a vCPU running the reset is refused before anything changes (R7),
    // so the write is still there and the VM is not left needing another reset.
    let mut bad = Vec::new();
    if rewritten {
        bad.push("guest memory was rewritten under a running vCPU");
    }
    if resume_blocked {
        bad.push("the VM is left partly reset (Resume refused)");
    }
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert!(
        bad.is_empty() && res.is_err(),
        "reset result {res:?}; {bad:?}"
    );
}
