# ADR-114 R4b — Per-app resource limits (handles, pages, CPU timer budget)

- Status: **Accepted** (2026-12-22 CET). Merged via [#209](https://github.com/artofdream/ctos/pull/209) (`4272b3cb`); green `main` CI: [smoke 50980532310](https://github.com/artofdream/ctos/actions/runs/50980532310), [archify-honesty 50980532636](https://github.com/artofdream/ctos/actions/runs/50980532636), [pages 50980532286](https://github.com/artofdream/ctos/actions/runs/50980532286). Nothing in this document changes a claim beyond the R4b ledger row; parent ADR-114 stays **Planned**. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-21 (CET)
- Base: main `1f2ebd22` (after [#208](https://github.com/artofdream/ctos/pull/208)).
- Machine: on-prem amd64 throwaway clone (QEMU `virt` TCG). No cloud, no CloudAgent, no AWS call.
- Related: [ADR-114](ADR-114-first-target-workload-record-processing.md) (parent, R4 resource limits), [ADR-114 R3d](ADR-114-r3d-memory-exhaustion.md) (memory exhaustion / `TooManyLoads`), [ADR-114 R3e](ADR-114-r3e-app-crash-survival.md) (app-crash survival / `KIND_APP`), [ADR-114 R4](ADR-114-r4-soak-restart.md) (soak and restart).
- Not touched: `user/`, `libctos/`, `Cargo.toml`, workflows, the ADR-091 rev 4 and ADR-106 sentences, `KIND_PROBE` (self-test probes unchanged), and `KIND_TASK` (A4 standing task probe unchanged).

## Question

ADR-114 R4 requires defining and enforcing per-app resource limits for loader-launched EL0 apps (`KIND_APP`):

> **Resource limits**: define and enforce per-app limits for CPU time (timer-based, using the existing lower-EL IRQ path), pages, open handles and output bytes; each limit has a test that exceeds it and sees a named refusal.

(Output-byte capping is already enforced by `FAT_FILE_MAX` / [ADR-115](ADR-115-file-cap-64kib.md) and [ADR-114 R3d](ADR-114-r3d-memory-exhaustion.md).) This slice implements explicit per-app caps for concurrent open handles, total mapped physical pages/frames, and lower-EL CNTP timer ticks.

## Decision (proposed)

Enforce explicit per-app `AppLimits` on every loader-launched `KIND_APP` run (`loader::run_image_expecting_uart_range` and `loader::run_image_status` / `run_image_status_with_limits`), with defaults `DEFAULT_APP_MAX_HANDLES = 2`, `DEFAULT_APP_MAX_PAGES = 3`, and `DEFAULT_APP_MAX_CPU_TICKS = 200`:

1. **Per-app concurrent handle quota (`src/syscall.rs`):**
   - Tracks the active app's open VFS handles across both FAT16 and memfs via `(cur_masks & !keep_masks).count_ones()` (seeded by `syscall::app_run_begin()` and configurable via `syscall::set_app_handle_limit`).
   - In `SYS_FS_CREATE` and `SYS_FS_OPEN` (after user-pointer and path validation), if `el0::is_app()` and `app_open_handles() >= max`, the kernel refuses the call cleanly (returns `0` without allocating a handle or creating a file), increments `app_handle_limit_hits()`, and emits `el0: app-limit kind=handles open=<n> max=<m>`.
   - Closing an open handle immediately restores capacity so subsequent opens succeed.
2. **Per-app page / frame quota (`src/loader.rs`):**
   - Complementary to R3d `TooManyLoads` (which enforces the ELF planner's structural `MAX_SEGS = 8` / `MAX_PAGES = 8` cap), `load_image_with_limit` checks total physical 4 KiB frames required by the app (`nplan + 1`, counting `PT_LOAD` pages plus the 1 user stack frame) against `max_pages` *before* allocating any frame.
   - Exceeding `max_pages` records `last_page_limit() = Some((need, max))`, emits `el0: app-limit kind=pages need=<need> max=<max>`, and rejects the load cleanly with 0 leaked physical frames.
3. **Per-app CPU / timer tick budget (`src/timer.rs`, `src/el0.rs`, `src/exception.rs`, `src/loader.rs`, `src/workapp.rs`):**
   - Before `ERET` for a `KIND_APP`, the loader arms per-CPU banked `el0::arm_app_cpu_budget(max_cpu_ticks)` and starts CNTP via `timer::arm_app_tick()` (~10 ms standard interval); after `ERET` returns, the loader stops CNTP (`timer::stop()`) and disarms the budget.
   - In `handle_irq_lower_el`, when a CNTP timer PPI 30 fires while a `KIND_APP` is standing, `el0::app_cpu_tick(ctx.elr)` increments the app's tick count. Reaching `max_cpu_ticks` clears active EL0 state, stops CNTP, releases the app's open VFS handles via `syscall::kill_app()`, logs `el0: app-limit kind=cpu ticks=<used> max=<max> elr=<elr>`, and unwinds to EL1 via `return_from_el0(ctx)` so `loader::teardown` unmaps pages and frees all frames (0 leaks).
   - `workapp::observe_probe` distinguishes CPU-budget preemption (`workapp: fail reason=cpu ... exit=1`) from synchronous app faults (`reason=fault`) and contained **virtual SError** (`reason=serror`).
4. **Deterministic QEMU tests and smoke checks (`src/loader.rs`, `src/workfault.rs`, `scripts/qemu-smoke.sh`):**
   - `r4b_handle_quota_enforced_and_survives`: EL0 app opens `/workin` (FAT16) + creates `/memlim` (memfs), sees 3rd open (`/probe`) refused cleanly (`0`), closes `/memlim`, re-opens `/probe` successfully, closes both, exits 0; verifies 0 leaks and survival of `/hello` and golden `/workapp`.
   - `r4b_page_quota_enforced_and_survives`: verifies 2-frame app fits at `max_pages=2`, 3-frame app is rejected at `max_pages=2` (`need=3 max=2`, 0 frames leaked) and fits at default `max_pages=3`, 2-frame app is rejected at `max_pages=1` (`need=2 max=1`, 0 frames leaked), and `/hello` + golden `/workapp` survive.
   - `r4b_cpu_budget_preempts_runaway_and_survives`: preempts both a pure infinite-loop app (`B .` at `0x80002004`) and a mid-run runaway app holding an open `/worktmp` FAT16 handle (`B .` at `0x8000201c`) at `max_cpu_ticks=4`; verifies 0 leaked handles/frames/clusters, intact previous `/workout`, and survival of `/hello` and golden `/workapp`.
   - `scripts/qemu-smoke.sh` requires all four kernel `el0: app-limit` lines and all three exact `workfault: r4b-limit` lines, with negative controls rejecting any non-zero leak count.

## Caveats

QEMU `virt` TCG only, not real hardware. Single-core lower-EL timer ticks only; CNTP tick intervals under TCG are coarse host-scheduled ticks, not a hard real-time CPU quota. A **virtual SError** during a run is not injected here and keeps the existing fail-closed path. ctos is a research / teaching kernel — not production-ready, not POSIX, and not a "secure OS". Parent [ADR-114](ADR-114-first-target-workload-record-processing.md) stays **Planned**.
