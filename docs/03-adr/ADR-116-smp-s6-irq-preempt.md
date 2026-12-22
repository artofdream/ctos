# ADR-116 — SMP slice S6: IRQ-driven preemption across cores and per-core timer ticks

- Status: **Accepted** (2026-12-22 CET). Merged via [#211](https://github.com/artofdream/ctos/pull/211) (`f0e216d6`); green `main` CI: [smoke 51056947071](https://github.com/artofdream/ctos/actions/runs/51056947071), [archify-honesty 51056947120](https://github.com/artofdream/ctos/actions/runs/51056947120), [pages 51056947220](https://github.com/artofdream/ctos/actions/runs/51056947220). Changes **no claim** beyond the S6 ledger row; does not widen ADR-091 rev 4 or ADR-106.
- Date: 2026-12-22
- Follows: [ADR-100](ADR-100-smp-race-story-plan.md) (SMP plan), [ADR-105](ADR-105-smp-s5-concurrent-el0-runq.md) (S5 concurrent EL0 and run-queue lock; implements its "Proposed next (not started)" item: *"IRQ-driven preemption across cores; per-core timer ticks counted separately"*), [ADR-106](ADR-106-smp-claim-sentence-proposal.md) (accepted multi-core claim sentence, unchanged).
- `_start` untouched. The default single-core build keeps its behaviour and its full smoke.

**ADR-091 revision 4 (one core) and ADR-106 are unchanged.** S6 lives strictly inside the opt-in `smp2-probe` build and does not widen any accepted claim.

## Context

In [ADR-105](ADR-105-smp-s5-concurrent-el0-runq.md) (S5), both cores pick private-`TaskSpace` EL0 tasks from a spin-locked run queue (`src/runq.rs`) and run them concurrently with allocator ASIDs, but each trip runs non-preemptively from `ERET` to `SYS_EXIT`. Both `ADR-105` ("Proposed next") and `ADR-106` (explicit limit: *"there is no preemptive cross-core scheduler"*) left IRQ-driven preemption across cores and per-core timer tick counting for the next SMP slice.

In addition, `src/timer.rs` previously tracked only a single global `TICKS` counter, and `handle_irq_lower_el` checked that global counter to decide whether the local core's CNTP timer had fired.

## Decision

### 1. Per-core CNTP timer tick counters (`src/timer.rs`, `src/exception.rs`)

- Add `PER_CPU_TICKS: [AtomicU64; percpu::NCPU]` in `src/timer.rs`, incremented for `percpu::id()` on each CNTP PPI 30 interrupt alongside the existing global `TICKS` counter (so the default single-core build and tests are unchanged).
- Expose `timer::cpu_tick_count(cpu)`, `timer::tick_count_this_cpu()`, and `timer::interval_ticks()`.
- `handle_irq_lower_el` now checks `timer::tick_count_this_cpu()` instead of the global `tick_count()`, preventing a tick on one core from being misattributed to another core.

### 2. Full EL0 frame save/resume on lower-EL timer IRQ (`src/exception.rs`, `src/smp.rs`)

- Under `#[cfg(feature = "smp2-probe")]`, add `exception::El0Frame` (`x[0..30]`, `lr`, `elr`, `spsr`, `sp_el0`) and `exception::eret_to_el0_frame_ttbr(frame, uttbr)` to enter or resume an EL0 task with all 31 GPRs, `ELR_EL1`, `SPSR_EL1`, and `SP_EL0` restored through the TTBR1 high alias of `frame`.
- In `handle_irq_lower_el`, when `timer_ticked` is true on a core that has S6 preemption armed (`smp::try_preempt_el0(ctx)`), save `ctx.x`, `ctx.lr`, `ctx.elr`, `ctx.spsr`, and `SP_EL0` into the core's banked save slot, clear `el0::ACTIVE`, and unwind cleanly via `return_from_el0(ctx)`.
- Back at EL1, `s6_run_slice` copies the saved `El0Frame` into the task, releases the core's ASID reservation (`asidgen::release_cpu()`), restores kernel `TTBR0`, and returns the task to the shared run queue as runnable (`runq::put(id, false)`), allowing either core to pick and resume it.

### 3. S6 cross-core preemption & migration probe (`smp2-probe`, after S5)

1. Core 0 resets `runq`, spawns **3** tasks (`S6_TASKS[0..3]`), each with its own private `TaskSpace` (execute-only text, RW data, RW stack), allocator ASID, unique 64-bit magic, callee-saved register canary (`x19`, also mirrored at `[sp, #0]`), and high-GPR canary (`x28`).
2. Both core 0 and core 1 arm their own banked GICv2 CNTP PPI 30 (`timer::init()`, ~10 ms interval, `EL0PCTEN` enabled) and synchronize at a start barrier.
3. Each EL0 task loops for ~3.5 timer intervals (~35 ms of `CNTPCT_EL0`) while repeatedly checking `[sp, #0] ^ x19 == 0`, then writes `(magic ^ corrupt, iters, x28)` to `TASK_DATA_VA` and calls `SVC #16` (`SYS_EXIT`).
4. Both cores pick from `runq`, run preemptible slices with IRQs unmasked (`SPSR_EL0_IRQ_ENABLED`), re-enqueue preempted tasks (`runq::put(id, false)`), and finish exited tasks (`runq::put(id, true)`).
5. Core 0 stops its timer, waits for core 1 to stop its timer, frees all 3 `TaskSpace`s, and checks:
   - separate per-core CNTP tick deltas `cpu0 >= 1` and `cpu1 >= 1` (`smp: s6 ticks cpu0=<n> cpu1=<m>`);
   - IRQ-driven preemptions on both cores (`cpu0 >= 1`, `cpu1 >= 1`), at least one cross-core mid-execution task migration (`migrations >= 1`), all 3 tasks completing with intact magic and GPR/stack canaries (`done=3/3`), and `runq::violations() == 0` (`smp: s6 preempt ...`);
   - pass line: `smp: ok cpu0+cpu1 s6 preempt=irq ticks=percpu migrated=yes`.
6. Core 1's ADR-105 fatal nested-BRK stack check runs immediately after S6 completes (or immediately after S5 if S5 failed, e.g. on `asid-reserve-drop-probe`), preserving the exact `smp: s5 cpu1 fatal nested stack=own cpu=1` marker.

### 4. Negative build `preempt-no-irq-probe`

- Cargo feature `preempt-no-irq-probe = ["smp2-probe"]` enters S6 EL0 tasks with `SPSR_EL0_MASKED` (IRQs masked) so CNTP never preempts either core.
- The probe must print `smp: s6 missed no-preempt cpu0=0 cpu1=0 ticks0=0 ticks1=0` and withhold `smp: ok cpu0+cpu1 s6 ...`; `smp2_check` in `scripts/qemu-smoke.sh` must fail.

## What this does not prove

- QEMU `virt` TCG (`-cpu cortex-a76 -smp 2`) opt-in `smp2-probe` build only — not the default single-core boot, not KVM, not real hardware.
- Not a general-purpose preemptive SMP OS: no priorities, no cross-core IPI/SGI reschedule wakeups, no user-facing threading API, no VFS/virtio SMP locking.
- Not a claim that "EL0 is isolated" on two cores; ADR-091 rev 4 and ADR-106 are unchanged.
- Not production, not a "secure OS", not POSIX.
