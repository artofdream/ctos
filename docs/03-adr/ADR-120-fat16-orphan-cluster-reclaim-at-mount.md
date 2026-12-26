# ADR-120 — FAT16 orphan-cluster reclaim at mount

- Status: **Accepted** (2026-12-26 CET). Merged via [#222](https://github.com/artofdream/ctos/pull/222) (`cf2f1dac`, reviewed head `3b4db690`); green `main` CI on `cf2f1dac`: [smoke 51606110897](https://github.com/artofdream/ctos/actions/runs/51606110897), [archify-honesty 51606111017](https://github.com/artofdream/ctos/actions/runs/51606111017), [pages 51606110993](https://github.com/artofdream/ctos/actions/runs/51606110993). Also green `main` CI on `86330233`: [smoke 51903549653](https://github.com/artofdream/ctos/actions/runs/51903549653), [archify-honesty 51903549589](https://github.com/artofdream/ctos/actions/runs/51903549589), [pages 51903549623](https://github.com/artofdream/ctos/actions/runs/51903549623), whose default smoke logs show the ADR-120 reclaim, refusal, negative-build and interrupted-repair checks. CI does not run KVM guests; the `cts-pi51` KVM evidence below is the on-prem record. Changes **no claim**; does not widen ADR-091 rev 4, ADR-106, or ADR-114. Not a journal, not power-loss proof.
- Date: 2026-12-24
- Follows: [ADR-114](ADR-114-first-target-workload-record-processing.md) (target workload `/workapp`; "FAT16 is not journaled (orphan clusters can leak)"), [R2d](ADR-114-r2d-rename-sync.md) (rename/sync; `/worktmp` is unlinked and recreated on every run), [R4c](ADR-114-r4c-output-bytes-and-powercut.md) (host-side mid-write power cut and `--check-fat`), [R4 soak](ADR-114-r4-soak-restart.md) (orphan cluster observed at `k = 5`).
- **Claim boundary (unchanged):** This ADR does **not** widen [ADR-091 revision 4](ADR-091-el0-isolated-accept-draft.md), [ADR-106](ADR-106-smp-claim-sentence-proposal.md) or [ADR-114](ADR-114-first-target-workload-record-processing.md). It is not a journal, not power-loss proof, and does not recover lost data.

## Context

FAT16 has no journal. A metadata update is several sector writes, and a stop between them can leave clusters marked allocated in a FAT copy that no directory entry reaches. ADR-114 records this as a known limit. Until now nothing reclaimed such clusters, so they stayed allocated until the image was rebuilt.

### Do orphans really occur, and in what form?

Diagnostic runs on `cts-i9` (TCG, not committed) stopped the record-app run after each of its disk writes (`fault::stop_after_writes(k)`, a stopped write, not a host kill) and scanned the image:

- The clean record-app run issues 15 disk writes (`diag writes=15`, `trace.log`).
- Of the 15 stop points `k = 0..14`, **9 left orphan clusters** (`sweep2.log`, `states.log`): `k = 1, 2, 3, 4, 6, 7, 12, 13, 14`.
- Forms seen: a whole chain of the deleted stale `/worktmp` (clusters 177 -> 178) after its dirent was marked deleted and before its chain was freed (`k = 1`); single clusters; and clusters recorded in **only one FAT copy** (`k = 2, 4, 6, 14`, `mirror_diff_entries=1`), which is what a stop between the FAT1 write and the FAT2 write leaves. `k = 13, 14` orphan the old `/workout` cluster 170 while the result is renamed into place.

Real host-side SIGKILL cuts:

- The existing R4c cut stops between `fs_write` calls. That image has **0 orphans** (`--check-fat` ok, `orphans=0`), so its reboot reports `freed=0`.
- A host SIGKILL right after `/worktmp`'s dirent is marked deleted and before its chain is freed (test-only cue `fat-unlink-cut-cue`) left **2 orphan clusters** (171, 172). On `cts-i9` the smoke check saw this; on `cts-pi51` (TCG) it happened in **5 of 5** repeats, and each reboot reclaimed both (free clusters 7918 -> 7920), with every file byte-identical and only FAT bytes changed.
- Timed host SIGKILL cuts of the unmodified default kernel on `cts-pi51` (TCG), killed 0 to 2.5 s after `libctos: work-hi`: **28 cuts, 0 left an orphan**. Some landed before the app wrote (free 7920), some while `/worktmp` existed (17 files, free 7919, `work: ok` not yet printed) and the rest after `work: ok`. The unlink window is short, so these untargeted cuts did not hit it. The orphan evidence from real kills therefore rests on the unlink-cut cue, together with the stopped-write sweep and the planted images.

## Decision

Run a reclaim pass once at mount, right after `fat::init` mounts the FAT16 volume (`src/fatorphan.rs`, called from `fat::init`). It is in the **default boot**.

1. Walk the directory tree (fixed root and subdirectory chains) and every file chain, following **FAT1**, and mark every reached cluster in a fixed bitmap (one bit per cluster, 8 KiB). Memory is bounded: the bitmap, a fixed queue of pending subdirectories (256), one sector buffer and a cached FAT sector pair.
2. A cluster >= 2 that is allocated in FAT1 **or** FAT2 and not marked is an orphan. It is freed (set to 0) in both copies.
3. **Fail closed.** On a read error, a loop, a cross-link, an out-of-range or free link inside a chain, a bad-cluster mark, a file chain whose length does not match its dirent size, nesting deeper than 8, more subdirectories than the queue holds, or an unsupported geometry, nothing is written and the kernel prints `fat: orphan-reclaim refused reason=<r> freed=0`. Mount behaviour is otherwise unchanged.
4. **FAT copies.** ctos writes FAT1 first and FAT2 second, so after a stop between the two copies FAT1 holds the newer value, and chains are followed in FAT1. A cluster counts as allocated if either copy says so. After the scan, every FAT2 entry that differs from FAT1 is rewritten to the FAT1 value. So an orphan recorded in one copy only is cleared in both, and a link that reached FAT1 only is completed in FAT2. A volume with no orphan and FAT1 == FAT2 is not written at all.
5. **Markers.** `fat: orphan-reclaim ok orphans=<n> freed=<n> mirror_fixed=<n> ticks=<t>`, or the refused line above.
6. **Interruption of the repair.** The pass only turns orphan entries into 0 and copies FAT1 entries into FAT2. It never changes the FAT1 entry of a reached cluster, so a stop during the repair leaves the same reached set, and the next mount finishes the remaining entries.

### Why the default boot, not an opt-in

- Cost: the pass runs once per boot. On a clean volume it writes nothing. Measured `ticks=` on a clean volume, default smoke on `cts-i9` (TCG) at `07e1571`: 544454, 657668 and 787628; 520668 in `cargo test` on `cts-i9` at the same commit. On `cts-pi51`, TCG reboots reported about 1.3 to 5.0 million ticks, and KVM mount stops 714806 to 1025497 ticks. These are counter ticks, not a performance claim.
- Risk: the pass never frees a reached cluster unless the volume is consistent, and refuses otherwise. The negative build `orphan-reclaim-neg-free-reachable`, which also frees the first reached cluster, is caught by `--check-fat`.
- An opt-in would leave the leak in the default boot, which is the case ADR-114 names. Because the clean-disk cost is one bounded scan with no writes, the default boot was chosen.

## Evidence

- `cargo test` `#[test_case]`s in `src/fatorphan.rs`: clean volume frees nothing and writes nothing; orphan chain (3 clusters) is freed and a rerun frees 0; an orphan in one FAT copy only is freed in both; cross-link, loop and read error are refused, free nothing and leave the volume unchanged.
- `scripts/qemu-smoke.sh`, ADR-120 block (full default smoke on `cts-i9` at `07e1571`, `smoke rc=0`): default boot marker `freed=0`; host-made images with 4 known orphans (both copies, FAT1 only, FAT2 only) reclaimed with the free count restored, every file byte-identical, nothing outside the two FATs changed, and a second boot that writes nothing; the R4c reboot reports `freed=0`; the unlink-cut SIGKILL leaves orphans that the reboot reclaims and still reaches the golden `/workout`; cross-linked and looping images are refused and unchanged; the negative build is caught; the interrupted repair (below).

### Interrupting the repair itself

On `cts-i9`, an image with 8 planted orphans spread over several FAT sectors (300 -> 301, 310, 311, 1000, 3000, 5000, 7000):

- Uninterrupted repair: `orphans=8 freed=8`, free clusters 7913 -> 7921.
- Repair cut by host SIGKILL right after the first FAT sector pair it wrote (test-only cue `orphan-reclaim-cut-cue`, `fatcut: reclaim-first-sector-written`): 4 orphans left (1000, 3000, 5000, 7000), free 7917.
- Next boot: `orphans=4 freed=4`; the image is **byte-identical** to the uninterrupted repair, `--check-fat` ok, every file byte-identical to the base. One more boot reports `freed=0` and writes nothing.

### Raspberry Pi 5 KVM (`cts-pi51`, QEMU 10.0.13, `-accel kvm -machine virt,gic-version=2 -cpu host`, `psci-exit` kernel, commit `07e1571`)

- Full KVM boot of a clean image: `fat: orphan-reclaim ok orphans=0 freed=0 mirror_fixed=0 ticks=754966`, then `work: ok` and `ctos: psci-exit status=ok`, exit 0.
- Full KVM boot of an image with 8 planted orphans: `orphans=8 freed=8`, `work: ok`, `psci-exit status=ok`; the resulting image is byte-identical to the clean boot's resulting image, `--check-fat` ok.
- KVM boot stopped by host SIGKILL at `fat: mount`: clean image reports `freed=0` and is unchanged; the 8-orphan image reports `orphans=8 freed=8`, free clusters 7916 -> 7924, every file byte-identical, only 32 FAT bytes changed, and the result is byte-identical to the clean base. A second such boot reports `freed=0` and leaves the image unchanged.
- `scripts/qemu-serial-inject.py` always passes `-cpu cortex-a76`, which KVM rejects, so the stop-at-mount KVM runs used a direct QEMU command line and a host SIGKILL when `fat: mount` appeared.

## What this does not prove

- Not a journal, not power-loss proof, and not crash-atomic rename. Torn sectors and reordered disk writes are not modelled.
- No recovery of lost data: an orphan can hold the bytes of a lost result, and freeing it does not bring them back.
- QEMU `virt` virtio-blk only (`cache=writethrough`), not real hardware or other disks. The **virtual SError** paths are unchanged.
- Only FAT16 as ctos writes it (FAT1 first). A volume written by another system that treats FAT2 as newer is outside this scope.
- The untargeted timed SIGKILL cuts on `cts-pi51` produced no orphan, so they do not show reclaim of an orphan; they show that such cuts left the volume consistent.
