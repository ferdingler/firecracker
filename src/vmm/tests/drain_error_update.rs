// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro, target overlay-async-cow, group g3 (cex4): `update_disk_image`
//! on the Async engine drains the ring and, if the drain fails, only logs it.
//! `update_file` then replaces the ring with the request still on it, so the
//! guest's request never reaches the used ring (the guest hangs). A request
//! that was accepted from the guest must complete, or the update must fail.
//!
//! The drain failure is made by pointing the ring's fd at /dev/null, so
//! `io_uring_enter` fails (`EOPNOTSUPP`) as any non-EINTR submit error would.

#![allow(clippy::tests_outside_test_module)]

mod common;

use std::os::fd::AsRawFd;

use common::{Driver, active_drive};
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::test_utils::default_mem;
use vmm::vstate::memory::{Bytes, GuestAddress};
use vmm_sys_util::tempfile::TempFile;

const DISK: usize = 64 * 1024;
const DATA: u64 = 0x4000;

fn ring_fd() -> i32 {
    for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
        let entry = entry.unwrap();
        if let Ok(target) = std::fs::read_link(entry.path())
            && target.to_string_lossy().contains("io_uring")
        {
            return entry.file_name().to_string_lossy().parse().unwrap();
        }
    }
    panic!("no io_uring fd");
}

#[test]
fn test_patch_drive_with_failed_drain_keeps_request() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let base = vec![0x11_u8; DISK];
    let (_disk, mut block) = active_drive(FileEngineType::Async, &mem, &driver, &base, false);

    // Make io_uring_enter on the ring fail.
    let null = std::fs::File::open("/dev/null").unwrap();
    // SAFETY: dup2 onto the ring's fd, both valid.
    assert!(unsafe { libc::dup2(null.as_raw_fd(), ring_fd()) } >= 0);

    // The guest submits a write; it sits on the ring, never submitted.
    mem.write_slice(&[0xee_u8; 4096], GuestAddress(DATA))
        .unwrap();
    driver.submit(true, 0, 4096);
    block.process_virtio_queues().unwrap();
    assert_eq!(driver.vq.used.idx.get(), 0);

    // PATCH /drives with a new image of the same size.
    let replacement = TempFile::new().unwrap();
    replacement.as_file().set_len(DISK as u64).unwrap();
    let res = block.update_disk_image(replacement.as_path().to_str().unwrap().to_string());

    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(1));
        block.process_async_completion_event();
    }
    // The update succeeded, so the accepted request must have been completed.
    assert!(
        res.is_err() || driver.vq.used.idx.get() == driver.issued,
        "update_disk_image returned Ok but the guest's write (avail idx {}) never reached \
         the used ring (used idx {}): the request was dropped with the old ring",
        driver.issued,
        driver.vq.used.idx.get()
    );
}
