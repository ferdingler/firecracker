// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Regression test: the GDB target's
//! `pause_vcpu` reads the vCPU's unsolicited `Exited` reply (any sequence number is accepted for
//! `Exited`) and drops it instead of keeping the exit code. The thread answers the queued
//! `Pause` with a second `Exited` only later. If the Vmm exit handler runs in between, it finds
//! no recorded code and no queued reply and stops the VM with `Ok` although the vCPU failed.
//!
//! Front door: a real microVM (KVM vCPU thread), the GDB target's `pause_vcpu` (the call the
//! GDB stub makes on a stop request) and the Vmm's own exit-event handler run by the
//! `EventManager`. The window between "gdb read the reply" and "the thread answered Pause" is
//! a few microseconds in production; the test widens it by stalling the already-exited vCPU
//! thread in a signal handler (the same kind of stall as a descheduled thread).

#![cfg(all(feature = "gdb", target_arch = "aarch64"))]
#![allow(clippy::tests_outside_test_module, clippy::undocumented_unsafe_blocks)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

use vmm::builder::build_microvm_for_boot;
use vmm::gdb::target::{FirecrackerTarget, vcpuid_to_tid};
use vmm::resources::VmResources;
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::InstanceInfo;
use vmm::vmm_config::machine_config::MachineConfig;
use vmm::vstate::memory::{Bytes, GuestAddress};
use vmm::{EventManager, FcExitCode};

/// Guest entry stub: `mov x1, #0x1000; ldp x2, x3, [x1]`. The load-pair has no instruction
/// syndrome, so with `KVM_CAP_ARM_NISV_TO_USER` enabled (see below) KVM_RUN returns
/// `KVM_EXIT_ARM_NISV`, which the vCPU loop treats as an unhandled exit: the vCPU thread exits
/// with `GenericError`.
const STUB: [u32; 2] = [0xD282_0001, 0xA940_8C22];
/// Where the test kernel (`test_pe.bin`, DRAM start + 2.5 MiB) is loaded.
const ENTRY: u64 = 0x8028_0000;

vmm_sys_util::ioctl_iow_nr!(
    KVM_ENABLE_CAP,
    kvm_bindings::KVMIO,
    0xa3,
    kvm_bindings::kvm_enable_cap
);

static ENTERED: AtomicBool = AtomicBool::new(false);

extern "C" fn stall(_: libc::c_int) {
    ENTERED.store(true, Ordering::SeqCst);
    let mut ts = libc::timespec {
        tv_sec: 4,
        tv_nsec: 0,
    };
    // nanosleep is async-signal-safe; sleep again for the rest if interrupted.
    unsafe { while libc::nanosleep(&ts, &mut ts) != 0 {} }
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

/// A vCPU fails (GenericError). GDB's stop request (`pause_vcpu`) reads its `Exited` reply.
/// The Vmm exit handler must still stop the VM with the failing code, not `Ok`.
#[test]
fn test_gdb_pause_of_failed_vcpu_keeps_exit_code() {
    let mut event_manager = EventManager::new().unwrap();
    let boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let cfg = MachineConfig {
        vcpu_count: 1,
        track_dirty_pages: true,
        ..MachineConfig::default()
    };
    let resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(cfg)
        .into();
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut event_manager,
        &get_empty_filters(),
    )
    .unwrap();

    {
        let v = vmm.lock().unwrap();
        let mem = v.vm.as_kvm().unwrap().guest_memory().clone();
        for (i, insn) in STUB.iter().enumerate() {
            mem.write_obj(*insn, GuestAddress(ENTRY + 4 * i as u64))
                .unwrap();
        }
    }

    let (_tx, rx) = channel::<usize>();
    let mut target = FirecrackerTarget::new(vmm.clone(), rx, GuestAddress(ENTRY));
    let tid = vcpuid_to_tid(0).unwrap();
    // Host KVM configuration under which the guest's no-syndrome access is an unhandled exit.
    {
        use std::os::fd::AsRawFd;
        let v = vmm.lock().unwrap();
        let fd = v.vm.as_kvm().unwrap().fd().as_raw_fd();
        let cap = kvm_bindings::kvm_enable_cap {
            cap: kvm_bindings::KVM_CAP_ARM_NISV_TO_USER,
            ..Default::default()
        };
        let rc = unsafe { libc::ioctl(fd, KVM_ENABLE_CAP() as _, &cap) };
        assert_eq!(
            rc,
            0,
            "setup: KVM_ENABLE_CAP: {}",
            std::io::Error::last_os_error()
        );
    }
    // The GDB target starts with vCPU 0 paused at the entry point; GDB's `continue` resumes it.
    target.resume_vcpu(tid).unwrap();

    // The guest runs the stub; the vCPU thread exits with GenericError, signals the exit
    // event and now waits for `Finish`. The Vmm exit handler has not run yet (this thread
    // is the event loop).
    thread::sleep(Duration::from_millis(700));

    // Stall the exited vCPU thread (it is blocked waiting for an event) so that it cannot
    // answer the Pause that GDB sends next.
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
    thread::sleep(Duration::from_millis(300));
    assert!(ENTERED.load(Ordering::SeqCst), "setup: stall did not run");

    // GDB asks to stop the vCPU. The stalled thread does not answer yet, so the reply read
    // here is the unsolicited Exited the thread sent before.
    let paused = target.pause_vcpu(tid);
    println!("pause_vcpu -> {paused:?}");

    // The Vmm exit handler runs now (the event loop gets the vCPU exit event).
    event_manager.run_with_timeout(500).unwrap();
    let code = vmm.lock().unwrap().shutdown_exit_code();
    println!("shutdown_exit_code -> {code:?}");
    // Let the thread finish before the process ends.
    thread::sleep(Duration::from_secs(4));
    assert_eq!(
        code,
        Some(FcExitCode::GenericError),
        "the vCPU exited with GenericError but the VM was stopped with {code:?} \
         (pause_vcpu returned {paused:?})"
    );
}
