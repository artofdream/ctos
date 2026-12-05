# ADR-106 — Accepted multi-core claim sentence (docs only)

- Status: **Accepted.** The sponsor accepted this sentence as written on 2026-12-05 (verbatim: “accept ADR-106”; 08:55 CET, Europe/Berlin, in the ctos chat). The claim sentence is unchanged (no tightening of clause (2)).
- Date: 2026-10-19 (proposed); **accepted 2026-12-05**.
- Follows: [ADR-091](ADR-091-el0-isolated-accept-draft.md) rev 4 (the current accepted one-core product claim), [ADR-100](ADR-100-smp-race-story-plan.md)–[ADR-105](ADR-105-smp-s5-concurrent-el0-runq.md) (the SMP race story, opt-in probes only).
- This accept changes **no code** and **does not** edit the ADR-091 rev 4 claim. Until this accept, and still after it, the ADR-091 product claim stays one core. This sentence is a separate accepted claim for the opt-in `smp2-probe` build only.

## Sponsor accept (verbatim)

- **Quote (verbatim):** “accept ADR-106”
- **Date:** 2026-12-05, 08:55 CET (Europe/Berlin).
- **Path:** the sponsor wrote it in the ctos chat.
- **What the accept covers:** the proposed sentence as written, including its limits. It does not tighten clause (2), does not rewrite ADR-091 rev 4, and does not fold in ADR-110 or ADR-112 **virtual SError** work.
- Recording this accept in a docs PR is not a second accept, and merging the PR is not a second accept.

## Accepted sentence

> On QEMU TCG, `-cpu cortex-a76`, `-smp 2`, the opt-in `smp2-probe` build has demonstrated: (1) each core has its own `TPIDR_EL1` → PerCpu block, exception / thread / fatal stacks and expected-fault flags; (2) broadcast TLBI (`tlbi …is`) removes a mapping from the other core's TLB; (3) an ASID allocator with generations keeps a running core's ASID reserved across a rollover (`tlbi vmalle1is`), and dropping that rule is caught; (4) two tasks with private TTBR0 tables and allocator ASIDs run EL0 concurrently on both cores, with a reach / task-to-task / execute-only check over both spaces. This is **not** a claim that "EL0 is isolated" on two cores in the ADR-091 sense: the default build is still one core; the probes are opt-in; TCG flushes a vCPU's soft TLB on any ASID change (so ASID tagging itself is not shown); there is no preemptive cross-core scheduler; and no KVM or real-hardware evidence is attached.

## Why this shape

- Tight to what ADR-102..105 actually printed on the box and in CI.
- Keeps ADR-091 rev 4 as the accepted one-core product claim. This sentence does not replace or extend it.
- Names the TCG / ASID-tagging limit explicitly so a future reader cannot treat the rollover proof as a hardware ASID-tag proof.

## Accept path (done 2026-12-05)

The written sponsor accept of this sentence as written was recorded on 2026-12-05. This ADR is Accepted. A one-line pointer was added to ADR-091 (rev 4's one-core sentence is unchanged). The ledger row moved from Proposed to Accepted. No code change is required for the accept itself.

ctos is a research and teaching kernel, not a secure OS. This is **not** a claim that "EL0 is isolated" on two cores in the ADR-091 sense.
