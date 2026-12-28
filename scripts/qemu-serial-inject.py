#!/usr/bin/env python3
"""Run the hello kernel and inject one PL011 RX byte after Hello World!.

QEMU 8.2's PL011 does not implement UARTCR.LBE. The M6 probe is a real
chardev byte on `-serial stdio`. Exit 124 if we kill the wfe loop
(same as timeout(1)).

ADR-045 / ADR-081 / ADR-082: also open a QMP unix socket and, after the guest prints
`el0: serror-arm`, attempt `inject-nmi` (research H1 from ADR-044).
On QEMU 10 virt (a57 and default a76; GICv3 / virtualization=on / max
also probed in ADR-081) this errors with
"machine does not provide NMIs" — log that honestly; do not fake a
taken SError. Guest keeps `el0: serror-park` when inject does not land.
"""
from __future__ import annotations

import json
import os
import queue
import shlex
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HELLO = os.environ.get("CTOS_HELLO_STRING", "Hello World!").encode()
SERROR_ARM = b"el0: serror-arm"
CPU1_SERROR_ARM = b"smp: cpu1 serror-arm"  # ADR-110 (N1)
INJECT = bytes([int(os.environ.get("CTOS_INPUT_BYTE", "0x41"), 0)])
TIMEOUT = float(os.environ.get("CTOS_QEMU_TIMEOUT", "20"))
# Give the guest a moment after the cue to ERET into the A-clear spin.
SERROR_INJECT_DELAY = float(os.environ.get("CTOS_SERROR_INJECT_DELAY", "0.0"))


TCPIN_CUE = b"net: tcp-in-listen"
TCPIN_SEND = b"ctos-hello\n"
TCPIN_EXPECT = b"ctos-in:ctos-hello\n"


UDPIN_CUE = b"net: udp-in-listen"
# ADR-121 T2 host script: (guest port role, payload). Paced, one datagram at a
# time, because the guest posts one RX buffer. The payload "end" ends the probe.
UDPIN_SCRIPT = [
    ("open", b"seq=1 id=1 value=1"),
    ("closed", b"seq=2 id=2 value=2"),
    ("open", b"seq=3 id=3 value=3"),
    ("open", b"seq=4 id=4 value=4"),
    ("closed", b"seq=5 id=5 value=5"),
    ("open", b"end"),
]
UDPIN_PACE_S = float(os.environ.get("CTOS_UDPIN_PACE_S", "0.15"))


def free_udp_port() -> int:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def udpin_client(open_port: int, closed_port: int, out: list[str]) -> None:
    """ADR-121 T2 host side: send the paced script to the two loopback
    hostfwd ports and report how many datagrams went to each."""
    sent = {"open": 0, "closed": 0}
    err = ""
    try:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        for role, payload in UDPIN_SCRIPT:
            port = open_port if role == "open" else closed_port
            s.sendto(payload, ("127.0.0.1", port))
            sent[role] += 1
            time.sleep(UDPIN_PACE_S)
        s.close()
    except OSError as e:
        err = f" err={type(e).__name__}"
    out.append(f"udp-in-client: sent-open={sent['open']} sent-closed={sent['closed']}{err}")


UDPIN3_CUE = b"libctos: udp-in-ready"
# ADR-121 T3 host script: datagrams for the EL0 sample, sent to guest 9000
# unless marked closed (guest 9001). Paced.
UDPIN3_SCRIPT = [
    ("open", b"seq=1 id=1 value=11"),
    ("closed", b"seq=9 id=9 value=9"),
    ("open", b"seq=2 id=00000002 value=-7"),
    ("open", b"t3-third-datagram"),
    ("open", b""),
    ("open", bytes(b"A"[0] + (i % 26) for i in range(214))),
]


def udpin3_client(open_port: int, closed_port: int, out: list[str]) -> None:
    """ADR-121 T3 host side: send the sample's datagrams, paced."""
    sent = {"open": 0, "closed": 0}
    err = ""
    try:
        time.sleep(0.2)
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        for role, payload in UDPIN3_SCRIPT:
            port = open_port if role == "open" else closed_port
            s.sendto(payload, ("127.0.0.1", port))
            sent[role] += 1
            time.sleep(0.3)
        s.close()
    except OSError as e:
        err = f" err={type(e).__name__}"
    out.append(f"udp-in3-client: sent-open={sent['open']} sent-closed={sent['closed']}{err}")


