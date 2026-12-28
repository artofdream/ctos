# ctos: one-page overview

> **One-pager** (28 December 2026; status as of `main` `e6f6e09`). A one-page overview of `ctos`: the mission, why it exists, the problem it solves, how it works, what works today and what is still missing, and its current specifications. Status words follow the [honesty ledger](framework/honesty-ledger.md). The detailed visitor pages are [What can run today](overview/what-can-run.md), [Prerequisites](overview/prerequisites.md) and [Drawbacks / limits](overview/limits.md).

> **Mission.** Learn how an operating system kernel works by building a small one from scratch in Rust for 64-bit ARM (AArch64), where every claim is backed by a test that actually ran.

**We build a learning kernel, not a product operating system.** ctos is a minimal bare-metal AArch64 OS kernel in Rust, described by its README as a learning and research project. It runs as a guest in the QEMU `virt` emulator. It is not a production OS, desktop, Linux distribution, POSIX system or container host, and it is not a Raspberry Pi port ([product vision](01-vision/product-vision.md)).

## 1. Why

**Why it matters:** a kernel is easiest to trust when each step is written down first and then proven by a probe, instead of being assumed from the code.

The project is document-first: the docs are read before kernel features are added, and work moves one milestone, one branch and one pull request at a time ([roadmap](04-roadmap/roadmap.md)). After milestone M9 the harness rests on three pillars: antifragility, security and performance ([ADR-011](03-adr/ADR-011-three-pillars.md)). Status words such as Verified are claims, and anything not probed stays Unknown (README, "Honesty").

## 2. The problem we're solving

**Why it matters:** kernel code runs with full control of the machine, so a small mistake can break isolation or hide a failure. The project studies those mechanics one probed step at a time.

- **Understand the basics in order.** The near-term product is a QEMU `virt` guest that owns the machine after load: UART text, then exceptions, paging, a heap and a tiny scheduler, in that order ([product vision](01-vision/product-vision.md)).
- **Keep user programs apart from the kernel.** User-mode (EL0) programs should not be able to read or change kernel memory. "EL0 isolated" is Verified only as the accepted [ADR-091](03-adr/ADR-091-el0-isolated-accept-draft.md) sentence, with its stated limits.
- **Run real work in user mode.** Freestanding sample programs, including a small language model, run in EL0 and are checked against host results.
- **Stay honest.** Failures become sensors, and agents do not merge their own work ([ADR-002](03-adr/ADR-002-pr-identity-split.md)).

## 3. How

**Why it matters:** splitting the kernel from the programs it runs, and giving those programs only a few controlled requests, is how the system keeps a faulty program from taking over the machine.

### Architecture

```mermaid
flowchart TB
  Q["QEMU virt guest<br/>AArch64, default -cpu cortex-a76"] --> K
  subgraph K["Kernel (EL1, kernel privilege)"]
    B["Boot, exceptions, timer, interrupts"]
    M["Paging, frames, heap<br/>W^X, guard pages, PAN"]
    S["Cooperative scheduler<br/>opt-in two-core smp2-probe build"]
    V["Thin VFS: memfs + FAT16 on virtio-blk<br/>read-only FAT32 on a second disk"]
    N["virtio-net probes<br/>ARP, ICMP, UDP, thin and inbound TCP"]
    L["ELF loader + app slots<br/>resource limits per app"]
  end
  K -- "loads from FAT16" --> U
  subgraph U["User programs (EL0, lower privilege)"]
    A["Freestanding samples built with libctos<br/>/hello, /fsdemo, /workapp, ..."]
    LM["/lmapp: tiny language model<br/>vendored engine-core, NEON"]
  end
  U -- "SVC requests<br/>(files, UART, yield, net)" --> K
```

*Figure 1. Architecture. The kernel runs at EL1 and loads freestanding user programs from a FAT16 disk into EL0. Those programs ask the kernel for services through supervisor calls (SVC).*

### From source to a checked boot

```mermaid
flowchart LR
  E(["Edit in-tree source"]) --> C["cargo build<br/>kernel + libctos samples"]
  C --> F["mkfat16.py<br/>FAT16 image with samples and models"]
  F --> Q["QEMU virt<br/>boot the kernel"]
  Q --> G{"Serial markers<br/>as expected?"}
  G -- yes --> T["cargo test<br/>+ force-fail check"]
  G -- no --> X(["Fail closed"])
```

*Figure 2. One rebuild for every sample. `./scripts/qemu-smoke.sh` builds the kernel, boots it in QEMU, checks the serial output for expected markers, runs `cargo test`, and fails closed if a marker is missing ([What can run today](overview/what-can-run.md)).*

### How the tiny language model runs in user mode

