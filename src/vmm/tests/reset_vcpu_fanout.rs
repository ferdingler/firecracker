// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro, reset-mark-transactions g8 (c11/c12): a pause or resume
//! fan-out that fails after some vCPUs already acted leaves
//! `instance_info.state` out of step with the vCPU threads, and a later
//! reset or mark is accepted on that stale state (R7).
//!
//! One vCPU thread is stopped from outside with ptrace (a host-side stall
//! longer than `RECV_TIMEOUT_SEC`, 30 s: a descheduled thread, a debugger, a
//! frozen cgroup). `pause_vcpus`/`resume_vcpus` then time out on that vCPU
//! although the other vCPU already acted.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]
#![cfg(target_arch = "aarch64")]

use std::sync::{Arc, Mutex};

use vmm::EventManager;
use vmm::FcExitCode;
use vmm::Vmm;
use vmm::builder::build_microvm_for_boot;
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::{InstanceInfo, VmState};
use vmm::vmm_config::machine_config::MachineConfig;
use vmm::vmm_config::snapshot::{MarkParams, ResetParams};

fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) -> Result<VmmData, String> {
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();
    controller
        .handle_request(action, &mut event_manager)
        .map_err(|e| format!("{e:?}"))
}

fn state(vmm: &Arc<Mutex<Vmm>>) -> VmState {
    vmm.lock().unwrap().instance_info().state
}

/// A two-vCPU microVM with dirty page tracking, started.
fn two_vcpu_vmm() -> (Arc<Mutex<Vmm>>, EventManager) {
    let mut event_manager = EventManager::new().unwrap();
    let boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let machine = MachineConfig {
        vcpu_count: 2,
        track_dirty_pages: true,
        ..MachineConfig::default()
    };
    let resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(machine)
        .into();
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut event_manager,
        &get_empty_filters(),
    )
    .unwrap();
    vmm.lock().unwrap().resume_vm().unwrap();
    (vmm, event_manager)
}

/// The kernel thread ids of the vCPU threads, in vCPU order.
fn vcpu_tids() -> Vec<i32> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc/self/task").unwrap() {
        let entry = entry.unwrap();
        let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap();
        if let Some(idx) = comm.trim().strip_prefix("fc_vcpu ") {
            let tid: i32 = entry.file_name().to_str().unwrap().parse().unwrap();
            found.push((idx.parse::<usize>().unwrap(), tid));
        }
    }
    found.sort_unstable();
    found.into_iter().map(|(_, tid)| tid).collect()
}

/// Scheduler state letter of a thread (R running, S sleeping, t traced stop).
fn thread_state(tid: i32) -> char {
    let stat = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")).unwrap();
    let after = &stat[stat.rfind(')').unwrap() + 2..];
    after.chars().next().unwrap()
}

/// A helper process that holds one thread of this process stopped with
/// ptrace until it is dropped (killing the helper detaches the thread).
struct Stall {
    helper: i32,
}

impl Stall {
    fn new(tid: i32) -> Self {
        let mut fds = [0i32; 2];
        // SAFETY: plain syscalls; the child only calls async-signal-safe functions.
        unsafe {
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                let ok = libc::ptrace(libc::PTRACE_SEIZE, tid, 0, 0) == 0
                    && libc::ptrace(libc::PTRACE_INTERRUPT, tid, 0, 0) == 0
                    && libc::waitpid(tid, std::ptr::null_mut(), libc::__WALL) == tid;
                let byte = [u8::from(ok)];
                libc::write(fds[1], byte.as_ptr().cast(), 1);
                loop {
                    libc::pause();
                }
            }
            let mut byte = [0u8];
            assert_eq!(libc::read(fds[0], byte.as_mut_ptr().cast(), 1), 1);
            assert_eq!(byte[0], 1, "helper could not ptrace the vCPU thread");
            Stall { helper: pid }
        }
    }
}

impl Drop for Stall {
    fn drop(&mut self) {
        // SAFETY: kills and reaps our own child.
        unsafe {
            libc::kill(self.helper, libc::SIGKILL);
            libc::waitpid(self.helper, std::ptr::null_mut(), 0);
        }
    }
}

