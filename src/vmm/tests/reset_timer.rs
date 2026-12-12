// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A mark taken while the guest is inside its arch timer interrupt handler
//! could not be restored (KVM ignores a write of the timer interrupt's
//! active bit), so it is refused.
//!
//! The guest (`data/timer_handler_guest.S`, a bare-metal aarch64 Image run
//! by KVM) arms the virtual timer, takes PPI 27 and stays in the handler
//! without ending the interrupt, counting handler entries at guest address
//! 0x8010_0000. The test drives the API (`VmmAction`).
#![cfg(target_arch = "aarch64")]
#![allow(clippy::tests_outside_test_module)]

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use vmm::builder::build_microvm_for_boot;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::InstanceInfo;
use vmm::vmm_config::snapshot::{MarkParams, ResetParams};
use vmm::vstate::memory::{Bytes, GuestAddress};
use vmm::{EventManager, FcExitCode, Vmm};
use vmm_sys_util::tempfile::TempFile;

const GUEST: &[u8] = include_bytes!("data/timer_handler_guest.bin");
/// Handler-entry counter in guest RAM.
const COUNTER: u64 = 0x8010_0000;

fn act(vmm: &Arc<Mutex<Vmm>>, action: VmmAction) -> Result<VmmData, String> {
    let mut controller = RuntimeApiController::new(vmm.clone());
    let mut event_manager = EventManager::new().unwrap();
    controller
        .handle_request(action, &mut event_manager)
        .map_err(|e| format!("{e:?}"))
}

fn counter(vmm: &Arc<Mutex<Vmm>>) -> u64 {
    let vmm = vmm.lock().unwrap();
    let mem = vmm.vm.as_kvm().unwrap().guest_memory();
    mem.read_obj::<u64>(GuestAddress(COUNTER)).unwrap()
}

#[test]
fn test_mark_refused_in_timer_handler() {
    let kernel = TempFile::new().unwrap();
    kernel.as_file().write_all(GUEST).unwrap();
    let mut boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    boot.kernel_image_path = kernel.as_path().to_str().unwrap().to_string();
    let resources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(MockVmConfig::new().with_dirty_page_tracking().into());
    let mut event_manager = EventManager::new().unwrap();
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources.into(),
        &mut event_manager,
        &get_empty_filters(),
    )
    .unwrap();
    vmm.lock().unwrap().resume_vm().unwrap();

    // Wait for the guest to be in its timer handler.
    let t0 = Instant::now();
    while counter(&vmm) == 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "guest never took the timer interrupt"
        );
        thread::sleep(Duration::from_millis(10));
    }
    act(&vmm, VmmAction::Pause).unwrap();

    let e = act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap_err();
    assert!(e.contains("arch timer interrupt"), "{e}");
    // The refused mark left no mark.
    let e = act(&vmm, VmmAction::ResetToMark(ResetParams::default())).unwrap_err();
    assert!(e.contains("no reset point"), "{e}");
    vmm.lock().unwrap().stop(FcExitCode::Ok);
}
