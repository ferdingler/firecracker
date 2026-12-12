// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The mark and the reset as transactions (R7), on a real KVM microVM with
//! two writable drives: a failed mark leaves no overlay and no mark, a
//! refused reset changes nothing, a reset that failed part way refuses to
//! resume, and a marked drive's path cannot change.
//!
//! The drives are activated directly, as the guest's virtio driver would
//! through the MMIO transport (there is no guest kernel), and these are
//! in-crate tests because `Vmm::device_manager` is private.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

use vmm_sys_util::tempdir::TempDir;

use crate::builder::build_microvm_for_boot;
use crate::devices::virtio::block::device::Block;
use crate::devices::virtio::block::virtio::test_utils::set_queue;
use crate::devices::virtio::device::VirtioDevice;
use crate::devices::virtio::generated::virtio_blk::{VIRTIO_BLK_S_OK, VIRTIO_BLK_T_OUT};
use crate::devices::virtio::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use crate::devices::virtio::test_utils::{VirtQueue, default_interrupt};
use crate::persist::{VmInfo, create_snapshot};
use crate::resources::VmResources;
use crate::seccomp::get_empty_filters;
use crate::test_utils::mock_resources::{MockBootSourceConfig, MockVmConfig, MockVmResources};
use crate::vmm_config::boot_source::BootSourceConfig;
use crate::vmm_config::drive::BlockDeviceConfig;
use crate::vmm_config::instance_info::InstanceInfo;
use crate::vmm_config::snapshot::{CreateSnapshotParams, MarkParams, ResetParams, SnapshotType};
use crate::vstate::memory::{Bytes, GuestAddress, GuestMemoryMmap};
use crate::{EventManager, FcExitCode, Vmm};

const DISK: u64 = 64 * 1024;
/// Guest memory used by the drives' queues and requests, inside the microVM's.
const BASE: u64 = crate::arch::DRAM_MEM_START + 0x10_0000;
const HEADER: u64 = BASE + 0x1000;
const STATUS: u64 = BASE + 0x3000;
const DATA: u64 = BASE + 0x4000;

struct Rig {
    vmm: Arc<Mutex<Vmm>>,
    dirs: [TempDir; 2],
    /// The queue of drive `a`, in `mem`.
    vq: &'static VirtQueue<'static>,
    vq_b: &'static VirtQueue<'static>,
    mem: &'static GuestMemoryMmap,
    _event_manager: EventManager,
}