```mermaid
flowchart LR
  P(["Prompt<br/>\"Once upon a time\""]) --> T["Tokenizer<br/>from the model's GGUF file"]
  T --> R["/lmapp in EL0<br/>engine-core, simd-neon"]
  M["/stories model<br/>kernel-mapped, read-only"] --> R
  R --> D["Decode tokens<br/>back to text"]
  D --> O(["lm: text=,<br/>there was a little g"])
  O --> H{"Same as host<br/>engine-core?"}
  H -- yes --> OK(["parity=exact"])
```

*Figure 3. ADR-126. The freestanding EL0 program `/lmapp` reads the trained `stories260K` Q4_0 model, generates 6 tokens greedily, and prints the decoded text. The kernel checks tokens, logit bits and text against host `engine-core`.*

## 4. Functionalities and gaps

**Why it matters:** the list shows what has actually been probed, so nobody mistakes a learning kernel for a general-purpose operating system. Status is as of `main` `e6f6e09`, 28 December 2026.

| What works today | Status |
|---|---|
| Boot in QEMU `virt`, serial output, exceptions, paging, heap and a cooperative two-task scheduler | **Works** |
| Memory protections: W^X, stack guard pages, read-only and non-executable splits, PAN enabled on `cortex-a76` | **Works** |
| User-mode (EL0) programs loaded from FAT16, with a documented SVC interface and `libctos` wrappers | **Works** |
| Files: in-memory memfs, FAT16 read and write on virtio-blk, read-only FAT32 on a second virtio-blk | **Works** |
| Network probes: virtio-net ARP, ICMP, minimal UDP, thin TCP and one inbound TCP open; small EL0 net, UDP and TCP samples | **Works** |
| Freestanding samples such as `/hello`, `/fsdemo`, `/fatdemo`, `/workapp` (record processing) and `/telapp` | **Works** |
| Step 4a: vendored `engine-core` runs synthetic GGUF fixtures, and EL0 `/inferapp` runs integer digit inference (ADR-122) | **Works** |
| EL0 `/lmapp` runs the trained `stories260K` Q4_0 model with NEON and prints decoded English text, matching the host exactly (ADR-124 to ADR-126) | **Works** |
| Two cores in the opt-in `-smp 2` `smp2-probe` build (SMP slices S1 to S7) | **Partial** |
| QEMU `virt` KVM guests hosted on Raspberry Pi 5 boards (ADR-113, ADR-118) | **Partial** |

| Gaps and non-goals | Status |
|---|---|
| Linux binaries, a shell, Python or other hosted runtimes | **Missing** |
| Sockets, network servers, POSIX or Linux filesystem applications | **Missing** |
| Booting ctos on bare-metal Raspberry Pi hardware, or any board other than QEMU `virt` (unprobed) | **Missing** |
| Containers (a stated non-goal, ADR-029) | **Missing** |
| x86_64 as a target (not implemented; not the primary path) | **Missing** |
| Real-board or throughput benchmark of the EL0 language model (ADR-126: QEMU `virt` TCG only) | **Missing** |

## 5. Specifications

**Why it matters:** the specifications say exactly which machine, tools and limits the results apply to, so a result is not read as broader than it is.

| Specification | Current state |
|---|---|
| Language and toolchain | Rust, nightly (`rust-toolchain.toml`), `rust-src` and `llvm-tools-preview` |
| Target | Custom `aarch64-ctos.json` (AArch64); primary ISA arm64 (ADR-003) |
| Machine | QEMU `virt`, PL011 UART, default `-cpu cortex-a76` |
| Privilege levels | EL1 kernel; EL0 freestanding user programs |
| Program format | Static ELF64 AArch64 on FAT16; default apps limited to 3 pages, 2 handles, 200 CPU ticks and 65,536 B output (ADR-124) |
| EL0 language-model limits | Opt-in `AppLimits::lm_limits()`: 352 pages, 2,000 CPU ticks; model mapped read-only, up to 512 KiB (ADR-124) |
| Inference engine | Vendored `engine-core` from `artofdream/rust-inference-engine` (`no_std` + `alloc`, zero external dependencies) |
| Interfaces | Serial console (PL011 UART); SVC calls from EL0; FAT16 files |
| Checks | `./scripts/qemu-smoke.sh`, `cargo test`, Docker smoke, GitHub Actions (`smoke`, `archify-honesty`, `pages`) |
| Documentation | mdBook site at https://ctos.artof.link |

### Key numbers

| Measure | Result | Source |
|---|---|---|
| `stories260K` Q4_0 model `/stories` | 277,024 B | ADR-126 |
| `/lmapp` program size | 98,656 B (cap 192 KiB) | ADR-126 |
| Prompt and output | "Once upon a time" gives `lm: text=, there was a little g` (22 bytes), 6 greedy tokens | ADR-126 |
| Host vs EL0 parity | Exact tokens, bit-exact first logit, exact decoded text, 0 leaked frames | ADR-126 |
| `cargo test` | 238/238 passed | ADR-126 |

These results are from QEMU `virt` TCG. They are not a real-board measurement and not a throughput benchmark (ADR-126).
