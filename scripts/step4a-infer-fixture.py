#!/usr/bin/env python3
"""Generate and verify deterministic Step 4a bare-metal inference fixtures.

Pure Python 3 stdlib (zero external dependencies) so CI and Docker can run it
offline. Produces:
  1. tests/fixtures/step4a/tiny_lm_q8_0.gguf  (~11 KiB, Q8_0 GGUF v3 Llama)
  2. tests/fixtures/step4a/tiny_lm_q4_0.gguf  (~7 KiB,  Q4_0 GGUF v3 Llama)
     Both fit inside ctos's 64 KiB TTBR1 kernel heap (total budget ~15 KiB)
     and exercise vendored engine-core (no_std + alloc, softfloat, -neon).
  3. tests/fixtures/step4a/inferin            (1,954 B, CTIN v1 int8/int32 MLP
                                               64 -> 16 -> 10 + 10 8x8 digits)
  4. tests/fixtures/step4a/inferout           (golden EL0 integer output)

Usage:
  python3 scripts/step4a-infer-fixture.py --write
  python3 scripts/step4a-infer-fixture.py --check [path/to/inferout]
"""

from __future__ import annotations

import argparse
import math
import struct
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FIX = ROOT / "tests" / "fixtures" / "step4a"

# ---------------------------------------------------------------------------
# Part 1: Tiny deterministic GGUF v3 Q8_0 / Q4_0 Llama fixtures (engine-core)
# ---------------------------------------------------------------------------

GGUF_MAGIC = b"GGUF"
GGUF_VERSION = 3
GGUF_ALIGN = 32
GGUF_TYPE_UINT32 = 4
GGUF_TYPE_FLOAT32 = 6
GGUF_TYPE_STRING = 8
GGUF_TYPE_ARRAY = 9

GGML_TYPE_F32 = 0
GGML_TYPE_Q4_0 = 2
GGML_TYPE_Q8_0 = 8


class Lcg:
    """Deterministic 64-bit LCG (zero external deps, identical across platforms)."""

    def __init__(self, seed: int) -> None:
        self.state = seed & 0xFFFF_FFFF_FFFF_FFFF

    def next_u32(self) -> int:
        self.state = (self.state * 6364136223846793005 + 1442695040888963407) & 0xFFFF_FFFF_FFFF_FFFF
        return (self.state >> 32) & 0xFFFF_FFFF

    def uniform(self, lo: float, hi: float) -> float:
        return lo + (self.next_u32() / 4294967296.0) * (hi - lo)


def pack_str(s: str) -> bytes:
    b = s.encode("utf-8")
    return struct.pack("<Q", len(b)) + b


def pack_kv_u32(k: str, v: int) -> bytes:
    return pack_str(k) + struct.pack("<II", GGUF_TYPE_UINT32, v)


def pack_kv_f32(k: str, v: float) -> bytes:
    return pack_str(k) + struct.pack("<If", GGUF_TYPE_FLOAT32, v)


def pack_kv_str(k: str, v: str) -> bytes:
    return pack_str(k) + struct.pack("<I", GGUF_TYPE_STRING) + pack_str(v)


def pack_kv_str_arr(k: str, items: list[str]) -> bytes:
    out = bytearray(pack_str(k))
    out += struct.pack("<IIQ", GGUF_TYPE_ARRAY, GGUF_TYPE_STRING, len(items))
    for item in items:
        out += pack_str(item)
    return bytes(out)


def align_up(off: int, align: int) -> int:
    rem = off % align
    return off if rem == 0 else off + (align - rem)


def f16_roundtrip(val: float) -> tuple[bytes, float]:
    b = struct.pack("<e", val)
    return b, struct.unpack("<e", b)[0]


def quantize_q8_0(vals: list[float]) -> bytes:
    assert len(vals) % 32 == 0
    out = bytearray()
    for i in range(0, len(vals), 32):
        blk = vals[i : i + 32]
        amax = max(abs(x) for x in blk)
        d_bytes, d = f16_roundtrip(amax / 127.0)
        inv = (1.0 / d) if d != 0.0 else 0.0
        out += d_bytes
        for x in blk:
            q = max(-127, min(127, int(round(x * inv))))
            out += struct.pack("<b", q)
    return bytes(out)