/// vCPU 1 does not answer a resume within the timeout while vCPU 0 resumed.
/// `resume_vm` fails and `instance_info.state` stays `Paused`, so a reset and
/// a mark are not refused as "VM must be paused" even though vCPU 0 runs the
/// guest. Intended (R7): both are refused because a vCPU is not parked, and
/// the VM state does not claim "paused" while a vCPU runs.
#[test]
fn test_failed_resume_fanout_keeps_paused_state_with_running_vcpu() {
    let (vmm, _evmgr) = two_vcpu_vmm();
    let tids = vcpu_tids();
    assert_eq!(tids.len(), 2, "vCPU threads: {tids:?}");

    act(&vmm, VmmAction::Pause).unwrap();
    act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap();
    assert_eq!(state(&vmm), VmState::Paused);
    assert_ne!(thread_state(tids[0]), 'R', "vCPU 0 should be parked");

    let stall = Stall::new(tids[1]);
    let resume = act(&vmm, VmmAction::Resume);
    assert!(resume.is_err(), "resume must fail with a stalled vCPU");

    // vCPU 0 acted on the resume and is running guest code.
    let mut running = false;
    for _ in 0..50 {
        if thread_state(tids[0]) == 'R' {
            running = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let st = state(&vmm);
    eprintln!("after failed resume: state {st:?}, vCPU 0 running {running}");

    // A reset or mark on this state (the vCPU 1 thread is still stalled, vCPU 0 runs).
    let reset = act(&vmm, VmmAction::ResetToMark(ResetParams::default()));
    eprintln!("reset result: {reset:?}");
    let mark = act(&vmm, VmmAction::MarkResetPoint(MarkParams::default()));
    eprintln!("mark result: {mark:?}");
    eprintln!("vCPU 0 state after: {}", thread_state(tids[0]));

    drop(stall);
    let _ = act(&vmm, VmmAction::Pause);
    vmm.lock().unwrap().stop(FcExitCode::Ok);

    assert!(
        !(running && st == VmState::Paused),
        "resume failed part way: state is {st:?} but vCPU 0 runs the guest"
    );
    assert!(reset.is_err() && mark.is_err(), "{reset:?} {mark:?}");
}

/// vCPU 1 does not answer a pause within the timeout while vCPU 0 parked.
/// `pause_vm` fails and `instance_info.state` stays `Running`, although
/// vCPU 0 is parked and the pause is still queued for vCPU 1. The VM stays
/// `Running` (it is not fully paused) and the vCPUs are not all known paused,
/// so a reset or mark is refused.
#[test]
fn test_failed_pause_fanout_keeps_running_state_with_parked_vcpu() {
    let (vmm, _evmgr) = two_vcpu_vmm();
    let tids = vcpu_tids();
    assert_eq!(tids.len(), 2, "vCPU threads: {tids:?}");
    std::thread::sleep(std::time::Duration::from_millis(100));

    let stall = Stall::new(tids[1]);
    let pause = act(&vmm, VmmAction::Pause);
    assert!(pause.is_err(), "pause must fail with a stalled vCPU");
    std::thread::sleep(std::time::Duration::from_millis(200));
    let st = state(&vmm);
    let vcpu0 = thread_state(tids[0]);
    eprintln!("after failed pause: state {st:?}, vCPU 0 thread state {vcpu0}");

    let all_paused = vmm.lock().unwrap().vm.as_kvm().unwrap().all_vcpus_paused();
    let reset = act(&vmm, VmmAction::ResetToMark(ResetParams::default()));
    let mark = act(&vmm, VmmAction::MarkResetPoint(MarkParams::default()));
    drop(stall);
    let _ = act(&vmm, VmmAction::Pause);
    vmm.lock().unwrap().stop(FcExitCode::Ok);

    assert_eq!(st, VmState::Running);
    assert!(!all_paused, "not every vCPU is known paused");
    assert!(reset.is_err() && mark.is_err(), "{reset:?} {mark:?}");
}