impl Rig {
    fn vmm(&self) -> MutexGuard<'_, Vmm> {
        self.vmm.lock().unwrap()
    }

    fn path(&self, id: &str) -> std::path::PathBuf {
        self.dirs[usize::from(id == "b")].as_path().join("disk.img")
    }

    /// Remove the directory of drive `b`: its overlay can no longer be
    /// created (the open backing file stays usable).
    fn break_b(&self) {
        std::fs::remove_file(self.path("b")).unwrap();
        std::fs::remove_dir(self.dirs[1].as_path()).unwrap();
    }

    /// `(drive id, overlay bytes)` of the writable drives, sorted.
    fn overlays(&self) -> Vec<(String, Option<u64>)> {
        let mut out = Vec::new();
        self.vmm()
            .device_manager
            .for_each_writable_drive(|id, block| {
                out.push((id.to_string(), block.overlay_bytes()));
                Ok(())
            })
            .unwrap();
        out.sort();
        out
    }

    /// The guest writes 4 KiB of `byte` at the start of drive `a`.
    fn write_a(&self, byte: u8) {
        let (mem, vq) = (self.mem, self.vq);
        mem.write_obj(VIRTIO_BLK_T_OUT, GuestAddress(HEADER))
            .unwrap();
        mem.write_obj(0u32, GuestAddress(HEADER + 4)).unwrap();
        mem.write_obj(0u64, GuestAddress(HEADER + 8)).unwrap();
        mem.write_obj(0xffu8, GuestAddress(STATUS)).unwrap();
        mem.write_slice(&[byte; 4096], GuestAddress(DATA)).unwrap();
        vq.dtable[0].set(HEADER, 16, VIRTQ_DESC_F_NEXT, 1);
        vq.dtable[1].set(DATA, 4096, VIRTQ_DESC_F_NEXT, 2);
        vq.dtable[2].set(STATUS, 1, VIRTQ_DESC_F_WRITE, 0);
        let idx = vq.avail.idx.get();
        vq.avail.ring[usize::from(idx)].set(0);
        vq.avail.idx.set(idx + 1);
        self.vmm()
            .device_manager
            .for_each_writable_drive(|id, block| {
                if id == "a" {
                    block.process_virtio_queues().unwrap();
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(vq.used.idx.get(), idx + 1, "write not completed");
        assert_eq!(
            u32::from(mem.read_obj::<u8>(GuestAddress(STATUS)).unwrap()),
            VIRTIO_BLK_S_OK
        );
    }
}

fn drive(id: &str, path: &std::path::Path) -> BlockDeviceConfig {
    BlockDeviceConfig {
        drive_id: id.to_string(),
        is_root_device: false,
        is_read_only: Some(false),
        path_on_host: Some(path.to_str().unwrap().to_string()),
        ..Default::default()
    }
}

/// A paused, dirty-tracking microVM with active writable drives `a` and `b`,
/// each in a directory of its own.
fn rig() -> Rig {
    rig_with(None)
}

/// As [`rig`], with drive `b` backed by the file `b_path` if given.
fn rig_with(b_path: Option<&str>) -> Rig {
    rig_full(b_path, false)
}

/// As [`rig_with`], with a vsock device if `with_vsock`.
fn rig_full(b_path: Option<&str>, with_vsock: bool) -> Rig {
    let dirs = [TempDir::new().unwrap(), TempDir::new().unwrap()];
    let mut event_manager = EventManager::new().unwrap();
    let boot_source: BootSourceConfig = MockBootSourceConfig::new().with_default_boot_args().into();
    let mut resources: VmResources = MockVmResources::new()
        .with_boot_source(boot_source)
        .with_vm_config(MockVmConfig::new().with_dirty_page_tracking().into())
        .into();
    // In-crate tests get a default balloon, which cannot be reset.
    resources.balloon = crate::vmm_config::balloon::BalloonBuilder::new();
    for (id, dir) in [("a", &dirs[0]), ("b", &dirs[1])] {
        let mut path = dir.as_path().join("disk.img");
        std::fs::File::create(&path).unwrap().set_len(DISK).unwrap();
        if let (true, Some(b_path)) = (id == "b", b_path) {
            path = b_path.into();
        }
        resources.set_block_device(drive(id, &path)).unwrap();
    }
    let vsock_dir = TempDir::new().unwrap();
    if with_vsock {
        resources
            .set_vsock_device(crate::vmm_config::vsock::VsockDeviceConfig {
                vsock_id: None,
                guest_cid: 3,
                uds_path: vsock_dir.as_path().join("v.sock").to_str().unwrap().into(),
                dmb_size_mib: None,
            })
            .unwrap();
    }
    let vmm = build_microvm_for_boot(
        &InstanceInfo::default(),
        &resources,
        &mut event_manager,
        &get_empty_filters(),
    )
    .unwrap();
    let vm_mem = vmm
        .lock()
        .unwrap()
        .vm
        .as_kvm()
        .unwrap()
        .guest_memory()
        .clone();
    let mem: &'static GuestMemoryMmap = Box::leak(Box::new(vm_mem));
    let vq: &'static VirtQueue<'static> =
        Box::leak(Box::new(VirtQueue::new(GuestAddress(BASE), mem, 16)));
    let vq_b: &'static VirtQueue<'static> = Box::leak(Box::new(VirtQueue::new(
        GuestAddress(BASE + 0x8000),
        mem,
        16,
    )));
    vmm.lock()
        .unwrap()
        .device_manager
        .for_each_writable_drive(|id, block| {
            set_queue(block, 0, if id == "a" { vq } else { vq_b }.create_queue());
            block.set_acked_features(block.avail_features());
            block.activate(mem.clone(), default_interrupt()).unwrap();
            Ok(())
        })
        .unwrap();
    vmm.lock().unwrap().resume_vm().unwrap();
    vmm.lock().unwrap().pause_vm().unwrap();
    Rig {
        vmm,
        dirs,
        vq,
        vq_b,
        mem,
        _event_manager: event_manager,
    }
}

/// A first mark that fails on drive `b` leaves no mark and no overlay on
/// drive `a`, and no manual dirty-log protection.
#[test]
fn test_failed_first_mark_leaves_nothing() {
    let rig = rig();
    rig.break_b();
    let before = rig.overlays();
    assert_eq!(before, vec![("a".into(), None), ("b".into(), None)]);

    let hot = MarkParams {
        hot_pages: true,
        uffd_refetch: false,
    };
    let e = rig.vmm().mark_reset_point(&hot).unwrap_err();
    assert!(e.to_string().contains("overlay"), "{e}");
    let vmm = rig.vmm();
    assert!(vmm.reset_point.is_none());
    assert!(
        !vmm.vm
            .as_kvm()
            .unwrap()
            .common
            .manual_dirty_log
            .load(Ordering::Acquire),
        "a refused mark left manual dirty-log protection on"
    );
    drop(vmm);
    assert_eq!(rig.overlays(), before);
}

/// A re-mark that fails leaves no mark (R7) and no overlay it can end, and the writes
/// made since the first mark are in the backing file, which is what the
/// drive reads as.
#[test]
fn test_failed_remark_leaves_no_mark_or_overlay() {
    // Drive `b`'s file is a device whose sync fails, so a re-mark (which
    // writes its overlay into the file) fails, the first mark does not.
    let rig = rig_with(Some("/dev/full"));
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    rig.write_a(0xee);
    assert!(rig.vmm().reset_point.is_some());
    // `a` is re-marked first or second; either way it must end up plain.
    let e = rig
        .vmm()
        .mark_reset_point(&MarkParams::default())
        .unwrap_err();
    assert!(rig.vmm().reset_point.is_none());
    // `b` cannot be written out either (its file fails every sync), and the
    // error says so; the other drive is plain.
    assert!(e.to_string().contains("ending the overlays"), "{e}");
    assert_eq!(rig.overlays()[0], ("a".into(), None));
    let file = std::fs::read(rig.path("a")).unwrap();
    assert!(file[..4096].iter().all(|b| *b == 0xee), "write kept");
    let e = rig
        .vmm()
        .reset_to_mark(&ResetParams::default())
        .unwrap_err();
    assert!(e.to_string().contains("no reset point"), "{e}");
}

/// A refused mark that changed nothing keeps the earlier one.
#[test]
fn test_refused_mark_keeps_earlier_mark() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    rig.vmm().instance_info.state = crate::VmState::Running;
    rig.vmm()
        .mark_reset_point(&MarkParams::default())
        .unwrap_err();
    rig.vmm().instance_info.state = crate::VmState::Paused;
    assert!(rig.vmm().reset_point.is_some());
}

/// A snapshot asks the drives, not the mark, whether writes sit in an
/// overlay: with none named in `drive_outputs` it is refused.
#[test]
fn test_snapshot_refused_for_unsaved_overlay() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    rig.write_a(0xee);
    // Whatever way the mark got lost, the overlay is still there.
    rig.vmm().reset_point = None;
    let snap_dir = TempDir::new().unwrap();
    let params = CreateSnapshotParams {
        snapshot_type: SnapshotType::Full,
        snapshot_path: snap_dir.as_path().join("vmstate"),
        mem_file_path: snap_dir.as_path().join("mem"),
        sync_snapshot_files: false,
        drive_outputs: Vec::new(),
    };
    let mut vmm = rig.vmm();
    let vm_info = VmInfo::from(&*vmm);
    let e = create_snapshot(&mut vmm, &vm_info, &params).unwrap_err();
    assert!(e.to_string().contains("drive_outputs"), "{e}");
}

