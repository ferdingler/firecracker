// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Async engine + overlay: a guest read request whose data descriptor has
//! length 0 (accepted by `Request::parse`, 0 is a multiple of 512) takes the
//! split path of `push_read` with no runs. It submits no operation, yet the
//! request is reported as submitted, so it never completes: its descriptor
//! head is never put on the used ring.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use std::thread;
use std::time::Duration;

use common::{Driver, active_drive, mark};
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::test_utils::default_mem;

const DISK: usize = 64 * 1024;

#[test]
fn test_async_overlay_zero_length_read_completes() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let base: Vec<u8> = (0..DISK).map(|i| (i * 7 % 251) as u8).collect();
    let (_disk, mut block) = active_drive(FileEngineType::Async, &mem, &driver, &base, false);
    let _state = mark(&mut block, &mut driver);

    // A zero-length read at the start of the drive.
    driver.submit(false, 0, 0);
    block.process_virtio_queues().unwrap();
    for _ in 0..500 {
        if driver.vq.used.idx.get() == driver.issued {
            break;
        }
        thread::sleep(Duration::from_millis(1));
        block.process_async_completion_event();
    }
    assert_eq!(
        driver.vq.used.idx.get(),
        driver.issued,
        "zero-length read was never completed (used ring has {} of {} requests)",
        driver.vq.used.idx.get(),
        driver.issued
    );
}
