# 2026-12-13 — ADR-114 R3a: first fail-closed fault tests (record app)

- Why: the user said "R3 go" (2026-12-13 16:19 CET). ADR-114 R3 asks for deliberate faults that must fail closed; R2d gave the app `/worktmp` + `fs_sync` + `fs_rename`.
- What: [R3a](../../docs/03-adr/ADR-114-r3a-fault-tests.md). A test-build-only virtio-blk fault injector (stop after *k* writes; no flush) with an undo log, and `#[test_case]`s running the real `/workapp`: a crash sweep over every write of a run (26 stops), a device without flush, missing and empty `/workin`, plus negative controls for the checkers and the injector.
- Outcome checked: exit 1 with the exact `work: fail reason=…` marker, `/workout` byte for byte old or golden-new after a "reboot", no `/worktmp` after a failed run, clean re-run back to golden. First run: 24 stops old, 2 new, 0 torn. **No bug found.**
- Smoke: exact lines from the `cargo test` log; a planted `torn=1` must not match. Local broken build (flush hook removed) fails the no-flush test.
- For the user: a stop after the dirent switch is reported as `work: fail` while `/workout` is already the complete new file; accepted here as fail closed.
- Next: read errors, oversized input, host-side QEMU kill + `fsck.fat`, torn sectors, memory exhaustion, app fault survival, a **virtual SError** during a run.
- QEMU only, not real hardware. FAT rename not crash-atomic; flush not power-loss proof. Research / teaching kernel, not a "secure OS". No cloud.
