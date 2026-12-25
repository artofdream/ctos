#!/usr/bin/env python3
"""ADR-121 T6 host checker for the /telapp storage and crash negatives.

  adr121-t6-check.py full|crash|vserror SERIAL IMAGE PREV
      full:     full-disk run of the unchanged /telapp.
      crash:    run of a crash-patched copy of the /telapp ELF.
      vserror:  containable virtual SError while /telapp runs (opt-in
                telapp-vserror build).
  adr121-t6-check.py vserror-park SERIAL IMAGE PREV
      uncontainable virtual SError: the kernel parks (fail closed).
  adr121-t6-check.py patch store|output|output-abort ELF OUT
      write the crash-patched copy of the published /telapp ELF.

PREV is the FAT image before the run; it must hold the previous /telout.
SERIAL is the guest serial log with CR stripped. Exit 0 = pass.

Pass: a named failure, the previous /telout byte for byte on the image
after the run, no torn /telout, and (except vserror-park) the guest kernel
went on: the guest lines "asid: ok" and "t2t: ok ..." after "telapp: run".
"""
import importlib.util
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


mkfat = _load("mkfat16", ROOT / "scripts" / "mkfat16.py")

GUEST_AFTER = [re.compile(r"^asid: ok$", re.M),
              re.compile(r"^t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va$", re.M)]
RUN = re.compile(r"^telapp: run ok=(\w+) pages=3 cpu_ticks=(\d+) frames_before=(\d+) frames_after=(\d+)"
                 r" open_handles=(\d+) binding_free=(\w+) killed=(\w+)$", re.M)
# The app writes "tel: fail reason=" and the reason in two uart_write calls;
# the kernel prints its "svc: uart n=.." trace between them.
FAIL = re.compile(r"tel: fail reason=(?:svc: uart n=\d+\r?\n)?([a-z]+?)(?=svc: |\r?\n)")
FAULT = re.compile(r"^el0: app-fault esr=(0x[0-9a-f]+) elr=(0x[0-9a-f]+) far=(0x[0-9a-f]+)$", re.M)

# Crash points in the published /telapp ELF: the instruction right after a
# `bl` to the fs_write stub. The layout of the ELF depends on the build
# environment, so the points are found by pattern, not by fixed address.
#   store:  bl fs_write ; cmp x0, x19 ; str xzr, [x20]   (stage_flush, /telstg)
#   output: bl fs_write ; cmp x0, x20 ; b.eq            (Out::flush, /teltmp)
TEXT_VA, TEXT_OFF = 0x80002000, 0x2000
BRK0 = bytes.fromhex("000020d4")
PATTERNS = {
    "store": ([0xEB13001F, 0xF900029F], BRK0),
    "output": ([0xEB14001F, 0x54000060], BRK0),
    # same point: mov x8, #0x5678 ; str xzr, [x8] (data abort, write)
    "output-abort": ([0xEB14001F, 0x54000060], bytes.fromhex("08cf8ad2") + bytes.fromhex("1f0100f9")),
}


def _text_range(d):
    import struct
    e_shoff = struct.unpack_from("<Q", d, 0x28)[0]
    es = struct.unpack_from("<H", d, 0x3A)[0]
    n = struct.unpack_from("<H", d, 0x3C)[0]
    for i in range(n):
        o = e_shoff + i * es
        addr, off, size = struct.unpack_from("<QQQ", d, o + 16)
        if addr == TEXT_VA:
            return off, size
    raise Fail("no .text at 0x80002000")


