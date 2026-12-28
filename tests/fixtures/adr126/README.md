# ADR-126 Fixture: `stories260K` (Q4_0, 2D-normalized)

- **File:** `stories260K-q4_0-2d.gguf`
- **Size:** 277,024 bytes (0.000258 GiB)
- **SHA-256:** `fd93abd9957992763c863e7e3f30934baf1e7a2e31b6c911a720cd109daed40d`
- **Architecture:** Llama (5 layers, dim 64, FFN 172, 8 heads / 4 KV heads, vocab 512, context 2048, RoPE dim 8)
- **Tensor types:** 31 Q4_0, 1 Q8_0 (`output.weight`), 11 F32 (norms), 5 F16 (`ffn_down`, row length 172 not divisible by 32)

## Provenance

1. **Upstream trained weights:** `stories260K` from [`karpathy/tinyllamas`](https://huggingface.co/karpathy/tinyllamas) (trained on TinyStories for [`karpathy/llama2.c`](https://github.com/karpathy/llama2.c)).
2. **Source F32 GGUF:** [`ggml-org/test-model-stories260K`](https://huggingface.co/ggml-org/test-model-stories260K) `stories260K-f32.gguf`
   - Size: 1,185,376 bytes
   - SHA-256: `270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d`
3. **Quantization:** `llama-quantize` (`llama.cpp` `b13721`, MIT) to `Q4_0`:
   - Raw output `stories260K-q4_0.gguf`: 277,888 bytes
   - SHA-256: `8730d51dda4bae8f4215e7f7b6ad44f9c4a9b107a583b899df2ea0c876b196f2`
4. **Dimension normalization:** `llama-quantize b13721` writes 4D tensor shapes (`[a, b, 1, 1]` and `[a, 1, 1, 1]`), whereas vendored `engine-core` requires exact 2D `[cols, rows]` for matrices and 1D `[len]` for norms. Trailing unit dimensions were stripped from the GGUF tensor-info table while keeping the aligned tensor data section and tensor offsets byte-for-byte identical, reducing the header by 864 bytes (277,888 B -> 277,024 B).

## License

MIT License (from `karpathy/tinyllamas` `README.md` `license: mit` and `karpathy/llama2.c` `LICENSE`):

```text
MIT License

Copyright (c) 2023 Andrej

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
