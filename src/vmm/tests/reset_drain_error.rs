// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro device-reset-vs-live-io g4 (cex4): a guest-triggered device
//! reset (the guest writes 0 to the MMIO status register, which calls
//! `VirtioDevice::reset`) waits for the I/O in flight. When that wait fails,
//! the VMM must not panic: the guest controls when a reset happens.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use std::fs;
use std::os::fd::AsRawFd;
use std::panic::{AssertUnwindSafe, catch_unwind};

use common::{Driver, active_drive};
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::test_utils::default_mem;

/// Make the process's io_uring file descriptor refuse `io_uring_enter`, the
/// way a failing syscall would (EBUSY, EAGAIN and ENOMEM are all possible
/// from `io_uring_enter` on a real host), by replacing it with /dev/null.
/// The ring's mmap'd queues stay valid, so requests can still be queued.
fn break_ring_fd() {
    let null = fs::File::open("/dev/null").unwrap();
    let mut broken = 0;
    for entry in fs::read_dir("/proc/self/fd").unwrap() {
        let entry = entry.unwrap();
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if target.to_string_lossy().contains("io_uring") {
            let fd: i32 = entry.file_name().to_string_lossy().parse().unwrap();
            // SAFETY: dup2 onto an fd this process owns; the ring keeps using the number.
            assert!(unsafe { libc::dup2(null.as_raw_fd(), fd) } >= 0);
            broken += 1;
        }
    }
    assert_eq!(broken, 1, "expected exactly one io_uring fd");
}

#[test]
fn test_guest_reset_with_failing_drain_does_not_panic() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let (_disk, mut block) = active_drive(
        FileEngineType::Async,
        &mem,
        &driver,
        &vec![7u8; 64 * 1024],
        false,
    );

    // The guest has a read in flight ...
    driver.submit(false, 0, 4096);
    // ... whose submission fails (the kick only logs it), so the request stays queued.
    break_ring_fd();
    block.process_virtio_queues().unwrap();

    // The guest resets the device (MMIO status write of 0).
    let outcome = catch_unwind(AssertUnwindSafe(|| block.reset()));
    assert!(
        outcome.is_ok(),
        "a guest-triggered device reset panicked the VMM because waiting for the I/O in flight failed"
    );
}
