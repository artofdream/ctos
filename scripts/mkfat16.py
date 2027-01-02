#!/usr/bin/env python3
"""Build a 4 MiB FAT16 raw image.

Always writes 8.3 PROBE = b'fat-hi' (VFS /probe, A7).
With --app (or CTOS_APP_ELF / target/hello-libctos.elf) also writes
8.3 HELLO = the app ELF (VFS /hello, A9 / ADR-030).
With --app2 (or CTOS_APP2_ELF / target/fs-libctos.elf) also writes
8.3 FSDEMO = the second sample ELF (VFS /fsdemo, ADR-059).
With --app3 (or CTOS_APP3_ELF / target/fat-libctos.elf) also writes
8.3 FATDEMO = the third sample ELF (VFS /fatdemo, ADR-061).
With --app4 (or CTOS_APP4_ELF / target/yield-libctos.elf) also writes
8.3 YLDEMO = the fourth sample ELF (VFS /yldemo, ADR-062).
With --app5 (or CTOS_APP5_ELF / target/net-libctos.elf) also writes
8.3 NETDEMO = the fifth sample ELF (VFS /netdemo, ADR-068).
With --app6 (or CTOS_APP6_ELF / target/udp-libctos.elf) also writes
8.3 UDPDEMO = the sixth sample ELF (VFS /udpdemo, ADR-071).
With --app7 (or CTOS_APP7_ELF / target/mkdir-libctos.elf) also writes
8.3 MKDEMO = the seventh sample ELF (VFS /mkdemo, ADR-075).
With --app8 (or CTOS_APP8_ELF / target/tcp-libctos.elf) also writes
8.3 TCPDEMO = the eighth sample ELF (VFS /tcpdemo, ADR-076).
With --app9 (or CTOS_APP9_ELF / target/work-libctos.elf) also writes
8.3 WORKAPP = the ADR-114 R2b record app ELF (VFS /workapp), and with
--workin (or CTOS_WORKIN / tests/fixtures/adr114/workin) 8.3 WORKIN = the
R1 golden input (VFS /workin), byte for byte.

After the guest run, --check-workout GOLDEN extracts 8.3 WORKOUT (VFS
/workout, written by the EL0 app) and fails unless it is complete under
the R1 rule (trailer ok= equals the result-line count) and equal to GOLDEN
byte for byte (ADR-114 R2b).

With --stale-work the image also carries a stale 8.3 WORKTMP (VFS
/worktmp, a 600-byte multi-cluster leftover with no trailer) and a stale,
complete-looking 8.3 WORKOUT (VFS /workout, an old result). The R2d work
app must remove the first and replace the second (ADR-114 R2d). The check
below also requires WORKTMP to be gone after the run.

After a guest FAT write mile (ADR-050), --check-write looks for 8.3 FWR
= b'fat-nw' left by the guest create+/write probe.

Host-visible: the same bytes the guest opens. Cluster count is >= 4085
so the volume is FAT16, not FAT12. Not a guest probe. Not FAT32.
"""
from __future__ import annotations

import argparse
import os
import sys

BYTES_PER_SEC = 512
SEC_PER_CLUS = 1
RESERVED = 1
NUM_FATS = 2
ROOT_ENTS = 512
FAT_SZ = 32
TOTAL_SEC = 8192  # 4 MiB
MEDIA = 0xF8
PROBE_NAME = b"PROBE   " + b"   "  # 8.3, no extension
PROBE_BYTES = b"fat-hi"
PROBE_CLUSTER = 2
HELLO_NAME = b"HELLO   " + b"   "
HELLO_CLUSTER = 3
FSDEMO_NAME = b"FSDEMO  " + b"   "
FATDEMO_NAME = b"FATDEMO " + b"   "
YLDEMO_NAME = b"YLDEMO  " + b"   "
NETDEMO_NAME = b"NETDEMO " + b"   "
UDPDEMO_NAME = b"UDPDEMO " + b"   "
MKDEMO_NAME = b"MKDEMO  " + b"   "
TCPDEMO_NAME = b"TCPDEMO " + b"   "
WORKAPP_NAME = b"WORKAPP " + b"   "
TELAPP_NAME = b"TELAPP  " + b"   "
INFERAPP_NAME = b"INFERAPP" + b"   "
LMAPP_NAME = b"LMAPP   " + b"   "
INFERIN_NAME = b"INFERIN " + b"   "
MODELQ4_NAME = b"MODELQ4 " + b"   "
MODELQ8_NAME = b"MODELQ8 " + b"   "
STORIES_NAME = b"STORIES " + b"   "
INFEROUT_NAME = b"INFEROUT" + b"   "
INFERTMP_NAME = b"INFERTMP" + b"   "
TELOUT_NAME = b"TELOUT  " + b"   "
TELTMP_NAME = b"TELTMP  " + b"   "
TELSTG_NAME = b"TELSTG  " + b"   "
WORKIN_NAME = b"WORKIN  " + b"   "
WORKOUT_NAME = b"WORKOUT " + b"   "
WORKTMP_NAME = b"WORKTMP " + b"   "
WVSEAT_NAME = b"WVSEAT  " + b"   "  # ADR-114 R3c opt-in point file
# --stale-work leftovers (ADR-114 R2d): a half-written temp and an old result.
STALE_WORKTMP = (b"stale-half-written-record-line\n" * 20)[:600]
STALE_WORKOUT = b"1,5,0000\nok=1 rejected=0\n"
WORKIN_MAX = 65_536  # vfs::FAT_FILE_MAX (ADR-115)
RO_MODEL_MAX = 512 * 1024  # vfs::FAT_RO_MODEL_MAX (ADR-123)
FWR_NAME = b"FWR     " + b"   "
FWR_BYTES = b"fat-nw"
APP_MAX = 64 * 1024
LMAPP_MAX = 224 * 1024
EOC = 0xFFFF


def _u16(n: int) -> bytes:
    return n.to_bytes(2, "little")


def _u32(n: int) -> bytes:
    return n.to_bytes(4, "little")


def first_data_sector() -> int:
    root_secs = (ROOT_ENTS * 32 + BYTES_PER_SEC - 1) // BYTES_PER_SEC
    return RESERVED + NUM_FATS * FAT_SZ + root_secs


def cluster_count() -> int:
    data = TOTAL_SEC - first_data_sector()
    return data // SEC_PER_CLUS


def cluster_bytes() -> int:
    return SEC_PER_CLUS * BYTES_PER_SEC


def clusters_for(size: int) -> int:
    if size <= 0:
        return 1
    cb = cluster_bytes()
    return (size + cb - 1) // cb


def default_app_path() -> str | None:
    env = os.environ.get("CTOS_APP_ELF")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "hello-libctos.elf")
    if os.path.isfile(cand):
        return cand
    return None


def default_app2_path() -> str | None:
    env = os.environ.get("CTOS_APP2_ELF")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "fs-libctos.elf")
    if os.path.isfile(cand):
        return cand
    return None


def default_app3_path() -> str | None:
    env = os.environ.get("CTOS_APP3_ELF")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "fat-libctos.elf")
    if os.path.isfile(cand):
        return cand
    return None


def default_app4_path() -> str | None:
    env = os.environ.get("CTOS_APP4_ELF")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "yield-libctos.elf")
    if os.path.isfile(cand):
        return cand
    return None


def default_app5_path() -> str | None:
    env = os.environ.get("CTOS_APP5_ELF")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "net-libctos.elf")
    if os.path.isfile(cand):
        return cand
    return None


def default_app6_path() -> str | None:
    env = os.environ.get("CTOS_APP6_ELF")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "udp-libctos.elf")
    if os.path.isfile(cand):
        return cand
    return None


def default_app7_path() -> str | None:
    env = os.environ.get("CTOS_APP7_ELF")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "mkdir-libctos.elf")
    if os.path.isfile(cand):
        return cand
    return None


def default_app8_path() -> str | None:
    env = os.environ.get("CTOS_APP8_ELF")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "tcp-libctos.elf")
    if os.path.isfile(cand):
        return cand
    return None


