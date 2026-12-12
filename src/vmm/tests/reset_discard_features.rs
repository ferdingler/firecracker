// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-place reset of a block drive whose guest renegotiated features after
//! the mark: the live worker must honour the restored `acked_features`
//! (R4: virtio device state equals the state at the mark).

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use std::panic::{AssertUnwindSafe, catch_unwind};

use common::{Driver, mark, reset};
use vmm::devices::virtio::block::virtio::VirtioBlock;
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::block::virtio::test_utils::{default_config, set_queue};
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::generated::virtio_blk::VIRTIO_BLK_F_DISCARD;
use vmm::devices::virtio::test_utils::{default_interrupt, default_mem};
use vmm_sys_util::tempfile::TempFile;

const DISK: usize = 64 * 1024;
const DISCARD_BIT: u64 = 1u64 << VIRTIO_BLK_F_DISCARD;

/// A Sync drive with DISCARD offered, activated with `acked` features.
fn drive(
    mem: &vmm::vstate::memory::GuestMemoryMmap,
    driver: &Driver,
    acked_discard: bool,
) -> (TempFile, VirtioBlock) {
    let disk = TempFile::new().unwrap();
    disk.as_file().set_len(DISK as u64).unwrap();
    let mut config = default_config(
        disk.as_path().to_str().unwrap().to_string(),
        FileEngineType::Sync,
    );
    config.discard = true;
    let mut block = VirtioBlock::new(config).unwrap();
    set_queue(&mut block, 0, driver.vq.create_queue());
    let acked = if acked_discard {
        block.avail_features()
    } else {
        block.avail_features() & !DISCARD_BIT
    };
    block.set_acked_features(acked);
    block.activate(mem.clone(), default_interrupt()).unwrap();
    (disk, block)
}

/// The guest resets the device and re-activates it with DISCARD acked or not.
fn guest_renegotiate(
    block: &mut VirtioBlock,
    mem: &vmm::vstate::memory::GuestMemoryMmap,
    driver: &Driver,
    acked_discard: bool,
) {
    assert!(block.reset());
    set_queue(block, 0, driver.vq.create_queue());
    let acked = if acked_discard {
        block.avail_features()
    } else {
        block.avail_features() & !DISCARD_BIT
    };
    block.set_acked_features(acked);
    block.activate(mem.clone(), default_interrupt()).unwrap();
}

/// Whether a discard completes with VIRTIO_BLK_S_OK (the driver helper asserts it).
fn discard_ok(block: &mut VirtioBlock, driver: &mut Driver) -> bool {
    catch_unwind(AssertUnwindSafe(|| driver.discard(block, 4096, 4096))).is_ok()
}

/// DISCARD acked at the mark, the guest then reset the device and re-negotiated
/// without it. After a reset to the mark the restored `acked_features` has
/// DISCARD, so the drive must accept discards as it did at the mark.
#[test]
fn test_reset_restores_discard_acked_at_mark() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let (_disk, mut block) = drive(&mem, &driver, true);
    let state = mark(&mut block, &mut driver);
    assert!(
        discard_ok(&mut block, &mut driver),
        "discard fails at the mark"
    );

    guest_renegotiate(&mut block, &mem, &driver, false);
    driver.reset();
    assert!(
        !discard_ok(&mut block, &mut driver),
        "discard accepted without DISCARD"
    );

    reset(&mut block, &mut driver, &state);
    assert_ne!(
        block.acked_features() & DISCARD_BIT,
        0,
        "acked_features not restored"
    );
    assert!(
        discard_ok(&mut block, &mut driver),
        "after reset DISCARD is acked as at the mark, but the worker rejects discards"
    );
}

/// The reverse: DISCARD not acked at the mark, acked later. After the reset a
/// discard must be refused, as it was at the mark.
#[test]
fn test_reset_restores_no_discard_acked_at_mark() {
    let mem = default_mem();
    let mut driver = Driver::new(&mem);
    let (_disk, mut block) = drive(&mem, &driver, false);
    let state = mark(&mut block, &mut driver);
    assert!(
        !discard_ok(&mut block, &mut driver),
        "discard accepted at the mark"
    );

    guest_renegotiate(&mut block, &mem, &driver, true);
    driver.reset();

    reset(&mut block, &mut driver, &state);
    assert_eq!(
        block.acked_features() & DISCARD_BIT,
        0,
        "acked_features not restored"
    );
    assert!(
        !discard_ok(&mut block, &mut driver),
        "after reset DISCARD is not acked, but the worker still accepts discards"
    );
}
