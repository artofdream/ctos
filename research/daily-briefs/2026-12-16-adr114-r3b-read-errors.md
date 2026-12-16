# 2026-12-16 — ADR-114 R3b: read I/O errors during the record app run

- Why: the user said "go for the next R3 slices (read I/O errors first, then a virtual SError during an app run)" on 2026-12-16 at 11:27 CET. This is the read-error slice only.
- What: [R3b](../../docs/03-adr/ADR-114-r3b-read-errors.md). The test-only injector can refuse one virtio-blk read (once) or that read and every later one (sticky). Two sweeps cover all 250 reads of a clean run.
- Bug found: FAT16 directory lookups reported a failed root read as "not found". At 6 read positions the app printed `work: ok` / exit 0 despite the refused read; at 2 of them (k = 244, 245) the root ended with two live `WORKOUT` dirents. Fixed in `src/fat.rs`: a read error in a lookup is now an I/O error for `open`, `create`, `unlink` and `rename`. The sweeps fail on the unfixed kernel and stay as regression tests.
- After the fix: `read-once-sweep reads=250 faults=250 io_old=245 io_new=3 missing_old=2 ok=0 dup=0 tmp_left=2 recovered=250`; sticky the same but `tmp_left=47`.
- For the user: 4 Proposed choices (input_missing token for a read error opening `/workin`; leftover `/worktmp`; once + sticky models; post-rename read error as in R3a choice 1).
- QEMU only, not real hardware. FAT rename not crash-atomic; flush not power-loss proof. A **virtual SError** during a run is the next slice. Research / teaching kernel, not a "secure OS". No cloud.
