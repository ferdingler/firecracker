# In-place reset: Unveil findings

An Unveil run (concurrency analysis, 4 targets) checked the in-place reset code
at commit 19e7e0d96 against the properties in
[in-place-reset-spec.md](in-place-reset-spec.md). It modelled the mark and
overlay lifecycle, the phases of a reset, block and vsock state at a reset, and
the vCPU and GIC reset in Lean 4 with Veil, ran bounded model checks, and turned
each counterexample into a test on the real code. Three independent reviewers
then judged each finding: does the test fail for the right reason, is the
behaviour intended, and can a user reach it.

Labels: a finding is **agent-confirmed** when a majority of the three reviewers
upheld it; its severity is the reviewers' median. No finding was rated high.
Every agent-confirmed finding is fixed, each with a regression test adapted from
its reproduction. The full report (one page per finding) is in the run
directory, `unveil-runs/fc-reset/`, outside this repository.

## Agent-confirmed, medium

- **A failed mark left a started overlay** (R7). `mark_reset_point` dropped the
  previous mark and started the drives' overlays one by one before steps that
  can fail, so a failure left earlier drives with an overlay no mark names.
  *Fixed:* the state is saved before any drive changes; a failure after that
  ends every overlay (writing it into its backing file) and leaves no mark.
- **A retried reset returned Ok with memory not at the mark** (R1, R7).
  `reset_memory` consumed the dirty-page tracking before steps that can fail, so
  the retry R7 allows no longer saw the pages the guest wrote. *Fixed:* a failed
  reset puts the pages it took back into the tracking.
- **A guest device reset with a read in flight lost memory restoration** (R1,
  R3). The block device's reset dropped the io_uring completions without marking
  the guest pages the kernel wrote as dirty. *Fixed:* the device reset waits for
  the I/O in flight with `drain_for_reset`, which marks them.
- **A reset that would be refused restored memory first** (R7). `reset_paused`
  drained I/O and restored guest memory before checking that each drive and
  device can be reset. *Fixed:* a read-only check of drives and devices (marked,
  overlaid, same backing file, still active) runs before anything changes, and a
  refused reset leaves the microVM as it was. A drive the guest reset after the
  mark therefore refuses the reset until the microVM is marked again.
- **`PATCH /drives` with a new `path_on_host` dropped the overlay of a marked
  drive** (R2), so a reset could not return the drive to the mark. *Fixed:* the
  request is refused while the drive is marked.
- **A snapshot after a failed first mark missed acknowledged writes** (R4):
  `create_snapshot` looked for unsaved overlay bytes only when a reset point
  existed. *Fixed:* it looks at each drive's overlay.

## Agent-confirmed, low

- **KVM's manual dirty-log mode stayed on after a refused `hot_pages` mark**.
  *Fixed:* it is enabled after the overlays start, with the mark's other
  fallible steps done first.
- **Nothing stopped resuming a partly reset microVM** (R7). *Fixed:* `Resume`
  and `resume_vm` are refused after a reset failed part way, until a reset
  succeeds or the microVM is marked again.
- **Block runtime state outside the queue was not restored** (R3, R6): the
  completion eventfd kept the discarded timeline's count, and the rate limiter's
  tokens were not reset. *Fixed:* the reset clears the eventfd and puts the rate
  limiter's buckets back (same timer fd, disarmed). A limiter blocked at the
  mark is restored unblocked, since the saved state does not record it.
- **vCPU fan-out replies were not matched to requests**: `pause_vcpus`,
  `resume_vcpus` and `reset_vcpus` returned at the first unexpected reply, and a
  reply arriving after `recv_timeout` stayed queued for the next command.
  *Fixed:* every vCPU's reply is read for each fan-out, and replies left from an
  earlier command are dropped first (an `Exited` reply's code is kept for the
  exit handler).
- **GIC redistributor LPI state**: `PROPBASER` and `PENDBASER` were restored
  with writes KVM ignores while LPIs are enabled. *Fixed:* `EnableLPIs` is
  cleared before the bases are written; the saved `GICR_CTLR` is restored last.
