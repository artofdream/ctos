# 2026-12-16 — ADR-114 R3c: a virtual SError during the record app run

- Why: the user said "go for the next R3 slices (read I/O errors first, then a virtual SError during an app run)" on 2026-12-16 at 11:27 CET. R3b (read errors) is merged and Verified; this is the **virtual SError** slice.
- What: [R3c](../../docs/03-adr/ADR-114-r3c-virtual-serror.md). The opt-in `workapp-vserror` build asks the ADR-111 EL2 shim for a virtual SError (`HCR_EL2.VSE`) at point *k* of the record app run: before the ERET, or right after any of its 38 public SVCs. The point comes from FAT `/wvseat`.
- Finding (main `b00e77e3`): the virtual SError was **silently ignored**. Apps and EL1 run with PSTATE.A masked, so it was never taken during the run. The app printed `work: ok`, the slot printed `workapp: ok`, `/workout` was new, and `ISR_EL1.A` was still set after the run. Nothing reported it before the end of the boot. ADR-114 R3 criterion 5 did not hold.
- Fix: check `ISR_EL1.A` before every public SVC and after an EL0 run returns; if an SError is pending, hard stop (park) with `exception: serror pending at=svc nr=<n>; hard stop` or `… at=el0-return; hard stop`.
- After the fix: `workapp-vserror: sweep points=39 stops=39 svc_stops=38 return_stops=1 old=36 new=3 torn=0 workapp_ok=0 work_ok_before_stop=2 rename_k=36`. Planted bad states caught 4/4. The `workapp-vserror-nostop` broken build was rejected 4/4.
- Not fixed (separate finding): an SError *taken* at EL0 while an app runs and no probe expects it resumes EL0 silently. It is unreachable today because apps run with A masked.
- For the user: 7 Proposed choices (hard stop vs recover; ISR check vs A-clear apps; marker; injection points; app marker printed before the stop; leftover `/worktmp`; scope to all apps).
- QEMU only, not real hardware; virtual, not physical, SError; `-smp 1`. Research / teaching kernel, not a "secure OS"; no claim that EL0 is isolated. No cloud.
