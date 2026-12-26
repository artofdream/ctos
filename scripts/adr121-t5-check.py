#!/usr/bin/env python3
"""ADR-121 T5 host checker for the /telapp negative runs.

  adr121-t5-check.py class SERIAL LOG IMAGE SCRIPT
      Exact named counts: the serial line is "tel: ok ok=.. rejected=.. dup=..
      lost=.." with the counts the T1 oracle derives from SCRIPT, /telout
      equals the oracle output byte for byte (mkfat16 --check-telout), no
      stored line is invalid, the run line shows a clean exit with frames,
      handles and the binding released, and the guest kernel went on: the
      guest lines "asid: ok" and "t2t: ok ..." appear after the
      "telapp: run" line.
  adr121-t5-check.py flood valid|invalid SERIAL LOG IMAGE SCRIPT
      Invariants for a host burst whose drops make the exact counts
      nondeterministic (see docs/03-adr/ADR-121-t5-negatives.md).

  adr121-t5-check.py gen-flood valid|invalid OUT
      Write the 20,000-datagram burst script (deterministic; not committed).

SERIAL is the guest serial log with CR stripped. Exit 0 = pass.
"""
import importlib.util
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


oracle = _load("adr121_golden", ROOT / "scripts" / "adr121-golden.py")
mkfat = _load("mkfat16", ROOT / "scripts" / "mkfat16.py")

RUN_OK = re.compile(
    r"^telapp: run ok=true pages=3 cpu_ticks=(\d+) frames_before=(\d+) frames_after=(\d+)"
    r" open_handles=(\d+) binding_free=(\w+) killed=(\w+)$", re.M)
RUN_ANY = re.compile(r"^telapp: run .*$|^el0: app-limit .*$|^el0: app-fault .*$|^telapp: probe missed$", re.M)
COUNTS = re.compile(r"^tel: (ok|idle) ok=(\d+) rejected=(\d+) dup=(\d+) lost=(\d+) ticks=(\d+)$", re.M)
SENT = re.compile(r"^tel-client: sent=(\d+) pace_ms=(\S+)$", re.M)
# Guest lines printed by src/main.rs after telapp::observe_probe(): the ASID
# probe ("asid: ok") and then the task-to-task probe ("t2t: ok ..."). The
# runner's host lines (hostfwd-client: ...) are printed after QEMU stopped and
# say nothing about the guest.
GUEST_AFTER = [re.compile(r"^asid: ok$", re.M),
              re.compile(r"^t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va$", re.M)]
FLOOD_N = 20000


class Fail(Exception):
    pass


def need(cond, msg):
    if not cond:
        raise Fail(msg)


