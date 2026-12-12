// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro overlay-block-io-worker g5 (cex-5): a guest-triggered device
//! reset of a drive with worker threads (`Threaded`: a drive configured with
//! `num_queues`, which the builder gives worker threads) waits for the reads in flight with
//! `BlockResources::reset` -> `drain(true)`. That wait drops each completion
//! without marking the guest pages the read wrote as dirty (the Inline path
//! uses `drain_for_reset(mem)`, which does). A later diff snapshot (or any
//! dirty-bitmap based restore) then misses pages whose contents changed.
//!
//! To have a read in flight when the reset request reaches the worker, the
//! guest makes a read and a GET_ID request available in one batch. The worker
//! queues the read on the io_uring ring, completes GET_ID at once and raises the
//! used-buffer interrupt, where the test stalls it; it submits the read only
//! after the interrupt returns. The reset request is sent during the stall, so
//! it is ready before the read's completion and the worker handles it first:
//! the read is in flight at the reset, as it is in a real VM whose disk is slow.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::Driver;
use vmm::devices::virtio::block::virtio::VirtioBlock;
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::block::virtio::test_utils::{default_config, set_queue};
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::generated::virtio_blk::VIRTIO_BLK_T_GET_ID;
use vmm::devices::virtio::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use vmm::devices::virtio::transport::{VirtioInterrupt, VirtioInterruptType};
use vmm::test_utils::single_region_mem_dirty_tracking;
use vmm::vstate::interrupts::InterruptError;
use vmm::vstate::memory::{Bytes, GuestAddress, GuestMemoryExtension};
use vmm_sys_util::tempfile::TempFile;

/// The driver's data buffer (tests/common/mod.rs `DATA`).
const DATA: u64 = 0x4000;
/// The GET_ID request's header, ID buffer and status, on another page.
const ID_HEADER: u64 = 0x2000;
const ID_DATA: u64 = 0x2100;
const ID_STATUS: u64 = 0x2200;

/// An interrupt that stalls its caller (the block worker thread) once.
#[derive(Debug)]
struct GateIrq {
    status: Arc<AtomicU32>,
    used: AtomicBool,
    entered: Mutex<Sender<()>>,
    release: Mutex<Receiver<()>>,
}

impl VirtioInterrupt for GateIrq {
    fn trigger(&self, _: VirtioInterruptType) -> Result<(), InterruptError> {
        if !self.used.swap(true, Ordering::SeqCst) {
            let _ = self.entered.lock().unwrap().send(());
            let _ = self.release.lock().unwrap().recv();
        }
        Ok(())
    }

    fn status(&self) -> Arc<AtomicU32> {
        self.status.clone()
    }
}

#[test]
fn test_threaded_reset_marks_pages_read_in_flight_dirty() {
    let mem = single_region_mem_dirty_tracking(0x10000);
    let mut driver = Driver::new(&mem);

    // A drive with a worker thread, as the VMM builder makes it.
    let disk = TempFile::new().unwrap();
    disk.as_file().set_len(64 * 1024).unwrap();
    std::os::unix::fs::FileExt::write_all_at(disk.as_file(), &[7u8; 4096], 0).unwrap();
    let mut config = default_config(
        disk.as_path().to_str().unwrap().to_string(),
        FileEngineType::Async,
    );
    // A set `num_queues` is what gives a drive worker threads
    // (`Block::spawn_worker`).
    config.num_queues = std::num::NonZeroU16::new(1);
    let mut block = VirtioBlock::new(config).unwrap();
    set_queue(&mut block, 0, driver.vq.create_queue());
    block.set_acked_features(block.avail_features());
    block.spawn_worker(Arc::new(vec![])).unwrap();
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let irq = Arc::new(GateIrq {
        status: Arc::new(AtomicU32::new(0)),
        used: AtomicBool::new(false),
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    });
    block.activate(mem.clone(), irq).unwrap();

    // The guest makes a read of the first page (chain 0) and a GET_ID
    // (chain 3) available together.
    driver.submit(false, 0, 4096);
    mem.write_obj(VIRTIO_BLK_T_GET_ID, GuestAddress(ID_HEADER))
        .unwrap();
    mem.write_obj(0u32, GuestAddress(ID_HEADER + 4)).unwrap();
    mem.write_obj(0u64, GuestAddress(ID_HEADER + 8)).unwrap();
    driver.vq.dtable[3].set(ID_HEADER, 16, VIRTQ_DESC_F_NEXT, 4);
    driver.vq.dtable[4].set(ID_DATA, 20, VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE, 5);
    driver.vq.dtable[5].set(ID_STATUS, 1, VIRTQ_DESC_F_WRITE, 0);
    driver.vq.avail.ring[1].set(3);
    driver.vq.avail.idx.set(2);
    let _ = mem.take_dirty();
    block.queue_event(0).unwrap().write(1).unwrap();

    // The worker has queued the read, completed GET_ID and is stalled in its
    // interrupt, before it submits the read.
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the worker never raised the interrupt for GET_ID");
    let releaser = thread::spawn(move || {
        // Let the reset request reach the worker first.
        thread::sleep(Duration::from_millis(500));
        release_tx.send(()).unwrap();
    });

    // The guest resets the device (MMIO status write of 0); the reset waits
    // for the read in flight.
    assert!(block.reset());
    releaser.join().unwrap();

    // The read was not completed to the guest (no used entry) ...
    assert_eq!(
        driver.vq.used.idx.get(),
        1,
        "the read completed before the reset; the test did not reach the state"
    );
    // ... but it did write the guest's page ...
    let mut buf = vec![0u8; 4096];
    mem.read_slice(&mut buf, GuestAddress(DATA)).unwrap();
    assert_eq!(buf, vec![7u8; 4096], "the read in flight did not run");

    // ... so the page must be in the dirty bitmap.
    let dirty = mem.take_dirty();
    let page_idx = (DATA / 4096) as usize;
    assert!(
        dirty[0][page_idx / 64] >> (page_idx % 64) & 1 == 1,
        "guest page 0x{DATA:x} was written by a read that a threaded-drive reset waited for, \
         but it is not in the dirty bitmap (a diff snapshot would omit it)"
    );
}
