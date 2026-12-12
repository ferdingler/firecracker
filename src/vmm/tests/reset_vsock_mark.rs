// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! R7: a refused mark changes nothing. `mark_reset_point` saves the device
//! state first, and for virtio-vsock that publishes a TRANSPORT_RESET event
//! on the live device (`prepare_save`), which makes the guest drop every
//! connection. If the mark is then refused (here: the guest is inside its arch
//! timer interrupt handler), the guest has still been told.
//!
//! Guest: `data/timer_handler_guest.S` (see `reset_timer.rs`; build the
//! `.bin` as its header says). The test drives the API (`VmmAction`) on a
//! microVM with an activated vsock device whose event queue holds one buffer.
#![cfg(target_arch = "aarch64")]
#![allow(clippy::tests_outside_test_module, clippy::cast_possible_truncation)]

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use vmm::builder::build_microvm_for_boot;
use vmm::devices::virtio::device::VirtioDevice;
use vmm::devices::virtio::test_utils::{VirtQueue, default_interrupt};
use vmm::resources::VmResources;
use vmm::rpc_interface::{RuntimeApiController, VmmAction, VmmData};
use vmm::seccomp::get_empty_filters;
use vmm::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use vmm::vmm_config::boot_source::BootSourceConfig;
use vmm::vmm_config::instance_info::InstanceInfo;
use vmm::vmm_config::snapshot::MarkParams;
use vmm::vmm_config::vsock::VsockDeviceConfig;
use vmm::vstate::memory::{Bytes, GuestAddress};
use vmm::{EventManager, FcExitCode, Vmm};
use vmm_sys_util::tempdir::TempDir;
use vmm_sys_util::tempfile::TempFile;

const GUEST: &[u8] = include_bytes!("data/timer_handler_guest.bin");
/// Handler-entry counter in guest RAM.
const COUNTER: u64 = 0x8010_0000;
/// Virtqueues of the vsock device (rx, tx, event), 64 KiB apart.
const QUEUES: u64 = 0x8020_0000;
/// The event buffer the guest posted.
const EVENT_BUF: u64 = 0x8030_0000;
const EVQ: usize = 2;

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
fn test_refused_mark_does_not_send_transport_reset() {
    let kernel = TempFile::new().unwrap();
    kernel.as_file().write_all(GUEST).unwrap();
    let uds_dir = TempDir::new().unwrap();
    let mut boot: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    boot.kernel_image_path = kernel.as_path().to_str().unwrap().to_string();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot)
        .with_vm_config(MockVmConfig::new().with_dirty_page_tracking().into())
        .into();
    resources
        .set_vsock_device(VsockDeviceConfig {
            vsock_id: None,
            guest_cid: 3,
            uds_path: uds_dir
                .as_path()
                .join("v.sock")
                .to_str()
                .unwrap()
                .to_string(),
            dmb_size_mib: None,
        })
        .unwrap();
    let mut event_manager = EventManager::new().unwrap();
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut event_manager,
        &get_empty_filters(),
    )
    .unwrap();

    // The guest driver: set up the three queues, post one buffer on the event
    // queue, and activate the device.
    let mem = vmm
        .lock()
        .unwrap()
        .vm
        .as_kvm()
        .unwrap()
        .guest_memory()
        .clone();
    let vqs: Vec<VirtQueue> = (0..3u64)
        .map(|i| VirtQueue::new(GuestAddress(QUEUES + i * 0x1_0000), &mem, 256))
        .collect();
    vqs[EVQ].dtable[0].set(
        EVENT_BUF,
        4,
        vmm::devices::virtio::queue::VIRTQ_DESC_F_WRITE,
        0,
    );
    vqs[EVQ].avail.ring[0].set(0);
    vqs[EVQ].avail.idx.set(1);
    mem.write_obj(0xdead_beef_u32, GuestAddress(EVENT_BUF))
        .unwrap();
    {
        // The device the builder attached is the one `resources` holds.
        let device = resources.vsock.get().unwrap();
        let mut vsock = device.lock().unwrap();
        for (i, vq) in vqs.iter().enumerate() {
            *vsock.queue_config_mut(i).unwrap() = vq.create_queue().config;
        }
        let features = vsock.avail_features();
        vsock.set_acked_features(features);
        vsock.activate(mem.clone(), default_interrupt()).unwrap();
    }
    vmm.lock().unwrap().resume_vm().unwrap();

    // Wait for the guest to be in its timer handler, then pause.
    let t0 = Instant::now();
    while counter(&vmm) == 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "guest never took the timer interrupt"
        );
        thread::sleep(Duration::from_millis(10));
    }
    act(&vmm, VmmAction::Pause).unwrap();
    assert_eq!(
        vqs[EVQ].used.idx.get(),
        0,
        "event queue used before the mark"
    );

    // The mark is refused while the guest handles a timer interrupt (R7).
    let e = act(&vmm, VmmAction::MarkResetPoint(MarkParams::default())).unwrap_err();
    assert!(e.contains("arch timer interrupt"), "{e}");

    // R7: a refused request changes nothing. The guest must not have been
    // sent a TRANSPORT_RESET (which makes it drop every vsock connection).
    let used = vqs[EVQ].used.idx.get();
    let event = mem.read_obj::<u32>(GuestAddress(EVENT_BUF)).unwrap();
    vmm.lock().unwrap().stop(FcExitCode::Ok);
    assert!(
        used == 0 && event == 0xdead_beef,
        "refused mark consumed the guest's event buffer: evq used.idx {used}, \
         buffer {event:#x} (TRANSPORT_RESET published)"
    );
}