def read_tel_files(img_path):
    img = pathlib.Path(img_path).read_bytes()
    root = (mkfat.first_data_sector() - (mkfat.ROOT_ENTS * 32) // mkfat.BYTES_PER_SEC) * mkfat.BYTES_PER_SEC
    out = {}
    for key, nm in (("stg", b"TELSTG     "), ("tmp", b"TELTMP     "), ("out", b"TELOUT     ")):
        e = mkfat._find_dirent(img, root, nm)
        if e is None:
            out[key] = None
            continue
        size = int.from_bytes(e[28:32], "little")
        cl = int.from_bytes(e[26:28], "little")
        out[key] = mkfat._read_chain(img, cl, size) if size else b""
    return out


def kernel_went_on(ser: str):
    runs = list(re.finditer(r"^telapp: run .*$", ser, re.M))
    need(len(runs) == 1, f"expected one 'telapp: run' line, found {len(runs)}")
    pos = runs[0].end()
    for rx in GUEST_AFTER:
        m = rx.search(ser, pos)
        need(m is not None, f"guest line /{rx.pattern}/ not printed after the 'telapp: run' line (guest did not go on)")
        pos = m.end()
    need("panic" not in ser.lower(), "kernel panic in the serial log")


def gen_flood(kind: str) -> bytes:
    lines = []
    for i in range(FLOOD_N):
        if kind == "valid":
            lines.append(b"seq=%d id=%d value=%d" % (i % 999 + 1, i % 999 + 1, i))
        elif kind == "invalid":
            lines.append(b"junk %d" % i)
        else:
            raise Fail(f"unknown flood kind {kind}")
    return b"\n".join(lines) + b"\n"


def clean_run(ser: str):
    m = RUN_OK.search(ser)
    need(m is not None, "no clean 'telapp: run ok=true' line: " + " / ".join(RUN_ANY.findall(ser)))
    ticks, fb, fa, handles, binding, killed = m.groups()
    need(int(ticks) <= 200, f"cpu_ticks={ticks} above the R4b cap of 200")
    need(fb == fa, f"frames_before={fb} frames_after={fa}")
    need(handles == "0" and binding == "true" and killed == "false",
         f"open_handles={handles} binding_free={binding} killed={killed}")
    need(re.search(r"^telapp: ok$", ser, re.M) is not None, "no 'telapp: ok' line")
    return int(ticks)


def check_class(ser_path, img_path, script_path):
    raw = pathlib.Path(ser_path).read_bytes()
    ser = raw.replace(b"\r", b"").decode("latin1")
    script = pathlib.Path(script_path).read_bytes()
    want = oracle.process(script)
    trailer = want.splitlines()[-1].decode()
    kernel_went_on(ser)
    need(b"tel: fail" not in raw and b"telapp: probe missed" not in raw, "/telapp run failed")
    m = COUNTS.search(ser)
    need(m is not None, "no 'tel: ok' / 'tel: idle' result line")
    got = "ok=%s rejected=%s dup=%s lost=%s" % m.groups()[1:5]
    need(m.group(1) == "ok", f"result is 'tel: {m.group(1)}', expected 'tel: ok' (script ends with end)")
    need(got == trailer, f"named counts '{got}' differ from the oracle '{trailer}'")
    ticks = clean_run(ser)
    files = read_tel_files(img_path)
    need(files["out"] is not None, "/telout missing")
    for line in files["out"].splitlines()[:-1]:
        need(oracle.parse_sample(line) is not None, f"stored invalid line {line!r}")
    r = subprocess.run([sys.executable, str(ROOT / "scripts" / "mkfat16.py"), "--check-telout", "/dev/stdin", img_path],
                       input=want, capture_output=True)
    need(r.returncode == 0, "/telout differs from the T1 oracle: " + r.stderr.decode().strip() + r.stdout.decode().strip())
    return f"tel: ok {got}; /telout == T1 oracle {len(want)} bytes; cpu_ticks={ticks}"


def check_flood_telout(kind, data, sent_lines, sent, serial=None, committed=False):
    """Invariants on a burst /telout: complete under the T1 trailer rule, valid
    UTF-8, trailer equal to the serial counts (finished run) or self-consistent
    (committed before a kill at the cap), ok equal to the stored lines, every
    stored line valid, canonical and sent, seqs strictly ascending, lost and
    dup consistent, and for a valid burst rejected == 0."""
    need(mkfat.telout_complete(data), "/telout missing or incomplete" if not committed
         else "committed /telout empty, truncated or incomplete")
    try:
        data.decode("utf-8")
    except UnicodeDecodeError:
        raise Fail("/telout is not valid UTF-8")
    lines = data.splitlines()
    body, trailer = lines[:-1], lines[-1].decode()
    tm = re.fullmatch(r"ok=(\d+) rejected=(\d+) dup=(\d+) lost=(\d+)", trailer)
    need(tm is not None, f"trailer '{trailer}' malformed")
    ok, rej, dup, lost = map(int, tm.groups())
    if serial is not None:
        need(trailer == "ok=%d rejected=%d dup=%d lost=%d" % tuple(serial),
             f"trailer '{trailer}' differs from the serial result")
    if committed:
        need(ok >= 1, "committed /telout holds no sample (ok=0)")
    need(len(body) == ok, f"{len(body)} stored lines but ok={ok}")
    sentset = set(sent_lines)
    seqs = []
    for line in body:
        rec = oracle.parse_sample(line)
        need(rec is not None, f"stored invalid line {line!r}")
        need(oracle.process(line + b"\n").splitlines()[0] == line, f"stored line not canonical {line!r}")
        need(line in sentset, f"stored line was never sent: {line!r}")
        seqs.append(rec[0])
    need(all(a < b for a, b in zip(seqs, seqs[1:])), "stored seqs not in strictly ascending order")
    need(lost == ((max(seqs) - ok) if seqs else 0), f"lost={lost} inconsistent with stored seqs")
    received = ok + rej + dup
    need(received <= sent, f"counted {received} datagrams but only {sent} were sent")
    if kind == "valid":
        need(rej == 0, f"valid burst counted rejected={rej}")
        need(dup == received - ok, "dup inconsistent")
    elif kind == "invalid":
        need(ok == 0 and dup == 0 and lost == 0 and not body, "invalid flood stored a sample")
        need(rej == received, "invalid flood counts inconsistent")
    else:
        raise Fail(f"unknown flood kind {kind}")
    return ok, rej, dup, lost


def check_flood(kind, ser_path, img_path, script_path):
    raw = pathlib.Path(ser_path).read_bytes()
    ser = raw.replace(b"\r", b"").decode("latin1")
    script = pathlib.Path(script_path).read_bytes()
    sent_lines = oracle.script_datagrams(script)
    sent = len(sent_lines)
    ms = SENT.search(ser)
    need(ms is not None and int(ms.group(1)) == sent, f"host sender line missing or sent != {sent}")
    need(ms.group(2) == "burst", "sender was not in burst mode")
    kernel_went_on(ser)
    need(b"tel: fail" not in raw, "/telapp printed tel: fail")
    files = read_tel_files(img_path)
    capped = re.search(r"^el0: app-limit kind=cpu ticks=200 max=200", ser, re.M) is not None
    if capped:
        # Killed at the unchanged 200-tick cap: clean kill, nothing published.
        need(re.search(r"^telapp: run ok=false pages=3 cpu_ticks=200 frames_before=(\d+) frames_after=\1"
                       r" open_handles=0 binding_free=true killed=true$", ser, re.M) is not None,
             "capped run did not release frames, handles and binding")
        need(COUNTS.search(ser) is None, "capped run printed a result line")
        if files["out"] is None or kind != "valid":
            # No /telout: clean kill, nothing published. A capped invalid
            # burst keeps the original rule: it must leave no /telout.
            need(files["out"] is None, "capped run left a /telout")
            return f"flood {kind}: sent={sent} ended at the 200-tick cap, clean kill, no /telout"
        # A valid burst can be killed at the cap right after it committed
        # /telout and before it exited. Accept that only if the committed
        # /telout passes the same invariants as a finished valid burst
        # (fail closed on an empty, truncated or malformed /telout).
        ok, rej, dup, lost = check_flood_telout(kind, files["out"], sent_lines, sent, committed=True)
        return (f"flood {kind}: sent={sent} ended at the 200-tick cap, clean kill, "
                f"valid /telout already committed (ok={ok} rejected={rej} dup={dup} lost={lost})")
    ticks = clean_run(ser)
    m = COUNTS.search(ser)
    need(m is not None, "no named result line")
    end, ok, rej, dup, lost = m.group(1), *map(int, m.groups()[1:5])
    need(end == "idle", f"burst without end ended with 'tel: {end}'")
    need(files["stg"] is None and files["tmp"] is None, "scratch file left after a finished run")
    data = files["out"]
    need(data is not None, "/telout missing or incomplete")
    ok, rej, dup, lost = check_flood_telout(kind, data, sent_lines, sent, serial=(ok, rej, dup, lost))
    received = ok + rej + dup
    return (f"flood {kind}: sent={sent} received={received} dropped={sent - received} "
            f"ok={ok} rejected={rej} dup={dup} lost={lost}; tel: idle; cpu_ticks={ticks}")


def main(argv):
    try:
        if len(argv) == 5 and argv[1] == "class":
            print("adr121-t5-check: class ok: " + check_class(argv[2], argv[3], argv[4]))
        elif len(argv) == 4 and argv[1] == "gen-flood":
            pathlib.Path(argv[3]).write_bytes(gen_flood(argv[2]))
            return 0
        elif len(argv) == 6 and argv[1] == "flood":
            print("adr121-t5-check: " + check_flood(argv[2], argv[3], argv[4], argv[5]))
        else:
            print(__doc__)
            return 2
    except Fail as e:
        print(f"adr121-t5-check: FAIL {e}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