TELIN_CUE = b"tel: ready"
# ADR-121 T4: pace between the golden script's datagrams (seconds). One RX
# buffer, so datagrams sent too fast can be lost.
TELIN_PACE_S = float(os.environ.get("CTOS_TEL_PACE_S", "0.15"))
# ADR-121 T5: CTOS_TEL_BURST=1 sends the script with no sleep at all between
# datagrams (a host burst). CTOS_TEL_PACE_S=0 still calls time.sleep(0) after
# each datagram, which slows the sender enough that no datagram was dropped.
TELIN_BURST = os.environ.get("CTOS_TEL_BURST", "0") == "1"
# ADR-121 T7: CTOS_TEL_REPEAT=1 sends the script once per "tel: ready" cue
# in a single QEMU boot (for 100-run CI and 1,000-run on-prem soaks).
TELIN_REPEAT = os.environ.get("CTOS_TEL_REPEAT", "0") == "1"
TELIN_SETTLE_S = float(
    os.environ.get("CTOS_TEL_SETTLE_S", "0.005" if TELIN_REPEAT else "0.2")
)


def telin_repeat_worker(port: int, script: str, q: "queue.Queue[bool | None]", out: list) -> None:
    """ADR-121 T7 host side: send the script once for each queued 'tel: ready' cue."""
    runs = 0
    sent = 0
    err = ""
    try:
        data = open(script, "rb").read()
        lines = data.split(b"\n")[:-1] if data.endswith(b"\n") else data.split(b"\n")
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            while True:
                item = q.get()
                if item is None:
                    break
                if TELIN_SETTLE_S > 0:
                    time.sleep(TELIN_SETTLE_S)
                for payload in lines:
                    s.sendto(payload, ("127.0.0.1", port))
                    sent += 1
                    if not TELIN_BURST:
                        time.sleep(TELIN_PACE_S)
                runs += 1
        finally:
            s.close()
    except OSError as e:
        err = f" err={type(e).__name__}"
    pace = "burst" if TELIN_BURST else str(int(round(TELIN_PACE_S * 1000)))
    out.append(f"tel-client: runs={runs} sent={sent} pace_ms={pace}{err}")


def telin_client(port: int, script: str, out: list) -> None:
    """ADR-121 T4 host side: send each LF-terminated line of the golden
    datagram script as one UDP datagram to guest 9000, paced."""
    sent = 0
    err = ""
    try:
        data = open(script, "rb").read()
        lines = data.split(b"\n")[:-1] if data.endswith(b"\n") else data.split(b"\n")
        time.sleep(0.2)
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        for payload in lines:
            s.sendto(payload, ("127.0.0.1", port))
            sent += 1
            if not TELIN_BURST:
                time.sleep(TELIN_PACE_S)
        s.close()
    except OSError as e:
        err = f" err={type(e).__name__}"
    pace = "burst" if TELIN_BURST else str(int(round(TELIN_PACE_S * 1000)))
    out.append(f"tel-client: sent={sent} pace_ms={pace}{err}")


def free_port() -> int:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def tcpin_client(open_port: int, closed_port: int, out: list[str]) -> None:
    """ADR-109 host side: negative (closed guest port must reset, no bytes),
    then positive (connect, send one line, read the reply to EOF, close)."""
    neg = "fail"
    try:
        c = socket.create_connection(("127.0.0.1", closed_port), timeout=5)
        c.settimeout(5)
        try:
            data = c.recv(64)
            neg = "reset" if data == b"" else f"fail-data:{len(data)}"
        except ConnectionResetError:
            neg = "reset"
        except socket.timeout:
            neg = "fail-no-reset"
        finally:
            c.close()
    except ConnectionRefusedError:
        neg = "reset"
    except OSError as e:
        neg = f"fail-{type(e).__name__}"
    pos = "fail"
    rx = b""
    try:
        c = socket.create_connection(("127.0.0.1", open_port), timeout=8)
        c.settimeout(8)
        c.sendall(TCPIN_SEND)
        while True:
            chunk = c.recv(256)
            if not chunk:
                break
            rx += chunk
            if len(rx) > 256:
                break
        c.close()
        pos = "ok" if rx == TCPIN_EXPECT else "fail-bytes"
    except socket.timeout:
        pos = "fail-timeout"
    except OSError as e:
        pos = f"fail-{type(e).__name__}"
    out.append(f"hostfwd-client: neg={neg} pos={pos} rx={len(rx)} eof={'yes' if pos == 'ok' else 'no'}")