def default_app9_path() -> str | None:
    env = os.environ.get("CTOS_APP9_ELF")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "target", "work-libctos.elf")
    if os.path.isfile(cand):
        return cand
    return None


def default_workin_path() -> str | None:
    env = os.environ.get("CTOS_WORKIN")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cand = os.path.join(root, "tests", "fixtures", "adr114", "workin")
    if os.path.isfile(cand):
        return cand
    return None


def _write_fat_entry(fat: bytearray, cluster: int, value: int) -> None:
    off = cluster * 2
    fat[off : off + 2] = _u16(value)


def _write_chain(fat: bytearray, start: int, nclus: int) -> None:
    for i in range(nclus):
        cl = start + i
        nxt = EOC if i == nclus - 1 else cl + 1
        _write_fat_entry(fat, cl, nxt)


def _put_dirent(img: bytearray, root_off: int, index: int, name: bytes, cluster: int, size: int) -> None:
    ent = bytearray(32)
    ent[0:11] = name
    ent[11] = 0x20
    ent[26:28] = _u16(cluster)
    ent[28:32] = _u32(size)
    off = root_off + index * 32
    img[off : off + 32] = ent


def _put_data(img: bytearray, start_cluster: int, data: bytes) -> None:
    data_off = first_data_sector() * BYTES_PER_SEC + (start_cluster - 2) * cluster_bytes()
    img[data_off : data_off + len(data)] = data


