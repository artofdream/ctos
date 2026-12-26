# 2026-12-25 — ADR-121 T7: soak and limits for /telapp under R4b/R4c caps

- What: [T7 page](../../docs/03-adr/ADR-121-t7-soak-limits.md). Opt-in `telsoak-100` (CI, in `scripts/qemu-smoke.sh`) and `telsoak-1000` (on-prem, `scripts/telapp-soak.sh`) consecutive soak of `/telapp` over real `hostfwd=udp:` in one QEMU boot, checking golden `/telout` and zero frame/handle/binding/FAT-cluster/dirent/FAT-mirror/scratch leaks on every run, plus `adr121-t7-check.py` and five fail-closed negative controls.
- Measured on cts-i9 (QEMU `virt` TCG, 1 core, `cntfrq=62.5 MHz`, `pace_ms=0`):
  - 100 runs: 8 s wall, 0 mismatches, 0 leaks, `pages=3`, `cpu_ticks` 2/2/3/3 (cap 200), `ticks` 1,789,103 / 2,021,238 / 2,363,669 / 2,504,638.
  - 1,000 runs: 53 s run (164 s incl. fresh build), 0 mismatches, 0 leaks, `pages=3`, `cpu_ticks` 2/2/3/4 (cap 200), `ticks` 1,819,302 / 2,190,603 / 2,533,354 / 3,606,196.
- ADR-121 stays Proposed; new T7 ledger row **Unknown**.
