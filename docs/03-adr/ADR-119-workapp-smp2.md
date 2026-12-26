# ADR-119 — Record app (`/workapp`) under the two-core scheduler (opt-in `workapp-smp2`)

- Status: **Accepted** (2026-12-26 CET). Merged via [#221](https://github.com/artofdream/ctos/pull/221) (`9bfc7226`, reviewed head `4d64a930`); green `main` CI on `9bfc7226`: [smoke 51592910170](https://github.com/artofdream/ctos/actions/runs/51592910170), [archify-honesty 51592910309](https://github.com/artofdream/ctos/actions/runs/51592910309), [pages 51592910164](https://github.com/artofdream/ctos/actions/runs/51592910164), including the opt-in `-smp 2` job (`workapp-smp2` ok, both negatives caught). Also green `main` CI on `86330233`: [smoke 51903549653](https://github.com/artofdream/ctos/actions/runs/51903549653), [archify-honesty 51903549589](https://github.com/artofdream/ctos/actions/runs/51903549589), [pages 51903549623](https://github.com/artofdream/ctos/actions/runs/51903549623). GHA CI covers the TCG `-smp 2` checks only; the Raspberry Pi 5 KVM evidence below is the on-prem per-board record (CI does not run KVM guests). Changes **no claim**; does not widen ADR-091 rev 4, ADR-106, ADR-114, ADR-116, ADR-117, or ADR-118, and does not claim that EL0 is isolated. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-24
- Follows: [ADR-105](ADR-105-smp-s5-concurrent-el0-runq.md) (S5 shared run queue), [ADR-114](ADR-114-first-target-workload-record-processing.md) (target workload, FAT `/workapp`), [ADR-116](ADR-116-smp-s6-irq-preempt.md) (S6 IRQ-driven preemption), [ADR-117](ADR-117-smp-s7-gicv2-sgi-ipi-reschedule.md) (S7 SGI/IPI wakeups), [ADR-118](ADR-118-psci-system-off-exit-and-pi5-kvm-evidence.md) (opt-in `psci-exit` used for the KVM runs below).
- **Claim boundary (unchanged):** This ADR does **not** widen [ADR-091 revision 4](ADR-091-el0-isolated-accept-draft.md), [ADR-106](ADR-106-smp-claim-sentence-proposal.md), [ADR-114](ADR-114-first-target-workload-record-processing.md), [ADR-116](ADR-116-smp-s6-irq-preempt.md), [ADR-117](ADR-117-smp-s7-gicv2-sgi-ipi-reschedule.md), or [ADR-118](ADR-118-psci-system-off-exit-and-pi5-kvm-evidence.md). It does not claim that EL0 is isolated. The KVM evidence below applies **only to QEMU `virt` KVM guests on the two Raspberry Pi 5 boards (`cts-pi5` and `cts-pi51`)**, reported per board, and does **not** cover bare-metal Raspberry Pi boot or other machines.
- The default single-core build and its full smoke are unchanged; everything here is behind the opt-in feature `workapp-smp2` (built on `smp2-probe`).

## Context

Through S7 the two-core scheduler ran only small synthetic EL0 probe tasks. The ADR-114 record app `/workapp` (loaded from FAT16, reading `/workin`, writing `/worktmp`, syncing and renaming it over `/workout`) ran only on the default single-core path, in the shared user address space. This slice asks whether the real record app can run as one task of the two-core scheduler, next to other preemptible EL0 tasks, and still produce the byte-exact 447 B golden `/workout`.

## Decision

### 1. `/workapp` as a task on the shared run queue (`src/smp.rs`, `src/loader.rs`)

- New opt-in feature `workapp-smp2 = ["smp2-probe"]`; `workapp-smp2-no-preempt = ["workapp-smp2"]` is the fail-closed negative build (EL0 entered with IRQs masked).
- After S7, core 0 reads the `/workapp` ELF from FAT and loads it with `loader::load_elf_into_task_space` into its own per-task `TaskSpace` (separate TTBR0 root and ASID slot). Two companion preemptible EL0 tasks (the S6 probe loops) are created next to it, and all three are placed on the shared locked run queue (`src/runq.rs`). Both cores pull tasks from that queue and run them with ~2 ms CNTP ticks for IRQ preemption.

### 2. User-pointer checks and copies against the running task's address space (`src/syscall.rs`, `src/paging.rs`, `src/exception.rs`)

- Under `smp2-probe`, when the current EL0 context has its own task TTBR0 (different from the shared user TTBR0), `user_range_ok`, `copy_from_user` and `copy_to_user` walk that task's page tables (`paging::ttbr_el0_translate`) and copy through the kernel's linear mapping of the resolved frames. Otherwise the previous path is used.
- On return to EL0, `stay_at_el0` restores the active per-CPU user TTBR0 instead of always the shared one.

### 3. Serialized file-system and UART system calls (`src/syscall.rs`)

- Under `workapp-smp2`, `SYS_UART_WRITE` and the `SYS_FS_*` calls (`CREATE`, `OPEN`, `READ`, `WRITE`, `CLOSE`, `MKDIR`, `UNLINK`, `RENAME`, `SYNC`) take one coarse spin lock (`SMP_SYSCALL_IO_LOCK`). EL1 runs system calls with IRQs masked and IRQ handlers never take this lock.

### 4. Staged placement so `/workapp` itself runs on both cores (`src/smp.rs`, `src/runq.rs`)

In the first version of this slice the pass condition only required at least one migration summed over **all** tasks. On `cts-pi51` KVM at `34ee199e`, `/workapp` itself ran only on cpu1 in three of five runs (`cpu0=0 ... migrations=0`), so that condition did not show that the app itself used both cores.

The app is now placed in stages, by restricting which core may pick it (`runq::pick_skipping`), not by retries or timing:

- Stage 0: only cpu0 may pick `/workapp`, so its first slice runs on cpu0.
- Stage 1: once `/workapp` has been preempted on cpu0, only cpu1 may pick it, so its next slice runs on cpu1 and the app migrates.
- Stage 2: once `/workapp` has been preempted on cpu1, either core may pick it.

The pass condition now also requires the app's own counters: `cpu0 >= 1`, `cpu1 >= 1` and `migrations >= 1` on the `smp: workapp run` line. Without preemption the app finishes its first slice on cpu0 and never leaves stage 0, so it stays on one core and the check fails closed.

### 5. Markers and host checker

- `smp: workapp go cpu0+cpu1 elf=<n> tasks=3`
- `work: ok records=33 rejected=22 ticks=<n>`
- `smp: workapp run cpu0=<n> cpu1=<n> preempts=<n> migrations=<n> exit=0 peer_cpu0=<n> peer_cpu1=<n> peer_done=2/2` (the `cpu0`, `cpu1` and `migrations` fields are `/workapp`'s own)
- `smp: workapp check preempt0=<n> preempt1=<n> migrations=<n> workout=447 tmp=gone frame_leaks=0 handle_leaks=0 viol=0` (`migrations` here is summed over all three tasks)
- Pass: `smp: ok cpu0+cpu1 workapp runq=shared io_lock=spin preempt=irq workout=447 leaks=0 viol=0`
- `scripts/qemu-smoke.sh` `workapp_smp2_check` requires these lines, with `cpu0`, `cpu1` and `migrations` non-zero on the `run` line, and compares the guest `/workout` byte-for-byte with `tests/fixtures/adr114/workout`. It runs inside the opt-in `-smp 2` smoke (`CTOS_SMP2_ONLY=1`, and the non-required CI job "QEMU -smp 2 bring-up").
- Negatives: `-smp 1` must fail the checker and print `smp: cpu1 missed seen=0x0`; `workapp-smp2-no-preempt` must fail the checker and print `smp: workapp missed no-preempt preempt0=0 preempt1=0 ticks0=0 ticks1=0`.

## Evidence (2026-12-24 CET, commit `0c4f8761`)

### QEMU TCG on `cts-i9` (x86_64 host, `-cpu cortex-a76`)

- `CTOS_SMP2_ONLY=1 ./scripts/qemu-smoke.sh`: exit `0`. Positive run: `smp: workapp run cpu0=4 cpu1=4 preempts=7 migrations=7 exit=0 peer_cpu0=6 peer_cpu1=6 peer_done=2/2`, `smp: workapp check preempt0=8 preempt1=9 migrations=10 workout=447 tmp=gone frame_leaks=0 handle_leaks=0 viol=0`, ok line printed, `/workout` golden.
- Five extra positive runs: all five printed the ok line and matched the golden `/workout`; `/workapp` itself had `cpu0=4 cpu1=4 migrations=7` in every run. (The inject harness returns `124` when it stops the guest at `smp: done`; `qemu-smoke.sh` ignores that code too, so pass/fail was decided from the markers and the golden file.)
- Negatives: `-smp 1` caught (`smp: cpu1 missed seen=0x0`); `workapp-smp2-no-preempt` caught (`smp: workapp run cpu0=1 cpu1=0 preempts=0 migrations=0 ...`, `smp: workapp missed no-preempt preempt0=0 preempt1=0 ticks0=0 ticks1=0`).

### QEMU `virt` KVM guests, per board (`--features workapp-smp2,psci-exit`, `CTOS_KVM=1 CTOS_QEMU_SMP=2`)

A run counts as a pass only if the runner exits `0`, `ctos: psci-exit status=ok` is present, the ok line is present (matched with `grep -F`), the `run` line shows the app's own `cpu0`, `cpu1` and `migrations` all non-zero, and `/workout` is the 447 B golden file.

| Board | Run | `/workapp` cpu0 | `/workapp` cpu1 | `/workapp` migrations | Result |
|---|---|---|---|---|---|
| `cts-pi5` | 1 | 2 | 2 | 3 | pass |
| `cts-pi5` | 2 | 4 | 3 | 6 | pass |
| `cts-pi5` | 3 | 3 | 2 | 4 | pass |
| `cts-pi5` | 4 | 2 | 3 | 3 | pass |
| `cts-pi5` | 5 | 3 | 2 | 4 | pass |
| `cts-pi51` | 1 | 4 | 3 | 6 | pass |
| `cts-pi51` | 2 | 3 | 2 | 4 | pass |
| `cts-pi51` | 3 | 4 | 2 | 4 | pass |
| `cts-pi51` | 4 | 3 | 2 | 4 | pass |
| `cts-pi51` | 5 | 3 | 4 | 5 | pass |

- `cts-pi5`: 5/5 pass; every run `leaks=0 viol=0`, `tmp=gone`. Temperature 58.2 °C before the build, 64.8 °C just before and after the runs; `throttled=0x0`.
- `cts-pi51`: 5/5 pass; every run `leaks=0 viol=0`, `tmp=gone`. Temperature 67.0 °C before the build, 74.7 °C just before the runs, 73.6 °C after; `throttled=0x0`. An unrelated ADR-120 build was running on `cts-pi51` during this time.
- Negatives on both boards, both fail-closed (runner exit `1`, `ctos: psci-exit status=fail`, no ok line): `-smp 1` printed `smp: cpu1 missed seen=0x0`; `workapp-smp2-no-preempt,psci-exit` printed `smp: workapp run cpu0=1 cpu1=0 preempts=0 migrations=0 exit=0 peer_cpu0=0 peer_cpu1=2 peer_done=2/2` and `smp: workapp missed no-preempt preempt0=0 preempt1=0 ticks0=0 ticks1=0`.

### Earlier runs at `34ee199e` (before staged placement, for comparison)

- `cts-pi51` KVM: five runs exited `0` with golden `/workout`, but `/workapp` itself had `cpu0=1 cpu1=2 migrations=1`, `cpu0=0 cpu1=2 migrations=0`, `cpu0=1 cpu1=1 migrations=1`, `cpu0=0 cpu1=2 migrations=0`, `cpu0=0 cpu1=2 migrations=0`.
- `cts-pi5` KVM: five runs exited `0` with golden `/workout`; `/workapp` itself had `cpu0=1 cpu1=3 migrations=2`, `cpu0=3 cpu1=2 migrations=4`, `cpu0=3 cpu1=2 migrations=4`, `cpu0=3 cpu1=2 migrations=4`, `cpu0=4 cpu1=2 migrations=4`.
- The pass counter printed `0/5` in both of those passes although every run printed the ok line. Cause: the counter matched with the regular expression `^smp: ok cpu0+cpu1 workapp ...`, where `+` means "one or more of the preceding character", so it never matched the literal `+`. Checked on raw logs: `grep -F 'smp: ok cpu0+cpu1 workapp'` finds the line, the old expression does not, and the escaped `cpu0\+cpu1` does. The `ctos: psci-exit` lines were matched and printed normally.

## What this does not claim

- Does **not** claim bare-metal boot on Raspberry Pi hardware, or KVM results on other machines.
- Does **not** widen ADR-091 rev 4, ADR-106, ADR-114, ADR-116, ADR-117, or ADR-118, and does not claim that EL0 is isolated.
- Does **not** cover multi-core soak runs, more than three tasks, or a second real application on the other core; the companion tasks are the S6 probe loops.
- Not production, not a "secure OS".