def build(app: bytes | None, app2: bytes | None = None, app3: bytes | None = None, app4: bytes | None = None, app5: bytes | None = None, app6: bytes | None = None, app7: bytes | None = None, app8: bytes | None = None, app9: bytes | None = None, workin: bytes | None = None, stale_work: bool = False, wvse_at: bytes | None = None, telapp: bytes | None = None, inferapp: bytes | None = None, inferin: bytes | None = None, modelq4: bytes | None = None, modelq8: bytes | None = None, lmapp: bytes | None = None, stories: bytes | None = None) -> bytearray:
    clusters = cluster_count()
    if clusters < 4085 or clusters >= 65525:
        raise SystemExit(f"mkfat16: cluster count {clusters} is not FAT16")
    img = bytearray(TOTAL_SEC * BYTES_PER_SEC)

    bpb = bytearray(BYTES_PER_SEC)
    bpb[0:3] = b"\xeb\x3c\x90"
    bpb[3:11] = b"CTOSFAT1"
    bpb[11:13] = _u16(BYTES_PER_SEC)
    bpb[13] = SEC_PER_CLUS
    bpb[14:16] = _u16(RESERVED)
    bpb[16] = NUM_FATS
    bpb[17:19] = _u16(ROOT_ENTS)
    bpb[19:21] = _u16(0)  # total_sec_16; use 32-bit
    bpb[21] = MEDIA
    bpb[22:24] = _u16(FAT_SZ)
    bpb[24:26] = _u16(32)
    bpb[26:28] = _u16(2)
    bpb[32:36] = _u32(TOTAL_SEC)
    bpb[36] = 0x80
    bpb[38] = 0x29
    bpb[39:43] = b"CTOS"
    bpb[43:54] = b"CTOSFAT16  "
    bpb[54:62] = b"FAT16   "
    bpb[510:512] = b"\x55\xaa"
    img[0:BYTES_PER_SEC] = bpb

    fat = bytearray(FAT_SZ * BYTES_PER_SEC)
    _write_fat_entry(fat, 0, 0xFF00 | MEDIA)
    _write_fat_entry(fat, 1, EOC)
    _write_chain(fat, PROBE_CLUSTER, 1)

    root = (first_data_sector() - (ROOT_ENTS * 32) // BYTES_PER_SEC) * BYTES_PER_SEC
    _put_dirent(img, root, 0, PROBE_NAME, PROBE_CLUSTER, len(PROBE_BYTES))
    _put_data(img, PROBE_CLUSTER, PROBE_BYTES)

    next_cluster = HELLO_CLUSTER
    dir_index = 1
    if app is not None:
        if not app:
            raise SystemExit("mkfat16: --app is empty")
        if len(app) > APP_MAX:
            raise SystemExit(f"mkfat16: app {len(app)} bytes is > {APP_MAX}")
        if app[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --app is not an ELF")
        nclus = clusters_for(len(app))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: app needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, HELLO_NAME, next_cluster, len(app))
        _put_data(img, next_cluster, app)
        next_cluster = last + 1
        dir_index += 1

    if app2 is not None:
        if not app2:
            raise SystemExit("mkfat16: --app2 is empty")
        if len(app2) > APP_MAX:
            raise SystemExit(f"mkfat16: app2 {len(app2)} bytes is > {APP_MAX}")
        if app2[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --app2 is not an ELF")
        nclus = clusters_for(len(app2))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: app2 needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, FSDEMO_NAME, next_cluster, len(app2))
        _put_data(img, next_cluster, app2)
        next_cluster = last + 1
        dir_index += 1

    if app3 is not None:
        if not app3:
            raise SystemExit("mkfat16: --app3 is empty")
        if len(app3) > APP_MAX:
            raise SystemExit(f"mkfat16: app3 {len(app3)} bytes is > {APP_MAX}")
        if app3[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --app3 is not an ELF")
        nclus = clusters_for(len(app3))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: app3 needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, FATDEMO_NAME, next_cluster, len(app3))
        _put_data(img, next_cluster, app3)
        next_cluster = last + 1
        dir_index += 1

    if app4 is not None:
        if not app4:
            raise SystemExit("mkfat16: --app4 is empty")
        if len(app4) > APP_MAX:
            raise SystemExit(f"mkfat16: app4 {len(app4)} bytes is > {APP_MAX}")
        if app4[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --app4 is not an ELF")
        nclus = clusters_for(len(app4))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: app4 needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, YLDEMO_NAME, next_cluster, len(app4))
        _put_data(img, next_cluster, app4)
        next_cluster = last + 1
        dir_index += 1

    if app5 is not None:
        if not app5:
            raise SystemExit("mkfat16: --app5 is empty")
        if len(app5) > APP_MAX:
            raise SystemExit(f"mkfat16: app5 {len(app5)} bytes is > {APP_MAX}")
        if app5[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --app5 is not an ELF")
        nclus = clusters_for(len(app5))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: app5 needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, NETDEMO_NAME, next_cluster, len(app5))
        _put_data(img, next_cluster, app5)
        next_cluster = last + 1
        dir_index += 1

    if app6 is not None:
        if not app6:
            raise SystemExit("mkfat16: --app6 is empty")
        if len(app6) > APP_MAX:
            raise SystemExit(f"mkfat16: app6 {len(app6)} bytes is > {APP_MAX}")
        if app6[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --app6 is not an ELF")
        nclus = clusters_for(len(app6))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: app6 needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, UDPDEMO_NAME, next_cluster, len(app6))
        _put_data(img, next_cluster, app6)
        next_cluster = last + 1
        dir_index += 1

    if app7 is not None:
        if not app7:
            raise SystemExit("mkfat16: --app7 is empty")
        if len(app7) > APP_MAX:
            raise SystemExit(f"mkfat16: app7 {len(app7)} bytes is > {APP_MAX}")
        if app7[0:4] != b"ELF":
            raise SystemExit("mkfat16: --app7 is not an ELF")
        nclus = clusters_for(len(app7))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: app7 needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, MKDEMO_NAME, next_cluster, len(app7))
        _put_data(img, next_cluster, app7)
        next_cluster = last + 1
        dir_index += 1

    if app8 is not None:
        if not app8:
            raise SystemExit("mkfat16: --app8 is empty")
        if len(app8) > APP_MAX:
            raise SystemExit(f"mkfat16: app8 {len(app8)} bytes is > {APP_MAX}")
        if app8[0:4] != b"ELF":
            raise SystemExit("mkfat16: --app8 is not an ELF")
        nclus = clusters_for(len(app8))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: app8 needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, TCPDEMO_NAME, next_cluster, len(app8))
        _put_data(img, next_cluster, app8)
        next_cluster = last + 1
        dir_index += 1

    if app9 is not None:
        if not app9:
            raise SystemExit("mkfat16: --app9 is empty")
        if len(app9) > APP_MAX:
            raise SystemExit(f"mkfat16: app9 {len(app9)} bytes is > {APP_MAX}")
        if app9[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --app9 is not an ELF")
        nclus = clusters_for(len(app9))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: app9 needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, WORKAPP_NAME, next_cluster, len(app9))
        _put_data(img, next_cluster, app9)
        next_cluster = last + 1
        dir_index += 1

    if workin is not None:
        # ADR-114 R1 golden input, byte for byte (1..=FILE_MAX bytes).
        if not workin or len(workin) > WORKIN_MAX:
            raise SystemExit(f"mkfat16: workin {len(workin)} bytes not in 1..={WORKIN_MAX}")
        nclus = clusters_for(len(workin))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: workin needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, WORKIN_NAME, next_cluster, len(workin))
        _put_data(img, next_cluster, workin)
        next_cluster = last + 1
        dir_index += 1

    if stale_work:
        # ADR-114 R2d: leftovers of an earlier crashed / older run.
        for name, data in ((WORKTMP_NAME, STALE_WORKTMP), (WORKOUT_NAME, STALE_WORKOUT)):
            nclus = clusters_for(len(data))
            last = next_cluster + nclus - 1
            if last >= cluster_count() + 2:
                raise SystemExit("mkfat16: stale work files need clusters; volume too small")
            _write_chain(fat, next_cluster, nclus)
            _put_dirent(img, root, dir_index, name, next_cluster, len(data))
            _put_data(img, next_cluster, data)
            next_cluster = last + 1
            dir_index += 1

    if telapp is not None:
        # ADR-121 T4: telemetry collector ELF as FAT /telapp (opt-in --telapp).
        if not telapp:
            raise SystemExit("mkfat16: --telapp is empty")
        if len(telapp) > APP_MAX:
            raise SystemExit(f"mkfat16: telapp {len(telapp)} bytes is > {APP_MAX}")
        if telapp[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --telapp is not an ELF")
        nclus = clusters_for(len(telapp))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: telapp needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, TELAPP_NAME, next_cluster, len(telapp))
        _put_data(img, next_cluster, telapp)
        next_cluster = last + 1
        dir_index += 1

    if inferapp is not None:
        if not inferapp:
            raise SystemExit("mkfat16: --inferapp is empty")
        if len(inferapp) > APP_MAX:
            raise SystemExit(f"mkfat16: inferapp {len(inferapp)} bytes is > {APP_MAX}")
        if inferapp[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --inferapp is not an ELF")
        nclus = clusters_for(len(inferapp))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: inferapp needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, INFERAPP_NAME, next_cluster, len(inferapp))
        _put_data(img, next_cluster, inferapp)
        next_cluster = last + 1
        dir_index += 1

    if inferin is not None:
        if not inferin or len(inferin) > WORKIN_MAX:
            raise SystemExit(f"mkfat16: inferin {len(inferin)} bytes not in 1..={WORKIN_MAX}")
        nclus = clusters_for(len(inferin))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: inferin needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, INFERIN_NAME, next_cluster, len(inferin))
        _put_data(img, next_cluster, inferin)
        next_cluster = last + 1
        dir_index += 1

    if lmapp is not None:
        if not lmapp:
            raise SystemExit("mkfat16: --lmapp is empty")
        if len(lmapp) > LMAPP_MAX:
            raise SystemExit(f"mkfat16: lmapp {len(lmapp)} bytes is > {LMAPP_MAX}")
        if lmapp[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: --lmapp is not an ELF")
        nclus = clusters_for(len(lmapp))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit(f"mkfat16: lmapp needs {nclus} clusters; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, LMAPP_NAME, next_cluster, len(lmapp))
        _put_data(img, next_cluster, lmapp)
        next_cluster = last + 1
        dir_index += 1

    for mlabel, mname, mdata in (("modelq4", MODELQ4_NAME, modelq4), ("modelq8", MODELQ8_NAME, modelq8), ("stories", STORIES_NAME, stories)):
        if mdata is not None:
            if not mdata or len(mdata) > RO_MODEL_MAX:
                raise SystemExit(f"mkfat16: {mlabel} {len(mdata)} bytes not in 1..={RO_MODEL_MAX}")
            nclus = clusters_for(len(mdata))
            last = next_cluster + nclus - 1
            if last >= cluster_count() + 2:
                raise SystemExit(f"mkfat16: {mlabel} needs {nclus} clusters; volume too small")
            _write_chain(fat, next_cluster, nclus)
            _put_dirent(img, root, dir_index, mname, next_cluster, len(mdata))
            _put_data(img, next_cluster, mdata)
            next_cluster = last + 1
            dir_index += 1

    if wvse_at is not None:
        # ADR-114 R3c (opt-in `workapp-vserror` builds only): the virtual
        # SError point for the record app run, as decimal text.
        nclus = clusters_for(len(wvse_at))
        last = next_cluster + nclus - 1
        if last >= cluster_count() + 2:
            raise SystemExit("mkfat16: wvseat needs a cluster; volume too small")
        _write_chain(fat, next_cluster, nclus)
        _put_dirent(img, root, dir_index, WVSEAT_NAME, next_cluster, len(wvse_at))
        _put_data(img, next_cluster, wvse_at)
        next_cluster = last + 1
        dir_index += 1

    for i in range(NUM_FATS):
        off = (RESERVED + i * FAT_SZ) * BYTES_PER_SEC
        img[off : off + len(fat)] = fat
    return img


def _dirent_at(img: bytes, root: int, index: int) -> bytes:
    off = root + index * 32
    return img[off : off + 32]


def _cluster_data(img: bytes, cluster: int, size: int) -> bytes:
    off = first_data_sector() * BYTES_PER_SEC + (cluster - 2) * cluster_bytes()
    return img[off : off + size]


def _find_dirent(img: bytes, root: int, name: bytes) -> bytes | None:
    # Root has ROOT_ENTS entries across root_secs.
    root_secs = (ROOT_ENTS * 32 + BYTES_PER_SEC - 1) // BYTES_PER_SEC
    for s in range(root_secs):
        base = root + s * BYTES_PER_SEC
        for i in range(BYTES_PER_SEC // 32):
            ent = img[base + i * 32 : base + i * 32 + 32]
            if ent[0] == 0:
                return None
            if ent[0] == 0xE5:
                continue
            if ent[0:11] == name:
                return ent
    return None


def check_write(path: str) -> None:
    """Host-visible ADR-050 check: guest left /fwr = fat-nw."""
    with open(path, "rb") as f:
        img = f.read()
    if len(img) != TOTAL_SEC * BYTES_PER_SEC:
        raise SystemExit(f"mkfat16: bad size {len(img)}")
    root = (first_data_sector() - (ROOT_ENTS * 32) // BYTES_PER_SEC) * BYTES_PER_SEC
    ent = _find_dirent(img, root, FWR_NAME)
    if ent is None:
        raise SystemExit("mkfat16: FWR dirent missing (guest create+/write)")
    size = int.from_bytes(ent[28:32], "little")
    cluster = int.from_bytes(ent[26:28], "little")
    if size != len(FWR_BYTES):
        raise SystemExit(f"mkfat16: FWR size {size} != {len(FWR_BYTES)}")
    if cluster < 2:
        raise SystemExit(f"mkfat16: FWR cluster {cluster} invalid")
    data = _cluster_data(img, cluster, size)
    if data != FWR_BYTES:
        raise SystemExit(f"mkfat16: FWR bytes {data!r} != {FWR_BYTES!r}")
    # PROBE must still be fat-hi (guest restore after write probe).
    probe = _dirent_at(img, root, 0)
    if probe[0:11] != PROBE_NAME:
        raise SystemExit("mkfat16: PROBE dirent missing after write mile")
    if _cluster_data(img, PROBE_CLUSTER, len(PROBE_BYTES)) != PROBE_BYTES:
        raise SystemExit("mkfat16: PROBE was not restored to fat-hi")
    print(
        f"mkfat16: check-write ok file=/fwr bytes={FWR_BYTES.decode()} "
        f"file=/probe restored={PROBE_BYTES.decode()}"
    )


def _read_chain(img: bytes, start: int, size: int) -> bytes:
    """Follow FAT #1 from ``start`` and return ``size`` bytes (fail closed)."""
    fat_off = RESERVED * BYTES_PER_SEC
    out = bytearray()
    cl = start
    seen = set()
    while len(out) < size:
        if cl < 2 or cl >= cluster_count() + 2 or cl in seen:
            raise SystemExit(f"mkfat16: bad cluster chain at {cl}")
        seen.add(cl)
        out += _cluster_data(img, cl, cluster_bytes())
        nxt = int.from_bytes(img[fat_off + cl * 2 : fat_off + cl * 2 + 2], "little")
        if len(out) >= size:
            break
        if nxt >= 0xFFF8:
            raise SystemExit("mkfat16: cluster chain ends before file size")
        cl = nxt
    return bytes(out[:size])


def workout_complete(data: bytes) -> bool:
    """R1 completeness rule: ends with `ok=<n> rejected=<m>\\n` and n equals
    the number of result lines before the trailer."""
    if not data.endswith(b"\n"):
        return False
    lines = data[:-1].split(b"\n")
    trailer = lines[-1]
    if not trailer.startswith(b"ok=") or b" rejected=" not in trailer:
        return False
    ok_s, rej_s = trailer[3:].split(b" rejected=", 1)
    for num in (ok_s, rej_s):
        if not num.isdigit() or (len(num) > 1 and num[:1] == b"0"):
            return False
    return int(ok_s) == len(lines) - 1


def check_inferout(path: str, golden_path: str) -> None:
    """Host-visible Step 4a check: guest /inferout == golden byte for byte, /infertmp gone."""
    with open(path, "rb") as f:
        img = f.read()
    if len(img) != TOTAL_SEC * BYTES_PER_SEC:
        raise SystemExit(f"mkfat16: bad size {len(img)}")
    with open(golden_path, "rb") as f:
        golden = f.read()
    root = (first_data_sector() - (ROOT_ENTS * 32) // BYTES_PER_SEC) * BYTES_PER_SEC
    if _find_dirent(img, root, INFERTMP_NAME) is not None:
        raise SystemExit("mkfat16: INFERTMP still present")
    ent = _find_dirent(img, root, INFEROUT_NAME)
    if ent is None:
        raise SystemExit("mkfat16: INFEROUT dirent missing (EL0 infer app did not write /inferout)")
    size = int.from_bytes(ent[28:32], "little")
    cluster = int.from_bytes(ent[26:28], "little")
    if size == 0 or size > WORKIN_MAX:
        raise SystemExit(f"mkfat16: INFEROUT size {size} not in 1..={WORKIN_MAX}")
    data = _read_chain(img, cluster, size)
    if data != golden:
        diff = next((i for i in range(min(len(data), len(golden))) if data[i] != golden[i]), min(len(data), len(golden)))
        raise SystemExit(f"mkfat16: INFEROUT != {golden_path} (bytes {len(data)} vs {len(golden)}, first diff at {diff})")
    trailer = data[:-1].rsplit(b"\n", 1)[-1].decode("ascii")
    print(f"mkfat16: check-inferout ok file=/inferout bytes={size} trailer={trailer!r} golden={golden_path}")


def check_workout(path: str, golden_path: str) -> None:
    """Host-visible ADR-114 R2b check: guest /workout == golden, byte for byte."""
    with open(path, "rb") as f:
        img = f.read()
    if len(img) != TOTAL_SEC * BYTES_PER_SEC:
        raise SystemExit(f"mkfat16: bad size {len(img)}")
    with open(golden_path, "rb") as f:
        golden = f.read()
    root = (first_data_sector() - (ROOT_ENTS * 32) // BYTES_PER_SEC) * BYTES_PER_SEC
    if _find_dirent(img, root, WORKTMP_NAME) is not None:
        raise SystemExit("mkfat16: WORKTMP still present (ADR-114 R2d: the temp file must be renamed away or removed)")
    ent = _find_dirent(img, root, WORKOUT_NAME)
    if ent is None:
        raise SystemExit("mkfat16: WORKOUT dirent missing (EL0 work app did not write /workout)")
    size = int.from_bytes(ent[28:32], "little")
    cluster = int.from_bytes(ent[26:28], "little")
    if size == 0 or size > WORKIN_MAX:
        raise SystemExit(f"mkfat16: WORKOUT size {size} not in 1..={WORKIN_MAX}")
    data = _read_chain(img, cluster, size)
    if not workout_complete(data):
        raise SystemExit("mkfat16: WORKOUT is incomplete under the R1 trailer rule")
    if data != golden:
        diff = next((i for i in range(min(len(data), len(golden))) if data[i] != golden[i]), min(len(data), len(golden)))
        raise SystemExit(
            f"mkfat16: WORKOUT != {golden_path} (bytes {len(data)} vs {len(golden)}, first diff at offset {diff})"
        )
    trailer = data[:-1].rsplit(b"\n", 1)[-1].decode("ascii")
    print(f"mkfat16: check-workout ok file=/workout bytes={size} trailer={trailer!r} golden={golden_path}")


def _live_dirents(img: bytes, root: int, name: bytes) -> list[bytes]:
    """Every live root dirent named ``name`` (does not stop at the first)."""
    out = []
    for i in range(ROOT_ENTS):
        ent = img[root + i * 32 : root + i * 32 + 32]
        if ent[0] == 0:
            break
        if ent[0] == 0xE5:
            continue
        if ent[0:11] == name:
            out.append(ent)
    return out


def work_state(path: str, golden_path: str) -> str:
    """ADR-114 R3c host check after a stopped run: exactly one live WORKOUT,
    byte for byte either the --stale-work old file or GOLDEN (never torn,
    never a third content). Returns `old` or `new`; fails closed otherwise."""
    with open(path, "rb") as f:
        img = f.read()
    if len(img) != TOTAL_SEC * BYTES_PER_SEC:
        raise SystemExit(f"mkfat16: bad size {len(img)}")
    with open(golden_path, "rb") as f:
        golden = f.read()
    root = (first_data_sector() - (ROOT_ENTS * 32) // BYTES_PER_SEC) * BYTES_PER_SEC
    outs = _live_dirents(img, root, WORKOUT_NAME)
    if len(outs) != 1:
        raise SystemExit(f"mkfat16: work-state live WORKOUT dirents={len(outs)} (want exactly 1)")
    ent = outs[0]
    size = int.from_bytes(ent[28:32], "little")
    cluster = int.from_bytes(ent[26:28], "little")
    if size == 0 or size > WORKIN_MAX:
        raise SystemExit(f"mkfat16: work-state WORKOUT size {size} not in 1..={WORKIN_MAX}")
    data = _read_chain(img, cluster, size)
    if data == STALE_WORKOUT:
        state = "old"
    elif data == golden:
        state = "new"
    else:
        raise SystemExit(f"mkfat16: work-state WORKOUT is neither the old file nor the golden ({size} bytes): torn")
    tmp = len(_live_dirents(img, root, WORKTMP_NAME))
    print(f"mkfat16: work-state workout={state} live=1 tmp={tmp}")
    return state


def telout_complete(data: bytes) -> bool:
    """ADR-121 T1 completeness rule: ends with the trailer
    ok=<n> rejected=<r> dup=<d> lost=<l> and n equals the sample lines."""
    if not data.endswith(b"\n"):
        return False
    lines = data[:-1].split(b"\n")
    t = lines[-1].split(b" ")
    if len(t) != 4:
        return False
    vals = []
    for part, key in zip(t, (b"ok=", b"rejected=", b"dup=", b"lost=")):
        if not part.startswith(key):
            return False
        num = part[len(key):]
        if not num.isdigit() or (len(num) > 1 and num[:1] == b"0"):
            return False
        vals.append(int(num))
    return vals[0] == len(lines) - 1


def check_telout(path: str, golden_path: str) -> None:
    """Host-visible ADR-121 T4 check: guest /telout == golden, byte for byte,
    complete under the T1 trailer rule, and no /teltmp or /telstg left."""
    with open(path, "rb") as f:
        img = f.read()
    if len(img) != TOTAL_SEC * BYTES_PER_SEC:
        raise SystemExit(f"mkfat16: bad size {len(img)}")
    with open(golden_path, "rb") as f:
        golden = f.read()
    root = (first_data_sector() - (ROOT_ENTS * 32) // BYTES_PER_SEC) * BYTES_PER_SEC
    for name in (TELTMP_NAME, TELSTG_NAME):
        if _find_dirent(img, root, name) is not None:
            raise SystemExit(f"mkfat16: {name.decode().strip()} still present (ADR-121 T4 temp/scratch file left)")
    ent = _find_dirent(img, root, TELOUT_NAME)
    if ent is None:
        raise SystemExit("mkfat16: TELOUT dirent missing (EL0 /telapp did not write /telout)")
    size = int.from_bytes(ent[28:32], "little")
    cluster = int.from_bytes(ent[26:28], "little")
    data = _read_chain(img, cluster, size) if size else b""
    if not telout_complete(data):
        raise SystemExit("mkfat16: TELOUT is incomplete under the T1 trailer rule")
    if data != golden:
        diff = next((i for i in range(min(len(data), len(golden))) if data[i] != golden[i]), min(len(data), len(golden)))
        raise SystemExit(
            f"mkfat16: TELOUT != {golden_path} (bytes {len(data)} vs {len(golden)}, first diff at offset {diff})"
        )
    trailer = data[:-1].rsplit(b"\n", 1)[-1].decode("ascii")
    print(f"mkfat16: check-telout ok file=/telout bytes={size} trailer={trailer!r} golden={golden_path}")


def check_fat(path: str) -> None:
    """Host-side FAT16 structural consistency check (ADR-114 R4c / R3.4).
    Verifies boot sector, BPB, FAT1 == FAT2 mirror, FAT[0..2] sentinels,
    recursive directory & file cluster chains (no out-of-range, bad-cluster,
    cyclic, cross-linked, or length-mismatched chains), and 0 orphan clusters."""
    with open(path, "rb") as f:
        img = f.read()
    if len(img) != TOTAL_SEC * BYTES_PER_SEC:
        raise SystemExit(f"mkfat16: check-fat bad size {len(img)}")
    if img[510:512] != b"\x55\xaa":
        raise SystemExit("mkfat16: check-fat missing 0x55AA")
    if img[54:62] != b"FAT16   ":
        raise SystemExit("mkfat16: check-fat FS type is not FAT16")
    fat1_off = RESERVED * BYTES_PER_SEC
    fat_bytes = FAT_SZ * BYTES_PER_SEC
    fat2_off = fat1_off + fat_bytes
    fat1 = img[fat1_off : fat1_off + fat_bytes]
    fat2 = img[fat2_off : fat2_off + fat_bytes]
    if fat1 != fat2:
        diff = next(i for i in range(fat_bytes) if fat1[i] != fat2[i])
        raise SystemExit(f"mkfat16: check-fat FAT1 != FAT2 mirror mismatch at byte {diff}")
    max_clus = cluster_count() + 1
    def fat_entry(c: int) -> int:
        return int.from_bytes(fat1[c * 2 : c * 2 + 2], "little")
    if fat_entry(0) != (0xFF00 | MEDIA) or fat_entry(1) != 0xFFFF:
        raise SystemExit(f"mkfat16: check-fat bad FAT[0..2] = ({fat_entry(0):#x}, {fat_entry(1):#x})")
    used: set[int] = set()
    files = 0
    dirs = 0
    data_start = first_data_sector() * BYTES_PER_SEC
    def walk_chain(start: int, label: str) -> list[int]:
        chain: list[int] = []
        seen: set[int] = set()
        c = start
        while True:
            if c < 2 or c > max_clus:
                raise SystemExit(f"mkfat16: check-fat {label} out-of-range cluster {c}")
            if c in seen:
                raise SystemExit(f"mkfat16: check-fat {label} cycle at cluster {c}")
            if c in used:
                raise SystemExit(f"mkfat16: check-fat {label} cross-linked cluster {c}")
            seen.add(c)
            used.add(c)
            chain.append(c)
            nxt = fat_entry(c)
            if nxt == 0xFFF7:
                raise SystemExit(f"mkfat16: check-fat {label} bad cluster {c}")
            if nxt >= 0xFFF8:
                break
            if nxt == 0:
                raise SystemExit(f"mkfat16: check-fat {label} unexpected free cluster after {c}")
            c = nxt
        return chain
    def walk_dir_bytes(buf: bytes, depth: int) -> None:
        nonlocal files, dirs
        if depth > 8:
            raise SystemExit("mkfat16: check-fat directory nesting > 8")
        for i in range(0, len(buf), 32):
            ent = buf[i : i + 32]
            if len(ent) < 32 or ent[0] == 0x00:
                break
            if ent[0] == 0xE5:
                continue
            attr = ent[11]
            if attr == 0x0F or (attr & 0x08):
                continue
            raw_name = ent[0:11]
            if raw_name in (b".          ", b"..         "):
                continue
            name = raw_name.decode("ascii", errors="replace").strip()
            cluster = int.from_bytes(ent[26:28], "little")
            size = int.from_bytes(ent[28:32], "little")
            if attr & 0x10:
                dirs += 1
                if cluster < 2:
                    raise SystemExit(f"mkfat16: check-fat dir {name!r} has invalid cluster {cluster}")
                chain = walk_chain(cluster, f"dir {name!r}")
                sub = b"".join(img[data_start + (c - 2) * cluster_bytes() : data_start + (c - 1) * cluster_bytes()] for c in chain)
                walk_dir_bytes(sub, depth + 1)
            else:
                files += 1
                want = clusters_for(size)
                if want == 0:
                    if cluster != 0:
                        raise SystemExit(f"mkfat16: check-fat empty file {name!r} has cluster {cluster}")
                else:
                    chain = walk_chain(cluster, f"file {name!r}")
                    if len(chain) != want:
                        raise SystemExit(f"mkfat16: check-fat file {name!r} chain len {len(chain)} != expected {want} for size {size}")
    root_off = (first_data_sector() - (ROOT_ENTS * 32) // BYTES_PER_SEC) * BYTES_PER_SEC
    walk_dir_bytes(img[root_off : root_off + ROOT_ENTS * 32], 0)
    orphans = [c for c in range(2, max_clus + 1) if fat_entry(c) != 0 and c not in used]
    if orphans:
        raise SystemExit(f"mkfat16: check-fat {len(orphans)} orphan cluster(s), first={orphans[0]}")
    print(f"mkfat16: check-fat ok fat_mirror=ok files={files} dirs={dirs} chains_ok=1 crosslinks=0 cycles=0 orphans=0")


def check_worktmp_partial(path: str, expected_size: int) -> None:
    """ADR-114 R4c / R3.4: verify /worktmp exists after mid-write SIGKILL with
    exact expected_size bytes and is incomplete under the R1 trailer rule."""
    with open(path, "rb") as f:
        img = f.read()
    if len(img) != TOTAL_SEC * BYTES_PER_SEC:
        raise SystemExit(f"mkfat16: bad size {len(img)}")
    root = (first_data_sector() - (ROOT_ENTS * 32) // BYTES_PER_SEC) * BYTES_PER_SEC
    ent = _find_dirent(img, root, WORKTMP_NAME)
    if ent is None:
        raise SystemExit("mkfat16: check-worktmp-partial WORKTMP missing")
    size = int.from_bytes(ent[28:32], "little")
    cluster = int.from_bytes(ent[26:28], "little")
    if size != expected_size:
        raise SystemExit(f"mkfat16: check-worktmp-partial WORKTMP size {size} != expected {expected_size}")
    data = _read_chain(img, cluster, size)
    if workout_complete(data):
        raise SystemExit("mkfat16: check-worktmp-partial WORKTMP unexpectedly complete (has valid trailer)")
    print(f"mkfat16: check-worktmp-partial ok bytes={size} complete=0")


def check(path: str, require_app: bool, require_app2: bool = False, require_app3: bool = False, require_app4: bool = False, require_app5: bool = False, require_app6: bool = False, require_app7: bool = False, require_app8: bool = False, require_app9: bool = False) -> None:
    with open(path, "rb") as f:
        img = f.read()
    if len(img) != TOTAL_SEC * BYTES_PER_SEC:
        raise SystemExit(f"mkfat16: bad size {len(img)}")
    if img[510:512] != b"\x55\xaa":
        raise SystemExit("mkfat16: missing 0x55AA")
    if img[54:62] != b"FAT16   ":
        raise SystemExit("mkfat16: FS type is not FAT16")
    root = (first_data_sector() - (ROOT_ENTS * 32) // BYTES_PER_SEC) * BYTES_PER_SEC
    probe = _dirent_at(img, root, 0)
    if probe[0:11] != PROBE_NAME:
        raise SystemExit("mkfat16: PROBE dirent missing")
    if _cluster_data(img, PROBE_CLUSTER, len(PROBE_BYTES)) != PROBE_BYTES:
        raise SystemExit("mkfat16: PROBE bytes missing")
    hello = _find_dirent(img, root, HELLO_NAME)
    has_hello = hello is not None
    if require_app and not has_hello:
        raise SystemExit("mkfat16: HELLO dirent missing (--require-app)")
    extra = ""
    if has_hello:
        size = int.from_bytes(hello[28:32], "little")
        cluster = int.from_bytes(hello[26:28], "little")
        if size < 64 or size > APP_MAX:
            raise SystemExit(f"mkfat16: HELLO size {size} is implausible")
        data = _cluster_data(img, cluster, size)
        if data[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: HELLO is not an ELF")
        extra = f" file=/hello bytes={size}"
    fsdemo = _find_dirent(img, root, FSDEMO_NAME)
    has_fsdemo = fsdemo is not None
    if require_app2 and not has_fsdemo:
        raise SystemExit("mkfat16: FSDEMO dirent missing (--require-app2)")
    if has_fsdemo:
        size = int.from_bytes(fsdemo[28:32], "little")
        cluster = int.from_bytes(fsdemo[26:28], "little")
        if size < 64 or size > APP_MAX:
            raise SystemExit(f"mkfat16: FSDEMO size {size} is implausible")
        data = _cluster_data(img, cluster, size)
        if data[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: FSDEMO is not an ELF")
        extra += f" file=/fsdemo bytes={size}"
    fatdemo = _find_dirent(img, root, FATDEMO_NAME)
    has_fatdemo = fatdemo is not None
    if require_app3 and not has_fatdemo:
        raise SystemExit("mkfat16: FATDEMO dirent missing (--require-app3)")
    if has_fatdemo:
        size = int.from_bytes(fatdemo[28:32], "little")
        cluster = int.from_bytes(fatdemo[26:28], "little")
        if size < 64 or size > APP_MAX:
            raise SystemExit(f"mkfat16: FATDEMO size {size} is implausible")
        data = _cluster_data(img, cluster, size)
        if data[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: FATDEMO is not an ELF")
        extra += f" file=/fatdemo bytes={size}"
    yldemo = _find_dirent(img, root, YLDEMO_NAME)
    has_yldemo = yldemo is not None
    if require_app4 and not has_yldemo:
        raise SystemExit("mkfat16: YLDEMO dirent missing (--require-app4)")
    if has_yldemo:
        size = int.from_bytes(yldemo[28:32], "little")
        cluster = int.from_bytes(yldemo[26:28], "little")
        if size < 64 or size > APP_MAX:
            raise SystemExit(f"mkfat16: YLDEMO size {size} is implausible")
        data = _cluster_data(img, cluster, size)
        if data[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: YLDEMO is not an ELF")
        extra += f" file=/yldemo bytes={size}"
    netdemo = _find_dirent(img, root, NETDEMO_NAME)
    has_netdemo = netdemo is not None
    if require_app5 and not has_netdemo:
        raise SystemExit("mkfat16: NETDEMO dirent missing (--require-app5)")
    if has_netdemo:
        size = int.from_bytes(netdemo[28:32], "little")
        cluster = int.from_bytes(netdemo[26:28], "little")
        if size < 64 or size > APP_MAX:
            raise SystemExit(f"mkfat16: NETDEMO size {size} is implausible")
        data = _cluster_data(img, cluster, size)
        if data[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: NETDEMO is not an ELF")
        extra += f" file=/netdemo bytes={size}"
    udpdemo = _find_dirent(img, root, UDPDEMO_NAME)
    has_udpdemo = udpdemo is not None
    if require_app6 and not has_udpdemo:
        raise SystemExit("mkfat16: UDPDEMO dirent missing (--require-app6)")
    if has_udpdemo:
        size = int.from_bytes(udpdemo[28:32], "little")
        cluster = int.from_bytes(udpdemo[26:28], "little")
        if size < 64 or size > APP_MAX:
            raise SystemExit(f"mkfat16: UDPDEMO size {size} is implausible")
        data = _cluster_data(img, cluster, size)
        if data[0:4] != b"\x7fELF":
            raise SystemExit("mkfat16: UDPDEMO is not an ELF")
        extra += f" file=/udpdemo bytes={size}"
    mkdemo = _find_dirent(img, root, MKDEMO_NAME)
    has_mkdemo = mkdemo is not None
    if require_app7 and not has_mkdemo:
        raise SystemExit("mkfat16: MKDEMO dirent missing (--require-app7)")
    if has_mkdemo:
        size = int.from_bytes(mkdemo[28:32], "little")
        cluster = int.from_bytes(mkdemo[26:28], "little")
        if size < 64 or size > APP_MAX:
            raise SystemExit(f"mkfat16: MKDEMO size {size} is implausible")
        data = _cluster_data(img, cluster, size)
        if data[0:4] != b"ELF":
            raise SystemExit("mkfat16: MKDEMO is not an ELF")
        extra += f" file=/mkdemo bytes={size}"
    tcpdemo = _find_dirent(img, root, TCPDEMO_NAME)
    has_tcpdemo = tcpdemo is not None
    if require_app8 and not has_tcpdemo:
        raise SystemExit("mkfat16: TCPDEMO dirent missing (--require-app8)")
    if has_tcpdemo:
        size = int.from_bytes(tcpdemo[28:32], "little")
        cluster = int.from_bytes(tcpdemo[26:28], "little")
        if size < 64 or size > APP_MAX:
            raise SystemExit(f"mkfat16: TCPDEMO size {size} is implausible")
        data = _cluster_data(img, cluster, size)
        if data[0:4] != b"ELF":
            raise SystemExit("mkfat16: TCPDEMO is not an ELF")
        extra += f" file=/tcpdemo bytes={size}"
    workapp = _find_dirent(img, root, WORKAPP_NAME)
    workin = _find_dirent(img, root, WORKIN_NAME)
    if require_app9 and (workapp is None or workin is None):
        raise SystemExit("mkfat16: WORKAPP or WORKIN dirent missing (--require-app9)")
    if workapp is not None:
        size = int.from_bytes(workapp[28:32], "little")
        cluster = int.from_bytes(workapp[26:28], "little")
        if size < 64 or size > APP_MAX:
            raise SystemExit(f"mkfat16: WORKAPP size {size} is implausible")
        if _cluster_data(img, cluster, 4) != b"\x7fELF":
            raise SystemExit("mkfat16: WORKAPP is not an ELF")
        extra += f" file=/workapp bytes={size}"
    if workin is not None:
        size = int.from_bytes(workin[28:32], "little")
        if size == 0 or size > WORKIN_MAX:
            raise SystemExit(f"mkfat16: WORKIN size {size} not in 1..={WORKIN_MAX}")
        extra += f" file=/workin bytes={size}"
    print(
        f"mkfat16: check ok file=/probe bytes={PROBE_BYTES.decode()}{extra} "
        f"sectors={TOTAL_SEC} clusters={cluster_count()}"
    )


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("image", help="raw FAT16 image path")
    p.add_argument(
        "--app",
        metavar="ELF",
        help="app ELF to store as FAT /hello (A9). Default: CTOS_APP_ELF or target/hello-libctos.elf",
    )
    p.add_argument(
        "--app2",
        metavar="ELF",
        help="second sample ELF as FAT /fsdemo (ADR-059). Default: CTOS_APP2_ELF or target/fs-libctos.elf",
    )
    p.add_argument(
        "--app3",
        metavar="ELF",
        help="third sample ELF as FAT /fatdemo (ADR-061). Default: CTOS_APP3_ELF or target/fat-libctos.elf",
    )
    p.add_argument(
        "--app4",
        metavar="ELF",
        help="fourth sample ELF as FAT /yldemo (ADR-062). Default: CTOS_APP4_ELF or target/yield-libctos.elf",
    )
    p.add_argument(
        "--app5",
        metavar="ELF",
        help="fifth sample ELF as FAT /netdemo (ADR-068). Default: CTOS_APP5_ELF or target/net-libctos.elf",
    )
    p.add_argument(
        "--app6",
        metavar="ELF",
        help="sixth sample ELF as FAT /udpdemo (ADR-071). Default: CTOS_APP6_ELF or target/udp-libctos.elf",
    )
    p.add_argument(
        "--app7",
        metavar="ELF",
        help="seventh sample ELF as FAT /mkdemo (ADR-075). Default: CTOS_APP7_ELF or target/mkdir-libctos.elf",
    )
    p.add_argument(
        "--app8",
        metavar="ELF",
        help="eighth sample ELF as FAT /tcpdemo (ADR-076). Default: CTOS_APP8_ELF or target/tcp-libctos.elf",
    )
    p.add_argument(
        "--no-app",
        action="store_true",
        help="write PROBE only (A7-only image; A9 guest path will miss)",
    )
    p.add_argument(
        "--check",
        action="store_true",
        help="verify an existing image (host-visible, not a guest probe)",
    )
    p.add_argument(
        "--require-app",
        action="store_true",
        help="with --check, require FAT /hello ELF",
    )
    p.add_argument(
        "--require-app2",
        action="store_true",
        help="with --check, require FAT /fsdemo ELF",
    )
    p.add_argument(
        "--require-app3",
        action="store_true",
        help="with --check, require FAT /fatdemo ELF",
    )
    p.add_argument(
        "--require-app4",
        action="store_true",
        help="with --check, require FAT /yldemo ELF",
    )
    p.add_argument(
        "--require-app5",
        action="store_true",
        help="with --check, require FAT /netdemo ELF",
    )
    p.add_argument(
        "--require-app6",
        action="store_true",
        help="with --check, require FAT /udpdemo ELF",
    )
    p.add_argument(
        "--require-app7",
        action="store_true",
        help="with --check, require FAT /mkdemo ELF",
    )
    p.add_argument(
        "--app9",
        metavar="ELF",
        help="ADR-114 R2b record app ELF as FAT /workapp. Default: CTOS_APP9_ELF or target/work-libctos.elf",
    )
    p.add_argument(
        "--workin",
        metavar="FILE",
        help="ADR-114 R1 golden input as FAT /workin. Default: CTOS_WORKIN or tests/fixtures/adr114/workin",
    )
    p.add_argument(
        "--stale-work",
        action="store_true",
        help="also write a stale FAT /worktmp and a stale complete /workout (ADR-114 R2d)",
    )
    p.add_argument(
        "--wvse-at",
        metavar="SPEC",
        help="also write FAT /wvseat = SPEC, '<k> <syndrome> [policy]' (ADR-114 R3c virtual SError point; opt-in builds only)",
    )
    p.add_argument(
        "--work-state",
        metavar="GOLDEN",
        help="after a stopped run: exactly one live /workout, equal to the --stale-work old file or GOLDEN (ADR-114 R3c)",
    )
    p.add_argument(
        "--require-app9",
        action="store_true",
        help="with --check, require FAT /workapp ELF and FAT /workin",
    )
    p.add_argument(
        "--check-workout",
        metavar="GOLDEN",
        help="after a guest run: FAT /workout must be complete and equal GOLDEN byte for byte (ADR-114 R2b)",
    )
    p.add_argument(
        "--require-app8",
        action="store_true",
        help="with --check, require FAT /tcpdemo ELF",
    )
    p.add_argument(
        "--check-write",
        action="store_true",
        help="verify guest FAT write mile left /fwr=fat-nw and restored /probe (ADR-050)",
    )
    p.add_argument(
        "--inferapp",
        metavar="ELF",
        help="Step 4a EL0 integer digit inference app ELF as FAT /inferapp (opt-in)",
    )
    p.add_argument(
        "--lmapp",
        metavar="ELF",
        help="ADR-124 EL0 tiny LM app ELF as FAT /lmapp (up to 224 KiB since ADR-127, opt-in)",
    )
    p.add_argument(
        "--inferin",
        metavar="FILE",
        help="Step 4a CTIN v1 model+samples input as FAT /inferin (opt-in)",
    )
    p.add_argument(
        "--modelq4",
        metavar="FILE",
        help="Step 4b quantized Q4_0 GGUF model as FAT /modelq4 (up to 512 KiB, opt-in)",
    )
    p.add_argument(
        "--modelq8",
        metavar="FILE",
        help="Step 4b quantized Q8_0 GGUF model as FAT /modelq8 (up to 512 KiB, opt-in)",
    )
    p.add_argument(
        "--stories",
        metavar="FILE",
        help="ADR-126 trained stories260K Q4_0 GGUF model as FAT /stories (up to 512 KiB, opt-in)",
    )
    p.add_argument(
        "--check-inferout",
        metavar="GOLDEN",
        help="after a guest run: FAT /inferout equals GOLDEN byte for byte, /infertmp gone",
    )
    p.add_argument(
        "--telapp",
        metavar="ELF",
        help="ADR-121 T4 telemetry collector ELF as FAT /telapp (opt-in; absent = image as before)",
    )
    p.add_argument(
        "--check-telout",
        metavar="GOLDEN",
        help="after a guest run: FAT /telout equals GOLDEN byte for byte, /teltmp and /telstg gone (ADR-121 T4)",
    )
    p.add_argument(
        "--check-fat",
        action="store_true",
        help="verify FAT16 structural consistency (mirror, chains, no cycles/crosslinks/orphans; ADR-114 R4c)",
    )
    p.add_argument(
        "--check-worktmp-partial",
        type=int,
        metavar="BYTES",
        help="verify /worktmp exists with exact BYTES and no R1 trailer after mid-write kill (ADR-114 R4c)",
    )
    args = p.parse_args()
    if args.check_write:
        check_write(args.image)
        return 0
    if args.check_fat:
        check_fat(args.image)
        return 0
    if args.check_inferout:
        check_inferout(args.image, args.check_inferout)
        return 0
    if args.check_telout:
        check_telout(args.image, args.check_telout)
        return 0
    if args.check_worktmp_partial is not None:
        check_worktmp_partial(args.image, args.check_worktmp_partial)
        return 0
    if args.work_state:
        work_state(args.image, args.work_state)
        return 0
    if args.check_workout:
        check_workout(args.image, args.check_workout)
        return 0
    if args.check:
        check(
            args.image,
            require_app=args.require_app,
            require_app2=args.require_app2,
            require_app3=args.require_app3,
            require_app4=args.require_app4,
            require_app5=args.require_app5,
            require_app6=args.require_app6,
            require_app7=args.require_app7,
            require_app8=args.require_app8,
            require_app9=args.require_app9,
        )
        return 0

    app_bytes = None
    app2_bytes = None
    app3_bytes = None
    app4_bytes = None
    app5_bytes = None
    app6_bytes = None
    app7_bytes = None
    app8_bytes = None
    app9_bytes = None
    workin_bytes = None
    if not args.no_app:
        app_path = args.app or default_app_path()
        if app_path is None:
            if args.app:
                raise SystemExit("mkfat16: --app path missing")
        else:
            if not os.path.isfile(app_path):
                raise SystemExit(f"mkfat16: app ELF not found: {app_path}")
            with open(app_path, "rb") as f:
                app_bytes = f.read()
        app2_path = args.app2 or default_app2_path()
        if app2_path is None:
            if args.app2:
                raise SystemExit("mkfat16: --app2 path missing")
        else:
            if not os.path.isfile(app2_path):
                raise SystemExit(f"mkfat16: app2 ELF not found: {app2_path}")
            with open(app2_path, "rb") as f:
                app2_bytes = f.read()
        app3_path = args.app3 or default_app3_path()
        if app3_path is None:
            if args.app3:
                raise SystemExit("mkfat16: --app3 path missing")
        else:
            if not os.path.isfile(app3_path):
                raise SystemExit(f"mkfat16: app3 ELF not found: {app3_path}")
            with open(app3_path, "rb") as f:
                app3_bytes = f.read()
        app4_path = args.app4 or default_app4_path()
        if app4_path is None:
            if args.app4:
                raise SystemExit("mkfat16: --app4 path missing")
        else:
            if not os.path.isfile(app4_path):
                raise SystemExit(f"mkfat16: app4 ELF not found: {app4_path}")
            with open(app4_path, "rb") as f:
                app4_bytes = f.read()
        app5_path = args.app5 or default_app5_path()
        if app5_path is None:
            if args.app5:
                raise SystemExit("mkfat16: --app5 path missing")
        else:
            if not os.path.isfile(app5_path):
                raise SystemExit(f"mkfat16: app5 ELF not found: {app5_path}")
            with open(app5_path, "rb") as f:
                app5_bytes = f.read()
        app6_path = args.app6 or default_app6_path()
        if app6_path is None:
            if args.app6:
                raise SystemExit("mkfat16: --app6 path missing")
        else:
            if not os.path.isfile(app6_path):
                raise SystemExit(f"mkfat16: app6 ELF not found: {app6_path}")
            with open(app6_path, "rb") as f:
                app6_bytes = f.read()
        app7_path = args.app7 or default_app7_path()
        if app7_path is None:
            if args.app7:
                raise SystemExit("mkfat16: --app7 path missing")
        else:
            if not os.path.isfile(app7_path):
                raise SystemExit(f"mkfat16: app7 ELF not found: {app7_path}")
            with open(app7_path, "rb") as f:
                app7_bytes = f.read()
        app8_path = args.app8 or default_app8_path()
        if app8_path is None:
            if args.app8:
                raise SystemExit("mkfat16: --app8 path missing")
        else:
            if not os.path.isfile(app8_path):
                raise SystemExit(f"mkfat16: app8 ELF not found: {app8_path}")
            with open(app8_path, "rb") as f:
                app8_bytes = f.read()
        app9_path = args.app9 or default_app9_path()
        if app9_path is None:
            if args.app9:
                raise SystemExit("mkfat16: --app9 path missing")
        else:
            if not os.path.isfile(app9_path):
                raise SystemExit(f"mkfat16: app9 ELF not found: {app9_path}")
            with open(app9_path, "rb") as f:
                app9_bytes = f.read()
        workin_path = args.workin or default_workin_path()
        if workin_path is not None:
            if not os.path.isfile(workin_path):
                raise SystemExit(f"mkfat16: workin not found: {workin_path}")
            with open(workin_path, "rb") as f:
                workin_bytes = f.read()

    os.makedirs(os.path.dirname(os.path.abspath(args.image)) or ".", exist_ok=True)
    telapp_bytes = None
    if args.telapp:
        if not os.path.isfile(args.telapp):
            raise SystemExit(f"mkfat16: telapp ELF not found: {args.telapp}")
        with open(args.telapp, "rb") as f:
            telapp_bytes = f.read()
    inferapp_bytes = None
    if args.inferapp:
        if not os.path.isfile(args.inferapp):
            raise SystemExit(f"mkfat16: inferapp ELF not found: {args.inferapp}")
        with open(args.inferapp, "rb") as f:
            inferapp_bytes = f.read()
    inferin_bytes = None
    if args.inferin:
        if not os.path.isfile(args.inferin):
            raise SystemExit(f"mkfat16: inferin not found: {args.inferin}")
        with open(args.inferin, "rb") as f:
            inferin_bytes = f.read()
    modelq4_bytes = None
    if args.modelq4:
        if not os.path.isfile(args.modelq4):
            raise SystemExit(f"mkfat16: modelq4 not found: {args.modelq4}")
        with open(args.modelq4, "rb") as f:
            modelq4_bytes = f.read()
    modelq8_bytes = None
    if args.modelq8:
        if not os.path.isfile(args.modelq8):
            raise SystemExit(f"mkfat16: modelq8 not found: {args.modelq8}")
        with open(args.modelq8, "rb") as f:
            modelq8_bytes = f.read()
    stories_bytes = None
    if args.stories:
        if not os.path.isfile(args.stories):
            raise SystemExit(f"mkfat16: stories model not found: {args.stories}")
        with open(args.stories, "rb") as f:
            stories_bytes = f.read()
    lmapp_bytes = None
    if args.lmapp:
        if not os.path.isfile(args.lmapp):
            raise SystemExit(f"mkfat16: lmapp ELF not found: {args.lmapp}")
        with open(args.lmapp, "rb") as f:
            lmapp_bytes = f.read()
    img = build(app_bytes, app2_bytes, app3_bytes, app4_bytes, app5_bytes, app6_bytes, app7_bytes, app8_bytes, app9_bytes, workin_bytes, args.stale_work, (args.wvse_at.encode() + b"\n") if args.wvse_at is not None else None, telapp_bytes, inferapp_bytes, inferin_bytes, modelq4_bytes, modelq8_bytes, lmapp_bytes, stories_bytes)
    with open(args.image, "wb") as f:
        f.write(img)
    extra = ""
    if app_bytes is not None:
        extra = f" file=/hello bytes={len(app_bytes)}"
    if app2_bytes is not None:
        extra += f" file=/fsdemo bytes={len(app2_bytes)}"
    if app3_bytes is not None:
        extra += f" file=/fatdemo bytes={len(app3_bytes)}"
    if app4_bytes is not None:
        extra += f" file=/yldemo bytes={len(app4_bytes)}"
    if app5_bytes is not None:
        extra += f" file=/netdemo bytes={len(app5_bytes)}"
    if app6_bytes is not None:
        extra += f" file=/udpdemo bytes={len(app6_bytes)}"
    if app7_bytes is not None:
        extra += f" file=/mkdemo bytes={len(app7_bytes)}"
    if app8_bytes is not None:
        extra += f" file=/tcpdemo bytes={len(app8_bytes)}"
    if app9_bytes is not None:
        extra += f" file=/workapp bytes={len(app9_bytes)}"
    if workin_bytes is not None:
        extra += f" file=/workin bytes={len(workin_bytes)}"
    if telapp_bytes is not None:
        extra += f" file=/telapp bytes={len(telapp_bytes)}"
    if inferapp_bytes is not None:
        extra += f" file=/inferapp bytes={len(inferapp_bytes)}"
    if inferin_bytes is not None:
        extra += f" file=/inferin bytes={len(inferin_bytes)}"
    if modelq4_bytes is not None:
        extra += f" file=/modelq4 bytes={len(modelq4_bytes)}"
    if modelq8_bytes is not None:
        extra += f" file=/modelq8 bytes={len(modelq8_bytes)}"
    if stories_bytes is not None:
        extra += f" file=/stories bytes={len(stories_bytes)}"
    print(
        f"mkfat16: wrote {args.image} bytes={len(img)} "
        f"file=/probe payload={PROBE_BYTES.decode()}{extra} "
        f"clusters={cluster_count()}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
