// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Regression test: `Vmm::pause_vm`
//! returns early with `?` when `pause_vcpus` fails after some vCPUs answered `Paused`. It
//! neither parks the rest nor undoes the pause, so the VM reports Running while vCPU 0 is
//! parked (`resume_vm` re-pauses on failure; `pause_vm` has no such undo).
//!
//! Front door: `VmmAction::Pause` on a running two-vCPU microVM (real KVM vCPU threads).
//! vCPU 1 is stalled in a signal handler longer than `RECV_TIMEOUT_SEC`.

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
use vmm::{EventManager, FcExitCode, Vmm};

/// How long the vCPU 1 thread stays inside the signal handler.
const STALL_SECS: u32 = 34;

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

/// A pause that fails part way must leave the VM in a consistent state: either every vCPU
/// runs and the state is Running, or the state is Paused. A vCPU 0 parked while the VM
/// reports Running is the bad outcome (R7: the recorded state matches the vCPUs).
#[test]
fn test_failed_pause_does_not_leave_vcpu_parked_while_running() {
    let (vmm, _evmgr) = two_vcpu_vmm();
    assert_eq!(state(&vmm), VmState::Running);

    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = stall as extern "C" fn(libc::c_int) as usize;
        assert_eq!(libc::sigaction(libc::SIGUSR2, &sa, std::ptr::null_mut()), 0);
        assert_eq!(
            libc::syscall(libc::SYS_tgkill, libc::getpid(), vcpu_tid(1), libc::SIGUSR2),
            0
        );
    }
    let stalled_at = Instant::now();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        ENTERED.load(Ordering::SeqCst),
        "setup: stall handler did not run"
    );

    let pause = act(&vmm, VmmAction::Pause);
    assert!(pause.is_err(), "setup: pause should time out ({pause:?})");

    let after = state(&vmm);
    let paused: Vec<bool> = {
        let guard = vmm.lock().unwrap();
        let kvm = guard.vm.as_kvm().unwrap();
        kvm.vcpus_handles().iter().map(|h| h.is_paused()).collect()
    };

    // Let the stalled vCPU finish before tearing down.
    std::thread::sleep(
        Duration::from_secs(u64::from(STALL_SECS) + 2).saturating_sub(stalled_at.elapsed()),
    );
    vmm.lock().unwrap().stop(FcExitCode::Ok);

    assert!(
        !(after == VmState::Running && paused[0]),
        "failed pause left vCPU 0 parked while the VM reports {after:?} (vCPU paused flags {paused:?})"
    );
}
