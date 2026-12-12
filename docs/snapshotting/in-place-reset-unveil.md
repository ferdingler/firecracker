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
agent-confirmed (5 medium, 11 low; none high), in 14 root causes. Seven come
from the fixes themselves; the rest are older gaps the first run did not model.
None is fixed yet.

Medium:

- **The incomplete-reset guard lives in the reset point** (72b52435a): a failed
  mark after a failed reset drops it, so `Resume` runs a partly reset microVM,
  and a snapshot of a partly reset microVM is not refused.
- **The reset pre-check misses vsock and net conditions** (72b52435a): a reset
  those devices refuse still fails after memory and drives were put back.
- **A Diff snapshot after a reset misses a used-ring page** a device wrote
  before the mark: the mark takes its dirty bitmap without committing the
  devices' dirty pages first.
- **A partial async write that skipped its copy-up** behind a whole-chunk write
  that then failed marks the chunk dirty with stale bytes in the rest of it
  (ec8c13697). *Fixed:* when the last write holding a chunk ends, the bytes no
  successful write covered are copied up from the backing file before the chunk
  is marked.

Low: a bad `dirty_bitmap_path` makes the microVM unresumable; a mark refused by
the timer check has already sent the vsock transport reset event (4f6f801cf),
and a mark with no free event buffer sends none while the reset still drops the
connections (*fixed:* the reset sends the event, or when the guest posts a
buffer); a Diff snapshot into the loaded memory file changes what a later
reset restores (A7); a `PATCH /drives` whose drain fails drops in-flight writes
(ec8c13697; *fixed:* the update is refused); the reset leaves
`config.rate_limiter` and `discard_supported` stale (*fixed*); a failed drain in
a guest device reset panics (predates the feature; *fixed:* the reset fails
instead, as for a vhost-user drive); a
late vCPU reply after a timed-out fan-out answers the next command; a pause or
resume that fails part way leaves the instance state out of step with the vCPUs,
and a reset is not refused then.

Fixed from this list (branch fix2/unveil-a): the incomplete-reset guard now
lives on the `Vmm`, is cleared only by a successful reset or mark, and also
refuses a snapshot; the reset pre-check covers the vsock and net conditions
(activated, queue count, CID or MAC); a bad `dirty_bitmap_path` is refused
before the guard is set; the timer check runs before `save_state`, so a refused
mark sends no vsock transport reset event; the mark commits the devices' dirty
pages before taking the bitmap; a snapshot into the memory file a marked
microVM reads pages from is refused (A7).

*Fixed (vCPU fan-out):* every event sent to a vCPU thread carries a sequence
number and the thread's reply echoes it, so a late reply to an earlier command
is dropped instead of read as the answer to a later one (`Exited` replies are
still kept). Each vCPU handle also tracks whether its latest `Pause`/`Resume`
was a `Pause` the thread answered. A resume that fails part way pauses the
vCPUs again (and leaves the state `Running` if that fails too), and a mark or
reset is refused unless every vCPU is known paused.
