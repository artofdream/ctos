# SVC syscall ABI (Track A / A1 / ADR-021)

**ABI + CRT + loader + standing-task + memfs + FAT16 + slot first-cut miles.** Sample **rebuild recipes** are A8 (docs). A9 is two artifacts + FAT `/hello` ([ADR-030](../03-adr/ADR-030-os-app-slots.md)) plus leftover cross-update / FAT-only hello ([ADR-032](../03-adr/ADR-032-track-a-leftovers.md)). Product “app hosting is done” is **Verified** under [ADR-048](../03-adr/ADR-048-app-hosting-claim-criteria.md) / [ADR-052](../03-adr/ADR-052-sponsor-accept-app-hosting.md) (freestanding slots). Not Linux. Not POSIX.

Kernel contract: [ADR-021](../03-adr/ADR-021-svc-syscall-abi.md). CRT / `libctos`: [ADR-022](../03-adr/ADR-022-libctos-crt.md). Guest loader: [ADR-023](../03-adr/ADR-023-elf-pt-load-loader.md). Standing-as-normal: [ADR-024](../03-adr/ADR-024-standing-el0-normal.md). Thin VFS + memfs: [ADR-027](../03-adr/ADR-027-thin-vfs-memfs.md). virtio-blk + FAT16: [ADR-028](../03-adr/ADR-028-virtio-blk-fat16.md). Parent plan: [issue #31](https://github.com/artofdream/ctos/issues/31). A1: [issue #32](https://github.com/artofdream/ctos/issues/32). A2: [issue #33](https://github.com/artofdream/ctos/issues/33). A3: [issue #34](https://github.com/artofdream/ctos/issues/34). A4: [issue #35](https://github.com/artofdream/ctos/issues/35). A6: [issue #37](https://github.com/artofdream/ctos/issues/37). Code: `src/syscall.rs`, `src/vfs.rs`, `libctos/`, `user/hello-libctos/`, `src/loader.rs`, `src/el0.rs`.

## Calling convention

AArch64 `SVC #<n>` where `n` is the syscall number. Arguments in `x0`, `x1`, `x2`. Return in `x0`.

Reserved **0–2** are ADR-013 probes (`#0` first-mile return, `#1` standing, `#2` restore). `libctos` must not issue them. Public numbers below are the freestanding contract; Linux ABI is out of scope.

## Public numbers

| Number | Name | Args | Effect |
| --- | --- | --- | --- |
| 16 | `exit` | `x0` = status | Halt the EL0 trip; return to the EL1 caller. Status is recorded. Not a process table. |
| 17 | `uart_write` | `x0` = pointer, `x1` = length | Write up to 64 user-mapped **and** kernel-mapped bytes to the virt PL011. `\n` → `\r\n`. Reject (including non-canonical / TTBR1 aliases) → `x0 = 0`. |
| 18 | `yield` | none | Dispatch-only hint; return to EL0. Does not switch EL1 tasks ([ADR-010](../03-adr/ADR-010-cooperative-rr-el1.md)). |
| 19 | `fs_create` | `x0` = path, `x1` = length | Create an empty memfs name and a handle. Path `/` + `[a-z0-9_-]`. | fd `>= 1`, or `0`. |
| 20 | `fs_open` | `x0` = path, `x1` = length | Open an existing memfs or FAT16 name. | fd `>= 1`, or `0`. Since ADR-114 R3b: `u64::MAX` when a disk read failed while looking the name up (not "missing"); other failures stay `0`. |
| 21 | `fs_read` | `x0` = fd, `x1` = buf, `x2` = length | Copy from the handle offset into a user-mapped **and** kernel-mapped range (cap 64). | bytes, or `u64::MAX` if rejected. `0` is a valid empty read. |
| 22 | `fs_write` | `x0` = fd, `x1` = buf, `x2` = length | Copy into the file at the handle offset (cap 64, file cap 256). | bytes, or `0`. |
| 23 | `fs_close` | `x0` = fd | Drop the handle. The file stays. | `0` on success, `u64::MAX` if rejected. |
| 24 | `net_mac` | `x0` = buf, `x1` = length (≥6) | Copy guest virtio-net MAC (6 bytes). Kernel owns the NIC ([ADR-068](../03-adr/ADR-068-el0-net-svc-sample.md)). | `6`, or `0`. |
| 25 | `net_ping` | none | Kernel-path ARP + ICMP echo to SLIRP `10.0.2.2`. Not sockets. | `0` on success, `u64::MAX` on fail. |
| 26 | `net_udp_dns` | none | Kernel-path ARP + UDP DNS probe vs SLIRP `10.0.2.3:53` ([ADR-071](../03-adr/ADR-071-n3x-el0-udp-svc.md)). DNS is probe bait only. Not sockets. Not a DNS product. | `0` on success, `u64::MAX` on fail. |
| 27 | `fs_mkdir` | `x0` = path, `x1` = length | Create a FAT16 root directory via thin VFS ([ADR-075](../03-adr/ADR-075-el0-fs-mkdir.md)). Memfs / nested paths fail closed. Not POSIX `mkdir`. | `0` Ok, `1` Exists, `2` BadPath, `u64::MAX` other. |
| 28 | `net_tcp_echo` | none | Kernel-path thin TCP echo vs QEMU `guestfwd` `10.0.2.4:7` ([ADR-076](../03-adr/ADR-076-el0-tcp-svc.md)). Same probe as ADR-074, quiet. Not sockets. Not listen/accept. | `0` on success, `u64::MAX` on fail. |
| 29 | `fs_unlink` | `x0` = path, `x1` = length | Delete one flat file via thin VFS ([ADR-114 R2a](../03-adr/ADR-114-r2a-el0-fs-unlink.md)): FAT16 root file or memfs name; frees the FAT chain and drops open handles to that name. Directories are never matched (`1`); nested paths fail closed (`2`). Not POSIX `unlink`. | `0` Ok, `1` Missing, `2` BadPath, `u64::MAX` other. |
| 30 | `fs_rename` | `x0` = old path, `x1` = length, `x2` = new path, `x3` = length | Rename one flat FAT16 root file, replacing a file target ([ADR-114 R2d](../03-adr/ADR-114-r2d-rename-sync.md)). Same directory only; directories are never matched or replaced; memfs and mixed paths fail closed; a name onto itself is `2`. Open handles to either name are dropped. Not POSIX `rename`; **not crash-atomic on FAT** (see the ADR for what one stop can leave). | `0` Ok, `1` source Missing, `2` BadPath, `u64::MAX` other. |
| 31 | `fs_sync` | `x0` = fd | Durability point for one open FAT file ([ADR-114 R2d](../03-adr/ADR-114-r2d-rename-sync.md)): the dirent must match the handle, then the virtio-blk device must complete a flush. Fails closed if the device has no flush. Not POSIX `fsync`; not power-loss proof. | `0` Ok, `u64::MAX` otherwise. |

Unknown `SVC` immediates park (fail-closed). Not POSIX. Not Linux VFS.

Track B B2 maps these numbers against Linux AArch64 (`svc #0`, `x8`): [linux-aarch64-syscall-gap.md](../research/linux-aarch64-syscall-gap.md). Track B B4 maps ELF / auxv / `PT_INTERP` against the freestanding loader: [ADR-033](../03-adr/ADR-033-linux-elf-auxv-pt-interp.md). Inspection only. **Not claiming Linux userspace.** **Not claiming dynamic Linux ELF.** Do not retarget 16–31 to Linux `x8`.

## Probe

Serial `svc: yield` / `svc: user-hi` / `svc: uart` / `svc: exit` / `svc: ok`. `#[test_case]` `el0_svc_abi_yield_uart_exit` + `el0_uart_write_rejects_kernel_data` + `el0_uart_write_rejects_high_alias`. File presence is not that probe.

## `libctos` (A2)

A `no_std` crate wraps the three public numbers. A hello payload linked against it is copied onto the standing EL0 page (A2) **and** parsed as ELF64 `PT_LOAD` on the guest (A3). Serial `libctos: hi` / `libctos: ok` / `libctos: linked`. File presence is not that probe.

## Guest loader (A3)

The kernel parses the hello ELF, maps each `PT_LOAD` into the user map-window, and `ERET`s to `e_entry` ([ADR-023](../03-adr/ADR-023-elf-pt-load-loader.md)). Serial `loader: mapped` / `loader: ok`. Not a Linux ELF ABI. Not `PT_INTERP`. A2–A4 and A9 read FAT `/hello`. Linux ELF/auxv gaps: [ADR-033](../03-adr/ADR-033-linux-elf-auxv-pt-interp.md). File presence is not that probe.

## Standing task (A4)

The A3 loader is how a payload appears. A4 makes standing EL0 the **supported path**: `is_active()` is true for the loaded task until `exit`; an unexpected fault restores fail-closed ([ADR-024](../03-adr/ADR-024-standing-el0-normal.md)). Serial `el0: task-enter` / `el0: task-active` / `el0: task-exit` / `el0: task-restored` / `el0: restore-fail` / `el0: task-ok`. Not isolation. Not a process table. Linux `fork`/`exec`/`wait` is a documented gap ([ADR-035](../03-adr/ADR-035-process-model-standing-el0.md)). File presence is not that probe.

## memfs (A6)

In-RAM named buffers behind a thin VFS ([ADR-027](../03-adr/ADR-027-thin-vfs-memfs.md), [filesystem.md](filesystem.md)). Serial `fs: create` / `fs: write` / `fs: read` / `fs: el0` / `fs: ok`. File presence is not that probe.

## FAT16 (A7)

Same VFS `open` on virtio-blk ([ADR-028](../03-adr/ADR-028-virtio-blk-fat16.md)). Serial `blk: ok` / `fat: ok`. `/probe` is the known FAT16 file. Write depth: [ADR-050](../03-adr/ADR-050-fat16-write.md) (`fat: write` / `fat: create`). Root listing: [ADR-056](../03-adr/ADR-056-fat16-readdir.md) (`fat: readdir` / `fat: entries`) — kernel/VFS probe, no new SVC. Root delete: [ADR-057](../03-adr/ADR-057-fat16-delete.md) (`fat: delete`) — kernel/VFS probe, no new SVC. Root mkdir kernel probe: [ADR-073](../03-adr/ADR-073-fat16-mkdir.md) (`fat: mkdir`). EL0 `fs_mkdir` (27): [ADR-075](../03-adr/ADR-075-el0-fs-mkdir.md). EL0 `net_tcp_echo` (28): [ADR-076](../03-adr/ADR-076-el0-tcp-svc.md). Not POSIX `getdents` / `unlink` / `mkdir`. File presence is not that probe.

## Sample recipes (A8)

Rebuild recipes for the probed classes: [what-can-run.md](../overview/what-can-run.md), in-tree `user/README.md`. Coop UART, RX echo, standing EL0 / `libctos` hello; optional memfs + FAT16. N4 adds 24–25 ([ADR-068](../03-adr/ADR-068-el0-net-svc-sample.md)). N3.x adds 26 ([ADR-071](../03-adr/ADR-071-n3x-el0-udp-svc.md)). ADR-075 adds 27 (`fs_mkdir`). ADR-076 adds 28 (`net_tcp_echo`). ADR-114 R2a adds 29 (`fs_unlink`). ADR-114 R2d adds 30 (`fs_rename`) and 31 (`fs_sync`). File presence is not a new runtime.

## OS/app slots (A9)

Host kernel ELF + published `hello-libctos.elf`. Guest reads FAT `/hello` through the same VFS and maps it with the A3 loader ([ADR-030](../03-adr/ADR-030-os-app-slots.md)). Serial `slot: fat` / `slot: mapped` / `slot: ok` / `perf: app-load`. No production embed on this path ([ADR-032](../03-adr/ADR-032-track-a-leftovers.md)): A2–A4 load the same FAT file. Cross-update (same published ELF on this OS and `ba6541c`) is ledger-**Verified**. Probe-only `include_bytes!` in `src/slot.rs` is ADR-046 measurement only — never print `slot: embed`. File presence is not that probe.

## Product claim + remaining non-goals (Track A)

Product “app hosting is done” is **Verified** under [ADR-048](../03-adr/ADR-048-app-hosting-claim-criteria.md) / [ADR-052](../03-adr/ADR-052-sponsor-accept-app-hosting.md) for freestanding OS/app slots. Isolation **enable** (PAN) is non-goal on default cortex-a57 ([ADR-047](../03-adr/ADR-047-isolation-leftovers-decisions.md)). Identity `.data`/heap tears are Verified (ADR-037/038). Still not Linux/POSIX/containers; “EL0 isolated” only as the [ADR-091](../03-adr/ADR-091-el0-isolated-accept-draft.md) sentence.