- **The async engine marked a chunk dirty when a write was submitted**, so a
  failed write left the chunk reading zeros or stale bytes (R2). *Fixed:* the
  chunks are marked when the write completes successfully.
- **`update_file` on an async drive dropped in-flight requests** without
  completing them. This predates the reset feature (7df135919). *Fixed:* the
  update finishes them into the used ring first, as a snapshot does.
- **A mark taken inside the arch-timer interrupt handler was not restored**: KVM
  ignores a write of the timer interrupt's active bit, so the reset re-inits the
  vCPU (A5) and the guest's handler state and the GIC disagreed. *Fixed:* such a
  mark is refused; the caller resumes briefly and marks again.

## Found while fixing

- **Only vCPU 0's redistributor was reset**: the reset addressed the GIC by each
  vCPU's raw MPIDR, which KVM's attribute mask reduces to vCPU 0, so with more
  than one vCPU the others' SGI and PPI state was neither cleared nor restored,
  and an active timer interrupt on them went unseen. The whole-machine pytest
  check caught it once the LPI fix made the base registers writable. *Fixed:*
  the reset uses the KVM form of each MPIDR, as a restore does.

## Not confirmed

- A reset refused for a re-pathed drive had already restored memory: judged
  documented by R7 ("fails part way"). The read-only check above now refuses it
  before anything changes.
- Backlogged vsock host connections survive a reset: R5 says the device keeps
  accepting host connections.
- A failed vCPU reinit leaves a secondary vCPU powered off: documented by R7;
  `Resume` is now refused after it.
- Each vCPU thread writes its saved counter in parallel, so the VM's counter
  offset after a reset depends on which thread writes last: the spec promises
  only that the counters go back, and the test exaggerated the skew.
- GICv2 hosts are not refused (model only; this host cannot create a GICv2).

## Held under bounded checking

Re-marking with async writes in flight is safe (the mark drains the ring before
starting the overlay), and kicking vCPUs during a reset had no violation.

## Second run (commit 4f6f801cf, after the fixes)

A second run with the same settings checked the code with the fixes above in
place. It found 16 more findings, all reproduced by a failing test and
agent-confirmed (5 medium, 11 low; none high), in 14 root causes. Seven came
from the fixes themselves; the rest were older gaps the first run did not model.
All are fixed, each with a regression test adapted from its reproduction.

Medium:

- **The incomplete-reset guard lived in the reset point** (72b52435a): a failed
  mark after a failed reset dropped it, so `Resume` ran a partly reset microVM,
  and a snapshot of a partly reset microVM was not refused. *Fixed:* the guard
  is on the `Vmm`, cleared only by a successful reset or mark, and refuses a
  snapshot too.
- **The reset pre-check missed vsock and net conditions** (72b52435a), so a
  reset those devices refuse failed after memory and drives were put back.
  *Fixed:* it checks them (activated, queue count, CID or MAC).
- **A Diff snapshot after a reset missed a used-ring page** a device wrote
  before the mark. *Fixed:* the mark commits the devices' dirty pages before
  taking its bitmap.
- **A partial async write that skipped its copy-up** behind a whole-chunk write
  that then failed marked the chunk dirty with stale bytes in the rest of it
  (ec8c13697). *Fixed:* when the last write holding a chunk ends, the bytes no
  successful write covered are copied up before the chunk is marked.

Low, all fixed:

- A bad `dirty_bitmap_path` made the microVM unresumable: it is now opened
  before anything changes.
- A mark refused by the timer check had already sent the vsock transport reset
  event (4f6f801cf): the check runs before the state is saved.
- A mark with no free vsock event buffer sent no transport reset event while the
  reset still dropped the connections: the reset sends it, or sends it when the
  guest next posts a buffer.
- A snapshot into the memory file a marked microVM reads pages from changed what
  a later reset restores (A7): such a snapshot is refused.
- A `PATCH /drives` whose async drain failed dropped in-flight writes
  (ec8c13697): the update is refused.
- The reset left the drive's configured rate limiter and `discard_supported`
  stale: both are restored.
- A failed drain in a guest device reset panicked (predates the feature): the
  device reset fails instead, as for a vhost-user drive.
