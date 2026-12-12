// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Unveil repro device-reset-vs-live-io g1 (cex1): after a PATCH of a drive's
//! rate limiter made following the mark, a reset puts the live limiter back
//! to the mark, but the drive's configuration (what GET /vm/config and later
//! snapshots report) must follow it.

#![allow(clippy::cast_possible_truncation, clippy::tests_outside_test_module)]

mod common;

use common::{Driver, active_drive, mark, reset};
use vmm::devices::virtio::block::virtio::device::FileEngineType;
use vmm::devices::virtio::test_utils::default_mem;
use vmm::rate_limiter::{BucketUpdate, TokenBucket};

#[test]
fn test_reset_keeps_drive_config_in_step_with_limiter() {
    for engine in [FileEngineType::Sync, FileEngineType::Async] {
        let mem = default_mem();
        let mut driver = Driver::new(&mem);
        let (_disk, mut block) = active_drive(engine, &mem, &driver, &vec![0u8; 64 * 1024], false);
        let config_at_mark = block.config().rate_limiter;
        let state = mark(&mut block, &mut driver);

        // PATCH /drives/{id} {"rate_limiter": ...} after the mark: a tiny
        // bandwidth bucket.
        block.update_rate_limiter(
            BucketUpdate::Update(TokenBucket::new(1000, 0, 100_000).unwrap()),
            BucketUpdate::None,
        );
        assert_ne!(block.config().rate_limiter, config_at_mark);

        reset(&mut block, &mut driver, &state);

        // The live limiter went back to the mark (not the 1000-byte one): a 4 KiB write is
        // served at once (Driver::write asserts completion).
        driver.write(&mut block, 0, &[1u8; 4096]);

        // ... so the configuration must say so too.
        assert_eq!(
            block.config().rate_limiter,
            config_at_mark,
            "{engine:?}: config reports the discarded PATCHed limiter while the live limiter is the mark's"
        );
    }
}
