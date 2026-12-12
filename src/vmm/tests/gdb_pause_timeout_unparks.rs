// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Regression test: a gdb `pause_vcpu` of a vCPU the API already paused sent a second `Pause`,
//! which cleared `VcpuHandle.paused`. When that
//! reply is late (stalled vCPU thread, more than `RECV_TIMEOUT_SEC`), the handle stays
//! "not known paused" although the thread was parked the whole time. `MarkResetPoint`
//! then refuses with "not every vCPU is known to be paused", and stays refused although the
//! vCPU is responsive again.
//!
//! Front door: `VmmAction::Pause` / `MarkResetPoint` on a real two-vCPU microVM, and the
//! public `FirecrackerTarget::pause_vcpu` that the gdb event loop calls. The stall is a
//! signal handler that sleeps on the vCPU 1 thread.

#![cfg(all(feature = "gdb", target_arch = "aarch64"))]
#![allow(clippy::tests_outside_test_module, clippy::undocumented_unsafe_blocks)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vm_memory::GuestAddress;
use vmm::builder::build_microvm_for_boot;
use vmm::gdb::target::{FirecrackerTarget, vcpuid_to_tid};
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::{InstanceInfo, VmState};
use vmm::vmm_config::snapshot::MarkParams;
use vmm::{EventManager, FcExitCode, RECV_TIMEOUT_SEC, Vmm};

const STALL_SECS: u32 = 36;

static ENTERED: AtomicBool = AtomicBool::new(false);

extern "C" fn stall(_: libc::c_int) {
    ENTERED.store(true, Ordering::SeqCst);
    let mut ts = libc::timespec {
        tv_sec: libc::time_t::from(STALL_SECS.cast_signed()),
        tv_nsec: 0,
    };
    // The kick signal of a Pause interrupts nanosleep; sleep again for the rest.
    unsafe { while libc::nanosleep(&ts, &mut ts) != 0 {} }
}

fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) -> Result<VmmData, String> {
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();
    controller
        .handle_request(action, &mut event_manager)
        .map_err(|e| format!("{e:?}"))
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

#[test]
fn test_gdb_pause_timeout_keeps_parked_vcpu_known_paused() {
    let (vmm, _evmgr) = two_vcpu_vmm();
    act(&vmm, VmmAction::Pause).unwrap();
    assert_eq!(vmm.lock().unwrap().instance_info().state, VmState::Paused);

    // A gdb client attached: vCPU 1 (gdb thread 2) is not marked paused by gdb.
    let (_tx, rx) = channel();
    let mut target = FirecrackerTarget::new(vmm.clone(), rx, GuestAddress(0x8000_0000));

    // Stall the (parked) vCPU 1 thread.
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

    // gdb pauses vCPU 1, which is already parked: no `Pause` is sent (it would be answered
    // late and clear the handle's paused flag), so this returns at once.
    let res = target.pause_vcpu(vcpuid_to_tid(1).unwrap());
    assert!(res.is_ok(), "gdb pause of a parked vCPU failed: {res:?}");
    assert!(stalled_at.elapsed() < RECV_TIMEOUT_SEC);

    // The vCPU thread wakes up and is responsive again.
    std::thread::sleep(
        Duration::from_secs(u64::from(STALL_SECS) + 2).saturating_sub(stalled_at.elapsed()),
    );
    assert_eq!(vmm.lock().unwrap().instance_info().state, VmState::Paused);

    // Intended: both vCPUs were parked throughout, so marking the paused VM works.
    let mark = act(&vmm, VmmAction::MarkResetPoint(MarkParams::default()));
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert!(
        mark.is_ok(),
        "MarkResetPoint of a fully parked, paused VM was refused after a timed-out gdb \
         pause of an already paused vCPU: {mark:?}"
    );
}
