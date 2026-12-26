#!/usr/bin/env python3
"""ADR-121 T7 host checker for /telapp consecutive soak runs (100 CI / 1000 on-prem)."""

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MKFAT16 = ROOT / "scripts" / "mkfat16.py"
GUEST_CONT_1 = "asid: ok"
GUEST_CONT_2 = "t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va"
EXPECTED_DATAGRAMS_PER_RUN = 29
CPU_TICK_CAP = 200
PAGE_CAP = 3


def fail(msg: str) -> None:
    print(f"adr121-t7-check: FAIL: {msg}", file=sys.stderr)
    sys.exit(1)


def main() -> None:
    if len(sys.argv) != 5:
        fail("usage: adr121-t7-check.py <expected_runs> <serial_log> <disk_img> <golden_telout>")
    try:
        want_runs = int(sys.argv[1])
    except ValueError:
        fail(f"invalid expected_runs: {sys.argv[1]!r}")
    if want_runs < 1:
        fail(f"expected_runs must be >= 1, got {want_runs}")

    ser_path = Path(sys.argv[2])
    img_path = Path(sys.argv[3])
    golden_path = Path(sys.argv[4])
    if not ser_path.is_file():
        fail(f"missing serial log: {ser_path}")
    if not img_path.is_file():
        fail(f"missing disk image: {img_path}")
    if not golden_path.is_file():
        fail(f"missing golden /telout: {golden_path}")

    raw = ser_path.read_bytes().replace(b"\r", b"")
    lines = raw.decode("utf-8", errors="replace").splitlines()

    for line in lines:
        if line.startswith("telsoak: FAIL") or line.startswith("telsoak: probe missed"):
            fail(f"guest reported soak failure: {line}")

    start_re = re.compile(r"^telsoak: start runs=(\d+) bytes=(\d+) pages=(\d+)$")
    soak_re = re.compile(
        r"^telsoak: soak runs=(\d+) pages=(\d+) mismatches=(\d+) "
        r"frame_leaks=(\d+) handle_leaks=(\d+) binding_leaks=(\d+) "
        r"cluster_leaks=(\d+) dirent_leaks=(\d+) fat_mirror_err=(\d+) scratch_left=(\d+)$"
    )
    ticks_re = re.compile(
        r"^telsoak: ticks runs=(\d+) cntfrq=(\d+) min=(\d+) p50=(\d+) p95=(\d+) max=(\d+)$"
    )
    cpu_re = re.compile(
        r"^telsoak: cpu_ticks runs=(\d+) cap=(\d+) min=(\d+) p50=(\d+) p95=(\d+) max=(\d+)$"
    )
    client_re = re.compile(r"^tel-client: runs=(\d+) sent=(\d+) pace_ms=(\d+)$")

    start_m = soak_m = ticks_m = cpu_m = client_m = None
    ok_idx = None
    for idx, line in enumerate(lines):
        if start_m is None:
            m = start_re.match(line)
            if m:
                start_m = m
        if soak_m is None:
            m = soak_re.match(line)
            if m:
                soak_m = m
        if ticks_m is None:
            m = ticks_re.match(line)
            if m:
                ticks_m = m
        if cpu_m is None:
            m = cpu_re.match(line)
            if m:
                cpu_m = m
        if ok_idx is None and line == "telsoak: ok":
            ok_idx = idx
        if client_m is None:
            m = client_re.match(line)
            if m:
                client_m = m

    if start_m is None:
        fail("missing telsoak: start line")
    start_runs, _bytes, start_pages = (int(x) for x in start_m.groups())
    if start_runs != want_runs:
        fail(f"start runs={start_runs}, expected {want_runs}")
    if not (1 <= start_pages <= PAGE_CAP):
        fail(f"start pages={start_pages} outside 1..={PAGE_CAP}")

    if soak_m is None:
        fail("missing telsoak: soak summary line")
    (
        soak_runs, soak_pages, mismatches, frame_leaks, handle_leaks,
        binding_leaks, cluster_leaks, dirent_leaks, fat_mirror_err, scratch_left,
    ) = (int(x) for x in soak_m.groups())
    if soak_runs != want_runs:
        fail(f"soak runs={soak_runs}, expected {want_runs}")
    if soak_pages != start_pages or not (1 <= soak_pages <= PAGE_CAP):
        fail(f"soak pages={soak_pages} invalid (cap {PAGE_CAP})")
    for name, val in (
        ("mismatches", mismatches),
        ("frame_leaks", frame_leaks),
        ("handle_leaks", handle_leaks),
        ("binding_leaks", binding_leaks),
        ("cluster_leaks", cluster_leaks),
        ("dirent_leaks", dirent_leaks),
        ("fat_mirror_err", fat_mirror_err),
        ("scratch_left", scratch_left),
    ):
        if val != 0:
            fail(f"non-zero {name}={val}")

    if ticks_m is None:
        fail("missing telsoak: ticks baseline line")
    t_runs, cntfrq, t_min, t_p50, t_p95, t_max = (int(x) for x in ticks_m.groups())
    if t_runs != want_runs:
        fail(f"ticks runs={t_runs}, expected {want_runs}")
    if cntfrq <= 0:
        fail(f"invalid cntfrq={cntfrq}")
    if not (0 < t_min <= t_p50 <= t_p95 <= t_max):
        fail(f"non-monotonic or zero ticks: min={t_min} p50={t_p50} p95={t_p95} max={t_max}")

    if cpu_m is None:
        fail("missing telsoak: cpu_ticks baseline line")
    c_runs, c_cap, c_min, c_p50, c_p95, c_max = (int(x) for x in cpu_m.groups())
    if c_runs != want_runs:
        fail(f"cpu_ticks runs={c_runs}, expected {want_runs}")
    if c_cap != CPU_TICK_CAP:
        fail(f"cpu_ticks cap={c_cap}, expected {CPU_TICK_CAP}")
    if not (0 <= c_min <= c_p50 <= c_p95 <= c_max <= CPU_TICK_CAP):
        fail(f"cpu_ticks out of bounds (cap {CPU_TICK_CAP}): min={c_min} p50={c_p50} p95={c_p95} max={c_max}")

    if ok_idx is None:
        fail("missing telsoak: ok line")

    after = lines[ok_idx + 1:]
    if GUEST_CONT_1 not in after or GUEST_CONT_2 not in after:
        fail("guest did not continue after telsoak: ok (missing asid: ok / t2t: ok)")

    if client_m is None:
        fail("missing clean tel-client: runs=... sent=... pace_ms=... line")
    cl_runs, cl_sent, cl_pace = (int(x) for x in client_m.groups())
    want_client_runs = want_runs + 1
    want_client_sent = want_client_runs * EXPECTED_DATAGRAMS_PER_RUN
    if cl_runs != want_client_runs or cl_sent != want_client_sent:
        fail(f"tel-client runs={cl_runs} sent={cl_sent}, expected runs={want_client_runs} sent={want_client_sent}")

    r1 = subprocess.run(
        [sys.executable, str(MKFAT16), "--check-telout", str(golden_path), str(img_path)],
        capture_output=True,
        text=True,
    )
    if r1.returncode != 0:
        fail(f"mkfat16 --check-telout failed: {r1.stderr.strip() or r1.stdout.strip()}")

    r2 = subprocess.run(
        [sys.executable, str(MKFAT16), "--check-fat", str(img_path)],
        capture_output=True,
        text=True,
    )
    if r2.returncode != 0:
        fail(f"mkfat16 --check-fat failed: {r2.stderr.strip() or r2.stdout.strip()}")

    print(
        f"adr121-t7-check: ok runs={want_runs} pages={soak_pages} "
        f"mismatches=0 leaks=0 "
        f"ticks(cntfrq={cntfrq})=min:{t_min}/p50:{t_p50}/p95:{t_p95}/max:{t_max} "
        f"cpu_ticks(cap={CPU_TICK_CAP})=min:{c_min}/p50:{c_p50}/p95:{c_p95}/max:{c_max} "
        f"pace_ms={cl_pace}"
    )


if __name__ == "__main__":
    main()
