# ADR-114 R2d — Replace and durability point: EL0 `fs_rename` (SYS 30) and `fs_sync` (SYS 31)

- Status: **Accepted.** Fourth R2 slice of [ADR-114](ADR-114-first-target-workload-record-processing.md). It adds two EL0 syscalls, a virtio-blk flush, and changes how the record app writes its result. It changes no claim: the ADR-114 row and the R1 row stay **Planned**. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-13 (CET)
- Base: main `725261e6` (after [#185](https://github.com/artofdream/ctos/pull/185), R2c ticks).
- Machine: on-prem amd64 host, throwaway clone. Local `./scripts/qemu-smoke.sh` (TCG). No cloud, no CloudAgent, no `kvm-recheck` dispatch.
- Asked by: relayed brief, 2026-12-13 ("next R2 slice: rename and a durability point"), under the standing go for the R2 slices as relayed.
- Accepted: **2026-12-13 15:27 CET**, by the user, who explicitly agreed and approved three spec choices (below). [#186](https://github.com/artofdream/ctos/pull/186) was merged by the user on 2026-12-13 at 15:26 CET as `7e5cba87`. Earlier R2 slice pages stay **Proposed**; this page records the user's acceptance of R2d only.

## Accepted spec choices (user, 2026-12-13 15:27 CET)

1. **Temp name `/worktmp`.** The path grammar allows no `.`, so `/workout.tmp` is not a legal name.
2. **A rename replaces an existing `/workout`.** The app never deletes the last good result first.
3. **A failed run keeps the previous complete `/workout`.** The failure shows as `work: fail reason=…` and exit code 1, not as a missing file.

Acceptance does not change the caveats on this page: the FAT16 rename is **not crash-atomic**, and the `fs_sync` flush is **not power-loss proof**. No interrupted-write test exists yet (R3).

ctos stays a research / teaching kernel: not production, not a "secure OS", not POSIX. Passing on QEMU says nothing about real disks or real power loss.

## Question

[ADR-114](ADR-114-first-target-workload-record-processing.md) criterion 4 (R3, interrupted write) expects *either the old output or the complete new output* to be visible after a stop, never a half-written file accepted as valid, and says "no atomic replace (write-temp-then-rename) and no durable commit point" is a gap. The [R1 rule](ADR-114-r1-record-spec.md) already makes a trailer-less `/workout` incomplete, but through R2c the app still wrote `/workout` in place (after unlinking the old one), so every run had a window with no good result and a half-written one. What is the smallest door that lets the app write elsewhere, make that durable, and switch names?

## Decision (proposed)

Two syscalls, a `libctos` wrapper each, and one change to the app.

| Nr | Call | Arguments | Behaviour | Return |
| --- | --- | --- | --- | --- |
| 30 | `fs_rename(old, new)` | `x0`/`x1` old path, `x2`/`x3` new path | Both paths are copied from EL0 (ADR-094 check, `PATH_MAX` 16, flat `/name` grammar) and must resolve to the **FAT16** mount. Rename the root file `old` to `new`. If `new` exists as a **file** it is replaced. Open handles to either name are dropped. | `0` Ok, `1` source Missing, `2` BadPath, `u64::MAX` other |
| 31 | `fs_sync(fd)` | `x0` = fd of an open FAT file | Re-read the file's dirent and require its first cluster and size to match the handle, then ask the virtio-blk device to flush (`VIRTIO_BLK_T_FLUSH`). | `0` only when the dirent matches **and** the device completed the flush, else `u64::MAX` |

- **`fs_rename` details.** Same directory only (the FAT16 root is the only directory). Directories are never matched as a source (`1`), and a directory as target is refused (`u64::MAX`). Memfs paths and a mixed pair (`/kprobe` → `/x`) are `2`. Renaming a name onto itself is `2` (fail closed, no silent no-op). The path grammar has no `.`, so `/workout.tmp` is **not a legal name**; the temp name is `/worktmp` (spec choice below). Not POSIX `rename`.
- **`fs_sync` details.** Not POSIX `fsync`. It takes an fd, not a path, and has no pointer, so it is **not** part of the ADR-094 pointer sweep. A memfs fd, fd 0, a closed fd, or a dirent that no longer matches the handle is `u64::MAX`. If the device did not offer `VIRTIO_BLK_F_FLUSH` the call is `u64::MAX`: there is no "assumed durable" path.
- **virtio-blk.** The driver now negotiates `VIRTIO_BLK_F_FLUSH` (device feature bit 9) when the device offers it, and `virtio::flush()` sends one `VIRTIO_BLK_T_FLUSH` request (two descriptors, no data) and waits for status OK with the same 2 s timeout as a sector transfer. Sector reads and writes are unchanged.

### What `fs_sync` guarantees, and what it does not

What it is: every FAT write in this kernel (`fs_create`, `fs_write`, the dirent update, `fs_rename`, `fs_unlink`) goes straight to `virtio::write_sector`, which submits one request and **waits for the device's OK status** before returning. There is no kernel block cache or write-back queue, so there is nothing else to flush on the guest side. What was missing was a way to ask the *device* to persist what it already acknowledged. `fs_sync` is that ask, plus a read-back of the file's dirent.

What `fs_sync` returning `0` means: (1) the dirent on the disk matches the open file (first cluster and size), (2) the device completed a flush request issued after every write made so far.

What it does **not** mean:

- **Not power-loss proof.** QEMU's smoke drive uses `cache=writethrough`, and under TCG on a file-backed raw image a flush says nothing about a real disk or real power loss. The claim ends at "the virtual device completed a flush".
- **Not ordering of the FAT, dirent and data writes against a crash.** `fs_sync` does not reorder or batch anything; the write order is the one in `src/fat.rs` (`fs_create`: FAT entry, then dirent, then zeroed cluster; `fs_write`: extend chain, data sector, then dirent size). A stop in the middle of a write leaves what that order leaves (for example the dirent size trails the data).
- **Not a barrier between two files.** One flush after the last write makes everything acknowledged so far durable; it does not tell you which file.
- **No journal, no fsck, no repair.** A stop can leak clusters; nothing reclaims them.

### What `fs_rename` does and does not give (FAT16)

Every step below is one 512-byte sector write. "Atomic" here assumes a 512-byte device write is not torn; that assumption is **not proven** and no power-cut test exists yet (that is R3).

| Case | Writes | After a stop between writes | Atomic? |
| --- | --- | --- | --- |
| `new` absent | rewrite the 11 name bytes of the source dirent in place | before: old name, after: new name. Nothing in between. | one sector write |
| `new` present, both dirents in the **same** root sector | one write: source dirent marked `0xE5` **and** target dirent repointed at the source chain and size; then free the old target chain | before: old target; after the write: new target. A stop before the free leaks the old chain. | the switch is one sector write; the free is separate |
| `new` present, dirents in **different** root sectors | (1) source dirent `0xE5` (its chain stays allocated), (2) target dirent repointed (the visible switch), (3) free the old target chain | stop after (1): the new result is lost (clusters stay allocated, unreferenced) and the **old target is intact**; stop after (2): new target visible, old chain leaked | **not** one write; no half-new target in any state |

The order in the third row is deliberate: the other obvious order (repoint the target first, delete the source second) leaves two dirents on one chain after a stop, and a later `fs_unlink` of the leftover temp name would free the other file's data. With this order no stop point cross-links a chain, so the app's "remove a stale `/worktmp` first" rule is safe after any stop.

So: rename never exposes a half-new target and never needs the app to delete the old result first, but it is **not crash-atomic on FAT** in the sense of "all or nothing in every case": the cost of a stop is a leaked chain or a lost new result, never a corrupt or half-written `/workout`. Showing more than that needs an interrupted-write test, which is R3.

### The app

`work-libctos` now runs: `fs_unlink("/worktmp")` (Ok or Missing; a stale one is never reused) → size `/workin` → `fs_create("/worktmp")` → stream the result into it → `fs_sync(fd)` → close both → `fs_rename("/worktmp", "/workout")`. `/workout` is never opened for writing. On any failure before the rename the app removes `/worktmp` and leaves the **previous `/workout` untouched**. The marker, `ticks=` and exit status are unchanged; `ticks=` now also covers the sync and the rename.

### Choices made against the R1 / ADR-114 text (temp name, replace and failed run accepted by the user on 2026-12-13; the others stand as written)

| Point | The text says | R2d does | Why |
| --- | --- | --- | --- |
| Temp name | the brief suggested `/workout.tmp` | `/worktmp` | The thin-VFS grammar is flat, 1–8 chars of `[a-z0-9_-]`, no `.`. `/workout.tmp` is a `BadPath` and FAT 8.3 would also need an extension. |
| Replace | "rename over `/workout`" | rename replaces an existing file target in the kernel | The app then never has to delete the last good result first. A rename onto a directory, and a rename onto itself, are refused. |
| `fs_sync` takes an fd | "an fsync-like call" | fd, not path | Matches the open handle; no second path copy; not in the pointer sweep. |
| Flush unsupported | "durability point or write-through statement" | `fs_sync` fails closed (`u64::MAX`) if the device has no flush | The app then reports `work: fail reason=io`; it never claims durability it did not get. QEMU virt offers the feature; a device that does not would fail the smoke, which is the honest outcome. |
| Failed run | R1: any non-complete `/workout` must not be treated as a result; ADR-114 criterion 4: old output or complete new output | a failed run leaves the **previous complete `/workout` visible** (it used to be deleted first) and removes the temp | This is the "old output or complete new output" the criterion asks for. The signal that this run failed is the `work: fail reason=` marker and exit status 1, **not** the absence of `/workout`. A reader must not infer success from `/workout` alone. |
| Failure token | R1 has a fixed token list | rename, sync, or temp-cleanup failures map to `io` | No new token invented. |
| Pointer sweep | pointer-taking syscalls join the ADR-094 sweep | `fs_rename` has **two** pointers, so the sweep has two cases for it: the old pointer (stub page) and the new pointer (valid EL0 data path for the first, stub page for the second). The summary counts syscalls, not arguments: `syscalls=9 denied=9`. The two `fs_rename` lines count as one syscall denied only if both were refused. | The accepted ADR-094 / ADR-091 S9 wording says 7, and #182 added a dated note for 8. This slice adds the same kind of dated note for 9 and rewrites nothing accepted. `fs_sync` takes no pointer, so it is not in the sweep. |

## Probes

| Check | Where | Proves |
| --- | --- | --- |
| `libctos: fat-rename` | `user/fat-libctos` (FAT `/fatdemo`), after `libctos: fat-unlink` | write + `fs_sync` + `fs_rename` moves the bytes (old name gone, new name holds `ren1`); a rename onto an existing file replaces it (`ren2`); missing source = 1; bad old path = 2; bad new path = 2; onto itself = 2; a refused rename changes nothing; `fs_sync(0)` and `fs_sync` of a closed fd are refused. Any miss prints `libctos: fat-fail`. |
| `el0: sys-ptr denied sys=fs_rename nr=30 read kernel-stub` and `… sys=fs_rename_new nr=30 read kernel-stub` | serial | both pointers of the new syscall are refused by the ADR-094 check, one refusal each |
| `el0: sys-ptr sweep syscalls=9 denied=9` | serial | the sweep now covers 9 pointer-taking syscalls (was 8) |
| `work: ok records=33 rejected=22 ticks=<n>` and `mkfat16: check-workout ok file=/workout bytes=447` | serial, host | the golden compare, both fail-closed negatives and `ticks>0` still pass with the new write path |
| stale `/worktmp` and stale `/workout` | smoke image | the smoke image is built with `--stale-work` (a 600-byte, two-cluster, trailer-less `/worktmp` and an old complete-looking `/workout`). After the run the host check requires `/worktmp` **gone** and `/workout` equal to the golden file, so a stale temp was removed and a stale result was replaced. |
| leftover-temp negative | host | a freshly built `--stale-work` image is run through `--check-workout`; it must fail with `WORKTMP still present`. If it passes, or fails for another reason, the smoke fails. |
| `#[test_case]` `fat16_rename_moves_and_replaces`, `fat16_rename_replace_across_root_sectors`, `fat16_rename_refusals_change_nothing`, `fat16_sync_fails_closed_on_bad_handles`, `fs_rename_and_sync_codes_fail_closed`, `syscall_numbers_are_documented` | `cargo test` | the FAT rename (target absent, same-sector replace, different-sector replace, directory / missing / grammar / memfs refusals, handle dropping), the sync refusals and the code maps and numbers |
| `build.rs` `assert_work_payload`, `assert_fat_payload` | build | the app ELFs encode SVC 30 and 31, no reserved SVC 0–2, and keep `/worktmp` / `libctos: fat-rename` in `.rodata` |

Not probed here, on purpose: a stop between the writes of a rename or of a `fs_write` (R3 interrupted write), power-loss behaviour, a flush on a device that lacks the feature, and a **virtual SError** during a run (which keeps the existing [ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md) fail-closed path; this ADR claims no survival).

## Remaining R2 items (one finding, one PR each; not here)

1. **`FILE_MAX` above 1 KiB**: only for a larger data size the sponsor sets; the R1 golden files fit today.
2. **Fixed EL0 buffer arena** instead of a heap, only if the app outgrows its stack page (it does not today).

R3 negatives (malformed file, memory exhaustion, app fault, **interrupted write using this slice's rename and sync**, and a **virtual SError** during a run) and R4 soak / limits / restart come after R2. The sponsor still sets any performance threshold after a baseline.

## Consequences

- `virtio-blk` setup now accepts `VIRTIO_BLK_F_FLUSH` if offered (the secondary read-only FAT32 disk also negotiates it; it never sends a flush).
- The record app no longer deletes a previous `/workout` at the start of a run, and a failed run no longer removes it. The R2b page's "the next run unlinks it" for an over-sized run is superseded by this page; that text is a record of R2b and is not rewritten.
- Kernel and `libctos` expose numbers 30 and 31; `docs/framework/syscall.md` lists them.
- No ledger row flips. A new R2d row records the probe status by evidence. The Verified R2a and R2b rows are left as they were.
