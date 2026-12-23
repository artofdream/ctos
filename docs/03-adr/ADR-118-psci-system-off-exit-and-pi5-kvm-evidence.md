# ADR-118 — Opt-in PSCI `SYSTEM_OFF` exit path (`psci-exit`) and Raspberry Pi 5 KVM evidence

- Status: **Accepted** (2026-12-23 CET). Merged via [#217](https://github.com/artofdream/ctos/pull/217) (`d5418de7`, reviewed head `310bba6c`); green `main` CI on `d5418de7`: [smoke 51394383732](https://github.com/artofdream/ctos/actions/runs/51394383732), [archify-honesty 51394383757](https://github.com/artofdream/ctos/actions/runs/51394383757), [pages 51394383756](https://github.com/artofdream/ctos/actions/runs/51394383756). GHA CI covers the TCG `psci-exit` checks only; the Raspberry Pi 5 KVM evidence below is the on-prem per-board record (CI does not run KVM guests). Changes **no claim**; does not widen ADR-091 rev 4, ADR-106, ADR-114, ADR-116, or ADR-117.
- Date: 2026-12-23
- Follows: [ADR-113](ADR-113-own-arm64-kvm-validation-box.md) (owned arm64 KVM validation box, Verified on `cts-pi5`), [ADR-114](ADR-114-first-target-workload-record-processing.md) (target workload `/workapp` and R4 soak), [ADR-116](ADR-116-smp-s6-irq-preempt.md) (SMP slice S6 IRQ-driven preemption), [ADR-117](ADR-117-smp-s7-gicv2-sgi-ipi-reschedule.md) (SMP slice S7 GICv2 SGI/IPI reschedule wakeups).
- **Claim boundary (unchanged):** This ADR does **not** widen [ADR-091 revision 4](ADR-091-el0-isolated-accept-draft.md), [ADR-106](ADR-106-smp-claim-sentence-proposal.md), [ADR-114](ADR-114-first-target-workload-record-processing.md), [ADR-116](ADR-116-smp-s6-irq-preempt.md), or [ADR-117](ADR-117-smp-s7-gicv2-sgi-ipi-reschedule.md). The KVM evidence recorded here applies **only to QEMU `virt` KVM guests on these two Raspberry Pi 5 boards (`cts-pi5` and `cts-pi51`)**, reported per board. It does **not** cover booting on bare-metal Raspberry Pi hardware or on any other machine. Both boards boot from SD cards; no SD-versus-NVMe comparison is made.
- Default TCG build and default `-semihosting` test exit are untouched.

## Context

Under QEMU TCG, ctos stops test and `force-fail` runs via ARM semihosting A64 `SYS_EXIT` (`hlt #0xf000`, `src/qemu.rs`), which returns a host exit code directly to `cargo test`.

Under real-silicon arm64 KVM (`-accel kvm -machine virt,gic-version=2 -cpu host`), ARM semihosting `HLT #0xf000` is not trapped as a QEMU semihosting exit: it traps inside the guest as an EL1 undefined-instruction exception (`esr=0x2000000`) and loops. Consequently, KVM runs cannot terminate cleanly through the default semihosting path.

## Decision

### 1. Opt-in `psci-exit` Cargo feature (`Cargo.toml`, `src/qemu.rs`, `src/exception.rs`, `src/main.rs`)

- Add an opt-in Cargo feature `psci-exit` (off by default; default TCG semihosting path unchanged).
- When `psci-exit` is enabled, `qemu::exit(code)` emits an explicit, lock-free serial marker before powering off:
  - `ctos: psci-exit status=ok` when `code == SUCCESS`
  - `ctos: psci-exit status=fail` otherwise
  and then invokes PSCI 0.2+ `PSCI_SYSTEM_OFF` (`0x8400_0008`) over the `hvc #0` conduit (the same conduit used by `src/smp.rs::psci_cpu_on`).
- Because `PSCI_SYSTEM_OFF` carries no exit code and QEMU exits `0` either way, pass/fail cannot be inferred from QEMU's process exit code alone.
- In `src/main.rs` (`smp2-probe` with `psci-exit`), `exit_success()` is called only when S1–S7 (`observe_probe`, `observe_s4`, `observe_s5`, `observe_s6`, `observe_s7`) and `finish_cpu1_fatal()` all return `true`; any miss calls `exit_failure()`.
- In `src/exception.rs`, `NEST_FATAL_ARMED` is latched immediately before the deliberate nested `brk #0` at the end of hello-kernel boot so `handle_fatal_exception` calls `exit_success()` only for that expected terminal probe, while any unexpected fatal exception, panic, or OOM calls `exit_failure()`. Secondary-core fatal parking in `smp2-probe` uses `park_forever()` so cpu1's deliberate fatal probe does not power off the VM.

### 2. Fail-closed host runner and TCG smoke coverage (`scripts/qemu-aarch64.sh`, `scripts/qemu-smoke.sh`)

- `scripts/qemu-aarch64.sh` supports `CTOS_PSCI_EXIT=1` (drops `-semihosting`, captures serial output, and runs `psci_check_log`) and `CTOS_KVM=1` (implies `CTOS_PSCI_EXIT=1` and passes `-accel kvm -machine virt,gic-version=2 -cpu host`; optional `CTOS_QEMU_SMP=<n>` passes `-smp <n>`).
- `psci_check_log` (also exposed as `--check-psci-log <logfile>`) fails closed (exit `1`) if any `ctos: psci-exit status=fail` line is present or if `ctos: psci-exit status=ok` is absent; it exits `0` only when `status=ok` is present and `status=fail` is absent.
- `scripts/qemu-smoke.sh` exercises 5 checker self-tests (empty log, missing status marker, `status=fail`, mixed `status=ok`+`status=fail`, valid `status=ok`), a TCG negative test (`cargo test --features force-fail,psci-exit` must exit non-zero with `status=fail` and no `status=ok`), and a TCG positive hello-kernel boot (`--features psci-exit` without `-semihosting` must exit `0` and print `work: ok records=33 rejected=22 ticks=...`, `exception: fatal nested`, and `ctos: psci-exit status=ok`).

### 3. Meaning of `status=ok` and required probe markers

`ctos: psci-exit status=ok` is necessary but not sufficient by itself:

- **`#[cfg(test)]` builds** (e.g., `worksoak-100`, `worksoak-1000`): `status=ok` means every `#[test_case]` returned without panic, OOM, or unexpected fault. Callers still verify the test-suite summary and soak markers (`205/205`, `runs=1000 mismatches=0`, zero leaks).
- **Non-test hello kernel** (`--features psci-exit`): `status=ok` means the kernel reached the end of boot (`trigger_fatal_nested`) without panic, OOM, or unexpected fault. Because `scripts/qemu-aarch64.sh` does not inject host serial input or an inbound TCP connection (unlike `scripts/qemu-serial-inject.py`), `input: rx missed` and `net: tcp-in probe missed` are printed there as expected. Callers must therefore also check per-probe markers: `scripts/qemu-smoke.sh` checks `work: ok records=33 rejected=22 ticks=...`, `exception: fatal nested`, and `ctos: psci-exit status=ok`; KVM workload verification additionally checks the `/workout` 447 B golden output byte-for-byte.
- **`smp2-probe` builds** (`--features smp2-probe,psci-exit`): `status=ok` means S1–S7 and `finish_cpu1_fatal` returned `true` inside the kernel, and any miss emits `status=fail`. Callers must still run `smp2_check` from `scripts/qemu-smoke.sh` over the serial log to verify every S1–S7 marker, exact cpu1 probe/tick counts, the console-lock torn-line guard, and absence of miss lines.

## Real-silicon KVM evidence (two Raspberry Pi 5 boards, 2026-12-23 CET)

Both boards are Raspberry Pi 5 (BCM2712, 4× Cortex-A76, 8 GB RAM, SD card boot), running Debian 13 trixie aarch64, Linux `6.18.65+rpt-rpi-2712`, QEMU `10.0.13`, native `/dev/kvm`, and Rust `nightly-2026-09-12`. All KVM runs used `-accel kvm -machine virt,gic-version=2 -cpu host` via `scripts/qemu-aarch64.sh` with `CTOS_KVM=1` (plus `CTOS_QEMU_SMP=2` for two-core runs).

### Commit provenance

- **Workload, soak, and `force-fail` runs** were executed on both boards at commit `e22909d134d2ad56caba47a5267ef1880325e470`.
- **`-smp 2` positive and negative-control reruns** were executed on both boards at merge commit `8284c97ae2eb869bc1166085bfc9b9f647325186` (merging `origin/main` `ff212553` — docs-only PR #216 — into `e22909d1`; `git diff e22909d1 8284c97a -- src scripts Cargo.toml` is empty).
- **Why `-smp 2` was rerun:** An initial `-smp 2` pass on `e22909d1` failed to define `smp2_check` in its temporary wrapper (logging exit `127` instead of running the marker checker), and a follow-up wrapper enabled `set -o pipefail`, which `scripts/qemu-smoke.sh` does not use (it runs `set -eu`). Re-checking the same saved `cts-pi51` logs with `smp2_check` gave 20/40 passes with `pipefail` and 40/40 without, so the `pipefail` results were not treated as evidence. Both earlier passes were discarded and replaced by the clean reruns below using `set -eu` (no `pipefail`) with `declare -F smp2_check` verified before running.

### Per-board workload, soak, and `force-fail` results (commit `e22909d1`)

| Board | `/workapp` hello boot (T1) | `worksoak-100` | `worksoak-1000` | `force-fail,psci-exit` | Thermal / throttling |
|---|---|---|---|---|---|
| `cts-pi5` | exit `0`, `work: ok records=33 rejected=22 ticks=520610`, `/workout` 447 B byte-exact, wall 18.017 s | 205/205 in 37.631 s | 205/205 in 52.877 s (1,000 runs, 0 mismatches, 0 leaks) | exit `1`, `status=fail` in 0.788 s | highest reading 67.5 °C (after T2), `throttled=0x0` |
| `cts-pi51` | exit `0`, `work: ok records=33 rejected=22 ticks=961288`, `/workout` 447 B byte-exact, wall 18.513 s | 205/205 in 45.353 s | 205/205 in 60.437 s (1,000 runs, 0 mismatches, 0 leaks) | exit `1`, `status=fail` in 1.026 s | highest reading 73.6 °C, `throttled=0x0` |

**T1 wall-time breakdown (`~18 s` vs `0.447 s` in the earlier `ba890bbe` trial):** Timed line-by-line on `cts-pi5` at `8284c97a`, running the hello kernel through `scripts/qemu-aarch64.sh` spends 0.057 s in `mkfat16.py`, 0.116 s in `mkfat32.sh`, 0.293 s booting to `net: tcp-in-listen`, **15.004 s** waiting for the uninjected ADR-109 inbound TCP probe (`net: tcp-in-fail reason=timeout`), 0.166 s on the remaining probes including `/workapp` (~0.006 s for `/workapp` itself), and **2.000 s** waiting for uninjected PL011 UART RX (`input: rx missed`), totaling 17.613 s in QEMU (~17.8–18.5 s end-to-end). The ~18 s figure therefore measures a full uninjected hello-kernel boot including ~17.0 s of host-injection timeouts; by arithmetic, the 0.447 s figure from the separate `ba890bbe` trial below cannot include those ~17 s of waits; why it did not is not recorded.

### Per-board `-smp 2` S1–S7 clean rerun results (commit `8284c97a`, code identical to `e22909d1`)

This is the **first real-silicon KVM result for ADR-117 (SMP S7)** on both boards.

#### `cts-pi5` (temp 55.4 °C at start, 63.7 °C just before runs, 64.2 °C at end; point readings, `throttled=0x0` at each)

- **5/5 positive runs** (`smp2-probe,psci-exit`, `-smp 2`): every run exited `0`, printed `ctos: psci-exit status=ok`, and passed `smp2_check` (exit `0`).
  - S6: `ticks cpu0=4 cpu1=4`, `preempt cpu0=4 cpu1=4`, `migrations` = 8, 8, 6, 8, 6 across the 5 runs, `done=3/3 viol=0`.
  - S7 (ADR-117): all 5/5 runs printed `smp: s7 wake cpu0->cpu1 sgi=1 sent=1 recv=1 src=0 ticks=0 task=ok`, `smp: s7 wake cpu1->cpu0 sgi=1 sent=1 recv=1 src=1 ticks=0 task=ok`, and `smp: ok cpu0+cpu1 s7 ipi=sgi1 wfi=yes bidir=yes timer_ticks=0 done=2/2 viol=0`.
- **3/3 negative controls (all fail-closed):**
  - `-smp 1`: runner exit `1`, `status=fail` (no `status=ok`), `smp2_check=1`, missing `/^smp: secondary up mpidr=0x0000000080000001[[:space:]]*$/` (`smp: cpu_on target=0x1 rc=-2`, `smp: cpu1 missed seen=0x0`).
  - `preempt-no-irq-probe` (S6): runner exit `1`, `status=fail` (no `status=ok`), `smp2_check=1`, missing `/^smp: s6 ticks cpu0=[1-9][0-9]* cpu1=[1-9][0-9]*[[:space:]]*$/` (`smp: s6 missed no-preempt cpu0=0 cpu1=0 ticks0=0 ticks1=0`).
  - `sgi-no-ipi-probe` (S7): runner exit `1`, `status=fail` (no `status=ok`), `smp2_check=1`, missing `/^smp: s7 wake cpu0->cpu1 sgi=1 sent=1 recv=1 src=0 ticks=0 task=ok[[:space:]]*$/` (`smp: s7 wake cpu0->cpu1 sgi=1 sent=0 recv=0 src=none ticks=1 task=missed`, `smp: s7 missed no-ipi sent0=0 recv1=0 ticks1=1`).

#### `cts-pi51` (temp 64.8 °C at start, 73.0 °C just before runs, 71.4 °C at end, 69.2 °C ten seconds later; point readings, `throttled=0x0` at each)

- **5/5 positive runs** (`smp2-probe,psci-exit`, `-smp 2`): every run exited `0`, printed `ctos: psci-exit status=ok`, and passed `smp2_check` (exit `0`).
  - S6: runs 1–4 `ticks cpu0=4 cpu1=4`, `preempt cpu0=4 cpu1=4`, `migrations` = 8, 8, 6, 8; run 5 `ticks cpu0=3 cpu1=4`, `preempt cpu0=3 cpu1=4`, `migrations=5`; all 5/5 `done=3/3 viol=0`.
  - S7 (ADR-117): all 5/5 runs printed `smp: s7 wake cpu0->cpu1 sgi=1 sent=1 recv=1 src=0 ticks=0 task=ok`, `smp: s7 wake cpu1->cpu0 sgi=1 sent=1 recv=1 src=1 ticks=0 task=ok`, and `smp: ok cpu0+cpu1 s7 ipi=sgi1 wfi=yes bidir=yes timer_ticks=0 done=2/2 viol=0`.
- **3/3 negative controls (all fail-closed):**
  - `-smp 1`: runner exit `1`, `status=fail` (no `status=ok`), `smp2_check=1`, missing `/^smp: secondary up mpidr=0x0000000080000001[[:space:]]*$/` (`smp: cpu_on target=0x1 rc=-2`, `smp: cpu1 missed seen=0x0`).
  - `preempt-no-irq-probe` (S6): runner exit `1`, `status=fail` (no `status=ok`), `smp2_check=1`, missing `/^smp: s6 ticks cpu0=[1-9][0-9]* cpu1=[1-9][0-9]*[[:space:]]*$/` (`smp: s6 missed no-preempt cpu0=0 cpu1=0 ticks0=0 ticks1=0`).
  - `sgi-no-ipi-probe` (S7): runner exit `1`, `status=fail` (no `status=ok`), `smp2_check=1`, missing `/^smp: s7 wake cpu0->cpu1 sgi=1 sent=1 recv=1 src=0 ticks=0 task=ok[[:space:]]*$/` (`smp: s7 wake cpu0->cpu1 sgi=1 sent=0 recv=0 src=none ticks=1 task=missed`, `smp: s7 missed no-ipi sent0=0 recv1=0 ticks1=1`).

### Separate earlier baseline trial (commit `ba890bbe`, pre-`psci-exit`, pre-ADR-117, `cts-pi5` only)

Kept separate from the `e22909d1` / `8284c97a` evidence above because it predates both `psci-exit` and ADR-117:

- On 2026-12-22–23 CET on `cts-pi5` at `main` `ba890bbe` (`-accel kvm -machine virt,gic-version=2 -cpu host`): `/workapp` completed in 0.447 s (447 B `/workout` byte-exact; by arithmetic this time excludes the ~17 s TCP/UART waits), `worksoak-100` 205/205 in 29.410 s, `worksoak-1000` 205/205 in 40.362 s, ADR-116 `-smp 2` 5/5 in 0.385–0.392 s (5–8 migrations, `viol=0`), `-smp 1` negative failed closed (`rc=-2`); 58.2 °C before and 67.0 °C after the soaks (single readings, not a peak), `throttled=0x0`. That trial exposed that semihosting `HLT #0xf000` traps (`esr=0x2000000`) and loops under KVM, motivating `psci-exit`.

## What this does not claim

- Does **not** claim bare-metal boot on Raspberry Pi 5 hardware or KVM behavior on other arm64 boards or hypervisors.
- Does **not** widen ADR-091 rev 4, ADR-106, ADR-114, ADR-116, or ADR-117.
- Does **not** replace the existing **virtual SError** KVM path ([ADR-112](ADR-112-b3-graviton-real-hardware-serror-plan.md) / [ADR-113](ADR-113-own-arm64-kvm-validation-box.md)).
- Not production, not a "secure OS".
