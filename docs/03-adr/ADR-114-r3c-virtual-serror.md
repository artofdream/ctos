# ADR-114 R3c — A virtual SError during the record app run

- Status: **Accepted.** No claim changes. The sponsor reviews; do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)). All seven spec choices were **decided** by the user (2026-12-17 CET, see below).
- Date: 2026-12-16 (CET); reworked 2026-12-17 (CET) for choice 1 = B (contain to the app)
- Base: main `b00e77e3` (after [#191](https://github.com/artofdream/ctos/pull/191); R3a and R3b Accepted and Verified).
- Asked by: the user, 2026-12-16 11:27 CET ("go for the next R3 slices (read I/O errors first, then a virtual SError during an app run)"). R3b was the read-error slice; this page is the **virtual SError** slice.
- Machine: on-prem amd64 throwaway clone, stock QEMU 10.2.1 TCG. No cloud, no CloudAgent.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) R3 criterion 5, [ADR-053](ADR-053-taken-serror-hard-stop.md) (hard stop), [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) (EL2 shim, virtual SError), [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md), [R3a](ADR-114-r3a-fault-tests.md), [R3b](ADR-114-r3b-read-errors.md).
- Accepted: **2026-12-17 06:19 CET**, when the user merged [#193](https://github.com/artofdream/ctos/pull/193) (head `990e9e11`) as `aeef12f4`, with the seven spec choices below (choice 1 = **B**, contain to the app; choices 2–7 **yes**). Main CI on `aeef12f477ecc8ed63a1e166d1b6958cf559ce2f` is green: smoke [49982674806](https://github.com/artofdream/ctos/actions/runs/49982674806) (all five jobs, including the opt-in EL2 shim virtual SError job), archify-honesty [49982674577](https://github.com/artofdream/ctos/actions/runs/49982674577), pages [49982674492](https://github.com/artofdream/ctos/actions/runs/49982674492). The parent [ADR-114](ADR-114-first-target-workload-record-processing.md) page stays **Proposed**; this page records the acceptance of R3c only. Acceptance does not change the caveats below: QEMU only, a **virtual SError** with a syndrome the test picks, not real hardware; no claim that EL0 is isolated; ctos is a research / teaching kernel, not a "secure OS".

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

First version (commit `1cca704`): hard stop (park) at the next kernel entry whenever `ISR_EL1.A` is set. The user then chose **1 = B** (2026-12-17 CET): *do not hard-stop the whole machine; contain the virtual SError to the specific app*. The fix is now:

- **Where it is noticed** (choice 2): at the next kernel entry from the app. `syscall::dispatch` checks `ISR_EL1.A` **before every public SVC**, and the three loader EL0 run paths check it **after the EL0 run returns** (after `SYS_EXIT`), before the run's result is trusted. This applies to every EL0 app (choice 7).
- **How it is taken** (`exception::serror_at_svc` / `serror_at_el0_return`): with PSTATE.A still masked at EL1, the kernel runs the RAS Error Synchronization Barrier (`ESB`, `hint #16`). On a FEAT_RAS CPU this *defers* the pending SError: it is cleared, and its syndrome is recorded in `DISR_EL1` (for a virtual SError with `HCR_EL2.AMO` set: `VDISR_EL2`, filled from `VSESR_EL2`). The kernel reads and clears `DISR_EL1`. Without FEAT_RAS, or with no valid record, the syndrome is **unknown**.
  - *Deviation from the brief's "briefly unmask PSTATE.A":* unmasking A at EL1 would take the SError on the current-EL SError vector, which in ctos is `handle_unhandled_exception` / `fatal_enter` (park). ESB is the Linux-style RAS way to take it in a controlled way at EL1 and read the same syndrome (ISS: IDS, AET, EA, DFSC). Physical SErrors would also go through ESB; only virtual ones are tested.
- **Classification** (`exception::classify_serror`, ISS bits [24:0]):

| Syndrome | IDS | DFSC | AET | Action |
|---|---|---|---|---|
| `0x1811` | 0 | `0x11` (async SError) | CE (corrected, `0b110`) | contain |
| `0x0811` | 0 | `0x11` | UEO (restartable, `0b010`) | contain |
| `0x0c11` | 0 | `0x11` | UER (recoverable, `0b011`) | contain |
| `0x0011` | 0 | `0x11` | UC (uncontainable, `0b000`) | hard stop |
| `0x0411` | 0 | `0x11` | **UEU** (unrecoverable, `0b001`) | hard stop |
| any with bit 24 | 1 (implementation defined) | – | – | hard stop |
| e.g. `0x0c10` | 0 | not `0x11` | – | hard stop |
| no FEAT_RAS / no `DISR_EL1` record | – | – | unknown | hard stop |

  **UEU decision: uncontainable** (conservative). UEU means the PE state may be corrupt and the error was not contained to the app's context, so the kernel is not trusted to keep running (Linux treats UEU as fatal as well).
- **Containable:** print `exception: serror contained at=svc nr=<n> aet=<ce|ueo|uer>; app killed` (or `exception: serror contained at=el0-return aet=<x>; app killed`), then kill **only that app** (`syscall::kill_app`): the SVC that was about to run does **not** run, the app's FAT and memfs handles are released without any write (handles the kernel held before the run are kept), its exit status is 1, and the loader tears down its pages. The run's result is never trusted. The slot prints `workapp: fail reason=serror exit=1` (R3b style; the app itself cannot print `work: fail`, because it is killed). The filesystem is left as is: `/workout` is the old or the new file (never torn), and a leftover `/worktmp` is acceptable (choice 6). The kernel keeps running.
- **Uncontainable, or any SError while the kernel itself runs outside the EL0 boundary:** park with the #192 markers `exception: serror pending at=svc nr=<n>; hard stop` / `exception: serror pending at=el0-return; hard stop` (ADR-053). An SError taken on the current-EL vector (EL1 with A clear) still parks there as before.
- **Attribution caveat.** With PSTATE.A masked at EL1, an SError that becomes pending while a syscall body runs (for example during the app's own disk write) is noticed at the next kernel entry and attributed to that app. That is the R3c scope (choice 4). It is not evidence that the error came from the app.
- **Injection path** (test-only `workapp-vserror`): FAT `/wvseat` holds `<k> <syndrome> [policy]`. The shim gets a new command 3, which sets `VSESR_EL2` (FEAT_RAS only, else it returns -1), before `HCR_EL2.VSE` is set. `policy` is for the negative controls only: `nostop` (ignore it), `parkall` (park even if containable), `containall` (contain even if not). The old `workapp-vserror-nostop` feature is gone; `nostop` replaces it.

## Result after the fix

The local run of `scripts/workapp-vserror-smoke.sh` (stock QEMU 10.2.1, `-cpu cortex-a76` with FEAT_RAS, `-smp 1`):

```
workapp-vserror: clean svcs=38 workapp=ok workout=golden
workapp-vserror: contain sweep points=39 contained=39 svc_contained=38 return_contained=1 hard_stops=0 old=36 new=3 torn=0 rerun_golden=39 kernel_alive=39 work_ok_before_kill=2 rename_k=36
workapp-vserror: contain aet=ce,ueo rows=4/4 contained
workapp-vserror: park syn=uc,ueu,ids,dfsc rows=16 hard_stops=16 contained=0 workapp_ok=0 old=8 new=8 torn=0
workapp-vserror: planted caught=11/11 (contain: no-contained-line, also-parked, no-rerun, no-asid, torn-line, torn-image, old-for-new; park: workapp-ok, no-stop, contained-line, torn-image)
workapp-vserror: nostop control rejected=4/4
workapp-vserror: parkall control rejected=4/4
workapp-vserror: containall control rejected=4/4
```

- **Contain sweep** (AET UER at every point *k* = 0..38). Each row needs: exactly one contained line and no hard stop; `workapp: fail reason=serror exit=1`; `workapp: virtual serror killed k=<k> workout=old|new live=1 tmp=0|1` (old for *k* = 0..35, before `fs_rename` ran; new from *k* = 36); then a **second clean run of the work app in the same boot** gives the golden 447-byte `/workout` (`workapp: virtual serror rerun exit=0 workout=golden bytes=447`), followed by `workapp: ok`, and the boot goes on to the next slot (`asid:`): the kernel is alive. The host checks the image too (`mkfat16.py --work-state` and `--check-workout`).
- *k* = 37 and 38: the app's own `work: ok` is already on serial before the kill (choice 5: still fail closed). *k* = 38 (after `SYS_EXIT`) is the `el0-return` row.
- **CE and UEO** rows at *k* = 1 and *k* = 36 are contained the same way.
- **Park rows**: AET UC, AET UEU, IDS = 1 and DFSC `0x10`, each at *k* = 0, 35, 36 and 38. Each has exactly one hard-stop line, no contained line and no `workapp: ok`; the host `/workout` is old before the rename point and new from it on, never torn.
- **Negative controls.** 11 planted bad logs or images, each rejected by the row checkers. Three wrong policies in the same build, each rejected at 4 of 4 points (0, 35, 36, 38): `nostop` (main's behaviour: `work: ok`, `workapp: ok`, nothing reported), `parkall` (a build that parks on a containable SError), `containall` (a build that keeps going on UC).
- **Default boot.** The `cargo test` `r3c_no_false_serror_stop` prints `workfault: serror-pending idle=0 clean-run=golden killed=0 classify=contain:ce,ueo,uer park:uc,ueu,ids,dfsc`: nothing pending, a full work app run passes every check without a kill, and the classification table holds. `qemu-smoke.sh` requires that exact line and that both checks (and the per-run handle snapshot) stay wired.

## CI

- `scripts/workapp-vserror-smoke.sh` runs in the existing opt-in job `QEMU EL2 shim virtual SError (opt-in, ADR-111; not required)`, after `el2-vserror-smoke.sh`. The job timeout is 50 minutes.
- `qemu-serial-inject.py` has two opt-ins: `CTOS_MKFAT16_EXTRA` (extra `mkfat16.py` flags) and several `CTOS_QEMU_STOP_AT` cues separated by `||`. When unset, the argv and the stop behaviour are unchanged.
- `mkfat16.py` has `--wvse-at SPEC` and `--work-state GOLDEN`.
- The NMI pin smokes (pinned QEMU, `CTOS_REQUIRE_TAKEN_SERROR=1`) still run the default build. The host NMI lands in the A-clear window there.

## Spec choices (decided by the user, 2026-12-17 CET)

1. **Hard stop or recover? Decided: B, contain to the app.** A containable SError (DFSC `0x11`, AET CE/UEO/UER, IDS 0) kills only that app; uncontainable (UC, UEU, IDS = 1, other DFSC, unknown) or in-kernel parks. See the table above.
2. **How is the SError noticed? Decided: yes,** at the next kernel entry (before each public SVC, and after an EL0 run). The same check on the timer IRQ entry, to bound the delay for compute-only apps, is a later slice.
3. **Serial markers. Decided: yes,** `exception: serror contained at=svc nr=<n> aet=<x>; app killed` / `… at=el0-return aet=<x>; app killed`, and `exception: serror pending at=svc nr=<n>; hard stop` / `… at=el0-return; hard stop`.
4. **Which injection points count? Decided: yes,** *k* = 0 plus after each of the 38 public SVC bodies, `-smp 1`.
5. **App marker printed before the stop. Decided: yes,** the app's own `work: ok` before the kill or stop still counts as fail closed; the trusted marker is the kernel's `workapp: ok`, and after a kill the slot prints `workapp: fail reason=serror exit=1`.
6. **Leftover `/worktmp`. Decided: yes,** acceptable (as R3b choice 2).
7. **Scope. Decided: yes,** the check covers every EL0 app.

## Caveats

- QEMU `virt` TCG only, not real hardware. The SError is a **virtual SError** raised by the repo's EL2 shim (ADR-111) with a syndrome the test picks; it is not a physical SError or hardware RAS. "Containable" here means the syndrome *says* so; nothing proves the error really was confined to the app. `-smp 1` only (the shim does not wrap PSCI `CPU_ON`).
- The check is at kernel entry, so delivery is deferred to the next SVC or EL0 return.
- Killing an app does not roll back its disk writes. The R2 write-then-rename rule keeps `/workout` old or new; other files the app writes are left as written.
- The FAT16 rename is **not crash-atomic**, and `fs_sync` is **not power-loss proof**. A hard stop is not a power cut: QEMU keeps the image as written.
- This makes no claim that EL0 is isolated, on one core or two. ctos is a research / teaching kernel, not a "secure OS", not production, not POSIX.

## Follow-ups (one finding, one PR each)

- The latent silent resume in `handle_serror_lower_el` for an unexpected SError taken while an EL0 app is active (see above; F2). It only matters if apps ever run with A clear.
- A pending-SError check on the IRQ entry (choice 2), for bounded delay with compute-only apps.
- Other deferred R3 slices are unchanged: input over `FILE_MAX`; host-side QEMU kill mid-run plus `fsck.fat -n`; torn-sector and reordered-write models; memory exhaustion; app crash / fault survival.

## Consequences

- Boot-kernel change: `src/exception.rs` (`serror_pending`, ESB/`DISR_EL1` deferral, `classify_serror`, the contain-or-park checks), `src/syscall.rs` (the check before each public SVC; `app_run_begin`, `kill_app`, `app_killed`), `src/loader.rs` (handle snapshot before the ERET, the check after the EL0 run returns, a killed run is never a success), `src/workapp.rs` (`workapp: fail reason=serror exit=1`), `src/fat.rs` / `src/vfs.rs` (release only the app's handles).
- Opt-in and test-only: `src/wvserror.rs`, the `workapp-vserror` feature, `src/el2.rs` compiled for it, and EL2 shim command 3 (`VSESR_EL2`).
- Scripts: `scripts/workapp-vserror-smoke.sh`, `mkfat16.py` flags, `qemu-serial-inject.py` opt-ins, and a `qemu-smoke.sh` R3c block. Workflow: one step in the opt-in EL2 job.
- After the merge of #193 as `aeef12f4` and green main CI, the ledger row is **Verified** and this page is **Accepted**.