def prepare_fat16(root: str) -> str:
    """Host-visible FAT16 image for A7 + catalog samples. Not a guest probe by itself."""
    img = os.environ.get("CTOS_BLK_IMAGE") or os.path.join(root, "target", "fat16.img")
    # ADR-114 R4c / R3.4: opt-in reuse of an existing host disk image (e.g. reboot
    # after mid-write SIGKILL on the exact same disk). Unset = rebuild as before.
    if os.environ.get("CTOS_BLK_KEEP") == "1" and os.path.isfile(img):
        return img
    app = os.environ.get("CTOS_APP_ELF") or os.path.join(root, "target", "hello-libctos.elf")
    app2 = os.environ.get("CTOS_APP2_ELF") or os.path.join(root, "target", "fs-libctos.elf")
    app3 = os.environ.get("CTOS_APP3_ELF") or os.path.join(root, "target", "fat-libctos.elf")
    app4 = os.environ.get("CTOS_APP4_ELF") or os.path.join(root, "target", "yield-libctos.elf")
    app5 = os.environ.get("CTOS_APP5_ELF") or os.path.join(root, "target", "net-libctos.elf")
    app6 = os.environ.get("CTOS_APP6_ELF") or os.path.join(root, "target", "udp-libctos.elf")
    mk = os.path.join(root, "scripts", "mkfat16.py")
    for label, path in (
        ("app", app),
        ("app2", app2),
        ("app3", app3),
        ("app4", app4),
        ("app5", app5),
        ("app6", app6),
    ):
        if not os.path.isfile(path):
            raise SystemExit(
                f"qemu-serial-inject: missing {label} ELF {path} (catalog / ADR-071)"
            )
    subprocess.check_call(
        [
            sys.executable,
            mk,
            "--app",
            app,
            "--app2",
            app2,
            "--app3",
            app3,
            "--app4",
            app4,
            "--app5",
            app5,
            "--app6",
            app6,
            img,
        ]
        # ADR-114 R3c: opt-in extra mkfat16 flags (e.g. --stale-work
        # --wvse-at K). Unset = argv unchanged.
        + (
            [
                "--inferapp",
                os.environ.get("CTOS_INFERAPP_ELF") or os.path.join(root, "target", "infer-libctos.elf"),
                "--inferin",
                os.environ.get("CTOS_INFERIN") or os.path.join(root, "tests", "fixtures", "step4a", "inferin"),
            ]
            if os.path.isfile(os.environ.get("CTOS_INFERAPP_ELF") or os.path.join(root, "target", "infer-libctos.elf"))
            and os.path.isfile(os.environ.get("CTOS_INFERIN") or os.path.join(root, "tests", "fixtures", "step4a", "inferin"))
            else []
        )
        + (
            [
                "--modelq4",
                os.environ.get("CTOS_MODELQ4") or os.path.join(root, "tests", "fixtures", "step4b", "tiny_lm_q4_0.gguf"),
            ]
            if os.path.isfile(os.environ.get("CTOS_MODELQ4") or os.path.join(root, "tests", "fixtures", "step4b", "tiny_lm_q4_0.gguf"))
            else []
        )
        + (
            [
                "--modelq8",
                os.environ.get("CTOS_MODELQ8") or os.path.join(root, "tests", "fixtures", "step4b", "tiny_lm_q8_0.gguf"),
            ]
            if os.path.isfile(os.environ.get("CTOS_MODELQ8") or os.path.join(root, "tests", "fixtures", "step4b", "tiny_lm_q8_0.gguf"))
            else []
        )
        + (
            [
                "--stories",
                os.environ.get("CTOS_STORIES") or os.path.join(root, "tests", "fixtures", "adr126", "stories260K-q4_0-2d.gguf"),
            ]
            if os.path.isfile(os.environ.get("CTOS_STORIES") or os.path.join(root, "tests", "fixtures", "adr126", "stories260K-q4_0-2d.gguf"))
            else []
        )
        + (
            [
                "--lmapp",
                os.environ.get("CTOS_LMAPP_ELF") or os.path.join(root, "target", "lm-libctos.elf"),
            ]
            if os.path.isfile(os.environ.get("CTOS_LMAPP_ELF") or os.path.join(root, "target", "lm-libctos.elf"))
            else []
        )
        + shlex.split(os.environ.get("CTOS_MKFAT16_EXTRA", "")),
        stdout=subprocess.DEVNULL,
    )
    return img


