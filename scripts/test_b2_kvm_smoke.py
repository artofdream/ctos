"""Self-test for b2-kvm-smoke.py's fail-closed verdict (ADR-112 B3 rows N, D, E).

Synthetic guest text only; no QEMU, no KVM. Standard library only; runs under
`python3 scripts/test_b2_kvm_smoke.py` or pytest. A pass here says the parser is
fail-closed. It says nothing about what real KVM delivers."""

import importlib.util
import os
import subprocess
import sys
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "b2-kvm-smoke.py"
spec = importlib.util.spec_from_file_location("b2_kvm_smoke", SCRIPT)
smoke = importlib.util.module_from_spec(spec)
sys.modules["b2_kvm_smoke"] = smoke
spec.loader.exec_module(smoke)

BOOT = b"b2: e0 entry\nb2: boot (ADR-085 KVM SError profile)\nel0: serror-arm\n"
TAKEN = BOOT + b"el0: serror\nb2: taken\nb2: esr=0xbf0000c7\nb2: done\n"
PARK = BOOT + b"el0: serror-park\nb2: not taken\nb2: done\n"
E = "0xbf0000c7"


def ev(text, injected=True, ok=True, no_inject=False, expect=""):
    return smoke.evaluate(text, injected, ok, no_inject, expect, "kvm")


class Rows(unittest.TestCase):
    def test_row_e_exact_match_passes(self):
        rc, msg = ev(TAKEN, expect=E)
        self.assertEqual(rc, 0, msg)
        self.assertIn("PASS taken lower-EL SError observed under accel=kvm", msg)
        self.assertIn("esr=0xbf0000c7 match=exact", msg)

    def test_row_e_wrong_value_fails(self):
        rc, msg = ev(TAKEN, expect="0xbf0000c8")
        self.assertEqual(rc, 1)
        self.assertIn("esr-mismatch", msg)

    def test_row_e_default_esr_fails(self):
        # The syndrome was dropped (has_esr ignored): KVM default ISS only.
        rc, msg = ev(TAKEN.replace(b"0xbf0000c7", b"0xbf000000"), expect=E)
        self.assertEqual(rc, 1)
        self.assertIn("esr-mismatch", msg)

    def test_row_e_missing_esr_line_fails(self):
        rc, msg = ev(TAKEN.replace(b"b2: esr=0xbf0000c7\n", b""), expect=E)
        self.assertEqual(rc, 1)
        self.assertIn("observed=none", msg)

    def test_row_e_two_esr_lines_fail(self):
        rc, _ = ev(TAKEN.replace(b"b2: done", b"b2: esr=0xbf0000c7\nb2: done"), expect=E)
        self.assertEqual(rc, 1)

    def test_row_e_prefix_is_not_a_match(self):
        rc, _ = ev(TAKEN.replace(b"0xbf0000c7", b"0xbf0000c71"), expect=E)
        self.assertEqual(rc, 1)

    def test_upper_case_line_is_not_a_match(self):
        rc, _ = ev(TAKEN.replace(b"0xbf0000c7", b"0xBF0000C7"), expect=E)
        self.assertEqual(rc, 1)

    def test_row_d_default_esr(self):
        rc, msg = ev(TAKEN.replace(b"0xbf0000c7", b"0xbf000000"), expect="0xbf000000")
        self.assertEqual(rc, 0, msg)

    def test_inject_error_fails(self):
        # Patch 0003 refuses (no KVM_CAP_ARM_INJECT_SERROR_ESR): never a pass.
        rc, msg = ev(PARK, ok=False, expect=E)
        self.assertEqual(rc, 1)
        self.assertIn("inject-error", msg)

    def test_taken_plus_park_fails(self):
        rc, _ = ev(TAKEN.replace(b"b2: done", b"el0: serror-park\nb2: done"), expect=E)
        self.assertEqual(rc, 1)

    def test_armed_only_marker_is_not_taken(self):
        rc, _ = ev(BOOT + b"b2: taken\nb2: esr=0xbf0000c7\n", expect=E)
        self.assertEqual(rc, 1)

    def test_legacy_no_expect_still_passes(self):
        rc, msg = ev(TAKEN)
        self.assertEqual(rc, 0, msg)

    def test_absence_fails(self):
        rc, _ = ev(BOOT)
        self.assertEqual(rc, 1)


class RowN(unittest.TestCase):
    def test_row_n_park_passes(self):
        rc, msg = ev(PARK, injected=False, ok=False, no_inject=True)
        self.assertEqual(rc, 0, msg)
        self.assertIn("PASS no-inject row parked", msg)

    def test_row_n_taken_fails(self):
        rc, _ = ev(TAKEN, injected=False, ok=False, no_inject=True)
        self.assertEqual(rc, 1)

    def test_row_n_inject_sent_fails(self):
        rc, _ = ev(PARK, injected=True, ok=True, no_inject=True)
        self.assertEqual(rc, 1)

    def test_row_n_needs_done(self):
        rc, _ = ev(PARK.replace(b"b2: done\n", b""), injected=False, ok=False, no_inject=True)
        self.assertEqual(rc, 1)

    def test_row_n_half_park_fails(self):
        rc, _ = ev(BOOT + b"el0: serror-park\nb2: done\n", injected=False, ok=False, no_inject=True)
        self.assertEqual(rc, 1)

    def test_row_n_esr_line_fails(self):
        rc, _ = ev(PARK.replace(b"b2: done", b"b2: esr=0xbf000000\nb2: done"),
                   injected=False, ok=False, no_inject=True)
        self.assertEqual(rc, 1)


class GicOverride(unittest.TestCase):
    def test_default_gic_is_3(self):
        self.assertEqual(smoke.resolve_gic(None), "3")
        cmd = smoke.build_qemu_cmd("/tmp/ctos.elf", "/tmp/qmp.sock", accel="kvm", gic=None)
        idx = cmd.index("-machine")
        self.assertEqual(cmd[idx + 1], "virt,gic-version=3")

    def test_gic_explicit_values(self):
        for val in ("3", "2", "host"):
            with self.subTest(gic=val):
                self.assertEqual(smoke.resolve_gic(val), val)
                cmd = smoke.build_qemu_cmd("/tmp/ctos.elf", "/tmp/qmp.sock", accel="kvm", gic=val)
                idx = cmd.index("-machine")
                self.assertEqual(cmd[idx + 1], f"virt,gic-version={val}")

    def test_invalid_gic_raises(self):
        for bad in ("", "4", "v2", "auto", "HOST", "3,secure=on"):
            with self.subTest(gic=bad):
                with self.assertRaises(ValueError):
                    smoke.resolve_gic(bad)
                with self.assertRaises(ValueError):
                    smoke.build_qemu_cmd("/tmp/ctos.elf", "/tmp/qmp.sock", accel="kvm", gic=bad)

    def test_cli_invalid_gic_exits_2(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith("CTOS_B2_")}
        env["CTOS_B2_GIC"] = "4"
        res = subprocess.run(
            [sys.executable, str(SCRIPT), "/tmp/nonexistent.elf"],
            env=env,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(res.returncode, 2, res.stdout + res.stderr)
        self.assertIn("FAIL CTOS_B2_GIC must be one of 3, 2, host", res.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=1)
