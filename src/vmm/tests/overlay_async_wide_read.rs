// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Async engine + overlay: a guest read that spans more overlay/backing runs
//! than the io_uring has entries (`IO_URING_NUM_ENTRIES` = 128) must complete.
//! `push_read` throttles such a read even on an empty ring (`num_ops + parts >
//! 128`), and the worker only retries a throttled queue on an io_uring
//! completion event, which never comes when nothing is in flight. The guest's
//! read is then never answered and the drive stops serving requests.
//!
//! The guest builds the layout with ordinary 4 KiB writes to every other chunk
//! (each lands in the overlay), then issues one read over the whole span.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use std::thread;
use std::time::{Duration, Instant};

use common::{Driver, active_drive, mark};
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::generated::virtio_blk::VIRTIO_BLK_T_IN;
use vmm::devices::virtio::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use vmm::test_utils::single_region_mem;
use vmm::vstate::memory::{Bytes, GuestAddress};

const CHUNK: usize = 4096;
/// Overlay chunks written: 70 overlay runs separated by 69 backing runs.
const WRITTEN: usize = 70;
const SPAN_CHUNKS: usize = 2 * WRITTEN - 1;
const DISK: usize = 2 * 1024 * 1024;

const HEADER: u64 = 0x1000;
const STATUS: u64 = 0x3000;
const DATA: u64 = 0x10000;

#[test]
fn test_async_read_spanning_many_overlay_runs_completes() {
    let mem = single_region_mem(4 * 1024 * 1024);
    let mut driver = Driver::new(&mem);
    let base: Vec<u8> = (0..DISK).map(|i| (i * 7 % 251) as u8).collect();
    let (_disk, mut block) = active_drive(FileEngineType::Async, &mem, &driver, &base, false);
    let _state = mark(&mut block, &mut driver);

    // Guest writes every other chunk: each goes to the overlay.
    let mut expect = base.clone();
    for i in 0..WRITTEN {
        let off = 2 * i * CHUNK;
        let data = vec![0xa5u8; CHUNK];
        driver.write(&mut block, off, &data);
        expect[off..off + CHUNK].copy_from_slice(&data);
    }

    // One read over the whole span: 139 runs.
    let len = SPAN_CHUNKS * CHUNK;
    mem.write_slice(&vec![0x5a; len], GuestAddress(DATA))
        .unwrap();
    mem.write_obj(VIRTIO_BLK_T_IN, GuestAddress(HEADER))
        .unwrap();
    mem.write_obj(0u32, GuestAddress(HEADER + 4)).unwrap();
    mem.write_obj(0u64, GuestAddress(HEADER + 8)).unwrap();
    mem.write_obj(0xffu8, GuestAddress(STATUS)).unwrap();
    driver.vq.dtable[0].set(HEADER, 16, VIRTQ_DESC_F_NEXT, 1);
    driver.vq.dtable[1].set(DATA, len as u32, VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE, 2);
    driver.vq.dtable[2].set(STATUS, 1, VIRTQ_DESC_F_WRITE, 0);
    let slot = usize::from(driver.issued % common::QSIZE);
    driver.vq.avail.ring[slot].set(0);
    driver.issued = driver.issued.wrapping_add(1);
    driver.vq.avail.idx.set(driver.issued);

    block.process_virtio_queues().unwrap();
    // The guest waits for the used entry; the host event loop would run
    // `process_async_completion_event` whenever the io_uring signals.
    let deadline = Instant::now() + Duration::from_secs(5);
    while driver.vq.used.idx.get() != driver.issued && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
        block.process_async_completion_event();
    }
    assert_eq!(
        driver.vq.used.idx.get(),
        driver.issued,
        "guest read of {SPAN_CHUNKS} chunks over {} runs was never completed (drive stalled)",
        2 * WRITTEN - 1
    );
    assert_eq!(mem.read_obj::<u8>(GuestAddress(STATUS)).unwrap(), 0);
    let mut got = vec![0u8; len];
    mem.read_slice(&mut got, GuestAddress(DATA)).unwrap();
    assert!(got == expect[..len], "read data wrong");
}