/// A marked drive's path cannot change: its overlay belongs to its file.
#[test]
fn test_patch_path_of_marked_drive_refused() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    let other = rig.path("a").with_file_name("other.img");
    std::fs::File::create(&other)
        .unwrap()
        .set_len(DISK)
        .unwrap();
    let e = rig
        .vmm()
        .update_block_device_path("a", other.to_str().unwrap().to_string())
        .unwrap_err();
    assert!(e.to_string().contains("marked"), "{e}");
    assert_eq!(rig.overlays()[0], ("a".into(), Some(0)));
}

/// A reset refused up front, because a drive was reset by the guest after
/// the mark, changes nothing: memory is not put back.
#[test]
fn test_refused_reset_changes_nothing() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    let addr = GuestAddress(crate::arch::DRAM_MEM_START + 0x20_0000 + 4093);
    let mem = rig.vmm().vm.as_kvm().unwrap().guest_memory().clone();
    mem.write_slice(&[0xa5; 16], addr).unwrap();
    rig.vmm()
        .device_manager
        .with_virtio_device("b", |block: &mut Block| {
            let Block::Virtio(b) = block else {
                panic!("virtio block")
            };
            assert!(b.reset(), "device reset");
        })
        .unwrap();
    let e = rig
        .vmm()
        .reset_to_mark(&ResetParams::default())
        .unwrap_err();
    assert!(e.to_string().contains("drive b"), "{e}");
    let mut bytes = [0u8; 16];
    mem.read_slice(&mut bytes, addr).unwrap();
    assert_eq!(bytes, [0xa5; 16], "a refused reset put memory back");
    // Nothing started, so the VM is not held back from running.
    assert!(!rig.vmm().reset_incomplete);
}