- A late vCPU reply after a timed-out fan-out answered the next command: every
  event carries a sequence number the reply echoes, and mismatched replies are
  dropped (`Exited` replies are still kept).
- A pause or resume that failed part way left the instance state out of step
  with the vCPUs, and a reset was not refused then: a failed resume pauses the
  vCPUs again, and a mark or reset is refused unless every vCPU is known paused.

Found while fixing: the base file's id was read after it was mapped, so a
failure leaked the mapping; it is now read first.

## Third run (commit bdb900b3b, after both rounds of fixes)

A third run with the same settings found 20 more findings: 19 reproduced by a
failing test and agent-confirmed (1 medium, 18 low; none high), in 18 root
causes, and one in the model only (GICv2, which this host cannot create). Four
came from the second round of fixes; the rest were older gaps on paths the
earlier runs did not model (gdb, worker-thread drives, virtio-net). All 19 are
fixed, each with a regression test; GICv2 is not.

Medium:

- **A Diff snapshot after a Full snapshot and a reset omitted pages the reset
  reverted**: the reset put back the mark's dirty base only. *Fixed:* the pages
  a reset rewrites join the dirty base.

Low, all fixed:

- Snapshot output paths: only `mem_file_path` was compared with the marked
  memory file. Now `snapshot_path`, `mem_file_path` and every `drive_outputs`
  path are compared, by device and inode, with the memory file and every marked
  drive's backing file.
- A mark that failed after saving the state had already sent the vsock transport
  reset event: a mark now does everything that can fail before `save_state`. A
  second mark while the event was unacknowledged sent another (ff85ff4d3): a
  published event ends the deferral and an unacknowledged one is left alone.
  While the event was deferred, host traffic reached the guest: it now waits.
- A failed re-mark left the dropped mark's dirty accounting set.
- `Overlay::end_write` dropped an acknowledged partial write when the gap
  copy-up failed (0dfa48244): the request that settles the chunk now fails (EIO)
  instead, and the earlier writes' ranges are kept until a later settling copies
  up and marks the chunk.
- `PATCH /drives` after a failed re-mark could still drop an overlay: the guard
  now asks the drive, not the reset point.
- Worker-thread drives: a reset did not mark the pages drained reads wrote, and
  a failed drain in a guest reset panicked. Every worker now drains with guest
  memory first, and a failure fails the reset, as for an inline drive.
- A multi-queue disk update that failed part way left the queues on different
  files: every queue now readies its new file first, and all switch together.
- gdb: a gdb pause could consume an `Exited` reply, gdb resume ignored the
  incomplete-reset guard, gdb's cached paused flag went stale after an API
  `Resume`, and a timed-out gdb pause cleared an API-paused vCPU's paused state.
  gdb now pauses and resumes vCPUs through the API's code and state.
- `pause_vm` did not undo a pause that failed part way: it now resumes the
  vCPUs, as `resume_vm` re-pauses them.
- The net reset restored neither the MMDS TCP stack nor the rate limiters: both
  go back to the mark.

## Testing added after the third run

- **Failure points** (`utils::failpoint`, test builds only): every fallible step
  of mark, reset, the drive overlay and drain paths, `PATCH /drives` and the
  vCPU fan-outs can be made to fail. `test_failure_at_every_step` fails each
  step of each scenario in turn and checks R7: nothing observable changed, or a
  reset is flagged incomplete and `Resume` is refused, and a fresh mark or reset
  then recovers. A mutation check (removing `pause_vm`'s undo) makes it fail.
- **Exhaustive reset functions**: every device reset (`reset_to_state` of block,
  its worker and resources, net, vsock and the MMIO transport, the rate limiter,
  the vsock muxer, the overlay) destructures its struct without `..`, so a new
  field does not compile until the reset says what it does with it. This found
  one more defect: the net reset kept the RX buffer size and tap offloads
  derived from the features at activation (*fixed*: recomputed from the restored
  features).
- **Known residual** the failure points found: a mark whose vCPU state read
  fails inside `save_state`, after the devices were saved, has already sent the
  vsock event. The mark checks the vCPUs can be read beforehand, so this needs a
  failure between that check and the read.
