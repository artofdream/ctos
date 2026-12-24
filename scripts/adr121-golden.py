#!/usr/bin/env python3
"""Host-side reference for the ADR-121 T1 telemetry collector spec.

Derives the expected output (/telout) from the golden datagram script
(telscript) exactly as docs/03-adr/ADR-121-t1-telemetry-spec.md defines it.
Pure python3 stdlib, read-only unless --write is given. This is a spec
oracle, not the EL0 app (T4) and not a measurement (no timing, no ticks).

  python3 scripts/adr121-golden.py --check   # golden /telout matches script
  python3 scripts/adr121-golden.py --write   # regenerate telout from telscript
  python3 scripts/adr121-golden.py --self-test
"""
import argparse
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
FIX = ROOT / "tests" / "fixtures" / "adr121"
PAYLOAD_MAX = 214  # largest accepted UDP payload (a 256 B frame); RX buffer NET_FRAME is 260 B since T4
OUTPUT_MAX = 65_536  # FAT_FILE_MAX and the R4c output quota
SEQ_MIN, SEQ_MAX = 1, 999  # seq range; at most 999 stored samples
ID_MAX = 8  # R1
VALUE_DIGITS_MAX = 10  # R1
I32_MIN, I32_MAX = -(2**31), 2**31 - 1  # R1
END = b"end"


def digits(b: bytes) -> bool:
    return len(b) > 0 and all(0x30 <= c <= 0x39 for c in b)


def parse_seq(b: bytes):
    """Decimal, 1..3 digits, no leading zero, value 1..999; else None."""
    if not (1 <= len(b) <= 3) or not digits(b) or b[:1] == b"0":
        return None
    n = int(b)
    return n if SEQ_MIN <= n <= SEQ_MAX else None


def parse_id(b: bytes) -> bool:
    """R1 id: 1..8 ASCII digits (leading zeros allowed, kept verbatim)."""
    return 1 <= len(b) <= ID_MAX and digits(b)


def parse_value(b: bytes):
    """R1 value: optional '-' then 1..10 digits, in i32 range; else None."""
    d = b[1:] if b[:1] == b"-" else b
    if not (1 <= len(d) <= VALUE_DIGITS_MAX) or not digits(d):
        return None
    n = int(d)
    if b[:1] == b"-":
        n = -n
    return n if I32_MIN <= n <= I32_MAX else None


def parse_sample(p: bytes):
    """Return (seq, id_bytes, value_int) for a valid sample, else None."""
    parts = p.split(b" ")
    if len(parts) != 3:
        return None
    for part, key in zip(parts, (b"seq=", b"id=", b"value=")):
        if not part.startswith(key):
            return None
    seq = parse_seq(parts[0][4:])
    rid = parts[1][3:]
    val = parse_value(parts[2][6:])
    if seq is None or val is None or not parse_id(rid):
        return None
    return seq, rid, val


def script_datagrams(data: bytes):
    """Split the script into datagram payloads (one per LF-terminated line)."""
    if data and not data.endswith(b"\n"):
        raise ValueError("script must end with LF")
    return data.split(b"\n")[:-1] if data else []


def process(data: bytes) -> bytes:
    stored = {}  # seq -> (id_bytes, canonical value)
    rejected = dup = 0
    for p in script_datagrams(data):
        if p == END:
            break  # end reached; later datagrams are ignored
        if len(p) > PAYLOAD_MAX:
            rejected += 1  # oversized: never truncated and stored
            continue
        rec = parse_sample(p)
        if rec is None:
            rejected += 1
            continue
        seq, rid, val = rec
        if seq in stored:
            dup += 1  # stored once; the first stored sample is kept
            continue
        stored[seq] = (rid, val)
    out = bytearray()
    for seq in sorted(stored):
        rid, val = stored[seq]
        out += b"seq=%d id=%s value=%d\n" % (seq, rid, val)
    ok = len(stored)
    lost = (max(stored) - ok) if stored else 0  # gaps in 1..highest stored seq
    out += b"ok=%d rejected=%d dup=%d lost=%d\n" % (ok, rejected, dup, lost)
    if len(out) > OUTPUT_MAX:
        raise ValueError("output_too_big")
    return bytes(out)