/// After a reset failed part way the VM is not resumed until a reset
/// succeeds.
#[test]
fn test_resume_refused_after_failed_reset() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    let bad = ResetParams {
        dirty_bitmap_path: Some("/dev/full".into()),
        ..Default::default()
    };
    rig.vmm().reset_to_mark(&bad).unwrap_err();
    let e = rig.vmm().resume_vm().unwrap_err();
    assert!(e.to_string().contains("failed part way"), "{e}");
    assert_eq!(rig.vmm().instance_info.state, crate::VmState::Paused);
    // `resume_vm` with the reset is refused the same way while it fails.
    let bad_resume = ResetParams {
        resume_vm: true,
        ..bad
    };
    rig.vmm().reset_to_mark(&bad_resume).unwrap_err();
    assert_eq!(rig.vmm().instance_info.state, crate::VmState::Paused);

    rig.vmm().reset_to_mark(&ResetParams::default()).unwrap();
    rig.vmm().resume_vm().unwrap();
    rig.vmm().stop(FcExitCode::Ok);
}

/// Group g1 (incomplete-reset guard lost): a reset failed part way; a mark
/// that then fails after the old mark was dropped must not make the partly
/// reset VM resumable (R5/R7: "resuming it is refused").
#[test]
fn test_g1_failed_mark_after_failed_reset_keeps_resume_refused() {
    // Drive `b`'s file is /dev/full: writing its overlay out at a re-mark fails.
    let rig = rig_with(Some("/dev/full"));
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    let bad = ResetParams {
        dirty_bitmap_path: Some("/dev/full".into()),
        ..Default::default()
    };
    rig.vmm().reset_to_mark(&bad).unwrap_err();
    assert!(
        rig.vmm().resume_vm().is_err(),
        "precondition: resume refused"
    );
    // The re-mark fails after the old mark was dropped.
    rig.vmm()
        .mark_reset_point(&MarkParams::default())
        .unwrap_err();
    let r = rig.vmm().resume_vm();
    assert!(
        r.is_err(),
        "resume of a partly reset VM was allowed after a failed mark (state {:?})",
        rig.vmm().instance_info.state
    );
}

