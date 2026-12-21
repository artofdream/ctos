# ADR-114 R3e — App-crash survival (data abort, BRK, and mid-run handle release)

- Status: **Accepted** (2026-12-21 CET). Merged via [#207](https://github.com/artofdream/ctos/pull/207) (`2028c783`); green `main` CI: [smoke 50866391186](https://github.com/artofdream/ctos/actions/runs/50866391186), [archify-honesty 50866391141](https://github.com/artofdream/ctos/actions/runs/50866391141), [pages 50866391347](https://github.com/artofdream/ctos/actions/runs/50866391347). Nothing in this document changes a claim beyond the R3e ledger row; parent ADR-114 stays **Planned**. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-21 (CET)
- Base: main `eba4cba3` (after [#206](https://github.com/artofdream/ctos/pull/206)).
- Machine: on-prem amd64 throwaway clone (QEMU `virt` TCG). No cloud, no CloudAgent, no AWS call.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) (parent, R3 criterion 3), [ADR-114 R3a](ADR-114-r3a-fault-tests.md), [ADR-114 R3b](ADR-114-r3b-read-errors.md), [ADR-114 R3c](ADR-114-r3c-virtual-serror.md), [ADR-114 R3d](ADR-114-r3d-memory-exhaustion.md), [ADR-114 R4](ADR-114-r4-soak-restart.md).
- Not touched: `user/work-libctos`, `libctos/`, `Cargo.toml`, workflows, the ADR-091 rev 4 and ADR-106 sentences, `KIND_PROBE` (self-test probes still park on unexpected faults) and `KIND_TASK` (A4 task probe still prints `el0: restore-fail`).

## Question

ADR-114 R3 criterion 3 requires proving app-crash survival for loader-launched EL0 apps:

> **App crash / fault**: the app takes a deliberate data abort (bad pointer) and a deliberate `brk`. **Today this parks the kernel** (see gaps). The criterion is: the kernel records `esr` / `elr` / `far`, tears the task down, and keeps running; another app survives. This needs a new kernel mile and is Planned.

Previously, `loader::run_image_expecting_uart_range` and `loader::run_image_status` installed `KIND_PROBE` (`el0::install_standing`), so any unexpected lower-EL synchronous fault fell through `handle_sync_lower_el` and parked the kernel.

## What was added

1. **Loader-launched EL0 app fault containment (`src/el0.rs`, `src/exception.rs`, `src/loader.rs`, `src/workapp.rs`)**:
   - Added `KIND_APP` (`el0::install_app`, `el0::is_app`, `el0::fault_app`, `el0::last_app_fault`) with per-CPU banked `(esr, elr, far)` storage, distinct from `KIND_PROBE` (probes still park on unexpected faults) and `KIND_TASK` (A4 standing task probe unchanged).
   - `loader::run_image_expecting_uart_range` and `loader::run_image_status` now install `KIND_APP` before `ERET`.
   - In `handle_sync_lower_el` (after all `EXPECT_*` probe flags, `SVC` dispatch, and `restore_fault()`), `el0::fault_app(ctx.esr, ctx.elr, far)` records `(esr, elr, far)`, clears active EL0 state, releases only the faulting app's open VFS handles via `syscall::kill_app()`, logs `el0: app-fault esr=<esr> elr=<elr> far=<far>`, and unwinds to EL1 via `return_from_el0(ctx)` so `loader::teardown` unmaps pages and frees frames.
   - `workapp::observe_probe` distinguishes a synchronous app fault (`workapp: fail reason=fault esr=... elr=... far=... exit=1`) from a contained **virtual SError** (`reason=serror`).
2. **Deterministic QEMU tests (`src/loader.rs`, `src/workfault.rs`)**:
   - `r3e_app_crash_data_abort_survives`: runs two minimal AArch64 EL0 ELFs that perform a bad-pointer load (`far=0x1234`, `EC=0x24`, `WnR=0`) and bad-pointer store (`far=0x2345`, `EC=0x24`, `WnR=1`) at `elr=0x80002004`. Verifies `run_image_status == None`, `syscall::app_killed()`, exact `(esr, elr, far)`, 0 leaked physical frames, 0 leaked VFS handles, previous `/workout` untouched, and clean survival of both `/hello` (`loader::run_image`) and golden `/workapp`.
   - `r3e_app_crash_brk_survives`: runs a minimal EL0 ELF executing `BRK #0x42` at `elr=0x80002004`. Verifies `EC=0x3c`, `imm16=0x42`, exact `elr`, 0 leaked frames/handles, previous `/workout` untouched, and clean survival of both `/hello` and golden `/workapp`.
   - `r3e_app_crash_mid_run_releases_handles_and_recovers`: runs an EL0 ELF that creates `/worktmp` via `SYS_FS_CREATE`, writes 8 partial bytes via `SYS_FS_WRITE`, leaves the FAT16 handle open, and crashes with a bad-pointer store (`far=0x5678`, `EC=0x24`, `WnR=1`, `elr=0x80002020`). Verifies the open FAT16 handle is released (`handles_leaked=0`), 0 physical frames leak, previous `/workout` stays intact, `/hello` succeeds, and golden `/workapp` removes stale `/worktmp` and writes golden `/workout` with 0 leaked FAT16 clusters and intact FAT1 == FAT2 mirror.
3. **Smoke wiring (`scripts/qemu-smoke.sh`)**:
   - Requires the kernel fault line `el0: app-fault esr=0x... elr=0x80002004 far=0x1234` and all three exact `workfault: app-crash ...` lines in `cargo test` serial output, plus a negative control rejecting `leaks=1`.

## Caveats

QEMU `virt` TCG only, not real hardware. Single-core synchronous lower-EL faults only. A **virtual SError** during a run is not injected here and keeps the existing fail-closed / R3c path ([ADR-053](ADR-053-taken-serror-hard-stop.md) / [ADR-111](ADR-111-n2-el2-shim-virtual-serror.md) / [ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md) / [ADR-114 R3c](ADR-114-r3c-virtual-serror.md)). Per-app CPU/memory/handle quotas (ADR-114 R4 resource limits) remain a separate future slice. ctos is a research / teaching kernel, not a "secure OS", not production, not POSIX.

## Consequences

- Kernel app-fault containment in `src/el0.rs`, `src/exception.rs`, `src/loader.rs`, and `src/workapp.rs`; test-only ELF builders and `#[test_case]` proofs in `src/loader.rs` and `src/workfault.rs`; smoke checks in `scripts/qemu-smoke.sh`.
- Ledger row **Verified** (2026-12-21 CET) after merge of #207 (`2028c783`) and green `main` CI. Parent ADR-114 stays **Planned** (R4 per-app resource limits remain open).
