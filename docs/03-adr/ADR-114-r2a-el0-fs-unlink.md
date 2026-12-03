# ADR-114 R2a — EL0 `fs_unlink` (SYS 29)

- Status: **Proposed.** First R2 slice of [ADR-114](ADR-114-first-target-workload-record-processing.md). It adds one EL0 syscall and its probe. It changes no claim: the ADR-114 row and the R1 row stay **Planned**. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-03 (CET)
- Base: main `892dfb2e` (after [#179](https://github.com/artofdream/ctos/pull/179), R1 spec).
- Machine: on-prem amd64 host, throwaway clone. Local `./scripts/qemu-smoke.sh` (TCG). No cloud, no CloudAgent, no `kvm-recheck` dispatch.
- Asked by: the user, 2026-12-03 ("go" on the first R2 slice, relayed).

ctos stays a research / teaching kernel: not production, not a "secure OS", not POSIX.

## Question

The R1 golden run assumes `/workout` does not exist before the run ([R1 spec](ADR-114-r1-record-spec.md), "Fit with today's limits"). There is no seek and no truncate, and `fs_create` on an existing name fails. So the app cannot start over on a second run, and a later R4 restart path cannot drop an incomplete `/workout`. Which missing op comes first?

## Decision (proposed)

Expose the kernel's existing thin-VFS delete ([ADR-057](ADR-057-fat16-delete.md) FAT16 root delete, memfs unlink) to EL0 as **`SYS_FS_UNLINK` = 29**, with a `libctos::fs_unlink(path)` wrapper. It is the smallest missing prerequisite: the kernel code exists and is probed (`fat: delete`); only the EL0 door was missing.

| `x0` / `x1` | Behaviour | Return |
| --- | --- | --- |
| path pointer / length | Copy the path from EL0 (ADR-094 permission check, `PATH_MAX` 16), check thin-VFS grammar (flat `/name`), route by prefix (`/mem…` memfs, else FAT16), delete the file, free its cluster chain, drop open handles to that name | `0` Ok, `1` Missing, `2` BadPath, `u64::MAX` other |

- **Directories are never matched.** The FAT16 dirent walk skips directory entries, so `fs_unlink("/fdir")` returns `1` Missing and leaves the directory. Directory removal stays a kernel-only rmdir ([ADR-077](ADR-077-fat16-nested-rmdir.md)).
- **Nested paths** (`/a/b`) fail the flat grammar and return `2`. FAT16 delete is root-only today.
- **Fail closed:** a pointer EL0 may not read returns `2` with exactly one refusal by the ADR-094 check; any other VFS error (for example a failed chain free) returns `u64::MAX`.
- Not POSIX `unlink`: no link counts, no "delete while open, keep reading" semantics (open handles to the name are dropped), no rename, no `fsync`, no durability promise.

## Probes

| Marker | Where | Proves |
| --- | --- | --- |
| `libctos: fat-unlink` | `user/fat-libctos` (FAT `/fatdemo`), after `libctos: fat-grow` | `fs_unlink("/egrow")` = 0 on the 600-byte, two-cluster file; `fs_open("/egrow")` = 0 afterwards; a second `fs_unlink("/egrow")` = 1; `fs_unlink("egrow")` (no `/`) = 2. Any miss prints `libctos: fat-fail` and the smoke fails. |
| `el0: sys-ptr denied sys=fs_unlink nr=29 read kernel-stub` | ADR-094 sweep | the new pointer-taking syscall is refused on the `_start` stub page |
| `el0: sys-ptr sweep syscalls=8 denied=8` | ADR-094 sweep | the sweep now covers 8 pointer-taking syscalls (was 7) |
| `#[test_case] fs_unlink_codes_fail_closed` | `cargo test` | `FsError` → return-code map; everything but Ok / Missing / BadPath is `u64::MAX` |
| `#[test_case] syscall_numbers_are_documented` | `cargo test` | `SVC #29` encoding |

`/fatdemo` keeps `libctos: fat-ok` as its last UART line (16 bytes), so the loader's `run_image_expecting` length check is unchanged. Because `/egrow` is now deleted at the end of each run, the next run takes the `fs_create` branch again instead of `fs_open`.

## Remaining R2 features (one finding, one PR each; not here)

1. **Workload app skeleton**: `user/work-libctos` (`/workapp` slot), golden `/workin` placed on the FAT16 image by `scripts/mkfat16.py`, `work: ok` / `work: fail reason=…` markers, byte compare of `/workout` against `tests/fixtures/adr114/workout`. Uses `fs_unlink` to clear a stale `/workout`.
2. **Run timing for the `ticks=` field**: EL0 cannot read CNTPCT today (no `CNTKCTL_EL1` setup), so either a kernel-side CNTPCT bracket around the trip (ADR-046 style) or a `SYS_*` time call. Measure first; threshold *TBD-by-sponsor*.
3. **`FILE_MAX` above 1 KiB**: only for the larger data size the sponsor sets; the R1 golden files fit today.
4. **Replace / durability point**: EL0 `rename` (or a documented new-file convention) and an `fsync`-like call or write-through statement, needed by R3 interrupted write and R4 restart.
5. **Fixed EL0 buffer arena** (instead of a heap), only if the app outgrows its stack page.

R3 negatives (including a **virtual SError** during a run, which keeps the [ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md) fail-closed path) and R4 soak / limits / restart come after R2.

## Consequences

- One new public syscall number (29). Unknown immediates still park.
- The ADR-094 sweep summary changes from `syscalls=7 denied=7` to `syscalls=8 denied=8`; the smoke requires the new line. The historical ADR-094 and ADR-091 S9 evidence rows describe the sweep as it was on their dates and are not rewritten.
- No ledger row flips. A new R2a row records the probe status by evidence.