/// Group g1 (c2): a snapshot of a VM whose reset failed part way (memory at
/// the mark, registers from the run) must be refused.
#[test]
fn test_g1_snapshot_of_partly_reset_vm_refused() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    let bad = ResetParams {
        dirty_bitmap_path: Some("/dev/full".into()),
        ..Default::default()
    };
    rig.vmm().reset_to_mark(&bad).unwrap_err();
    let snap_dir = TempDir::new().unwrap();
    let params = CreateSnapshotParams {
        snapshot_type: SnapshotType::Full,
        snapshot_path: snap_dir.as_path().join("vmstate"),
        mem_file_path: snap_dir.as_path().join("mem"),
        sync_snapshot_files: false,
        drive_outputs: Vec::new(),
    };
    let mut vmm = rig.vmm();
    let vm_info = VmInfo::from(&*vmm);
    let r = create_snapshot(&mut vmm, &vm_info, &params);
    assert!(r.is_err(), "snapshot of a partly reset VM was written");
}

/// R1/R5, unveil reset-mark-transactions g6 (cex c9): a device writes its used ring
/// after the last snapshot and before the mark. A mark does not report those
/// queue pages to the dirty bitmap (devices do so only when committed), so
/// the pages a later reset leaves out of the dirty log are also missing from
/// the base set. A Diff snapshot taken after the reset must still hold the
/// used ring as it was at the mark.
#[test]
fn test_diff_after_reset_keeps_used_ring_written_before_mark() {
    use std::os::unix::fs::FileExt;

    let rig = rig();
    let (mem, vq) = (rig.mem, rig.vq);

    // The guest makes one write request available: header, data and
    // descriptors, avail ring. Taken before the Full snapshot below, so they
    // are not dirty after it.
    mem.write_obj(VIRTIO_BLK_T_OUT, GuestAddress(HEADER))
        .unwrap();
    mem.write_obj(0u32, GuestAddress(HEADER + 4)).unwrap();
    mem.write_obj(0u64, GuestAddress(HEADER + 8)).unwrap();
    mem.write_obj(0xffu8, GuestAddress(STATUS)).unwrap();
    mem.write_slice(&[0x77; 4096], GuestAddress(DATA)).unwrap();
    vq.dtable[0].set(HEADER, 16, VIRTQ_DESC_F_NEXT, 1);
    vq.dtable[1].set(DATA, 4096, VIRTQ_DESC_F_NEXT, 2);
    vq.dtable[2].set(STATUS, 1, VIRTQ_DESC_F_WRITE, 0);
    vq.avail.ring[0].set(0);
    vq.avail.idx.set(1);

    let snap_dir = TempDir::new().unwrap();
    let params = |ty: SnapshotType, n: &str| CreateSnapshotParams {
        snapshot_type: ty,
        snapshot_path: snap_dir.as_path().join(format!("vmstate-{n}")),
        mem_file_path: snap_dir.as_path().join(format!("mem-{n}")),
        sync_snapshot_files: false,
        drive_outputs: Vec::new(),
    };
    {
        let mut vmm = rig.vmm();
        let vm_info = VmInfo::from(&*vmm);
        create_snapshot(&mut vmm, &vm_info, &params(SnapshotType::Full, "full")).unwrap();
    }

    // The device serves the request (as when the guest was running): it
    // writes the used ring and the status byte.
    rig.vmm()
        .device_manager
        .for_each_writable_drive(|id, block| {
            if id == "a" {
                block.process_virtio_queues().unwrap();
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(vq.used.idx.get(), 1, "write not completed");

    // Mark, then reset at once: nothing else changes.
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    rig.vmm().reset_to_mark(&ResetParams::default()).unwrap();
    assert_eq!(vq.used.idx.get(), 1, "the reset changed the used ring");

    let diff = params(SnapshotType::Diff, "diff");
    {
        let mut vmm = rig.vmm();
        let vm_info = VmInfo::from(&*vmm);
        create_snapshot(&mut vmm, &vm_info, &diff).unwrap();
    }

    // The used ring's index and first element, live and in the Diff file.
    let used = vq.used.idx.location.0;
    let mut live = [0u8; 16];
    mem.read_slice(&mut live, GuestAddress(used)).unwrap();
    let mut saved = [0u8; 16];
    std::fs::File::open(&diff.mem_file_path)
        .unwrap()
        .read_exact_at(&mut saved, used - crate::arch::DRAM_MEM_START)
        .unwrap();
    assert_ne!(live, [0u8; 16], "the used ring is empty");
    assert_eq!(
        saved, live,
        "the Diff snapshot lacks the used ring page the device wrote before the mark"
    );
    rig.vmm().stop(FcExitCode::Ok);
}

/// A reset whose `dirty_bitmap_path` cannot be written is refused before
/// anything changes: the paused microVM stays resumable.
#[test]
fn test_bad_bitmap_path_is_a_clean_refusal() {
    let rig = rig();
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    let bad = ResetParams {
        dirty_bitmap_path: Some("/nonexistent-dir/dirty.bitmap".into()),
        ..Default::default()
    };
    let e = rig.vmm().reset_to_mark(&bad).unwrap_err();
    assert!(e.to_string().contains("dirty.bitmap"), "{e}");
    assert!(!rig.vmm().reset_incomplete);
    rig.vmm().resume_vm().unwrap();
    rig.vmm().stop(FcExitCode::Ok);
}

/// Guest memory of the vsock event queue and its one buffer.
const EVQ: u64 = BASE + 0x2_0000;
const EVQ_BUF: u64 = BASE + 0x3_0000;

/// A mark that fails (R7: "leaves no mark and no overlay") must not show the
/// guest anything: `save_state` runs `prepare_save`, which publishes a vsock
/// `TRANSPORT_RESET` on the event queue, before the overlays are started. Here
/// drive `b` cannot get an overlay, the mark fails, and the guest nevertheless
/// found a TRANSPORT_RESET event in its event queue and will drop every vsock
/// connection although nothing was marked.
#[test]
fn test_failed_mark_publishes_nothing_to_guest() {
    use crate::devices::virtio::vsock::{Vsock, VsockUnixBackend};

    let rig = rig_full(None, true);
    let evq: &'static VirtQueue<'static> =
        Box::leak(Box::new(VirtQueue::new(GuestAddress(EVQ), rig.mem, 16)));
    let rx: &'static VirtQueue<'static> = Box::leak(Box::new(VirtQueue::new(
        GuestAddress(EVQ + 0x1_0000),
        rig.mem,
        16,
    )));
    let tx: &'static VirtQueue<'static> = Box::leak(Box::new(VirtQueue::new(
        GuestAddress(EVQ + 0x2_0000),
        rig.mem,
        16,
    )));
    evq.dtable[0].set(EVQ_BUF, 4, VIRTQ_DESC_F_WRITE, 0);
    evq.avail.ring[0].set(0);
    evq.avail.idx.set(1);
    rig.mem
        .write_obj(0xdead_beefu32, GuestAddress(EVQ_BUF))
        .unwrap();
    // The guest's vsock driver: gives the device an event buffer and
    // activates it.
    rig.vmm()
        .device_manager
        .with_virtio_device::<Vsock<VsockUnixBackend>, _, _>("vsock", |v| {
            v.queues[0] = rx.create_queue();
            v.queues[1] = tx.create_queue();
            v.queues[2 /* EVQ_INDEX */] = evq.create_queue();
            v.set_acked_features(v.avail_features());
            v.activate(rig.mem.clone(), default_interrupt()).unwrap();
        })
        .unwrap();

    rig.break_b();
    rig.vmm()
        .mark_reset_point(&MarkParams::default())
        .unwrap_err();
    assert!(rig.vmm().reset_point.is_none());

    let used = evq.used.idx.get();
    let payload: u32 = rig.mem.read_obj(GuestAddress(EVQ_BUF)).unwrap();
    assert_eq!(
        used, 0,
        "the failed mark published a vsock TRANSPORT_RESET event (event payload {payload:#x}) \
         to the guest"
    );
}

impl Rig {
    /// The guest writes 4 KiB of `byte` at the start of drive `b`; the
    /// device acknowledges it (status OK, used ring advanced).
    fn write_b(&self, byte: u8) {
        let (mem, vq) = (self.mem, self.vq_b);
        let (header, status, data) = (HEADER + 0x8000, STATUS + 0x8000, DATA + 0x8000);
        mem.write_obj(VIRTIO_BLK_T_OUT, GuestAddress(header))
            .unwrap();
        mem.write_obj(0u32, GuestAddress(header + 4)).unwrap();
        mem.write_obj(0u64, GuestAddress(header + 8)).unwrap();
        mem.write_obj(0xffu8, GuestAddress(status)).unwrap();
        mem.write_slice(&[byte; 4096], GuestAddress(data)).unwrap();
        vq.dtable[0].set(header, 16, VIRTQ_DESC_F_NEXT, 1);
        vq.dtable[1].set(data, 4096, VIRTQ_DESC_F_NEXT, 2);
        vq.dtable[2].set(status, 1, VIRTQ_DESC_F_WRITE, 0);
        let idx = vq.avail.idx.get();
        vq.avail.ring[usize::from(idx)].set(0);
        vq.avail.idx.set(idx + 1);
        self.vmm()
            .device_manager
            .for_each_writable_drive(|id, block| {
                if id == "b" {
                    block.process_virtio_queues().unwrap();
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(vq.used.idx.get(), idx + 1, "write not completed");
        assert_eq!(
            u32::from(mem.read_obj::<u8>(GuestAddress(status)).unwrap()),
            VIRTIO_BLK_S_OK
        );
    }
}

/// Unveil repro overlay-block-io-worker g3 (cex-3): a re-mark fails because
/// the drive's overlay cannot be written into its backing file (the
/// filesystem holding it is full: `ENOSPC`). The failure ends no
/// mark (`reset_point` is None) but leaves the overlay holding the guest's
/// acknowledged writes. `update_block_device_path` only refuses a drive that
/// is in the mark, so a PATCH of `path_on_host` goes through and
/// `update_file` drops the overlay: acknowledged writes that were never
/// stored in the old image are discarded without an error. The PATCH must be
/// refused (or the writes stored first) while such an overlay exists.
#[test]
fn test_patch_path_after_failed_remark_keeps_acked_writes() {
    // Drive `b`'s file and overlay live on a small tmpfs directory.
    let shm = std::path::PathBuf::from(format!("/dev/shm/obw-g3-{}", std::process::id()));
    std::fs::create_dir_all(&shm).unwrap();
    let b_img = shm.join("disk.img");
    std::fs::File::create(&b_img)
        .unwrap()
        .set_len(DISK)
        .unwrap();
    let rig = rig_with(Some(b_img.to_str().unwrap()));
    rig.vmm().mark_reset_point(&MarkParams::default()).unwrap();
    rig.write_b(0xee);
    assert!(
        rig.overlays()[1].1.unwrap() > 0,
        "the overlay holds the write"
    );
    // The filesystem fills up.
    {
        use std::io::Write;
        let mut filler = std::fs::File::create(shm.join("filler")).unwrap();
        for block in [1 << 20, 4096] {
            let zeros = vec![0u8; block];
            while filler.write_all(&zeros).is_ok() {}
        }
    }
    // The re-mark cannot write the overlay into the backing file.
    rig.vmm()
        .mark_reset_point(&MarkParams::default())
        .unwrap_err();
    assert!(rig.vmm().reset_point.is_none());
    let held = rig.overlays()[1].1;
    assert!(
        held.is_some_and(|b| b > 0),
        "setup: the failed mark should leave drive b's overlay with its acked write: {held:?}"
    );

    let other = rig.path("a").with_file_name("other.img");
    std::fs::File::create(&other)
        .unwrap()
        .set_len(DISK)
        .unwrap();
    let res = rig
        .vmm()
        .update_block_device_path("b", other.to_str().unwrap().to_string());
    let after = rig.overlays()[1].1;
    assert!(
        res.is_err() || after.is_some_and(|b| b > 0),
        "PATCH path_on_host of drive b succeeded and dropped its overlay: the guest's \
         acknowledged write ({held:?} bytes in the overlay, never stored in the old image) \
         is gone ({after:?})"
    );
}
