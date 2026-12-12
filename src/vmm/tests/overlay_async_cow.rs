// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Async engine + overlay: a partial write that overlaps a whole-chunk write
//! still in flight skips the copy-up of the chunk (`prepare_write` sees the
//! chunk in `pending`). If the whole-chunk write then fails, the partial write
//! marks the chunk dirty anyway, and the guest reads the bytes the partial
//! write did not touch from the overlay file, not from the backing file.
//!
//! The failing write is made through the device's real path: the process's
//! RLIMIT_FSIZE is set just past the first 1 KiB of the chunk in the overlay
//! file, so io_uring completes the 4 KiB write short (1 KiB), which the
//! engine treats as failed. The 512 B write fits under the limit.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use std::thread;
use std::time::Duration;

use common::{Driver, QSIZE, active_drive, mark};
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::generated::virtio_blk::VIRTIO_BLK_T_OUT;
use vmm::devices::virtio::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use vmm::devices::virtio::test_utils::default_mem;
use vmm::vstate::memory::{Bytes, GuestAddress};

const DISK: usize = 64 * 1024;
const CHUNK: usize = 4096;

fn base_pattern() -> Vec<u8> {
    (0..DISK).map(|i| (i * 7 % 251) as u8).collect()
}

#[test]
fn test_async_partial_write_over_failed_whole_chunk_write() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let base = base_pattern();
    let (_disk, mut block) = active_drive(FileEngineType::Async, &mem, &driver, &base, false);
    let _state = mark(&mut block, &mut driver);

    // Two chains on the queue: W1 (descriptors 0-2) writes the whole of chunk 1,
    // W2 (descriptors 3-5) writes its first 512 bytes. Distinct buffers.
    let chunk_off = CHUNK as u64;
    let w1 = [(0x1000u64, 0x3000u64, 0x4000u64), (0x1100, 0x3001, 0x5000)];
    mem.write_slice(&vec![0xa1; CHUNK], GuestAddress(w1[0].2))
        .unwrap();
    mem.write_slice(&vec![0xb2; 512], GuestAddress(w1[1].2))
        .unwrap();
    for (i, &(hdr, status, data)) in w1.iter().enumerate() {
        let len: u32 = if i == 0 { CHUNK as u32 } else { 512 };
        mem.write_obj(VIRTIO_BLK_T_OUT, GuestAddress(hdr)).unwrap();
        mem.write_obj(0u32, GuestAddress(hdr + 4)).unwrap();
        mem.write_obj(chunk_off / 512, GuestAddress(hdr + 8))
            .unwrap();
        mem.write_obj(0xffu8, GuestAddress(status)).unwrap();
        let d = i as u16 * 3;
        driver.vq.dtable[usize::from(d)].set(hdr, 16, VIRTQ_DESC_F_NEXT, d + 1);
        driver.vq.dtable[usize::from(d) + 1].set(data, len, VIRTQ_DESC_F_NEXT, d + 2);
        driver.vq.dtable[usize::from(d) + 2].set(status, 1, VIRTQ_DESC_F_WRITE, 0);
        driver.vq.avail.ring[i].set(d);
    }
    const { assert!(QSIZE >= 6) };
    driver.vq.avail.idx.set(2);

    // Past this size in the overlay file a write is cut short.
    // SAFETY: plain libc calls; this test binary runs only this test.
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let lim = libc::rlimit {
            rlim_cur: chunk_off + 1024,
            rlim_max: libc::RLIM_INFINITY,
        };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &lim), 0);
    }

    block.process_virtio_queues().unwrap();
    // Let the kernel run both writes under the limit, then lift it before
    // the completions are taken: the copy-up that settles the chunk writes
    // past it.
    thread::sleep(Duration::from_millis(200));
    // Lift the limit.
    // SAFETY: as above.
    unsafe {
        let lim = libc::rlimit {
            rlim_cur: libc::RLIM_INFINITY,
            rlim_max: libc::RLIM_INFINITY,
        };
        libc::setrlimit(libc::RLIMIT_FSIZE, &lim);
    }

    for _ in 0..2000 {
        if driver.vq.used.idx.get() == 2 {
            break;
        }
        thread::sleep(Duration::from_millis(1));
        block.process_async_completion_event();
    }
    assert_eq!(driver.vq.used.idx.get(), 2, "writes not completed");
    let status = |a: u64| mem.read_obj::<u8>(GuestAddress(a)).unwrap();
    eprintln!("W1 status {} W2 status {}", status(0x3000), status(0x3001));
    assert_ne!(status(0x3000), 0, "W1 should have failed (short write)");
    assert_eq!(status(0x3001), 0, "W2 should have succeeded");

    // Intended: only W2's 512 bytes changed; everything else in the drive,
    // the rest of chunk 1 included, reads as the backing file.
    let mut expect = base.clone();
    expect[CHUNK..CHUNK + 512].fill(0xb2);
    // The driver's own queue bookkeeping now sits at 2 requests issued.
    driver_sync(&mut driver, 2);
    let got = driver.read_all(&mut block, DISK);
    let first_bad = got.iter().zip(&expect).position(|(a, b)| a != b);
    assert_eq!(
        first_bad, None,
        "guest reads stale overlay bytes outside the partial write, first at {first_bad:?}"
    );
}

/// `Driver` counts its own requests; tell it two were issued by hand.
fn driver_sync(driver: &mut Driver, issued: u16) {
    driver.issued = issued;
}
