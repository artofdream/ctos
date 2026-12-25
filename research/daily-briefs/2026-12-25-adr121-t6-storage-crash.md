# 2026-12-25 — ADR-121 T6: storage and crash negatives for /telapp

- What: [T6 page](../../docs/03-adr/ADR-121-t6-storage-crash.md). Smoke checks for a full disk (0, 20 and 60 free clusters) and for app crashes of patched copies of the `/telapp` ELF, plus an opt-in script for a virtual SError during the `/telapp` run.
- Finding: a refused `/telstg` append left the scratch handle open (`open_handles=1`). Fixed in `/telapp` by closing the handle before `tel: fail reason=io`.
- Not produced: the output-byte quota, which `/telapp` cannot reach (about 40,666 B written at most, quota 65,536 B).
- ADR-121 stays Proposed; new T6 ledger row **Unknown**.
