// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro overlay-block-io-worker g6 (cex-6): a guest-triggered device
//! reset (the guest writes 0 to the MMIO status register, which calls
//! `VirtioDevice::reset`) on a THREADED drive (num_queues set) waits for the I/O in flight. When that wait fails,
//! the VMM must not panic: the guest controls when a reset happens.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use std::fs;
use std::os::fd::AsRawFd;
use std::panic::{AssertUnwindSafe, catch_unwind};

use std::sync::Arc;
use std::time::Duration;

use common::Driver;
use vmm::devices::virtio::block::virtio::VirtioBlock;
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::block::virtio::test_utils::{default_config, set_queue};
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::test_utils::{default_interrupt, default_mem};
use vmm_sys_util::tempfile::TempFile;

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
fn test_guest_reset_of_threaded_drive_with_failing_drain_does_not_panic() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let disk = TempFile::new().unwrap();
    disk.as_file().set_len(64 * 1024).unwrap();
    let mut config = default_config(
        disk.as_path().to_str().unwrap().to_string(),
        FileEngineType::Async,
    );
    config.num_queues = std::num::NonZeroU16::new(1);
    let mut block = VirtioBlock::new(config).unwrap();
    block.spawn_worker(Arc::new(vec![])).unwrap();
    set_queue(&mut block, 0, driver.vq.create_queue());
    block.set_acked_features(block.avail_features());
    block.activate(mem.clone(), default_interrupt()).unwrap();

    // The guest has a read in flight; its submission fails on the worker
    // thread (which only logs it), so the request stays pending.
    driver.submit(false, 0, 4096);
    break_ring_fd();
    block.kick();
    std::thread::sleep(Duration::from_millis(300));

    // The guest resets the device (MMIO status write of 0).
    let outcome = catch_unwind(AssertUnwindSafe(|| block.reset()));
    assert!(
        outcome.is_ok(),
        "a guest-triggered reset of a threaded drive panicked the VMM because waiting for the I/O in flight failed"
    );
}
