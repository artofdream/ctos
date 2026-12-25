# 2026-12-25 — ADR-121 T5: negatives for /telapp

- What: [T5 page](../../docs/03-adr/ADR-121-t5-negatives.md). Smoke checks for malformed, oversized, duplicate and lost input to `/telapp`, each with exact named counts and `/telout` equal to the T1 oracle, plus burst checks for a flood of valid and of invalid datagrams, checked by invariants because drops make the exact counts vary. Test-focused: no app or kernel change.
- Finding: oversized datagrams with a payload above 218 B are dropped before the guest classifies them and are not counted as rejected; they are never stored.
- Not here: T6 and T7. No networking capability claim. ADR-121 stays Proposed; new T5 ledger row **Unknown**.