def self_test() -> None:
    def s(*lines):
        return b"".join(l + b"\n" for l in lines)
    # plain in-order run
    assert process(s(b"seq=1 id=1 value=0", b"seq=2 id=2 value=42", END)) == \
        b"seq=1 id=1 value=0\nseq=2 id=2 value=42\nok=2 rejected=0 dup=0 lost=0\n"
    # out of order is placed by seq; canonical value; id kept verbatim
    assert process(s(b"seq=2 id=00000004 value=007", b"seq=1 id=1 value=-0", END)) == \
        b"seq=1 id=1 value=0\nseq=2 id=00000004 value=7\nok=2 rejected=0 dup=0 lost=0\n"
    # missing head and interior gap
    assert process(s(b"seq=3 id=3 value=3", b"seq=5 id=5 value=5", END)).endswith(
        b"ok=2 rejected=0 dup=0 lost=3\n")
    # missing tail is not observable: not counted
    assert process(s(b"seq=1 id=1 value=1", END)).endswith(b"lost=0\n")
    # duplicate, same or different value: dup, first stored kept
    assert process(s(b"seq=1 id=1 value=5", b"seq=1 id=9 value=6",
                     b"seq=1 id=1 value=5", END)) == \
        b"seq=1 id=1 value=5\nok=1 rejected=0 dup=2 lost=0\n"
    # rejected classes
    for bad in (b"", b"end ", b"END", b"seq=1 id=1 value=5\r", b"seq=1  id=1 value=5",
                b" seq=1 id=1 value=5", b"seq=1 id=1 value=5 ", b"id=1 seq=1 value=5",
                b"seq=0 id=1 value=1", b"seq=01 id=1 value=1", b"seq=1000 id=1 value=1",
                b"seq=-1 id=1 value=1", b"seq=+1 id=1 value=1",
                b"seq=1 id= value=1", b"seq=1 id=123456789 value=1", b"seq=1 id=1a value=1",
                b"seq=1 id=1 value=", b"seq=1 id=1 value=-", b"seq=1 id=1 value=+5",
                b"seq=1 id=1 value=2147483648", b"seq=1 id=1 value=-2147483649",
                b"seq=1 id=1 value=12345678901", b"seq=1 id=1 value=0x10",
                b"seq=1,id=1,value=1", b"\xff", b"seq=1\x00id=1 value=1"):
        assert process(s(bad, END)).endswith(b"ok=0 rejected=1 dup=0 lost=0\n"), bad
    # range and i32 edges are valid
    assert process(s(b"seq=999 id=99999999 value=-2147483648",
                     b"seq=1 id=1 value=2147483647", END)) == \
        b"seq=1 id=1 value=2147483647\nseq=999 id=99999999 value=-2147483648\n" \
        b"ok=2 rejected=0 dup=0 lost=997\n"
    # oversized: 215 B rejected even though it starts like a valid sample
    big = b"seq=1 id=1 value=1" + b"x" * (PAYLOAD_MAX + 1 - 18)
    assert len(big) == PAYLOAD_MAX + 1
    assert process(s(big, END)).endswith(b"ok=0 rejected=1 dup=0 lost=0\n")
    # a 214 B payload is within the limit (rejected here only for padding)
    edge = b"seq=1 id=1 value=1" + b"x" * (PAYLOAD_MAX - 18)
    assert len(edge) == PAYLOAD_MAX
    assert process(s(edge, b"seq=2 id=2 value=2", END)).startswith(b"seq=2 id=2 value=2\n")
    # end: later datagrams ignored; no end at all gives the same output
    assert process(s(b"seq=1 id=1 value=1", END, b"seq=2 id=2 value=2", b"junk")) == \
        process(s(b"seq=1 id=1 value=1")) == \
        b"seq=1 id=1 value=1\nok=1 rejected=0 dup=0 lost=0\n"
    # nothing received: trailer only
    assert process(s(END)) == process(b"") == b"ok=0 rejected=0 dup=0 lost=0\n"
    # malformed script (no final LF) is an oracle error, not a datagram
    try:
        process(b"end")
    except ValueError:
        pass
    else:
        raise AssertionError("script without final LF")
    # largest possible output fits the caps: 999 longest lines + trailer
    full = s(*[b"seq=%d id=99999999 value=-2147483648" % i for i in range(1, 1000)], END)
    o = process(full)
    assert o.endswith(b"ok=999 rejected=0 dup=0 lost=0\n") and len(o) <= OUTPUT_MAX


def main() -> int:
    ap = argparse.ArgumentParser()
    g = ap.add_mutually_exclusive_group(required=True)
    g.add_argument("--check", action="store_true")
    g.add_argument("--write", action="store_true")
    g.add_argument("--self-test", action="store_true")
    a = ap.parse_args()
    self_test()
    if a.self_test:
        print("adr121-golden: self-test ok")
        return 0
    data = (FIX / "telscript").read_bytes()
    want = process(data)
    if a.write:
        (FIX / "telout").write_bytes(want)
        print(f"adr121-golden: wrote telout ({len(want)} bytes)")
        return 0
    have = (FIX / "telout").read_bytes()
    if have != want:
        print("adr121-golden: FAIL telout does not match telscript under the spec")
        return 1
    n = len(script_datagrams(data))
    print(f"adr121-golden: ok datagrams={n} out={len(have)} {want.splitlines()[-1].decode()}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
