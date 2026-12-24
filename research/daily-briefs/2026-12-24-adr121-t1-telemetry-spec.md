# 2026-12-24 — ADR-121 T1: telemetry collector spec + golden files (spec only)

- Why: the sponsor said "let s fix first #222 then the telemetry collector unless it can be done in parallel?" on 2026-12-24 13:03 CET; read as a go to build with the ADR-121 recommended defaults.
- What: [T1 spec](../../docs/03-adr/ADR-121-t1-telemetry-spec.md). One datagram = one payload, exactly `seq=<n> id=<id> value=<v>` (seq 1..999, no leading zero; id and value as R1) or exactly `end`. Payload over 214 B, bad grammar, CR/LF, NUL or non-ASCII: rejected. Duplicate seq: `dup`, first stored kept. `lost` = missing seq in 1..highest stored seq; a missing tail is not observable and not counted. Output `/telout`: stored samples in seq order, one `seq=<n> id=<id> value=<v>` line each, trailer `ok=<n> rejected=<r> dup=<d> lost=<l>`.
- Golden files: `tests/fixtures/adr121/telscript` (802 B, 31 datagrams) and `telout` (248 B, `ok=9 rejected=16 dup=3 lost=3`). `scripts/adr121-golden.py --check` / `--self-test` is a host-side oracle, not wired into a required check.
- Not here: kernel inbound UDP (T2), EL0 receive calls (T3), `/telapp` (T4), negatives (T5, T6), soak and limits (T7). No networking capability claim.
- Ledger: new T1 row **Unknown**; ADR-121 row stays **Unknown**; ADR-121 stays Proposed. Docs + fixtures only; no cloud.
