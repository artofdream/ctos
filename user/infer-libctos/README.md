# infer-libctos (Step 4a EL0 integer digit inference app)

Freestanding AArch64 EL0 application linked against `libctos`. Runs strictly
inside the unchanged `ctos` 3-page sandbox (ADR-097 / ADR-114 R4b):

- 1 read-only page (`0x8000_0000`, ELF headers + `.rodata`)
- 1 execute-only text page (`0x8000_2000`, `.text`)
- 1 user stack page (`0x8000_7000`, 4 KiB)
- 0 writable `.data` / `.bss` pages, 0 heap, pure integer arithmetic

Reads FAT `/inferin` (CTIN v1: 64->16->10 `i8`/`i32` MLP + 10 8x8 digit
samples, 1,954 B) in 512 B `fs_read` chunks, computes the two-layer integer
forward pass on the EL0 stack, writes `/infertmp`, calls `fs_sync`, and
renames over `/inferout` (ADR-114 R2d). Prints:

`infer: ok samples=10 matched=10 ticks=<n>`
