# ADR-121 T1 — Telemetry collector spec: datagram grammar, golden script, golden /telout (spec only)

- Status: **Spec (Proposed).** This page fixes the T1 datagram grammar, counting rules, output format and golden files for the [ADR-121](ADR-121-telemetry-collector-scope.md) small telemetry collector. It changes no claim. There is no app, no SVC, no kernel or `libctos` change, no smoke marker and **no measurement** here; those are T2+. ADR-121 stays **Proposed**. Do not self-merge ([ADR-002](ADR-002-pr-identity-split.md)).
- Date: 2026-12-24 (CET)
- Base: main `b22b1554` (after [#219](https://github.com/artofdream/ctos/pull/219) and [#220](https://github.com/artofdream/ctos/pull/220), ADR-121 merged as Proposed).
- Machine: on-prem amd64 host, throwaway clone. Docs + fixtures + a host-side Python oracle only. No cloud, no CloudAgent, no `kvm-recheck` dispatch.
- Sponsor go: 2026-12-24, 13:03 CET (Europe/Berlin), the sponsor said "let s fix first #222 then the telemetry collector unless it can be done in parallel?". This was read as a go to build the collector with the ADR-121 recommended defaults, and the sponsor was told so.
- Files: [`tests/fixtures/adr121/telscript`](https://github.com/artofdream/ctos/blob/main/tests/fixtures/adr121/telscript) (golden datagram script), [`tests/fixtures/adr121/telout`](https://github.com/artofdream/ctos/blob/main/tests/fixtures/adr121/telout) (golden expected `/telout`), [`scripts/adr121-golden.py`](https://github.com/artofdream/ctos/blob/main/scripts/adr121-golden.py) (host-side oracle).

ctos stays a research / teaching kernel: not production, not a "secure OS", not POSIX. Passing this spec on the host says nothing about QEMU, a network path, or real hardware.

## Accepted decisions (sponsor go 2026-12-24 13:03 CET)

Recorded here as the ADR-121 recommended defaults, which the go was read to accept:

| # | Decision | Accepted |
| --- | --- | --- |
| 1 | Build the collector at all | Yes, build it. |
| 2 | UDP or TCP ingest | UDP. |
| 3 | Port | One fixed guest port 9000. |
| 4 | Narrow EL0 receive under Track N | Yes, only `net_udp_bind` and `net_udp_recv`, receive-only, as ADR-121 describes them. |
| 5 | Record format | `seq=<n> id=<id> value=<v>`, one per datagram, plus an `end` datagram. |
| 6 | Limits | R4b/R4c caps unchanged (2 handles, 3 pages, 200 CPU ticks, 65,536 output bytes). |
| 7 | Soak count | 100 in CI, 1,000 opt-in on-prem (as ADR-114). |
| 8 | Ledger flag for the ADR-121 row | **Unknown**. |

Later slices T2 to T7 are each their own PR after sponsor review. T1 starts none of them.

## Fit with today's limits (read from `main`)

| Limit on `main` | Value | How T1 fits |
| --- | --- | --- |
| `NET_FRAME` (`src/virtio.rs`) | 256 B, about 214 B UDP payload | A datagram payload is at most **214 B**; longer is rejected (see below). |
| `vfs::FAT_FILE_MAX` and R4c output quota | 65,536 B | Golden script **802 B**, golden `/telout` **248 B**. The largest possible `/telout` under this spec is **37,885 B** (see "Size bound"). |
| `FS_IO_MAX` (per `fs_write`) | 512 B | The app writes `/teltmp` in chunks of at most 512 B (T4). |
| FAT16 path grammar | flat `/name`, 1–8 of `[a-z0-9_-]` | `/telapp`, `/teltmp`, `/telout`. |
| R4b pages | 3 pages (code, data, stack) | The app needs room for up to 999 stored samples. Whether that fits in 3 pages is **measured in later slices, not assumed** (ADR-121). T1 fixes only the count bound. |
| R4b handles / CPU ticks | 2 handles, 200 CPU ticks | Unchanged; not exercised by a host oracle. |

## Script format (host side)

- The golden datagram script is a byte file. Each **LF-terminated line is one UDP datagram payload**; the LF is the script separator and is **not** part of the payload. The file must end with LF.
- A datagram payload is the bytes of that line. An empty line is an empty datagram (0 B), which is rejected.
- The script is a host test input. It is never written to the guest disk.

## Datagram grammar

A datagram is the **`end` datagram** if and only if its payload is exactly the three bytes `end`.

A datagram is a **valid sample** if and only if its payload is at most 214 B and matches, byte for byte:

```text
sample = "seq=" seq " id=" id " value=" value
seq    = NZDIGIT / NZDIGIT DIGIT / NZDIGIT DIGIT DIGIT   ; 1..999, no leading zero
id     = 1*8 DIGIT                 ; as R1, leading zeros allowed, kept verbatim
value  = [ "-" ] 1*10 DIGIT        ; as R1, leading zeros allowed
NZDIGIT = %x31-39
DIGIT  = %x30-39                   ; ASCII '0'..'9' only
```

and the value, read as a signed decimal, is in the `i32` range −2147483648 … 2147483647.

Every other datagram is **rejected**: empty; any byte other than the single ASCII space 0x20 between fields, or a leading or trailing space; a double space; a tab; `` or `
` inside the payload; a NUL or any non-ASCII byte; fields in another order; `+`; `seq` of `0`, with a leading zero, with more than 3 digits, or above 999; the R1 reject classes for `id` and `value`; `END` or `end `. A rejected datagram is never stored and never crashes the app or the kernel.

## Choices this spec settles (left open by ADR-121)

| Question | Choice | Why |
| --- | --- | --- |
| `seq` start | **1** | The simplest start that lets a missing first sample be counted (see `lost`). |
| `seq` range | **1 … 999** | Three digits keep `seq` small and bounded, so the fixed sample buffer and `lost` are bounded; far more than the golden script needs. |
| `seq` leading zeros | **Not allowed** (`seq=01` is rejected) | One spelling per number, so a duplicate cannot hide behind another spelling; simplest parser. |
| Bytes per datagram | The payload is exactly the line; **no line ending** in the payload | ADR-121 says one ASCII line per datagram; a trailing `
` or `
` would need its own rule. Any `` / `
` in the payload rejects the datagram. |
| Field separator | Exactly one ASCII space | As written in ADR-121. |
| Payload over 214 B | **Rejected**, counted in `rejected`, even if its first bytes look valid; never truncated and stored | ADR-121 "Oversized" rule. |
| Duplicate with a different value | Counts as `dup`; the **first** stored sample for that `seq` is kept | ADR-121 says a duplicate is "stored once"; first-arrival is the simplest rule and needs no comparison of values. `id` is not part of the duplicate test; `seq` alone is. |
| A duplicate of a `seq` whose first datagram was rejected | Stored normally (it is the first valid one) | A rejected datagram is never stored, so it leaves nothing to duplicate. |
| `lost` | Number of `seq` values in **1 … highest stored `seq`** that were never stored, i.e. `highest − ok`; **0** if nothing was stored | Counts a missing head and interior gaps, agreeing with ADR-121 "missing numbers are counted in `lost` at the end". |
| Missing tail | **Not counted** | Neither the samples nor `end` say how many samples the sender meant to send, so samples after the highest received `seq` cannot be known to be missing. Counting them would need a count in `end`, which the accepted record format does not have. |
| Datagrams after `end` | **Ignored**, not counted | `end` closes the run (ADR-121: on `end` the app writes `/telout`). |
| No `end` in the script | The output is the same as if `end` followed the last datagram | ADR-121 ends the run on `end` *or* the idle deadline and writes the same output. The named result for a missing `end` is the T4 negative, not T1. |
| Output sample line | `seq=<n> id=<id> value=<v>`, the input grammar with canonical `seq` and `value` | Reuses the R1 canonical value (no leading zeros, `-0` → `0`); `id` verbatim as in R1. |

## Processing (per datagram, in arrival order)

1. If the payload is exactly `end`, stop; later datagrams are ignored.
2. If the payload is longer than 214 B, `rejected` + 1.
3. If the payload is not a valid sample, `rejected` + 1.
4. If its `seq` is already stored, `dup` + 1; otherwise store it.

Then write the stored samples in ascending `seq` order.

## Output format (`/telout`)

```text
output  = *( "seq=" seq " id=" id " value=" canonical-value LF ) trailer   ; lines in ascending seq
trailer = "ok=" count " rejected=" count " dup=" count " lost=" count LF   ; decimal, no leading zeros
```

- `ok` is the number of stored samples (distinct `seq`), `rejected` the rejected datagrams, `dup` the duplicate valid samples, `lost` as defined above. Every datagram up to and including the first `end` is counted at most once; `end` itself is not counted.
- The output is **complete if and only if** it ends with a trailer whose `ok` equals the number of sample lines before it. Any other `/telout` is incomplete, never a result (same hook as R1).
- With no stored sample the output is the trailer alone, e.g. `ok=0 rejected=0 dup=0 lost=0`.
- The planned serial marker is ADR-121's `tel: ok ok=<n> rejected=<r> dup=<d> lost=<l> ticks=<t>` (T4); T1 adds no marker.

## Size bound

The longest output line is `seq=999 id=99999999 value=-2147483648` + LF = **38 B**. With at most **999** stored samples, the sample lines are at most 37,962 B, and the longest trailer (`ok=999 rejected=<r> dup=<d> lost=998`) is bounded by the datagram count the run can process; even with 10-digit counters it is under 60 B. The largest `/telout` with 999 stored samples and small counters is 37,885 B, under 65,536 B. So **999 samples fit the output caps**; whether they fit the 3-page cap is for later slices to measure.

## Golden files

- `tests/fixtures/adr121/telscript`: 31 datagrams, 802 bytes — valid samples (including out-of-order arrival, leading-zero `id` and `value`, `-0`, `i32` min and max), 3 duplicates (one with a different value), missing `seq` 5, 8 and 11, 16 malformed or oversized datagrams (empty, bad grammar, CR, double space, `+`, leading-zero and zero `seq`, `seq` 1000, long `id`, `i32` overflow, trailing space, commas, NUL, non-ASCII, `END`, a 216 B payload), then `end`, then 2 datagrams after `end` that are ignored.
- `tests/fixtures/adr121/telout`: 10 lines, 248 bytes, trailer `ok=9 rejected=16 dup=3 lost=3`.
- Both are byte-exact (`.gitattributes` marks them `-text`, so no line-ending rewrite).
- `python3 scripts/adr121-golden.py --check` recomputes `telout` from `telscript` with this spec and fails on any byte difference; `--self-test` checks each rule above on small inputs. It is a spec oracle on the host, not the EL0 app, and like the R1 oracle at its own slice it is not wired into a required check by this PR.

## Not in T1 (left on purpose)

- Kernel inbound UDP, `hostfwd=udp:` (T2); EL0 `net_udp_bind` / `net_udp_recv` (T3); `/telapp` and the golden run (T4); negatives including flood (T5); storage, app crash and **virtual SError** (T6); soak and limits (T7).
- Any measurement, `ticks=` baseline or threshold.
- No networking capability: T1 proves only host-side files. Not "has networking", not "has sockets". QEMU SLIRP / `hostfwd` on loopback only, once built.
- A **virtual SError** keeps the existing fail-closed path; no survival claim.
- The ADR-121 ledger row stays **Unknown**. Nothing flips until probes are Verified on CI and the sponsor accepts the wording.

- **T4 note (2026-12-24, CET):** since ADR-121 T4, `NET_FRAME` is 260 B so the 216 B oversized datagram of the golden script reaches the classifier. The largest accepted UDP payload is unchanged at 214 B.