class QmpClient:
    """Minimal QMP client for inject-nmi (ADR-045). Fail-soft on errors."""

    def __init__(self, path: str) -> None:
        self.path = path
        self.sock: socket.socket | None = None
        self.buf = b""

    def connect(self, deadline: float) -> bool:
        while time.monotonic() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                s.connect(self.path)
                s.setblocking(False)
                self.sock = s
                return True
            except OSError:
                time.sleep(0.02)
        return False

    def _read_json(self, deadline: float) -> dict | None:
        assert self.sock is not None
        while time.monotonic() < deadline:
            if b"\n" in self.buf:
                line, self.buf = self.buf.split(b"\n", 1)
                line = line.strip()
                if not line:
                    continue
                return json.loads(line.decode())
            ready, _, _ = select.select([self.sock], [], [], 0.05)
            if not ready:
                continue
            try:
                chunk = self.sock.recv(4096)
            except BlockingIOError:
                continue
            if not chunk:
                return None
            self.buf += chunk
        return None

    def handshake(self, deadline: float) -> bool:
        if self.sock is None:
            return False
        greet = self._read_json(deadline)
        if not greet or "QMP" not in greet:
            return False
        self.sock.sendall(b'{"execute":"qmp_capabilities"}\n')
        reply = self._read_json(deadline)
        return bool(reply) and "return" in reply

    def _exec(self, cmd: str, deadline: float) -> dict:
        assert self.sock is not None
        self.sock.sendall(f'{{"execute":"{cmd}"}}\n'.encode())
        while True:
            reply = self._read_json(deadline)
            if reply is None:
                raise TimeoutError(f"qmp {cmd} timeout")
            # Skip async events (STOP/RESUME/…) until the command reply.
            if "event" in reply and "return" not in reply and "error" not in reply:
                continue
            return reply

    def stop(self, deadline: float) -> str:
        try:
            r = self._exec("stop", deadline)
            return "ok" if "return" in r else str(r)
        except (OSError, json.JSONDecodeError, TimeoutError, ConnectionError) as e:
            return f"stop-error:{e}"

    def cont(self, deadline: float) -> str:
        try:
            r = self._exec("cont", deadline)
            return "ok" if "return" in r else str(r)
        except (OSError, json.JSONDecodeError, TimeoutError, ConnectionError) as e:
            return f"cont-error:{e}"

    def hmp_nmi(self, cpu: int, deadline: float) -> str:
        """ADR-110: HMP `nmi` on one vCPU (QMP inject-nmi has no cpu arg)."""
        if self.sock is None:
            return "no-socket"
        cmd = {"execute": "human-monitor-command",
               "arguments": {"command-line": "nmi", "cpu-index": cpu}}
        try:
            self.sock.sendall((json.dumps(cmd) + "\n").encode())
        except OSError as e:
            return f"send-error:{e}"
        while True:
            reply = self._read_json(deadline)
            if reply is None:
                return "timeout"
            if "event" in reply and "return" not in reply and "error" not in reply:
                continue
            break
        if "error" in reply:
            return "error:" + (reply["error"].get("desc") or "?")
        text = (reply.get("return") or "").strip()
        return f"error:{text}" if text else "ok"

    def inject_nmi(self, deadline: float) -> str:
        if self.sock is None:
            return "no-socket"
        try:
            self.sock.sendall(b'{"execute":"inject-nmi"}\n')
        except OSError as e:
            return f"send-error:{e}"
        reply = self._read_json(deadline)
        if reply is None:
            return "timeout"
        if "return" in reply:
            return "ok"
        err = reply.get("error") or {}
        desc = err.get("desc") or str(reply)
        return f"error:{desc}"

    def close(self) -> None:
        if self.sock is not None:
            try:
                self.sock.close()
            except OSError:
                pass
            self.sock = None


