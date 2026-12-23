# ADR-117 — SMP slice S7: cross-core GICv2 SGI / IPI reschedule wakeups

- Status: **Accepted** (2026-12-23 CET). Merged via [#215](https://github.com/artofdream/ctos/pull/215) (`50fda99e`, reviewed head `41a061f7`); green `main` CI on `50fda99e`: [smoke 51343695708](https://github.com/artofdream/ctos/actions/runs/51343695708), [archify-honesty 51343695710](https://github.com/artofdream/ctos/actions/runs/51343695710), [pages 51343695782](https://github.com/artofdream/ctos/actions/runs/51343695782). Changes **no claim** beyond the S7 ledger row; does not widen ADR-091 rev 4, ADR-106, or ADR-114. QEMU TCG only; not KVM, not real hardware (not run on the arm64 KVM box).
- Date: 2026-12-22
- Follows: [ADR-100](ADR-100-smp-race-story-plan.md) (SMP plan), [ADR-105](ADR-105-smp-s5-concurrent-el0-runq.md) (S5 concurrent EL0 and run-queue lock), [ADR-116](ADR-116-smp-s6-irq-preempt.md) (S6 IRQ-driven preemption and per-core timer ticks; explicitly left cross-core IPI/SGI reschedule wakeups out of scope), [ADR-106](ADR-106-smp-claim-sentence-proposal.md) (accepted multi-core claim sentence, unchanged).
- `_start` untouched. The default single-core build keeps its behaviour and its full smoke.

**ADR-091 revision 4 (one core), ADR-106, and ADR-114 are unchanged.** S7 lives strictly inside the opt-in `smp2-probe` build and does not widen any accepted claim.

## Context

In [ADR-116](ADR-116-smp-s6-irq-preempt.md) (S6), both cores run preemptible EL0 tasks from the shared spin-locked run queue (`src/runq.rs`) using per-core CNTP timer ticks, but an idle core still busy-spins (`core::hint::spin_loop()`) waiting for work because `src/gic.rs` only handled the CNTP timer PPI (ID 30) and had no Software Generated Interrupt (SGI) / Inter-Processor Interrupt (IPI) send or receive path.

To wake an idle core out of `WFI` on demand when a peer core enqueues runnable work — without waiting for a periodic timer tick — the kernel needs GICv2 `GICD_SGIR` delivery, per-CPU SGI accounting, and a race-free `WFI` sleep/wake sequence proven with both positive and fail-closed negative tests.

## Decision

### 1. GICv2 SGI support and per-CPU accounting (`src/gic.rs`, `smp2-probe`)

- Reserve SGI #1 as the dedicated reschedule IPI (`RESCHED_SGI_ID = 1`, avoiding SGI #0).
- Add `GICD_SGIR` (offset `0xF00`) and `SGI_PRIORITY = 0x90` (within `GICC_PMR_ALLOW_ALL = 0xFF`).
- Expose `gic::enable_sgi(id)` to program `GICD_IPRIORITYR + id` and `GICD_ISENABLER0` (`1 << id`) on the calling core's banked GICv2 interface.
- Expose `gic::send_sgi(target_cpu, id)` which issues `dsb ishst` (ordering prior memory writes such as `runq::spawn()` before the interrupt), writes `((1 << target_cpu) << 16) | (id & 0x0f)` (`TargetListFilter = 0b00`, Group 0) to `GICD_SGIR`, issues `dsb ish`, and increments `PER_CPU_SGI_SENT[this_cpu]`.
- In `gic::handle_irq()`, when `id == RESCHED_SGI_ID`:
  - Record the sender CPUID from `GICC_IAR` bits `[12:10]` in `PER_CPU_LAST_SGI_SRC[this_cpu]`.
  - Increment `PER_CPU_SGI_RECEIVED[this_cpu]`.
  - EOI the full `iar` value via `GICC_EOIR` (preserving the source CPUID bits required by GICv2).

### 2. Race-free `WFI` wait with bounded CNTP safety watchdog (`src/timer.rs`, `src/smp.rs`)

- Add `timer::arm_oneshot(ticks)` (`smp2-probe` only) to program a single long-period (~500 ms, `CNTFRQ / 2`) CNTP safety watchdog without modifying `INTERVAL`.
- In `s7_wait_for_sgi(parked_flag, watchdog_ticks)`:
  1. Mask IRQs (`PSTATE.I = 1`), stop CNTP, snapshot this core's `cpu_tick_count` and `sgi_received_count`, and arm the ~500 ms one-shot CNTP safety watchdog.
  2. Publish `parked_flag = 1` (`SeqCst`, `dsb ish`, `sev`).
  3. Loop until `sgi_received_count` or `cpu_tick_count` advances: execute `dsb sy; wfi` with `PSTATE.I = 1` (ARMv8-A `WFI` wakes on any pending GIC IRQ regardless of `PSTATE.I`, eliminating lost wakeups if the SGI lands before `wfi`), then briefly unmask IRQs (`gic::unmask_irqs(); isb; gic::mask_irqs()`) so the EL1 IRQ vector acknowledges, counts, and EOIs the interrupt.
  4. Stop CNTP immediately and return `(woken_by_sgi, timer_ticks_during_wait)`.
- In the positive path, the peer core sends SGI #1 immediately after seeing `parked_flag == 1`, so the sleeping core wakes long before the ~500 ms watchdog and observes `timer_ticks_during_wait == 0`.

### 3. Bidirectional S7 probe (`smp2-probe`, after S6)

1. **Phase 1 (CPU0 → CPU1):** Core 0 resets `runq`, pre-allocates 2 private-`TaskSpace` EL0 tasks (`S7_TASKS[0..2]`, XO text, RW data, RW stack, allocator ASIDs, unique 64-bit magics), and signals `s7_go = 1`. Core 1 enables SGI #1 and parks in `WFI`. Core 0 spawns task 0 into `runq` and sends `RESCHED_SGI_ID` to CPU1. Core 1 wakes from `WFI` with `ticks == 0`, verifies `IAR` delivered SGI #1 from `src=0`, picks task 0 from `runq`, runs it in EL0, verifies its written magic/rotated canary, and marks it done.
2. **Phase 2 (CPU1 → CPU0):** Core 0 parks in `WFI`. Core 1 spawns task 1 into `runq` and sends `RESCHED_SGI_ID` to CPU0. Core 0 wakes from `WFI` with `ticks == 0`, verifies `IAR` delivered SGI #1 from `src=1`, picks task 1 from `runq`, runs it in EL0, verifies its canary, and marks it done.
3. Core 0 frees both `TaskSpace`s and emits machine-checked markers:
   - `smp: s7 go cpu0+cpu1 sgi=1`
   - `smp: s7 wake cpu0->cpu1 sgi=1 sent=1 recv=1 src=0 ticks=0 task=ok`
   - `smp: s7 wake cpu1->cpu0 sgi=1 sent=1 recv=1 src=1 ticks=0 task=ok`
   - `smp: ok cpu0+cpu1 s7 ipi=sgi1 wfi=yes bidir=yes timer_ticks=0 done=2/2 viol=0`

### 4. Fail-closed negative control (`sgi-no-ipi-probe`)

- Cargo feature `sgi-no-ipi-probe` (implies `smp2-probe`) suppresses `gic::send_sgi(...)` while leaving the receiver's `WFI` wait path unchanged.
- CPU1 sleeps in `WFI` until the bounded ~500 ms CNTP safety watchdog fires (`ticks1 >= 1`), observes `sent0=0 recv1=0`, does not falsely report SGI receipt, prints `smp: s7 missed no-ipi sent0=0 recv1=0 ticks1=<n>`, and withholds `smp: ok cpu0+cpu1 s7 ...`.
- `scripts/qemu-smoke.sh` (`CTOS_SMP2_ONLY=1`, also run by the opt-in `qemu-smp2` CI job) builds and runs `smp2-probe,sgi-no-ipi-probe` and requires `smp2_check` to fail with the named miss line present and no S7 ok line.

## What this does not prove

- QEMU `virt` TCG (`-cpu cortex-a76 -smp 2`) opt-in `smp2-probe` build only — not the default single-core boot, not KVM, not real hardware, not GICv3.
- Not a general-purpose SMP scheduler: no priorities, no load balancing, no user-facing threading API, no VFS/virtio SMP locking.
- Does not widen ADR-091 rev 4 (one core), ADR-106, or ADR-114.
- Not production, not a "secure OS", not POSIX.
