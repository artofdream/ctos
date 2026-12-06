# ADR-114 R2c — Run timing: `ticks=<n>` on the work-app success marker

- Status: **Proposed.** Third R2 slice of [ADR-114](ADR-114-first-target-workload-record-processing.md). It adds a CNTPCT count to the success marker. It changes no claim: the ADR-114 row and the R1 row stay **Planned**. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-06 (CET)
- Base: main `536493c0` (after [#184](https://github.com/artofdream/ctos/pull/184), R2b ledger Verified).
- Machine: on-prem amd64 host, throwaway clone. Local `./scripts/qemu-smoke.sh` (TCG). No cloud, no CloudAgent, no `kvm-recheck` dispatch.
- Asked by: the user, 2026-12-06 ("New slice … ADR-114 R2c, run timing").

ctos stays a research / teaching kernel: not production, not a "secure OS", not POSIX. Passing on QEMU says nothing about real hardware. The number is a **coarse QEMU TCG timing, not a benchmark**.

## Question

[R1](ADR-114-r1-record-spec.md) planned the success marker `work: ok records=<ok> rejected=<rejected> ticks=<t>`, and [ADR-114](ADR-114-first-target-workload-record-processing.md) said to record **CNTPCT ticks for the whole run**, same method as [ADR-046](ADR-046-slot-perf-delta.md), on the default smoke machine, with a pass/fail threshold *TBD-by-sponsor* after at least one baseline. R2b shipped the marker without `ticks=` so that no unmeasured number was printed. How should `ticks=<t>` be produced, without inventing a unit or a threshold?

## Decision (proposed)

The app prints `work: ok records=<ok> rejected=<rejected> ticks=<t>` on success. `<t>` is a decimal **CNTPCT_EL0** count (no leading zeros) over `run()`: `fs_unlink` of a stale `/workout`, both passes over `/workin`, the write of `/workout`, and the two closes. Fail markers are unchanged and have no `ticks=` field. `/workout` is unchanged (still compared byte for byte with the R1 golden file).

There is no time syscall on `main`, and EL0 cannot read the counter until the kernel allows it. This slice **does not add a syscall**. Instead the kernel sets `CNTKCTL_EL1.EL0PCTEN` at `timer::init` (and again before the `/workapp` trip) so the app can `mrs CNTPCT_EL0` itself. That is the same physical generic-timer register ADR-046 uses via `timer::cntpct()`. `EL0PTEN` stays clear: EL0 cannot program the physical timer. The ADR-094 pointer-taking sweep stays `syscalls=8 denied=8`.

The last UART write is now variable length (`ticks=1` … a 20-digit `u64`), so the slot uses `run_image_expecting_uart_range` with 40..=59 bytes for the golden counts. Smoke requires the exact prefix `work: ok records=33 rejected=22 ticks=` followed by a decimal integer `> 0`, and rejects any faster/slower/percent claim. It does **not** require an exact tick value.

No threshold is set here. Measure first; the sponsor sets a pass/fail number after a baseline. TCG timings are not hardware timings.

### Choices made against the R1 / ADR-114 text (for sponsor review)

| Point | The text says | R2c does | Why |
| --- | --- | --- | --- |
| Unit | "CNTPCT ticks", "same method as ADR-046" | CNTPCT_EL0 counts, decimal, no leading zeros | Matches the named counter. Not nanoseconds, not CNTVCT, not a wall-clock. |
| Who samples | ADR-046 samples in the kernel around a trip | The app samples CNTPCT_EL0 at the start and end of `run()`, after the kernel enables `EL0PCTEN` | The planned marker is an EL0 UART line, so the app has to know `<t>`. No new syscall. The counter is the same one ADR-046 reads. |
| What "the whole run" covers | "the whole run" | `run()` only: unlink + both I/O passes + closes | Not the ELF load, map, or `ERET`; not `libctos: work-hi` / `yield`; not the marker `uart_write`. Those are slot overhead, not the workload. |
| `ticks=0` | not stated | the work still succeeded, so the app prints `ticks=0` and exits 0; smoke fails the `> 0` check | Does not invent a new fail token for a measurement miss. Unlikely on this path under TCG. |
| Threshold | *TBD-by-sponsor* after a baseline | none | This slice only reports the count. |

## Probes

| Check | Where | Proves |
| --- | --- | --- |
| `work: ok records=33 rejected=22 ticks=<n>` with `n > 0` | `qemu-smoke` serial | the R1 success marker now includes a positive CNTPCT count |
| no faster/slower/percent on that line | `qemu-smoke` | no invented bench claim |
| `mkfat16: check-workout ok file=/workout bytes=447` | host, after the guest run | `/workout` still equals the R1 golden file byte for byte |
| corrupted golden and no-trailer copy are refused | host negatives | the R2b compare is unchanged and still fail-closed |
| `workapp: fat` / `libctos: work-hi` / `workapp: mapped` / `workapp: ok` | serial | the slot still loads and exits 0; last UART length is 40..=59 |
| `el0: sys-ptr sweep syscalls=8 denied=8` | serial | no new pointer-taking syscall |
| `build.rs` `assert_work_payload` | build | rodata still has `work: ok records=` and now ` ticks=` |

## Remaining R2 items (one finding, one PR each; not here)

1. **Replace / durability point**: EL0 `rename` (or a documented new-file convention) and an `fsync`-like call or write-through statement, needed by R3 interrupted write and R4 restart.
2. **`FILE_MAX` above 1 KiB**: only for a larger data size the sponsor sets; the R1 golden files fit today.
3. **Fixed EL0 buffer arena** instead of a heap, only if the app outgrows its stack page (it does not today).

R3 negatives (malformed file, memory exhaustion, app fault, interrupted write, and a **virtual SError** during a run, which keeps the [ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md) fail-closed path) and R4 soak / limits / restart come after R2. The sponsor still sets any performance threshold after a baseline.

## Consequences

- `timer::init` sets `CNTKCTL_EL1.EL0PCTEN` for the rest of the boot. EL0 may read `CNTPCT_EL0` and `CNTFRQ_EL0`. It still cannot program the physical timer.
- The `/workapp` slot no longer checks a single UART length of 32 bytes.
- No ledger row flips. A new R2c row records the probe status by evidence. The Verified R2b row is left as it was (its marker did not yet include `ticks=`).