def main() -> int:
    if len(sys.argv) < 2:
        print("qemu-serial-inject: missing kernel ELF", file=sys.stderr)
        return 1
    elf = sys.argv[1]
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    img = prepare_fat16(root)
    # ADR-107: FAT32 image on a second read-only virtio-blk (listed first so
    # the FAT16 disk stays the guest's first-found blk).
    f32 = os.environ.get("CTOS_FAT32_IMAGE") or os.path.join(root, "target", "fat32.img")
    if not os.environ.get("CTOS_FAT32_IMAGE"):
        subprocess.check_call([os.path.join(root, "scripts", "mkfat32.sh"), f32])

    qmp_dir = tempfile.mkdtemp(prefix="ctos-qmp-")
    qmp_sock = os.path.join(qmp_dir, "qmp.sock")
    qmp = QmpClient(qmp_sock)

    qemu = os.environ.get("CTOS_QEMU", "qemu-system-aarch64")
    tcpin_open = free_port()
    tcpin_closed = free_port()
    while tcpin_closed == tcpin_open:
        tcpin_closed = free_port()
    tcpin_out: list[str] = []
    udpin_open = free_udp_port()
    udpin_closed = free_udp_port()
    while udpin_closed == udpin_open:
        udpin_closed = free_udp_port()
    udpin_out: list[str] = []
    udpin_thread: threading.Thread | None = None
    udpin3_out: list[str] = []
    udpin3_thread: threading.Thread | None = None
    telin_out: list = []
    telin_thread: threading.Thread | None = None
    telin_queue: "queue.Queue[bool | None] | None" = None
    telin_pos = 0
    # ADR-121 T4: script to send after the guest cue "tel: ready" (unset = off).
    telin_script = os.environ.get("CTOS_TEL_SCRIPT", "")
    tcpin_thread: threading.Thread | None = None
    cmd = [
        qemu,
        "-machine",
        "virt",
        # ADR-079: FEAT_PAN default; historical a57 was pan: absent.
        "-cpu",
        "cortex-a76",
        "-m",
        "128M",
        "-display",
        "none",
        "-serial",
        "stdio",
        "-semihosting",
        "-qmp",
        f"unix:{qmp_sock},server,nowait",
        "-drive",
        f"if=none,file={f32},format=raw,readonly=on,id=hd32",
        "-device",
        "virtio-blk-device,drive=hd32",
        "-drive",
        f"if=none,file={img},format=raw,cache=writethrough,id=hd0",
        "-device",
        "virtio-blk-device,drive=hd0",
        "-netdev",
        f"user,id=net0,guestfwd=tcp:10.0.2.4:7-cmd:{Path(__file__).resolve().parent / 'tcp-echo-stdio.sh'}"
        # ADR-109: inbound TCP. Host loopback only; 8080 listens, 8081 does not.
        f",hostfwd=tcp:127.0.0.1:{tcpin_open}-:8080,hostfwd=tcp:127.0.0.1:{tcpin_closed}-:8081"
        # ADR-121 T2: inbound UDP. Host loopback only; guest 9000 accepts, 9001 does not.
        f",hostfwd=udp:127.0.0.1:{udpin_open}-:9000,hostfwd=udp:127.0.0.1:{udpin_closed}-:9001",
        "-device",
        "virtio-net-device,netdev=net0",
        "-kernel",
        elf,
    ]
    # ADR-111 (N2): opt-in machine options and extra args (EL2 shim run:
    # `virt,virtualization=on` + `-device loader,file=<shim>,cpu-num=0`).
    # Absent (every existing smoke) keeps the exact argv above.
    machine = os.environ.get("CTOS_QEMU_MACHINE", "")
    if machine:
        cmd[2] = machine
    extra = os.environ.get("CTOS_QEMU_EXTRA", "")
    if extra:
        cmd[1:1] = shlex.split(extra)
    # ADR-104 (S4): opt-in core count for the SMP probe runs. Absent (the
    # default smoke) keeps QEMU's single core, exactly as before.
    smp = os.environ.get("CTOS_QEMU_SMP", "")
    if smp:
        if not smp.isdigit():
            print("qemu-serial-inject: CTOS_QEMU_SMP must be a number", file=sys.stderr)
            return 1
        cmd[1:1] = ["-smp", smp]
    # ADR-104: optional early stop once this serial text appears (opt-in).
    # ADR-114 R3c: several cues may be given, separated by "||" (any one
    # stops the run). A single cue behaves as before.
    stop_at = [c for c in os.environ.get("CTOS_QEMU_STOP_AT", "").encode().split(b"||") if c]
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    assert proc.stdin is not None
    assert proc.stdout is not None
    fd = proc.stdout.fileno()
    os.set_blocking(fd, False)

    deadline = time.monotonic() + TIMEOUT
    buf = bytearray()
    injected = False
    stopped_at_cue = False
    serror_armed = False
    serror_standing_seen = False
    serror_injected = False
    cpu1_env = os.environ.get("CTOS_QEMU_NMI_CPU1", "")
    cpu1_nmi = int(cpu1_env) if cpu1_env.strip() else None
    cpu1_injected = False
    standing_count_at_arm = 0
    qmp_ready = False
    qmp_result = "not-attempted"

    # Connect QMP early (server,nowait) while guest boots.
    if qmp.connect(min(deadline, time.monotonic() + 2.0)):
        if qmp.handshake(min(deadline, time.monotonic() + 2.0)):
            qmp_ready = True
        else:
            qmp_result = "handshake-failed"
            qmp.close()
    else:
        qmp_result = "connect-failed"

    while time.monotonic() < deadline:
        timeout_left = deadline - time.monotonic()
        if timeout_left <= 0:
            break
        ready, _, _ = select.select([fd], [], [], min(0.05, timeout_left))
        if ready:
            chunk = os.read(fd, 4096)
            if chunk:
                sys.stdout.buffer.write(chunk)
                sys.stdout.buffer.flush()
                buf += chunk
                if stop_at and any(c in buf for c in stop_at):
                    stopped_at_cue = True
                    break
                if tcpin_thread is None and TCPIN_CUE in buf:
                    tcpin_thread = threading.Thread(
                        target=tcpin_client,
                        args=(tcpin_open, tcpin_closed, tcpin_out),
                        daemon=True,
                    )
                    tcpin_thread.start()
                if udpin3_thread is None and UDPIN3_CUE in buf:
                    udpin3_thread = threading.Thread(
                        target=udpin3_client,
                        args=(udpin_open, udpin_closed, udpin3_out),
                        daemon=True,
                    )
                    udpin3_thread.start()
                if telin_script and TELIN_REPEAT:
                    while True:
                        idx = buf.find(TELIN_CUE, telin_pos)
                        if idx < 0:
                            break
                        telin_pos = idx + len(TELIN_CUE)
                        if telin_queue is None:
                            telin_queue = queue.Queue()
                            telin_thread = threading.Thread(
                                target=telin_repeat_worker,
                                args=(udpin_open, telin_script, telin_queue, telin_out),
                                daemon=True,
                            )
                            telin_thread.start()
                        telin_queue.put(True)
                elif telin_script and telin_thread is None and TELIN_CUE in buf:
                    telin_thread = threading.Thread(
                        target=telin_client,
                        args=(udpin_open, telin_script, telin_out),
                        daemon=True,
                    )
                    telin_thread.start()
                if udpin_thread is None and UDPIN_CUE in buf:
                    udpin_thread = threading.Thread(
                        target=udpin_client,
                        args=(udpin_open, udpin_closed, udpin_out),
                        daemon=True,
                    )
                    udpin_thread.start()
                if not injected and HELLO in buf:
                    proc.stdin.write(INJECT)
                    proc.stdin.flush()
                    injected = True
                if not serror_armed and SERROR_ARM in buf:
                    serror_armed = True
                    standing_count_at_arm = buf.count(b"el0: standing")
                    # ADR-083: inject as soon as the arm cue is seen so SError
                    # is pending before/while ERET to EL0 with A clear. Waiting
                    # only for `el0: standing` was too late on a short TCG spin.
                    if qmp_ready and not serror_injected:
                        time.sleep(SERROR_INJECT_DELAY)
                        # Pause guest so TCG cannot race past the A-clear window.
                        stop_r = qmp.stop(deadline)
                        qmp_result = qmp.inject_nmi(deadline)
                        cont_r = qmp.cont(deadline)
                        serror_injected = True
                        msg = (
                            f"qemu-serial-inject: qmp stop=>{stop_r} "
                            f"inject-nmi=>{qmp_result} cont=>{cont_r}"
                            f" (ADR-083 pin / ADR-045 EXPECT; park if not taken)\n"
                        )
                        sys.stdout.buffer.write(msg.encode())
                        sys.stdout.buffer.flush()
                # ADR-110 (N1): cpu1 arm cue -> HMP `nmi` on CTOS_QEMU_NMI_CPU1.
                if (cpu1_nmi is not None and not cpu1_injected
                        and CPU1_SERROR_ARM in buf and qmp_ready):
                    time.sleep(SERROR_INJECT_DELAY)
                    stop_r = qmp.stop(deadline)
                    nmi_r = qmp.hmp_nmi(cpu1_nmi, deadline)
                    cont_r = qmp.cont(deadline)
                    cpu1_injected = True
                    sys.stdout.buffer.write(
                        f"qemu-serial-inject: cpu1-arm qmp stop=>{stop_r} "
                        f"nmi(cpu-index={cpu1_nmi})=>{nmi_r} cont=>{cont_r}\n".encode())
                    sys.stdout.buffer.flush()
                if (
                    serror_armed
                    and buf.count(b"el0: standing") > standing_count_at_arm
                ):
                    serror_standing_seen = True
            elif proc.poll() is not None:
                break
        if proc.poll() is not None:
            rest = os.read(fd, 4096)
            if rest:
                sys.stdout.buffer.write(rest)
                sys.stdout.buffer.flush()
            break

    # Harness lines below must start on a fresh line: a CTOS_QEMU_STOP_AT cue
    # can stop the run before the guest's trailing newline arrives, and the
    # smoke checks match cue lines exactly (grep -x).
    if buf and not buf.endswith(b"\n"):
        sys.stdout.buffer.write(b"\n")
        sys.stdout.buffer.flush()
        buf += b"\n"

    # A CTOS_QEMU_STOP_AT run must end at the cue: kill and reap QEMU before
    # waiting for the host sender threads, or the guest keeps running (and,
    # on a kept image, keeps writing) while the paced UDP sender finishes.
    killed_at_cue = False
    if stopped_at_cue and proc.poll() is None:
        proc.kill()
        try:
            proc.wait(timeout=1)
        except subprocess.TimeoutExpired:
            proc.terminate()
        killed_at_cue = True

    if tcpin_thread is not None:
        tcpin_thread.join(timeout=2)
        for line in tcpin_out:
            sys.stdout.buffer.write((line + "\n").encode())
        if not tcpin_out:
            sys.stdout.buffer.write(b"hostfwd-client: not finished\n")
        sys.stdout.buffer.flush()

    if udpin_thread is not None:
        udpin_thread.join(timeout=5)
        for line in udpin_out:
            sys.stdout.buffer.write((line + "\n").encode())
        if not udpin_out:
            sys.stdout.buffer.write(b"udp-in-client: not finished\n")
        sys.stdout.buffer.flush()

    if udpin3_thread is not None:
        udpin3_thread.join(timeout=5)
        for line in udpin3_out:
            sys.stdout.buffer.write((line + "\n").encode())
        if not udpin3_out:
            sys.stdout.buffer.write(b"udp-in3-client: not finished\n")
        sys.stdout.buffer.flush()

    if telin_queue is not None:
        telin_queue.put(None)
    if telin_thread is not None:
        # Reached only after QEMU was killed at a stop cue (#226) or exited.
        telin_thread.join(timeout=5)
        for line in telin_out:
            sys.stdout.buffer.write((line + "\n").encode())
        if not telin_out:
            sys.stdout.buffer.write(b"tel-client: not finished\n")
        sys.stdout.buffer.flush()

    if serror_armed and not serror_injected:
        note = (
            f"qemu-serial-inject: serror-arm seen but qmp not injected "
            f"(ready={qmp_ready}, standing_after={serror_standing_seen}, "
            f"result={qmp_result})\n"
        )
        sys.stdout.buffer.write(note.encode())
        sys.stdout.buffer.flush()

    qmp.close()
    try:
        os.unlink(qmp_sock)
    except OSError:
        pass
    try:
        os.rmdir(qmp_dir)
    except OSError:
        pass

    if proc.poll() is None:
        proc.kill()
        try:
            proc.wait(timeout=1)
        except subprocess.TimeoutExpired:
            proc.terminate()
        rest = b""
        try:
            rest = os.read(fd, 4096)
        except OSError:
            rest = b""
        if rest:
            sys.stdout.buffer.write(rest)
            sys.stdout.buffer.flush()
        return 124
    if killed_at_cue:
        rest = b""
        try:
            rest = os.read(fd, 4096)
        except OSError:
            rest = b""
        if rest:
            sys.stdout.buffer.write(rest)
            sys.stdout.buffer.flush()
        return 124
    return proc.returncode if proc.returncode is not None else 1


if __name__ == "__main__":
    sys.exit(main())
