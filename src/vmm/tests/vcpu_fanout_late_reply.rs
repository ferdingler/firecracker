// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro (target vcpu-gic-fanout, group g1): a vCPU thread still stalled when the next
//! command is sent answers the earlier timed-out Pause after the next fan-out's discard of
//! stale replies. The next command (Resume) reads that late `Paused` as its own answer and
//! fails although every vCPU resumed.
//!
//! Front door: `VmmAction::Pause` / `VmmAction::Resume` on a running two-vCPU microVM
//! (real KVM vCPU threads). The stall is a signal handler that sleeps on the vCPU 0 thread
//! (a vCPU thread stalled for longer than 30 s, e.g. by the host scheduler or a SIGSTOP of
//! that thread under a debugger).

#![allow(clippy::tests_outside_test_module, clippy::undocumented_unsafe_blocks)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vmm::builder::build_microvm_for_boot;
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::{InstanceInfo, VmState};
use vmm::{EventManager, FcExitCode, RECV_TIMEOUT_SEC, Vmm};

/// How long the vCPU 0 thread stays inside the signal handler.
const STALL_SECS: u32 = 36;

static ENTERED: AtomicBool = AtomicBool::new(false);

extern "C" fn stall(_: libc::c_int) {
    ENTERED.store(true, Ordering::SeqCst);
    let mut ts = libc::timespec {
        tv_sec: libc::time_t::from(STALL_SECS.cast_signed()),
        tv_nsec: 0,
    };
    // nanosleep is async-signal-safe. The kick signal of a Pause interrupts it, so sleep
    // again for the remaining time until the whole stall has passed.
    unsafe { while libc::nanosleep(&ts, &mut ts) != 0 {} }
}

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

fn two_vcpu_vmm() -> (Arc<Mutex<Vmm>>, EventManager) {
    let mut event_manager = EventManager::new().unwrap();
    let boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(MockVmConfig::new().with_dirty_page_tracking().into())
        .into();
    resources.machine_config.vcpu_count = 2;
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

/// Thread id of the vCPU thread with the given index.
fn vcpu_tid(index: u8) -> libc::pid_t {
    let want = format!("fc_vcpu {index}");
    for entry in std::fs::read_dir("/proc/self/task").unwrap() {
        let path = entry.unwrap().path();
        let comm = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
        if comm.trim_end() == want {
            return path.file_name().unwrap().to_str().unwrap().parse().unwrap();
        }
    }
    panic!("no thread named {want}");
}

/// Pause times out against a stalled vCPU 0; the user immediately issues Resume while vCPU 0 is
/// still stalled. vCPU 0 then handles Pause and Resume in order and ends up running. The Resume
/// request must succeed (all vCPUs run) and the recorded state must be Running.
#[test]
fn test_resume_after_timed_out_pause_reads_its_own_reply() {
    let (vmm, _evmgr) = two_vcpu_vmm();
    assert_eq!(state(&vmm), VmState::Running);

    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = stall as extern "C" fn(libc::c_int) as usize;
        assert_eq!(libc::sigaction(libc::SIGUSR2, &sa, std::ptr::null_mut()), 0);
        let pid = libc::getpid();
        assert_eq!(
            libc::syscall(libc::SYS_tgkill, pid, vcpu_tid(0), libc::SIGUSR2),
            0
        );
    }
    let stalled_at = Instant::now();
    std::thread::sleep(Duration::from_millis(300));
    assert!(ENTERED.load(Ordering::SeqCst), "setup: stall did not run");

    // Pause times out: vCPU 0 is stalled, its Pause stays in its inbox. The failed pause then
    // resumes the vCPUs again, which times out on vCPU 0 too (its Resume also waits).
    // vCPU 0 wakes inside that resume's wait and answers the Pause (late, dropped: it is not
    // this request's) and then the Resume, so every vCPU runs again.
    let first = act(&vmm, VmmAction::Pause);
    assert!(first.is_err(), "setup: pause should time out ({first:?})");
    assert!(stalled_at.elapsed() >= RECV_TIMEOUT_SEC);
    // Let vCPU 0 finish both events.
    std::thread::sleep(Duration::from_secs(1));
    let after_pause = state(&vmm);

    // The next Pause and Resume each read their own reply, not a late one.
    let pause = act(&vmm, VmmAction::Pause);
    let paused = state(&vmm);
    let resume = act(&vmm, VmmAction::Resume);
    let after = state(&vmm);
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert_eq!(
        after_pause,
        VmState::Running,
        "a failed pause must leave the recorded state Running (every vCPU runs again)"
    );
    assert!(
        pause.is_ok() && paused == VmState::Paused,
        "Pause after the late replies failed: {pause:?}, VM state {paused:?}"
    );
    assert!(
        resume.is_ok() && after == VmState::Running,
        "Resume read a late reply of an earlier request as its answer: {resume:?}, VM state \
         {after:?}"
    );
}