def find_point(d, kind):
    """File offset of the instruction after the fs_write bl for KIND."""
    import struct
    words, _ = PATTERNS[kind]
    off, size = _text_range(d)
    w = list(struct.unpack_from("<%dI" % (size // 4), d, off))
    # fs_write stub: svc #0x16 ; ret
    stubs = [i for i in range(len(w) - 1) if w[i] == 0xD40002C1 and w[i + 1] == 0xD65F03C0]
    need(len(stubs) == 1, f"expected one fs_write stub, found {len(stubs)}")
    hits = []
    for i in range(len(w) - 3):
        ins = w[i]
        if ins >> 26 != 0x25:
            continue
        imm = ins & 0x3FFFFFF
        if imm & 0x2000000:
            imm -= 0x4000000
        if i + imm != stubs[0]:
            continue
        if w[i + 1:i + 3] == words:
            hits.append(off + 4 * (i + 1))
    need(len(hits) == 1, f"expected one {kind} crash point, found {len(hits)}")
    return hits[0]


class Fail(Exception):
    pass


def need(cond, msg):
    if not cond:
        raise Fail(msg)


def patch(kind, src, dst):
    d = bytearray(pathlib.Path(src).read_bytes())
    fo = find_point(d, kind)
    new = PATTERNS[kind][1]
    d[fo:fo + len(new)] = new
    va = TEXT_VA + fo - _text_range(d)[0]
    pathlib.Path(dst).write_bytes(bytes(d))
    print(f"adr121-t6-check: patch {kind} ok va={va:#x} bytes={len(d)}")


def tel_files(path):
    img = pathlib.Path(path).read_bytes()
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


def previous_intact(img, prev):
    before = tel_files(prev)
    need(before["out"] is not None and mkfat.telout_complete(before["out"]),
         "PREV image has no complete previous /telout")
    after = tel_files(img)
    need(after["out"] is not None, "/telout missing after the run")
    need(mkfat.telout_complete(after["out"]), "/telout after the run is torn or partial (T1 trailer rule)")
    need(after["out"] == before["out"],
         f"/telout changed: {len(before['out'])} B before, {len(after['out'])} B after")
    return before, after


def one_run(ser):
    runs = list(RUN.finditer(ser))
    need(len(runs) == 1, f"expected one 'telapp: run' line, found {len(runs)}")
    return runs[0]


def kernel_went_on(ser, run):
    pos = run.end()
    for rx in GUEST_AFTER:
        m = rx.search(ser, pos)
        need(m is not None, f"guest line /{rx.pattern}/ not printed after the 'telapp: run' line (guest did not go on)")
        pos = m.end()
    need("panic" not in ser.lower(), "kernel panic in the serial log")


def no_success(ser):
    need(re.search(r"^tel: (ok|idle) ", ser, re.M) is None, "the run printed a 'tel: ok' or 'tel: idle' result")
    need(re.search(r"^telapp: ok$", ser, re.M) is None, "the slot printed 'telapp: ok'")


def check_full(ser, img, prev):
    before, after = previous_intact(img, prev)
    reasons = FAIL.findall(ser)
    need(reasons == ["io"], f"expected exactly one 'tel: fail reason=io', found {reasons}")
    run = one_run(ser)
    ok, ticks, fb, fa, handles, binding, killed = run.groups()
    need(ok == "false" and killed == "false", f"run ok={ok} killed={killed}")
    need(handles == "0", f"open_handles={handles} (handle left open)")
    need(binding == "true", f"binding_free={binding}")
    need(fb == fa, f"frames_before={fb} frames_after={fa}")
    need(int(ticks) <= 200, f"cpu_ticks={ticks} above 200")
    no_success(ser)
    kernel_went_on(ser, run)
    if after["stg"] is None and after["tmp"] is None:
        left = "no scratch left"
    else:
        left = "scratch left: " + ", ".join(f"/{k}" for k in ("stg", "tmp") if after[k] is not None)
    return f"full disk ok: tel: fail reason=io; previous /telout intact ({len(before['out'])} B); {left}; open_handles=0; cpu_ticks={ticks}; guest went on"


def check_crash(ser, img, prev):
    before, after = previous_intact(img, prev)
    run = one_run(ser)
    faults = [f for f in FAULT.findall(ser) if f[1] != "0x800020d8"]
    need(len(faults) == 1, f"expected one app fault of /telapp, found {faults}")
    esr, elr, far = faults[0]
    need(run.group(7) == "true" and run.group(1) == "false", "the run was not recorded as killed")
    need(run.group(5) == "0" and run.group(6) == "true", f"open_handles={run.group(5)} binding_free={run.group(6)}")
    need(run.group(3) == run.group(4), "frames changed")
    need(not FAIL.findall(ser), "unexpected 'tel: fail' line")
    no_success(ser)
    kernel_went_on(ser, run)
    kind = "brk" if esr == "0xf2000000" else "dabort"
    tmp = "none" if after["tmp"] is None else f"{len(after['tmp'])} B"
    stg = "none" if after["stg"] is None else f"{len(after['stg'])} B"
    return (f"crash ok: {kind} esr={esr} elr={elr} far={far}; previous /telout intact ({len(before['out'])} B); "
            f"/telstg {stg}, /teltmp {tmp} left; open_handles=0; guest went on")


def check_vserror(ser, img, prev):
    before, after = previous_intact(img, prev)
    ask = re.findall(r"^workapp: virtual serror ask k=(\d+) svc=(\S+) syn=(0x[0-9a-f]+) el2-shim=yes vsesr=set vse=set$", ser, re.M)
    need(len(ask) == 1, f"expected one virtual SError ask with the EL2 shim, found {ask}")
    cont = re.findall(r"^exception: serror contained at=(svc nr=\d+|el0-return) aet=(\w+); app killed$", ser, re.M)
    need(len(cont) == 1, f"expected one contained virtual SError, found {cont}")
    need(re.search(r"^exception: serror pending .*; hard stop", ser, re.M) is None, "hard stop")
    run = one_run(ser)
    need(run.group(7) == "true" and run.group(1) == "false", "the run was not recorded as killed")
    need(run.group(5) == "0" and run.group(6) == "true", f"open_handles={run.group(5)} binding_free={run.group(6)}")
    kernel_went_on(ser, run)
    k, svc, syn = ask[0]
    return (f"virtual SError ok: k={k} svc={svc} syn={syn}; contained at={cont[0][0]} aet={cont[0][1]}; app killed; "
            f"previous /telout intact ({len(before['out'])} B); guest went on")


def check_park(ser, img, prev):
    before, after = previous_intact(img, prev)
    ask = re.findall(r"^workapp: virtual serror ask k=(\d+) svc=(\S+) syn=(0x[0-9a-f]+) el2-shim=yes vsesr=set vse=set$", ser, re.M)
    need(len(ask) == 1, f"expected one virtual SError ask, found {ask}")
    stop = re.findall(r"^exception: serror pending at=(svc nr=\d+|el0-return); hard stop", ser, re.M)
    need(len(stop) == 1, f"expected one hard stop, found {stop}")
    need("serror contained" not in ser, "contained line on an uncontainable virtual SError")
    need(re.search(r"^telapp: run ", ser, re.M) is None, "the slot reported a run after the hard stop")
    need(re.search(r"^t2t: ok ", ser, re.M) is None, "guest went on after the hard stop")
    k, svc, syn = ask[0]
    return (f"virtual SError park ok: k={k} svc={svc} syn={syn}; hard stop at={stop[0]}; "
            f"previous /telout intact ({len(before['out'])} B); kernel parked (fail closed)")


def _root_off():
    return (mkfat.first_data_sector() - (mkfat.ROOT_ENTS * 32) // mkfat.BYTES_PER_SEC) * mkfat.BYTES_PER_SEC


def _fat_get(img, c):
    return int.from_bytes(img[mkfat.BYTES_PER_SEC + 2 * c:mkfat.BYTES_PER_SEC + 2 * c + 2], "little")


def _fat_set(img, c, v):
    for f in range(mkfat.NUM_FATS):
        o = (1 + f * mkfat.FAT_SZ) * mkfat.BYTES_PER_SEC + 2 * c
        img[o:o + 2] = v.to_bytes(2, "little")


def fill(path, free_left):
    """Add root file /FILL that leaves exactly free_left free clusters."""
    img = bytearray(pathlib.Path(path).read_bytes())
    last = mkfat.cluster_count() + 1
    free = [c for c in range(2, last + 1) if _fat_get(img, c) == 0]
    need(len(free) > free_left, f"only {len(free)} free clusters")
    take = free[:len(free) - free_left]
    root = _root_off()
    slot = None
    for i in range(mkfat.ROOT_ENTS):
        e = img[root + i * 32]
        if e in (0, 0xE5):
            slot = i
            break
    need(slot is not None, "no free root dirent")
    for a, b in zip(take, take[1:]):
        _fat_set(img, a, b)
    _fat_set(img, take[-1], 0xFFFF)
    ent = bytearray(32)
    ent[0:11] = b"FILL       "
    ent[11] = 0x20
    ent[26:28] = take[0].to_bytes(2, "little")
    ent[28:32] = (len(take) * 512).to_bytes(4, "little")
    img[root + slot * 32:root + slot * 32 + 32] = ent
    pathlib.Path(path).write_bytes(bytes(img))
    left = sum(1 for c in range(2, last + 1) if _fat_get(img, c) == 0)
    print(f"adr121-t6-check: fill ok free_clusters={left}")


def put_telapp(path, elf_path):
    """Replace the data of FAT /telapp with ELF (same length required)."""
    img = bytearray(pathlib.Path(path).read_bytes())
    elf = pathlib.Path(elf_path).read_bytes()
    root = _root_off()
    e = mkfat._find_dirent(img, root, b"TELAPP     ")
    need(e is not None, "no /telapp")
    size = int.from_bytes(e[28:32], "little")
    need(size == len(elf), f"/telapp is {size} B, replacement {len(elf)} B")
    c = int.from_bytes(e[26:28], "little")
    data_off = mkfat.first_data_sector() * mkfat.BYTES_PER_SEC
    i = 0
    while True:
        o = data_off + (c - 2) * 512
        chunk = elf[i:i + 512]
        img[o:o + len(chunk)] = chunk
        i += 512
        n = _fat_get(img, c)
        if n >= 0xFFF8 or i >= len(elf):
            break
        c = n
    pathlib.Path(path).write_bytes(bytes(img))


def put_seat(path, spec):
    """Add root file /wvseat with SPEC (virtual SError point, opt-in build)."""
    img = bytearray(pathlib.Path(path).read_bytes())
    data = (spec + "\n").encode()
    root = _root_off()
    need(mkfat._find_dirent(img, root, b"WVSEAT     ") is None, "/wvseat already present")
    last = mkfat.cluster_count() + 1
    free = [c for c in range(2, last + 1) if _fat_get(img, c) == 0]
    need(free, "no free cluster")
    slot = None
    for i in range(mkfat.ROOT_ENTS):
        if img[root + i * 32] in (0, 0xE5):
            slot = i
            break
    need(slot is not None, "no free root dirent")
    c = free[0]
    _fat_set(img, c, 0xFFFF)
    o = mkfat.first_data_sector() * mkfat.BYTES_PER_SEC + (c - 2) * 512
    img[o:o + len(data)] = data
    ent = bytearray(32)
    ent[0:11] = b"WVSEAT     "
    ent[11] = 0x20
    ent[26:28] = c.to_bytes(2, "little")
    ent[28:32] = len(data).to_bytes(4, "little")
    img[root + slot * 32:root + slot * 32 + 32] = ent
    pathlib.Path(path).write_bytes(bytes(img))


def main():
    a = sys.argv[1:]
    try:
        if len(a) == 3 and a[0] == "put-seat":
            put_seat(a[1], a[2])
            return 0
        if len(a) == 3 and a[0] == "fill":
            fill(a[1], int(a[2]))
            return 0
        if len(a) == 3 and a[0] == "put-telapp":
            put_telapp(a[1], a[2])
            return 0
        if len(a) == 4 and a[0] == "patch":
            need(a[1] in PATTERNS, f"unknown patch {a[1]}")
            patch(a[1], a[2], a[3])
            return 0
        need(len(a) == 4, __doc__)
        mode, ser, img, prev = a
        ser = pathlib.Path(ser).read_text(errors="replace").replace("\r", "")
        fn = {"full": check_full, "crash": check_crash, "vserror": check_vserror, "vserror-park": check_park}.get(mode)
        need(fn is not None, f"unknown mode {mode}")
        print("adr121-t6-check: " + fn(ser, img, prev))
        return 0
    except Fail as e:
        print(f"adr121-t6-check: FAIL {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())


