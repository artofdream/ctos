# ADR-114 R3c — A virtual SError during the record app run

- Status: **Proposed.** No claim changes. The sponsor reviews; do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-16 (CET)
- Base: main `b00e77e3` (after [#191](https://github.com/artofdream/ctos/pull/191); R3a and R3b Accepted and Verified).
- Asked by: the user, 2026-12-16 11:27 CET ("go for the next R3 slices (read I/O errors first, then a virtual SError during an app run)"). R3b was the read-error slice; this page is the **virtual SError** slice.
- Machine: on-prem amd64 throwaway clone, stock QEMU 10.2.1 TCG. No cloud, no CloudAgent.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) R3 criterion 5, [ADR-053](ADR-053-taken-serror-hard-stop.md) (hard stop), [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) (EL2 shim, virtual SError), [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md), [R3a](ADR-114-r3a-fault-tests.md), [R3b](ADR-114-r3b-read-errors.md).

## Question

ADR-114 R3 criterion 5 says a **virtual SError** taken during the run follows the existing fail-closed path and is "not silently ignored". What actually happens when the [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) EL2 shim raises a virtual SError (`HCR_EL2.VSE`) while the EL0 record app `/workapp` runs? Where does it land (EL0, a syscall, mid-write or mid-rename)? What is on serial, and what is `/workout` on disk afterwards: the old file, the golden new file, or torn?

## How it was probed

- New opt-in, test-only build feature `workapp-vserror` (`src/wvserror.rs`). The point *k* is read at run time from FAT `/wvseat`. *k* = 0 asks the shim just before the ERET into the app. *k* ≥ 1 asks right after the body of the app's *k*-th public SVC, so the kernel's disk work for that call is already done, as for an SError that arrives while the call runs. The default build makes no shim calls.
- Same QEMU set-up as the ADR-111 opt-in job: `-M virt,virtualization=on`, the shim loaded with `-device loader,file=<shim>,cpu-num=0`, `-smp 1`.
- The FAT16 image starts with a complete old `/workout` and a stale `/worktmp` (`mkfat16.py --stale-work`). `mkfat16.py --work-state GOLDEN` checks the disk afterwards: exactly one live `WORKOUT` dirent, byte for byte either the old file or the golden new file, otherwise "torn" (fail).
- A clean run makes **38** public SVCs, so there are 39 points (*k* = 0..38).

## What happens today (main `b00e77e3`): finding

**The virtual SError is silently ignored during the run.**

- ctos ERETs to EL0 apps with SPSR `0x340` (PSTATE.A **masked**), and EL1 runs with A masked too. A pending virtual SError is therefore never taken during the run: not at EL0, not inside a syscall, and not in the middle of a write or rename (the kernel's sector writes are never interrupted by it).
- Result at every point probed (entry, and after SVCs 3, 20, 35 to 38): the app printed `work: ok records=33 rejected=22 ticks=…` and exited 0, the slot printed `workapp: ok`, and `/workout` was the golden new file. `ISR_EL1.A` was still 1 after the run (SError still pending).
- Nothing reported it later either. The pending SError was never taken up to the end of the boot. The standing-EL0 `el0: serror-arm` window, the only place ctos clears A, runs **before** the work app.
- So criterion 5 ("not silently ignored") did not hold.

A related latent issue, **not fixed here** (separate finding, see Follow-ups): if an SError *is* taken at EL0 while an app runs and no probe expects it, `handle_serror_lower_el` resumes EL0 without printing anything. This was seen only in a local throwaway build that ERETs the app with A clear: it was taken at the first EL0 instruction, no serial line was printed, `work: ok`, `workapp: ok`. The default and the shipped opt-in builds cannot reach it today, because apps run with A masked.

## Fix (this PR, one finding)

The conservative default, which keeps the existing hard stop ([ADR-053](ADR-053-taken-serror-hard-stop.md)), fails closed and keeps the old `/workout` whenever the rename has not run:

- `exception::serror_pending()` reads `ISR_EL1.A`.
- `syscall::dispatch` checks it **before every public SVC**. If an SError is pending, it prints `exception: serror pending at=svc nr=<n>; hard stop` and parks.
- The three loader EL0 run paths check it **after the EL0 run returns** (after `SYS_EXIT`), before the run's result is trusted. If an SError is pending, they print `exception: serror pending at=el0-return; hard stop` and park.
- There is no recovery, no retry and no attempt to "kill only the app". This applies to every EL0 app, not only `/workapp`.

## Result after the fix

The local sweep over every point (`scripts/workapp-vserror-smoke.sh`, stock QEMU 10.2.1):

```
workapp-vserror: clean svcs=38 workapp=ok workout=new
workapp-vserror: sweep points=39 stops=39 svc_stops=38 return_stops=1 old=36 new=3 torn=0 workapp_ok=0 work_ok_before_stop=2 rename_k=36
workapp-vserror: planted caught=4/4 (workapp-ok, no-stop, torn, new-before-rename)
workapp-vserror: nostop control rejected=4/4
```

- *k* = 0..35, before `fs_rename` ran: hard stop at the next SVC; `/workout` is the **old** file. A leftover `/worktmp` stays at some points (never trusted; the next run removes it, as in R3b choice 2).
- *k* = 36, after the `fs_rename` body: hard stop at the next SVC (the marker `uart_write`); `/workout` is the complete **new** file, and no `work: ok` is printed.
- *k* = 37, after the app's `work: ok` write: hard stop at `SYS_EXIT`; new `/workout`. *k* = 38, after `SYS_EXIT`: hard stop at `el0-return`; new `/workout`. At these two points the app's own `work: ok` line is already on serial (choice 5).
- Never `workapp: ok`, never a torn `/workout`, always exactly one live `WORKOUT` dirent.
- **Negative controls.** The planted bad states are a `workapp: ok` line added, the stop line removed, one flipped byte in `/workout`, and a new file where the old one is required; the row checker rejects all four. The broken-build control `workapp-vserror-nostop` (the same build without the two checks) is rejected at 4 of 4 points (0, 35, 36, 38): `work: ok`, `workapp: ok`, no stop. That is main's behaviour.
- **Default boot.** The `cargo test` `r3c_no_false_serror_hard_stop` prints `workfault: serror-pending idle=0 clean-run=golden`: nothing is pending in a plain boot, and a full work app run passes every check. `qemu-smoke.sh` requires that exact line and that both checks stay wired.

## CI

- `scripts/workapp-vserror-smoke.sh` runs in the existing opt-in job `QEMU EL2 shim virtual SError (opt-in, ADR-111; not required)`, after `el2-vserror-smoke.sh`. The job timeout goes from 30 to 50 minutes.
- `qemu-serial-inject.py` gets two opt-ins: `CTOS_MKFAT16_EXTRA` (extra `mkfat16.py` flags) and several `CTOS_QEMU_STOP_AT` cues separated by `||`. When unset, the argv and the stop behaviour are unchanged.
- `mkfat16.py` gets `--wvse-at K` and `--work-state GOLDEN`.
- The NMI pin smokes (pinned QEMU, `CTOS_REQUIRE_TAKEN_SERROR=1`) still run the default build. The host NMI lands in the A-clear window there. A host NMI that arrived while A is masked would now hard-stop at the next app SVC instead of staying pending silently.

## Spec choices for the user (Proposed)

The implementation takes the conservative default where a choice blocked it (flagged **default**). Recommendations are in *italics*.

1. **Hard stop or recover?** **Default:** hard stop (park), as ADR-053. The alternative is to end only the app (`work: fail reason=serror`, exit 1) and keep the kernel running. *Recommend: keep the hard stop. Recovery would need evidence that the SError is contained to the app, which QEMU cannot give.*
2. **How is the SError noticed?** **Default:** check `ISR_EL1.A` at kernel entry (before each public SVC, and after an EL0 run). The alternatives are to ERET apps with A clear so the SError is taken as an exception (this needs the latent handler issue fixed first), or both. A pure compute loop that makes no SVC is only stopped when it next calls the kernel or exits. *Recommend: keep the ISR check now. Adding the same check on the timer IRQ entry, to bound that delay, is a later slice.*
3. **Serial marker.** **Default:** `exception: serror pending at=svc nr=<n>; hard stop` and `exception: serror pending at=el0-return; hard stop`. The alternative is to reuse `exception: unhandled lower serror`, which is less exact because the SError was not taken. *Recommend: keep the new lines.*
4. **Which injection points count?** **Default:** *k* = 0 (before the ERET) and right after each public SVC body (38 points), on `-smp 1` only. Mid-instruction and mid-sector points are not separate: with A masked at EL1, the kernel's disk work is never interrupted. *Recommend: accept as the R3c scope.*
5. **App marker printed before the stop.** At *k* = 37 and 38 the app's `work: ok` line is on serial before the hard stop. The slot never prints `workapp: ok`, and `/workout` is the complete new file. **Default:** counts as fail closed, consistent with R3a choice 1 and R3b choice 4. The trusted success marker is the kernel's `workapp: ok`. *Recommend: accept. Holding the app's UART output until a clean exit is possible later but not done.*
6. **Leftover `/worktmp` after a stop.** **Default:** acceptable, as R3b choice 2. *Recommend: yes.*
7. **Scope of the kernel change.** The check applies to every EL0 app, not only `/workapp`. *Recommend: yes. A pending SError is not specific to one app.*

## Caveats

- QEMU `virt` TCG only, not real hardware. The SError is a **virtual SError** raised by the repo's EL2 shim (ADR-111), not a physical SError or hardware RAS. `-smp 1` only (the shim does not wrap PSCI `CPU_ON`).
- The check is at kernel entry, so delivery is deferred to the next SVC or EL0 return.
- The FAT16 rename is **not crash-atomic**, and `fs_sync` is **not power-loss proof**. A hard stop is not a power cut: QEMU keeps the image as written.
- This makes no claim that EL0 is isolated, on one core or two. ctos is a research / teaching kernel, not a "secure OS", not production, not POSIX.

## Follow-ups (one finding, one PR each)

- The latent silent resume in `handle_serror_lower_el` for an unexpected SError taken while an EL0 app is active (see above). It only matters if choice 2 moves to A-clear apps.
- A pending-SError check on the IRQ entry (choice 2), if the user wants bounded delay for compute-only apps.
- Other deferred R3 slices are unchanged: input over `FILE_MAX`; host-side QEMU kill mid-run plus `fsck.fat -n`; torn-sector and reordered-write models; memory exhaustion; app crash / fault survival.

## Consequences

- Boot-kernel change: `src/exception.rs` (`serror_pending`, the two hard-stop checks), `src/syscall.rs` (the check before each public SVC) and `src/loader.rs` (the check after the EL0 run returns).
- Opt-in and test-only: `src/wvserror.rs`, the `workapp-vserror` / `workapp-vserror-nostop` features, and `src/el2.rs` compiled for both features.
- Scripts: `scripts/workapp-vserror-smoke.sh`, `mkfat16.py` flags, `qemu-serial-inject.py` opt-ins, and a `qemu-smoke.sh` R3c block. Workflow: one step in the opt-in EL2 job.
- New ledger row **Unknown** until the user merges and main CI is green.