def quantize_q4_0(vals: list[float]) -> bytes:
    assert len(vals) % 32 == 0
    out = bytearray()
    for i in range(0, len(vals), 32):
        blk = vals[i : i + 32]
        idx = max(range(32), key=lambda j: abs(blk[j]))
        signed_max = blk[idx]
        d_bytes, d = f16_roundtrip(signed_max / -8.0)
        inv = (1.0 / d) if d != 0.0 else 0.0
        qs = [max(0, min(15, int(math.trunc(x * inv + 8.5)))) for x in blk]
        out += d_bytes
        for j in range(16):
            out.append((qs[j] & 0x0F) | ((qs[j + 16] & 0x0F) << 4))
    return bytes(out)


def pack_f32(vals: list[float]) -> bytes:
    return struct.pack(f"<{len(vals)}f", *vals)


def build_tiny_gguf(quant_type: int) -> bytes:
    rng = Lcg(20261225)
    vocab = [
        "<unk>", "<bos>", "<eos>",
        "ctos", " rust", " infer", " ok", " bare",
        " metal", " arm64", " qemu", " tiny", " lm", " step", " 4a", "\n",
    ]
    vocab_size = len(vocab)  # 16
    dim = 32
    n_layers = 1
    n_heads = 2
    n_kv_heads = 2
    kv_dim = dim
    hidden_dim = 32
    ctx_len = 16
    rms_eps = 1e-5
    rope_base = 10000.0

    def rand_vec(n: int, scale: float) -> list[float]:
        return [rng.uniform(-scale, scale) for _ in range(n)]

    def rand_norm(n: int) -> list[float]:
        return [1.0 + rng.uniform(-0.08, 0.08) for _ in range(n)]

    def encode_2d(vals: list[float]) -> tuple[int, bytes]:
        if quant_type == GGML_TYPE_Q8_0:
            return GGML_TYPE_Q8_0, quantize_q8_0(vals)
        if quant_type == GGML_TYPE_Q4_0:
            return GGML_TYPE_Q4_0, quantize_q4_0(vals)
        return GGML_TYPE_F32, pack_f32(vals)

    tensors: list[tuple[str, tuple[int, ...], int, bytes]] = []
    # token_embd kept in F32 (or quantized — F32 is 2,048 B and exercises mixed F32+quant)
    tensors.append(("token_embd.weight", (dim, vocab_size), GGML_TYPE_F32, pack_f32(rand_vec(vocab_size * dim, 0.25))))
    for i in range(n_layers):
        tensors.append((f"blk.{i}.attn_norm.weight", (dim,), GGML_TYPE_F32, pack_f32(rand_norm(dim))))
        for name, out_d, in_d in [
            (f"blk.{i}.attn_q.weight", dim, dim),
            (f"blk.{i}.attn_k.weight", kv_dim, dim),
            (f"blk.{i}.attn_v.weight", kv_dim, dim),
            (f"blk.{i}.attn_output.weight", dim, dim),
        ]:
            t, b = encode_2d(rand_vec(out_d * in_d, 0.20))
            tensors.append((name, (in_d, out_d), t, b))
        tensors.append((f"blk.{i}.ffn_norm.weight", (dim,), GGML_TYPE_F32, pack_f32(rand_norm(dim))))
        for name, out_d, in_d in [
            (f"blk.{i}.ffn_gate.weight", hidden_dim, dim),
            (f"blk.{i}.ffn_up.weight", hidden_dim, dim),
            (f"blk.{i}.ffn_down.weight", dim, hidden_dim),
        ]:
            t, b = encode_2d(rand_vec(out_d * in_d, 0.20))
            tensors.append((name, (in_d, out_d), t, b))
    tensors.append(("output_norm.weight", (dim,), GGML_TYPE_F32, pack_f32(rand_norm(dim))))
    t, b = encode_2d(rand_vec(vocab_size * dim, 0.25))
    tensors.append(("output.weight", (dim, vocab_size), t, b))

    kvs = [
        pack_kv_str("general.architecture", "llama"),
        pack_kv_str("general.name", "ctos-step4a-tiny-lm"),
        pack_kv_u32("llama.context_length", ctx_len),
        pack_kv_u32("llama.embedding_length", dim),
        pack_kv_u32("llama.block_count", n_layers),
        pack_kv_u32("llama.feed_forward_length", hidden_dim),
        pack_kv_u32("llama.attention.head_count", n_heads),
        pack_kv_u32("llama.attention.head_count_kv", n_kv_heads),
        pack_kv_f32("llama.attention.layer_norm_rms_epsilon", rms_eps),
        pack_kv_f32("llama.rope.freq_base", rope_base),
        pack_kv_u32("llama.rope.dimension_count", dim // n_heads),
        pack_kv_str("tokenizer.ggml.model", "llama"),
        pack_kv_str_arr("tokenizer.ggml.tokens", vocab),
        pack_kv_u32("tokenizer.ggml.bos_token_id", 1),
        pack_kv_u32("tokenizer.ggml.eos_token_id", 2),
        pack_kv_u32("tokenizer.ggml.unknown_token_id", 0),
    ]

    hdr = bytearray()
    hdr += GGUF_MAGIC
    hdr += struct.pack("<IQQ", GGUF_VERSION, len(tensors), len(kvs))
    for kv in kvs:
        hdr += kv

    data = bytearray()
    for name, dims, gtype, payload in tensors:
        off = align_up(len(data), GGUF_ALIGN)
        if off > len(data):
            data += b"\x00" * (off - len(data))
        hdr += pack_str(name)
        hdr += struct.pack("<I", len(dims))
        for d in dims:
            hdr += struct.pack("<Q", d)
        hdr += struct.pack("<IQ", gtype, off)
        data += payload

    data_start = align_up(len(hdr), GGUF_ALIGN)
    if data_start > len(hdr):
        hdr += b"\x00" * (data_start - len(hdr))
    return bytes(hdr) + bytes(data)


# ---------------------------------------------------------------------------
# Part 2: Compact CTIN v1 integer-quantized 8x8 digit model for EL0 /inferapp
# ---------------------------------------------------------------------------

DIGIT_TEMPLATES: list[list[str]] = [
    [
        "..####..",
        ".##..##.",
        ".##..##.",
        ".##..##.",
        ".##..##.",
        ".##..##.",
        ".##..##.",
        "..####..",
    ],
    [
        "...##...",
        "..###...",
        "...##...",
        "...##...",
        "...##...",
        "...##...",
        "...##...",
        ".######.",
    ],
    [
        ".#####..",
        "##...##.",
        ".....##.",
        "....##..",
        "...##...",
        "..##....",
        ".##.....",
        "#######.",
    ],
    [
        ".#####..",
        "##...##.",
        ".....##.",
        "..####..",
        ".....##.",
        ".....##.",
        "##...##.",
        ".#####..",
    ],
    [
        "....##..",
        "...###..",
        "..####..",
        ".##.##..",
        "##..##..",
        "#######.",
        "....##..",
        "....##..",
    ],
    [
        "#######.",
        "##......",
        "######..",
        ".....##.",
        ".....##.",
        ".....##.",
        "##...##.",
        ".#####..",
    ],
    [
        "..####..",
        ".##.....",
        "##......",
        "######..",
        "##...##.",
        "##...##.",
        "##...##.",
        ".#####..",
    ],
    [
        "#######.",
        ".....##.",
        "....##..",
        "...##...",
        "..##....",
        "..##....",
        "..##....",
        "..##....",
    ],
    [
        ".#####..",
        "##...##.",
        "##...##.",
        ".#####..",
        "##...##.",
        "##...##.",
        "##...##.",
        ".#####..",
    ],
    [
        ".#####..",
        "##...##.",
        "##...##.",
        ".######.",
        ".....##.",
        "....##..",
        "...##...",
        ".####...",
    ],
]


def template_to_i8(rows: list[str]) -> list[int]:
    out: list[int] = []
    for r in rows:
        for ch in r:
            out.append(64 if ch == "#" else -16)
    assert len(out) == 64
    return out


def build_ctin_v1() -> tuple[bytes, bytes]:
    """Build deterministic CTIN v1 (64 -> 16 -> 10 i8/i32 MLP + 10 test digits).

    Hidden units 0..9 act as matched filters for digits 0..9 (centered template
    weights), and hidden units 10..15 act as complementary stroke detectors so
    both layers perform real non-trivial ReLU + linear projection in i32.
    """
    n_in, n_hid, n_out, n_samples = 64, 16, 10, 10
    samples = [template_to_i8(t) for t in DIGIT_TEMPLATES]

    w1: list[int] = []
    b1: list[int] = []
    for h in range(n_hid):
        if h < 10:
            # Template-matched signed weights in [-48, +64]
            row = [64 if px > 0 else -48 for px in samples[h]]
            bias = -512
        else:
            # Regional stroke detectors (top/mid/bot/left/right/center)
            row = []
            for y in range(8):
                for x in range(8):
                    if h == 10:
                        w = 32 if y < 3 else -16
                    elif h == 11:
                        w = 32 if 3 <= y <= 4 else -16
                    elif h == 12:
                        w = 32 if y >= 5 else -16
                    elif h == 13:
                        w = 32 if x < 4 else -16
                    elif h == 14:
                        w = 32 if x >= 4 else -16
                    else:
                        w = 40 if (2 <= x <= 5 and 2 <= y <= 5) else -16
                    row.append(w)
            bias = -256
        w1.extend(row)
        b1.append(bias)

    w2: list[int] = []
    b2: list[int] = []
    for o in range(n_out):
        row = []
        for h in range(n_hid):
            if h < 10:
                row.append(64 if h == o else -16)
            else:
                # Small deterministic coupling from stroke detectors
                row.append(8 if ((o + h) % 2 == 0) else -4)
        w2.extend(row)
        b2.append(0)

    buf = bytearray()
    buf += b"CTIN"
    buf += struct.pack("<HHHHHH", 1, n_in, n_hid, n_out, n_samples, 0)
    buf += struct.pack(f"<{len(w1)}b", *w1)
    buf += struct.pack(f"<{len(b1)}i", *b1)
    buf += struct.pack(f"<{len(w2)}b", *w2)
    buf += struct.pack(f"<{len(b2)}i", *b2)
    for label, px in enumerate(samples):
        buf.append(label)
        buf += struct.pack("<64b", *px)

    golden = run_ctin_reference(bytes(buf))
    return bytes(buf), golden


def run_ctin_reference(data: bytes) -> bytes:
    """Exact integer reference matching user/infer-libctos/src/main.rs."""
    assert data[:4] == b"CTIN"
    ver, n_in, n_hid, n_out, n_samples, _ = struct.unpack_from("<HHHHHH", data, 4)
    assert (ver, n_in, n_hid, n_out, n_samples) == (1, 64, 16, 10, 10)
    off = 16
    w1 = struct.unpack_from(f"<{n_hid * n_in}b", data, off)
    off += n_hid * n_in
    b1 = struct.unpack_from(f"<{n_hid}i", data, off)
    off += n_hid * 4
    w2 = struct.unpack_from(f"<{n_out * n_hid}b", data, off)
    off += n_out * n_hid
    b2 = struct.unpack_from(f"<{n_out}i", data, off)
    off += n_out * 4

    lines: list[str] = []
    matched = 0
    for s in range(n_samples):
        label = data[off]
        off += 1
        x = struct.unpack_from(f"<{n_in}b", data, off)
        off += n_in

        hid = [0] * n_hid
        for h in range(n_hid):
            acc = b1[h]
            base = h * n_in
            for i in range(n_in):
                acc += w1[base + i] * x[i]
            hid[h] = (acc >> 6) if acc > 0 else 0

        best_idx = 0
        best_score = -(1 << 30)
        for o in range(n_out):
            acc = b2[o]
            base = o * n_hid
            for h in range(n_hid):
                acc += w2[base + h] * hid[h]
            if o == 0 or acc > best_score:
                best_score = acc
                best_idx = o

        if best_idx == label:
            matched += 1
        lines.append(f"{s},{best_idx},{label},{best_score}\n")
    lines.append(f"ok={n_samples} matched={matched}\n")
    return "".join(lines).encode("ascii")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--write", action="store_true", help="Write fixtures under tests/fixtures/step4a/")
    ap.add_argument("--check", nargs="?", const=str(FIX / "inferout"), help="Check inferout against reference")
    args = ap.parse_args()

    if args.write:
        FIX.mkdir(parents=True, exist_ok=True)
        q8 = build_tiny_gguf(GGML_TYPE_Q8_0)
        q4 = build_tiny_gguf(GGML_TYPE_Q4_0)
        inferin, inferout = build_ctin_v1()
        (FIX / "tiny_lm_q8_0.gguf").write_bytes(q8)
        (FIX / "tiny_lm_q4_0.gguf").write_bytes(q4)
        (FIX / "inferin").write_bytes(inferin)
        (FIX / "inferout").write_bytes(inferout)
        print(f"step4a-fixture: wrote tiny_lm_q8_0.gguf ({len(q8)} B), tiny_lm_q4_0.gguf ({len(q4)} B), inferin ({len(inferin)} B), inferout ({len(inferout)} B)")
        print(inferout.decode("ascii"), end="")
        return 0

    if args.check:
        inferin = (FIX / "inferin").read_bytes()
        expected = run_ctin_reference(inferin)
        actual = Path(args.check).read_bytes()
        if actual != expected:
            print(f"step4a-fixture: FAIL {args.check} mismatch (got {len(actual)} B, want {len(expected)} B)", file=sys.stderr)
            return 1
        print(f"step4a-fixture: ok {args.check} matches reference ({len(actual)} B)")
        return 0

    ap.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
