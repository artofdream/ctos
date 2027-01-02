#!/bin/sh
# Fail-closed host smoke: build, require UART hello + paging + heap +
# two-task sched + W^X + stack guards + RO+NX text/data + EL0 first mile +
# EL0 no-kernel-read + standing EL0 + lower-EL IRQ while standing (ADR-040) + lower-EL FIQ (ADR-043) + SError QMP attempt (ADR-045) + SVC ABI (ADR-021) + libctos CRT (ADR-022) + guest ELF loader (ADR-023) + standing task (ADR-024) + ASID isolation + TTBR1 private page +
# TTBR1 high-VA EL1 exec + identity-tear (ADR-018/019/020/025/037/038/049) + PAN ID (ADR-026) + CNTPCT baseline + boot-delta + IRQ-to-handler
# delta + host ELF size +
# timer tick + injected UART RX + BRK + fatal nested lines, then cargo test.
# virtio-blk + FAT16 (ADR-028): host builds target/fat16.img and QEMU
# attaches `-drive if=none,file=...,id=hd0 -device virtio-blk-device,drive=hd0`.
# A9 / ADR-030: the same image also carries FAT /hello (app ELF).
# Leftover mile (ADR-032): A2–A4 also load that FAT file (no embed);
# host smoke then boots the same app ELF on documented prior OS
# ba6541c (A9 merge — earliest main tip with the slot path).
# Host `-drive` without guest virtio + VFS read is not a probe.
# N1 / ADR-066 + N2 / ADR-067 + N5 / ADR-074: QEMU attaches
# `-netdev user,id=net0,guestfwd=tcp:10.0.2.4:7-cmd:…/tcp-echo-stdio.sh`
# `-device virtio-net-device,netdev=net0`. Host netdev alone is not a probe.
# N2 adds ICMP echo markers `net: icmp-tx` / `net: icmp-rx` / `net: ping-ok`.
# N3 / ADR-070: UDP markers `net: udp-tx` / `net: udp-rx` / `net: udp-ok`
# (DNS query to SLIRP 10.0.2.3:53 — transport probe, not a DNS product).
# N5 / ADR-074: thin TCP markers `net: tcp-syn` / `net: tcp-est` / `net: tcp-tx` /
# `net: tcp-rx` / `net: tcp-ok` via guestfwd echo at 10.0.2.4:7 (not a sockets product).
# ADR-069: `perf: net-ping` (EL0 net_ping CNTPCT; prefix only — ticks vary).
# ADR-072: `perf: udp-dns` (EL0 net_udp_dns CNTPCT; prefix only — ticks vary).
# ADR-078: `perf: tcp-echo` (EL0 net_tcp_echo CNTPCT; prefix only — ticks vary).
# N3.x / ADR-071: EL0 `net_udp_dns` (26) + FAT `/udpdemo` (`libctos: udp-ok` / `udpdemo: ok`).
# ADR-075: EL0 `fs_mkdir` (27) + FAT `/mkdemo` (`libctos: mkdir-ok` / `mkdemo: ok`).
# ADR-077: nested FAT mkdir `/fdir/nest` + empty rmdir (`fat: nested` / `fat: rmdir`).
# ADR-076: EL0 `net_tcp_echo` (28) + FAT `/tcpdemo` (`libctos: tcp-ok` / `tcpdemo: ok`).
# ADR-114 R2a: EL0 `fs_unlink` (29) via FAT `/fatdemo` (`libctos: fat-unlink`); sys-ptr sweep 8.
# ADR-114 R2d: EL0 `fs_rename` (30) + `fs_sync` (31) via FAT `/fatdemo` (`libctos: fat-rename`);
# sys-ptr sweep 9 syscalls (fs_rename has two pointers: two denial lines). The work app
# writes `/worktmp`, syncs, renames over `/workout`; the image starts with a stale
# `/worktmp` and a stale `/workout`.
# ADR-114 R2b: record app FAT `/workapp` reads FAT `/workin` (R1 golden), writes `/workout`.
# ADR-114 R2c: success marker is `work: ok records=33 rejected=22 ticks=<n>` (`ticks` is a
# CNTPCT_EL0 count, must be present and >0; value varies under TCG). Host compares
# /workout byte for byte with tests/fixtures/adr114/workout; a corrupted golden and a
# no-trailer copy must be caught.
# ADR-098: PAN held while handling EL0 exceptions (`pan: ok held …`; leak build must be caught).
# ADR-093: public-identifier guard runs first (scripts/check-public-ids.sh).
# ADR-096: task-to-task EL0 isolation (`t2t: ok`; leak build must be caught).
# ADR-097: EL0 app text execute-only, rodata on app-hdr (`xo: ok`; leak build must be caught).
# Used by Docker and GitHub Actions. Do not treat file presence as boot.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"

# ADR-093: public-identifier guard (fail closed, before any build).
# Self-test first so a broken matcher cannot pass a dirty tree.
sh ./scripts/check-public-ids.sh --self-test
sh ./scripts/check-public-ids.sh

# ADR-087 / ADR-092..098 leak-build log checks. Shared by the single-core
# leak builds and the ADR-104 S4 leak build that runs the probes on core 1.
inv_leak_check() {
    grep "ident: inv" "$1" || true
    if ! grep -q "ident: inv-leak-probe planted va=0x40000000" "$1"; then
        echo "qemu-smoke: inv-leak-probe kernel did not plant (ADR-087)" >&2
        return 1
    fi
    if ! grep -q "ident: inv-leak k lo=0x40000000" "$1"; then
        echo "qemu-smoke: planted identity page NOT reported by the inventory (ADR-087)" >&2
        return 1
    fi
    if grep -q "ident: inv-ok" "$1" || grep -q "^ident: ok" "$1"; then
        echo "qemu-smoke: inventory passed despite a planted identity page (ADR-087)" >&2
        return 1
    fi
    return 0
}
# $1 = log; $2 = the line that must report the xo probe miss (main.rs on
# core 0, or the ADR-104 cpu1 tag line).
el0_leak_check() {
    grep -a -E "el0-reach:|el0: write|sys-ptr|t2t:|xo:" "$1" || true
    for re in '^el0: write-succeeded user-ro va=0x80009000 ' \
              '^el0: sys-ptr control rw-data n=6[[:space:]]*$' \
              'el0: sys-ptr leaked kernel-stub n=8[[:space:]]*$' \
              '^el0: sys-ptr leaked kernel-window n=8[[:space:]]*$' \
              '^el0: sys-ptr leaked xo-text n=6 intact=false checks=0[[:space:]]*$' \
              '^el0: sys-ptr skip write-ro[[:space:]]*$' \
              '^el0-reach: leak-probe planted va=0x80007000[[:space:]]*$' \
              '^el0-reach: leak k lo=0x80007000 hi=0x80008000 pa=0x[0-9a-f]+ mem el0-ro el0-nx why=kernel-pa[[:space:]]*$' \
              '^el0-reach: leak u lo=0x80007000 hi=0x80008000 pa=0x[0-9a-f]+ mem el0-ro el0-nx why=kernel-pa[[:space:]]*$' \
              '^el0-reach: steady k=1 u=1 a=0 h=0 pages=2 leaks=2[[:space:]]*$' \
              '^t2t: leak-probe planted b-frame in a-ttbr0 va=0x80007000[[:space:]]*$' \
              '^t2t: leak walk b-frame u-refs=1 u-el0=1[[:space:]]*$' \
              '^t2t: leak read asid=1 va=0x80007000 got=0x7a5cb0b0[[:space:]]*$' \
              '^t2t: leak write asid=1 va=0x80007000 b=0x7a5ceeee[[:space:]]*$' \
              '^xo: bad pan live-syscall pstate-pan=0 sctlr-span=1[[:space:]]*$' \
              '^xo: leak live text ap=3 el0=rx sys-read=allow[[:space:]]*$' \
              '^xo: leak layout text ap=3 el0=rx[[:space:]]*$' \
              '^xo: leak el0-read-text va=0x80002000 got=0x[0-9a-f]*[1-9a-f][0-9a-f]*[[:space:]]*$' \
              'xo: leak sys-read text n=8 checks=0[[:space:]]*$' \
              '^xo: bad el1-pan control pan=true mrs-pan=0 fault=false spsr-pan=false[[:space:]]*$' \
              "$2"; do
        if ! grep -E -q "$re" "$1"; then
            echo "qemu-smoke: el0-leak-probe missing /$re/ (ADR-092)" >&2
            return 1
        fi
    done
    if grep -q "el0: write-ok" "$1" || grep -q "el0-reach: ok" "$1" \
        || grep -q "el0: sys-ptr ok" "$1" || grep -q "el0: sys-ptr denied" "$1" \
        || grep -q "t2t: ok" "$1" || grep -q "xo: ok" "$1" \
        || grep -q "xo: el0-read-text fault" "$1" || grep -q "xo: sys-read text denied" "$1"; then
        echo "qemu-smoke: ADR-092/094/096/097 walk / store / sys-ptr / t2t / xo probe passed despite a planted leak" >&2
        return 1
    fi
    # ADR-098: the boot probe still passes in this kernel, but PAN is lost while
    # handling EL0 exceptions and after EL0 trips; that must be reported.
    grep -a -E "pan:" "$1" || true
    for re in '^pan: enabled[[:space:]]*$' \
              '^pan: el1-fault[[:space:]]*$' \
              '^pan: lost live-syscall pstate-pan=0 sctlr-span=1[[:space:]]*$' \
              '^pan: lost after-el0 trips=[1-9][0-9]* mrs-pan=0 el1-load va=0x80003000 fault=no spsr-pan=0[[:space:]]*$' \
              '^pan: held missed live-taken=true live-ok=false after-el0=false[[:space:]]*$'; do
        if ! grep -a -E -q "$re" "$1"; then
            echo "qemu-smoke: el0-leak-probe missing /$re/ (ADR-098)" >&2
            return 1
        fi
    done
    if grep -a -q "pan: ok held" "$1" || grep -a -q "pan: live-syscall pstate-pan=1" "$1" \
        || grep -a -q "pan: after-el0 " "$1"; then
        echo "qemu-smoke: ADR-098 PAN-held check passed despite the PAN fix being undone" >&2
        return 1
    fi
    return 0
}

# ADR-100 S1 + ADR-102 S2 + ADR-103 S3 + ADR-104 S4: opt-in secondary-CPU
# probe (`--features smp2-probe`, QEMU `-smp 2`). Not part of the default run: set CTOS_SMP2_SMOKE=1 to add it
# after the default smoke, or CTOS_SMP2_ONLY=1 to run only the id guard + this.
# Fail-closed: the checker must PASS on `-smp 2`, must FAIL on the same ELF
# under `-smp 1` (PSCI CPU_ON has no core to start), and must FAIL on each
# ADR-102 negative build (neg-pan / neg-span / neg-vbar) with its miss line.
smp2_check() {
    for re in '^smp: boot \(ADR-100 opt-in\)[[:space:]]*$' \
              '^smp: cpu0 mpidr=0x0000000080000000[[:space:]]*$' \
              '^smp: secondary up mpidr=0x0000000080000001[[:space:]]*$' \
              '^smp: cpu_on target=0x1 rc=0[[:space:]]*$' \
              '^smp: ok cpu1 mpidr=0x0000000080000001 up[[:space:]]*$' \
              '^smp: cpu1 regs mmu=1 pan=1 span=0 vbar=own sp=own pc=high mpidr=0x0000000080000001[[:space:]]*$' \
              '^smp: cpu1 exc brk handled esr=0xf2005102 elr=brk handler-pan=1 vbar=own[[:space:]]*$' \
              '^smp: ok cpu1 s2 mmu-on pan=1 span=0 vbar=own exc=handled console=locked[[:space:]]*$' \
              '^smp: xtlb cpu1 fault ec=0x25 dfsc=trans-l[0-3] far=window own-vectors[[:space:]]*$' \
              '^smp: xtlb unmap cpu0 → cpu1 fault[[:space:]]*$' \
              '^smp: s4 go cpu1[[:space:]]*$' \
              '^smp: cpu1 kernel-mode tpidr=percpu1 vbar=kernel spsel=0 sp=own-thread pan=1 span=0 cpu=1[[:space:]]*$' \
              '^smp: cpu1 probes ok n=13 cpu=1[[:space:]]*$' \
              '^smp: asidgen alloc cpu0\+cpu1 n=300 unique range=3\.\.=255 gens=[2-9] rollovers=[1-9][[:space:]]*$' \
              '^smp: asidgen rollover gen [0-9]+->[0-9]+ asid [0-9]+ reissued \(flush=vmalle1is\)[[:space:]]*$' \
              '^smp: asidgen cpu1 fault ec=0x25 dfsc=trans-l[0-3] gen-seen=[0-9]+ cpu=1[[:space:]]*$' \
              '^smp: asidgen reissue cpu0 rollover → cpu1 fault[[:space:]]*$' \
              '^smp: ok cpu1 s4 percpu=tpidr el0=cpu1 probes=13 asidgen=unique,rollover-is[[:space:]]*$' \
              '^smp: s5 guards unmapped thread,exc,fatal cpu=1[[:space:]]*$' \
              '^smp: s5 go cpu0\+cpu1[[:space:]]*$' \
              '^smp: s5 cpu1 hold asid=[0-9]+ still-active=yes run=ok cpu=1[[:space:]]*$' \
              '^smp: s5 cpu1 fatal nested stack=own cpu=1[[:space:]]*$' \
              '^smp: s5 runs cpu0=[1-9][0-9]* cpu1=[1-9][0-9]* rollover=yes reissued=no reach=ok xo=ok viol=0[[:space:]]*$' \
              '^smp: ok cpu0\+cpu1 s5 runq=locked asid=reserved concurrent=el0 reach,t2t,xo[[:space:]]*$' \
              '^smp: s6 go cpu0\+cpu1 tasks=3[[:space:]]*$' \
              '^smp: s6 ticks cpu0=[1-9][0-9]* cpu1=[1-9][0-9]*[[:space:]]*$' \
              '^smp: s6 preempt cpu0=[1-9][0-9]* cpu1=[1-9][0-9]* migrations=[1-9][0-9]* done=3/3 viol=0[[:space:]]*$' \
              '^smp: ok cpu0\+cpu1 s6 preempt=irq ticks=percpu migrated=yes[[:space:]]*$' \
              '^smp: s7 go cpu0\+cpu1 sgi=1[[:space:]]*$' \
              '^smp: s7 wake cpu0->cpu1 sgi=1 sent=1 recv=1 src=0 ticks=0 task=ok[[:space:]]*$' \
              '^smp: s7 wake cpu1->cpu0 sgi=1 sent=1 recv=1 src=1 ticks=0 task=ok[[:space:]]*$' \
              '^smp: ok cpu0\+cpu1 s7 ipi=sgi1 wfi=yes bidir=yes timer_ticks=0 done=2/2 viol=0[[:space:]]*$' \
              '^el0: ok[[:space:]]*$' \
              '^svc: ok[[:space:]]*$' \
              '^el0: sys-ptr ok[[:space:]]*$' \
              '^libctos: ok[[:space:]]*$' \
              '^loader: ok[[:space:]]*$' \
              '^pan: ok held boot,live-syscall,after-el0[[:space:]]*$' \
              '^asid: ok[[:space:]]*$' \
              '^t2t: ok ' \
              '^xo: ok ' \
              '^ttbr1: ok[[:space:]]*$' \
              '^ident: ok[[:space:]]*$' \
              '^el0-reach: ok ' \
              '^smp: done[[:space:]]*$'; do
        if ! tr -d '\r' <"$1" | grep -a -E -q "$re"; then
            echo "qemu-smoke: smp2 missing /$re/ (ADR-100/ADR-102)" >&2
            return 1
        fi
    done
    # ADR-104 (S4): every isolation probe ran on core 1 and passed there.
    for p in el0 svc sys-ptr libctos loader pan-held asid t2t xo ttbr1 ident el0-reach pan; do
        if [ "$(tr -d '\r' <"$1" | grep -a -c -x "smp: cpu1 probe $p ok cpu=1")" != 1 ]; then
            echo "qemu-smoke: smp2 'smp: cpu1 probe $p ok cpu=1' not exactly once (ADR-104)" >&2
            return 1
        fi
    done
    for c in 0 1; do
        for i in 0 1 2 3; do
            if [ "$(tr -d '\r' <"$1" | grep -a -c -x "smp: tick cpu$c $i")" != 1 ]; then
                echo "qemu-smoke: smp2 console line 'smp: tick cpu$c $i' not exactly once (ADR-102)" >&2
                return 1
            fi
        done
    done
    # Console lock (ADR-102): every line that mentions `smp:` must be one
    # whole known line. A torn or interleaved line fails closed.
    if tr -d '\r' <"$1" | grep -a 'smp:' | grep -a -v -E -x \
        'smp: (boot \(ADR-100 opt-in\)|cpu0 mpidr=0x[0-9a-f]{16}|secondary up mpidr=0x[0-9a-f]{16}|cpu_on target=0x1 rc=-?[0-9]+|ok cpu1 mpidr=0x[0-9a-f]{16} up|tick cpu[01] [0-3]|cpu1 regs mmu=[01] pan=[01] span=[01] vbar=(own|other) sp=(own|other) pc=(high|low) mpidr=0x[0-9a-f]{16}|cpu1 exc brk handled esr=0x[0-9a-f]+ elr=brk handler-pan=1 vbar=own|ok cpu1 s2 mmu-on pan=1 span=0 vbar=own exc=handled console=locked|xtlb cpu1 fault ec=0x25 dfsc=trans-l[0-3] far=window own-vectors|xtlb unmap cpu0 → cpu1 fault|s4 go cpu1|cpu1 kernel-mode tpidr=(percpu1|missing) vbar=(kernel|other) spsel=[01] sp=(own-thread|other) pan=[01] span=[01] cpu=[01]|cpu1 probe [a-z0-9-]+ (ok|missed) cpu=1|cpu1 probes (ok n=[0-9]+ cpu=1|missed failed=[0-9]+ n=[0-9]+)|asidgen alloc cpu0\+cpu1 n=[0-9]+ (unique|duplicate) range=(3\.\.=255|bad) gens=[0-9]+ rollovers=[0-9]+|asidgen rollover gen [0-9]+->[0-9]+ asid [0-9]+ reissued \(flush=(vmalle1is|local)\)|asidgen cpu1 fault ec=0x25 dfsc=trans-l[0-3] gen-seen=[0-9]+ cpu=1|asidgen cpu1 read the retired page under the reissued asid cpu=1|asidgen reissue cpu0 rollover → cpu1 fault|asidgen leak|ok cpu1 s4 percpu=tpidr el0=cpu1 probes=[0-9]+ asidgen=unique,rollover-is|s4 missed .*|s5 guards unmapped thread,exc,fatal cpu=1|s5 go cpu0\+cpu1|s5 cpu1 hold asid=[0-9]+ still-active=(yes|no) run=(ok|missed) cpu=1|s5 asid reissued while running cpu=1 asid=[0-9]+|s5 cpu1 fatal nested stack=own cpu=1|s5 cpu1 fatal missed seen=[0-9]+|s5 runs cpu0=[0-9]+ cpu1=[0-9]+ rollover=(yes|no) reissued=(yes|no) reach=(ok|missed) xo=(ok|missed) viol=[0-9]+|ok cpu0\+cpu1 s5 runq=locked asid=reserved concurrent=el0 reach,t2t,xo|s5 missed|s5 reach .*|s5 t2t .*|s5 xo .*|s5 guard .*|s6 go cpu0\+cpu1 tasks=[0-9]+|s6 ticks cpu0=[0-9]+ cpu1=[0-9]+|s6 preempt cpu0=[0-9]+ cpu1=[0-9]+ migrations=[0-9]+ done=[0-9]+/[0-9]+ viol=[0-9]+|ok cpu0\+cpu1 s6 preempt=irq ticks=percpu migrated=yes|s6 missed.*|s7 go cpu0\+cpu1 sgi=[0-9]+|s7 wake cpu0->cpu1 sgi=[0-9]+ sent=[0-9]+ recv=[0-9]+ src=(0|1|none) ticks=[0-9]+ task=(ok|missed)|s7 wake cpu1->cpu0 sgi=[0-9]+ sent=[0-9]+ recv=[0-9]+ src=(0|1|none) ticks=[0-9]+ task=(ok|missed)|ok cpu0\+cpu1 s7 ipi=sgi[0-9]+ wfi=yes bidir=yes timer_ticks=0 done=2/2 viol=0|s7 missed.*|workapp go cpu0\+cpu1 elf=[0-9]+ tasks=[0-9]+|workapp run cpu0=[0-9]+ cpu1=[0-9]+ preempts=[0-9]+ migrations=[0-9]+ exit=[0-9]+ peer_cpu0=[0-9]+ peer_cpu1=[0-9]+ peer_done=[0-9]+/[0-9]+|workapp check preempt0=[0-9]+ preempt1=[0-9]+ migrations=[0-9]+ workout=[0-9]+ tmp=(gone|left) frame_leaks=[0-9]+ handle_leaks=[0-9]+ viol=[0-9]+|ok cpu0\+cpu1 workapp runq=shared io_lock=spin preempt=irq workout=447 leaks=0 viol=0|workapp missed.*|done)' >/dev/null; then
        echo "qemu-smoke: smp2 unexpected or torn smp: line (ADR-102 console lock)" >&2
        return 1
    fi
    if grep -a -q -E "smp: (cpu1 (missed|s2 missed|pan lost|vbar mismatch|mmu missed|exc missed|probe [a-z0-9-]+ missed|probes missed)|xtlb (leak|missed|cpu1 (first|other|read after))|s4 missed|asidgen (leak|missed|cpu1 (first|slot|other|read))|s5 missed|s5 asid reissued while running|s6 missed|s7 missed|workapp missed)" "$1"; then
        echo "qemu-smoke: smp2 cpu1 miss line on serial (ADR-100/ADR-102)" >&2
        return 1
    fi
    return 0
}
workapp_smp2_check() {
    if ! smp2_check "$1"; then
        return 1
    fi
    for re in '^smp: workapp go cpu0\+cpu1 elf=[0-9]+ tasks=3[[:space:]]*$' \
              '^work: ok records=33 rejected=22 ticks=[1-9][0-9]*[[:space:]]*$' \
              '^smp: workapp run cpu0=[1-9][0-9]* cpu1=[1-9][0-9]* preempts=[0-9]+ migrations=[1-9][0-9]* exit=0 peer_cpu0=[0-9]+ peer_cpu1=[0-9]+ peer_done=2/2[[:space:]]*$' \
              '^smp: workapp check preempt0=[1-9][0-9]* preempt1=[1-9][0-9]* migrations=[1-9][0-9]* workout=447 tmp=gone frame_leaks=0 handle_leaks=0 viol=0[[:space:]]*$' \
              '^smp: ok cpu0\+cpu1 workapp runq=shared io_lock=spin preempt=irq workout=447 leaks=0 viol=0[[:space:]]*$'; do
        if ! tr -d '\r' <"$1" | grep -a -E -q "$re"; then
            echo "qemu-smoke: workapp-smp2 missing /$re/ (ADR-119)" >&2
            return 1
        fi
    done
    return 0
}
smp2_run() {
    timeout "$smp2_timeout" "$smp2_qemu" -machine virt -cpu cortex-a76 -smp "$2" -m 128M \
        -display none -serial stdio -kernel "$1" </dev/null >"$smp2_log" 2>&1 || true
    echo "qemu-smoke: smp2 serial ($1, -smp $2):"
    tr -d '\r' <"$smp2_log" | grep -a "smp:" || true
}
# ADR-104 (S4): core 0 brings up virtio-blk / FAT for the probes core 1
# runs, so the S4 runs use the inject script's QEMU devices (`-smp 2` via
# CTOS_QEMU_SMP) and stop at `smp: done`.
smp2_run_dev() {
    CTOS_QEMU_SMP="$2" CTOS_QEMU_STOP_AT="smp: done" CTOS_QEMU_TIMEOUT="$smp2_dev_timeout" \
        python3 "$ROOT/scripts/qemu-serial-inject.py" "$1" >"$smp2_log" 2>&1 || true
    echo "qemu-smoke: smp2 serial ($1, -smp $2, devices):"
    tr -d '\r' <"$smp2_log" | grep -a "smp:" || true
}
smp2_smoke() {
    smp2_timeout="${CTOS_SMP2_TIMEOUT:-10}"
    smp2_dev_timeout="${CTOS_SMP2_DEV_TIMEOUT:-180}"
    smp2_qemu="${CTOS_QEMU:-qemu-system-aarch64}"
    echo "qemu-smoke: smp2-probe (ADR-100 S1 + ADR-102 S2 opt-in, -smp 2, timeout ${smp2_timeout}s)"
    cargo build --features smp2-probe --target-dir target/smp2-probe
    smp2_elf="target/smp2-probe/aarch64-ctos/debug/ctos"
    smp2_log=$(mktemp)
    smp2_run_dev "$smp2_elf" 2
    if ! smp2_check "$smp2_log"; then
        rm -f "$smp2_log"; exit 1
    fi
    echo "qemu-smoke: smp2 ok (-smp 2: S1–S7; cpu1 MMU/PAN/VBAR, xtlb, PerCpu EL0 probes on cpu1, ASID rollover, concurrent EL0 on both cores with reserved ASID + reach/t2t/xo, IRQ-driven cross-core preemption + per-core ticks + migration, bidirectional GICv2 SGI/IPI WFI reschedule wakeups, cpu1 fatal on own stack, guard pages)"
    smp2_run "$smp2_elf" 1
    if smp2_check "$smp2_log" 2>/dev/null; then
        echo "qemu-smoke: smp2 checker PASSED under -smp 1 (negative test failed, ADR-100)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    if ! tr -d '\r' <"$smp2_log" | grep -a -E -q '^smp: cpu1 missed seen=0x0[[:space:]]*$'; then
        echo "qemu-smoke: smp2 negative (-smp 1) did not print 'smp: cpu1 missed' (ADR-100)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    echo "qemu-smoke: smp2 negative caught (-smp 1: checker fails, cpu1 missed; fail-closed ok)"
    for neg in pan span vbar; do
        case "$neg" in
            pan) want='^smp: cpu1 pan lost \(pstate pan=0\)[[:space:]]*$' ;;
            span) want='^smp: cpu1 pan lost \(handler pan=0 span=1\)[[:space:]]*$' ;;
            vbar) want='^smp: cpu1 vbar mismatch[[:space:]]*$' ;;
        esac
        cargo build --features "smp2-neg-$neg" --target-dir "target/smp2-neg-$neg"
        smp2_run "target/smp2-neg-$neg/aarch64-ctos/debug/ctos" 2
        if smp2_check "$smp2_log" 2>/dev/null; then
            echo "qemu-smoke: smp2 checker PASSED on neg-$neg build (negative test failed, ADR-102)" >&2
            rm -f "$smp2_log"; exit 1
        fi
        if ! tr -d '\r' <"$smp2_log" | grep -a -E -q "$want" ||
           ! tr -d '\r' <"$smp2_log" | grep -a -E -q '^smp: cpu1 s2 missed verdict=[3-7] '; then
            echo "qemu-smoke: smp2 neg-$neg did not print its miss lines (ADR-102)" >&2
            rm -f "$smp2_log"; exit 1
        fi
        echo "qemu-smoke: smp2 neg-$neg caught (checker fails, miss line present; fail-closed ok)"
    done
    # ADR-103 S3 negative: local-only TLBI must leave core 1 reading the
    # page core 0 unmapped (`smp: xtlb leak`), and the checker must fail.
    cargo build --features local-tlbi-leak-probe --target-dir target/smp2-leak
    smp2_run "target/smp2-leak/aarch64-ctos/debug/ctos" 2
    if smp2_check "$smp2_log" 2>/dev/null; then
        echo "qemu-smoke: smp2 checker PASSED on local-tlbi-leak-probe (negative test failed, ADR-103)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    if ! tr -d '\r' <"$smp2_log" | grep -a -E -q '^smp: xtlb leak[[:space:]]*$'; then
        echo "qemu-smoke: local-tlbi-leak-probe did not print 'smp: xtlb leak' (ADR-103)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    echo "qemu-smoke: smp2 local-tlbi leak caught (checker fails, smp: xtlb leak; fail-closed ok)"
    # ADR-104 S4 negative: the existing leak builds (ADR-087 inventory plant,
    # ADR-092..098 reach / write / sys-ptr / t2t / xo / PAN-keep) plus the
    # local-only ASID-rollover flush, with the probes on core 1. Every leak
    # must be reported on cpu1 with its ok marker withheld, the rollover
    # reissue must read the retired page (`smp: asidgen leak`), and the
    # checker must fail.
    cargo build --features smp2-probe,asid-rollover-local-probe,inv-leak-probe,reach-leak-probe,write-leak-probe,sysptr-leak-probe,t2t-leak-probe,xo-leak-probe,pan-keep-leak-probe --target-dir target/smp2-s4-leak
    smp2_run_dev "target/smp2-s4-leak/aarch64-ctos/debug/ctos" 2
    if smp2_check "$smp2_log" 2>/dev/null; then
        echo "qemu-smoke: smp2 checker PASSED on the S4 leak build (negative test failed, ADR-104)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    if ! inv_leak_check "$smp2_log" || ! el0_leak_check "$smp2_log" '^smp: cpu1 probe xo missed cpu=1[[:space:]]*$'; then
        echo "qemu-smoke: S4 leak build: a leak was not reported on cpu1 (ADR-104)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    for re in '^smp: cpu1 kernel-mode tpidr=percpu1 vbar=kernel spsel=0 sp=own-thread pan=1 span=1 cpu=1[[:space:]]*$' \
              '^smp: cpu1 probes missed failed=7 n=13[[:space:]]*$' \
              '^smp: asidgen rollover gen [0-9]+->[0-9]+ asid [0-9]+ reissued \(flush=local\)[[:space:]]*$' \
              '^smp: asidgen cpu1 read the retired page under the reissued asid cpu=1[[:space:]]*$' \
              '^smp: asidgen leak[[:space:]]*$' \
              '^smp: done[[:space:]]*$'; do
        if ! tr -d '\r' <"$smp2_log" | grep -a -E -q "$re"; then
            echo "qemu-smoke: S4 leak build missing /$re/ (ADR-104)" >&2
            rm -f "$smp2_log"; exit 1
        fi
    done
    for p in el0 sys-ptr pan-held t2t xo ident el0-reach; do
        if ! tr -d '\r' <"$smp2_log" | grep -a -q -x "smp: cpu1 probe $p missed cpu=1"; then
            echo "qemu-smoke: S4 leak build: probe $p not reported missed on cpu1 (ADR-104)" >&2
            rm -f "$smp2_log"; exit 1
        fi
    done
    if tr -d '\r' <"$smp2_log" | grep -a -q -E "^smp: (ok cpu1 s4|asidgen reissue cpu0 rollover → cpu1 fault)"; then
        echo "qemu-smoke: S4 leak build printed an S4 ok line (ADR-104)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    echo "qemu-smoke: smp2 S4 leaks caught on cpu1 (inventory, reach, write, sys-ptr, t2t, xo, PAN-keep, local ASID-rollover flush; fail-closed ok)"
    # ADR-105 S5 negative: drop the reserved-running-ASID rule. Core 1's
    # running ASID must be reissued mid-run; the checker must fail; no S5 ok.
    cargo build --features smp2-probe,asid-reserve-drop-probe --target-dir target/smp2-s5-neg
    smp2_run_dev "target/smp2-s5-neg/aarch64-ctos/debug/ctos" 2
    if smp2_check "$smp2_log" 2>/dev/null; then
        echo "qemu-smoke: smp2 checker PASSED on asid-reserve-drop-probe (negative test failed, ADR-105)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    if ! tr -d '\r' <"$smp2_log" | grep -a -E -q '^smp: s5 asid reissued while running cpu=1 asid=[0-9]+[[:space:]]*$' ||
       tr -d '\r' <"$smp2_log" | grep -a -q -E '^smp: ok cpu0\+cpu1 s5'; then
        echo "qemu-smoke: asid-reserve-drop-probe did not catch the reissue (ADR-105)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    echo "qemu-smoke: smp2 S5 reserve-drop caught (checker fails, asid reissued while running; fail-closed ok)"
    # ADR-116 S6 negative: enter EL0 with IRQs masked so CNTP timer preemption
    # never fires on either core; checker must fail; no S6 ok.
    cargo build --features smp2-probe,preempt-no-irq-probe --target-dir target/smp2-s6-neg
    smp2_run_dev "target/smp2-s6-neg/aarch64-ctos/debug/ctos" 2
    if smp2_check "$smp2_log" 2>/dev/null; then
        echo "qemu-smoke: smp2 checker PASSED on preempt-no-irq-probe (negative test failed, ADR-116)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    if ! tr -d '\r' <"$smp2_log" | grep -a -E -q '^smp: s6 missed no-preempt cpu0=0 cpu1=0 ticks0=0 ticks1=0[[:space:]]*$' ||
       tr -d '\r' <"$smp2_log" | grep -a -q -E '^smp: ok cpu0\+cpu1 s6'; then
        echo "qemu-smoke: preempt-no-irq-probe did not catch missing preemption (ADR-116)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    echo "qemu-smoke: smp2 S6 no-preempt negative caught (checker fails, no-preempt miss line present; fail-closed ok)"
    # ADR-117 S7 negative: suppress GICv2 GICD_SGIR sends while CPU1 sleeps in
    # WFI (exits only via the bounded CNTP safety watchdog); checker must fail;
    # no S7 ok; miss line reports sent0=0 recv1=0.
    cargo build --features smp2-probe,sgi-no-ipi-probe --target-dir target/smp2-s7-neg
    smp2_run_dev "target/smp2-s7-neg/aarch64-ctos/debug/ctos" 2
    if smp2_check "$smp2_log" 2>/dev/null; then
        echo "qemu-smoke: smp2 checker PASSED on sgi-no-ipi-probe (negative test failed, ADR-117)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    if ! tr -d '\r' <"$smp2_log" | grep -a -E -q '^smp: s7 missed no-ipi sent0=0 recv1=0 ticks1=[1-9][0-9]*[[:space:]]*$' ||
       tr -d '\r' <"$smp2_log" | grep -a -q -E '^smp: ok cpu0\+cpu1 s7'; then
        echo "qemu-smoke: sgi-no-ipi-probe did not catch missing SGI wakeup (ADR-117)" >&2
        rm -f "$smp2_log"; exit 1
    fi
    echo "qemu-smoke: smp2 S7 no-ipi negative caught (checker fails, no-ipi miss line present; fail-closed ok)"
    # ADR-119: opt-in two-core /workapp run on shared runq with IRQ preemption.
    cargo build --features workapp-smp2 --target-dir target/smp2-workapp
    wa_elf="target/smp2-workapp/aarch64-ctos/debug/ctos"
    wa_img=$(mktemp /tmp/ctos-smp2-workapp-XXXXXX.img)
    wa_extra="--app7 $ROOT/target/mkdir-libctos.elf --app8 $ROOT/target/tcp-libctos.elf --app9 $ROOT/target/work-libctos.elf --workin $ROOT/tests/fixtures/adr114/workin --stale-work"
    CTOS_BLK_IMAGE="$wa_img" CTOS_MKFAT16_EXTRA="$wa_extra" smp2_run_dev "$wa_elf" 2
    if ! workapp_smp2_check "$smp2_log"; then
        rm -f "$smp2_log" "$wa_img"; exit 1
    fi
    if ! python3 -B "$ROOT/scripts/mkfat16.py" --check-workout "$ROOT/tests/fixtures/adr114/workout" "$wa_img"; then
        echo "qemu-smoke: workapp-smp2 guest /workout differs from golden (ADR-119)" >&2
        rm -f "$smp2_log" "$wa_img"; exit 1
    fi
    echo "qemu-smoke: workapp-smp2 ok (-smp 2: /workapp from FAT on shared runq + peer EL0 work, IRQ preemption, /workapp itself ran on cpu0 and cpu1 and migrated (staged placement), 447 B golden /workout exact, leaks=0, viol=0; ADR-119)"
    # ADR-119 negative 1: -smp 1 must be rejected.
    smp2_run "$wa_elf" 1
    if workapp_smp2_check "$smp2_log" 2>/dev/null; then
        echo "qemu-smoke: workapp-smp2 checker PASSED under -smp 1 (negative test failed, ADR-119)" >&2
        rm -f "$smp2_log" "$wa_img"; exit 1
    fi
    if ! tr -d '\r' <"$smp2_log" | grep -a -E -q '^smp: cpu1 missed seen=0x0[[:space:]]*$'; then
        echo "qemu-smoke: workapp-smp2 negative (-smp 1) did not print cpu1 missed (ADR-119)" >&2
        rm -f "$smp2_log" "$wa_img"; exit 1
    fi
    echo "qemu-smoke: workapp-smp2 negative caught (-smp 1: checker fails, cpu1 missed; fail-closed ok)"
    # ADR-119 negative 2: workapp-smp2-no-preempt (IRQs masked in EL0) must be rejected.
    cargo build --features workapp-smp2-no-preempt --target-dir target/smp2-workapp-neg
    CTOS_BLK_IMAGE="$wa_img" CTOS_MKFAT16_EXTRA="$wa_extra" smp2_run_dev "target/smp2-workapp-neg/aarch64-ctos/debug/ctos" 2
    if workapp_smp2_check "$smp2_log" 2>/dev/null; then
        echo "qemu-smoke: workapp-smp2 checker PASSED on workapp-smp2-no-preempt (negative test failed, ADR-119)" >&2
        rm -f "$smp2_log" "$wa_img"; exit 1
    fi
    if ! tr -d '\r' <"$smp2_log" | grep -a -E -q '^smp: workapp missed no-preempt preempt0=0 preempt1=0 ticks0=0 ticks1=0[[:space:]]*$' ||
       tr -d '\r' <"$smp2_log" | grep -a -q -E '^smp: ok cpu0\+cpu1 workapp'; then
        echo "qemu-smoke: workapp-smp2-no-preempt did not catch missing preemption (ADR-119)" >&2
        rm -f "$smp2_log" "$wa_img"; exit 1
    fi
    echo "qemu-smoke: workapp-smp2 no-preempt negative caught (checker fails, no-preempt miss line present; fail-closed ok)"
    rm -f "$smp2_log" "$wa_img"
}
if [ "${CTOS_SMP2_ONLY:-0}" = 1 ]; then
    smp2_smoke
    echo "qemu-smoke: smp2-only ok"
    exit 0
fi

HELLO="${CTOS_HELLO_STRING:-Hello World!}"
PAGING="${CTOS_PAGING_STRING:-paging: ok}"
HEAP="${CTOS_HEAP_STRING:-heap: ok}"
SCHED="${CTOS_SCHED_STRING:-sched: ok}"
SCHED_A="${CTOS_SCHED_A_STRING:-sched: task a}"
SCHED_B="${CTOS_SCHED_B_STRING:-sched: task b}"
PERF="${CTOS_PERF_STRING:-perf: cntpct}"
IRQDELTA="${CTOS_IRQDELTA_STRING:-perf: irq-delta}"
WX="${CTOS_WX_STRING:-wx: ok}"
GUARD="${CTOS_GUARD_STRING:-guard: ok}"
RO="${CTOS_RO_STRING:-ro: ok}"
EL0="${CTOS_EL0_STRING:-el0: ok}"
ASID="${CTOS_ASID_STRING:-asid: ok}"
TTBR1="${CTOS_TTBR1_STRING:-ttbr1: ok}"
IDENT="${CTOS_IDENT_STRING:-ident: ok}"
BOOTDELTA="${CTOS_BOOTDELTA_STRING:-perf: boot-delta}"
ELFSIZE="${CTOS_ELFSIZE_STRING:-perf: elf-size}"
TICK="${CTOS_TICK_STRING:-timer: tick}"
INPUT="${CTOS_INPUT_STRING:-input: rx 0x41}"
BRK="${CTOS_BRK_STRING:-exception: sync BRK}"
FATAL="${CTOS_FATAL_STRING:-exception: fatal nested}"
TIMEOUT_SECS="${CTOS_QEMU_TIMEOUT:-20}"

# NFR-03: Linux coreutils has sha256sum; macOS typically has shasum, not
# sha256sum. OpenSSL is a third option. The same-app proof is still the
# `cp` of the published ELF; this only pins the bytes in the log.
sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" | awk '{print $NF}'
    else
        return 1
    fi
}

QEMU_BIN="${CTOS_QEMU:-qemu-system-aarch64}"
if [ -n "${CTOS_QEMU:-}" ]; then
    if [ ! -x "$QEMU_BIN" ]; then
        echo "qemu-smoke: CTOS_QEMU=$QEMU_BIN not executable" >&2
        exit 1
    fi
elif ! command -v qemu-system-aarch64 >/dev/null 2>&1; then
    echo "qemu-smoke: qemu-system-aarch64 not on PATH (or set CTOS_QEMU)" >&2
    exit 1
fi
echo "qemu-smoke: using $($QEMU_BIN --version | head -1)"


echo "qemu-smoke: cargo build"
cargo build

elf="target/aarch64-ctos/debug/ctos"
if [ ! -x "$elf" ]; then
    echo "qemu-smoke: missing $elf" >&2
    exit 1
fi

# NFR-08 host probe: debug ELF byte size. Not a budget, not a bench.
elf_bytes=$(wc -c < "$elf" | tr -d ' ')
echo "$ELFSIZE bytes=$elf_bytes"
if [ -z "$elf_bytes" ] || [ "$elf_bytes" -lt 4096 ]; then
    echo "qemu-smoke: elf-size implausibly small ($elf_bytes)" >&2
    exit 1
fi
echo "qemu-smoke: host ELF size present ($elf_bytes bytes)"

# A9 host artifacts: OS image (already $elf) + published app ELF.
# ADR-059: second freestanding sample ELF for FAT /fsdemo.
# ADR-061: third freestanding sample ELF for FAT /fatdemo.
# ADR-062: fourth freestanding sample ELF for FAT /yldemo.
# ADR-068: fifth freestanding sample ELF for FAT /netdemo.
# ADR-071: sixth freestanding sample ELF for FAT /udpdemo.
# ADR-075: seventh freestanding sample ELF for FAT /mkdemo.
# ADR-076: eighth freestanding sample ELF for FAT /tcpdemo.
app="${CTOS_APP_ELF:-$ROOT/target/hello-libctos.elf}"
app2="${CTOS_APP2_ELF:-$ROOT/target/fs-libctos.elf}"
app3="${CTOS_APP3_ELF:-$ROOT/target/fat-libctos.elf}"
app4="${CTOS_APP4_ELF:-$ROOT/target/yield-libctos.elf}"
app5="${CTOS_APP5_ELF:-$ROOT/target/net-libctos.elf}"
app6="${CTOS_APP6_ELF:-$ROOT/target/udp-libctos.elf}"
app7="${CTOS_APP7_ELF:-$ROOT/target/mkdir-libctos.elf}"
app8="${CTOS_APP8_ELF:-$ROOT/target/tcp-libctos.elf}"
# ADR-114 R2b: record app ELF for FAT /workapp + R1 golden files.
app9="${CTOS_APP9_ELF:-$ROOT/target/work-libctos.elf}"
workin="$ROOT/tests/fixtures/adr114/workin"
workout_golden="$ROOT/tests/fixtures/adr114/workout"
if [ ! -f "$app" ]; then
    echo "qemu-smoke: missing app payload $app (A9 / ADR-030; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$app2" ]; then
    echo "qemu-smoke: missing app2 payload $app2 (ADR-059; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$app3" ]; then
    echo "qemu-smoke: missing app3 payload $app3 (ADR-061; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$app4" ]; then
    echo "qemu-smoke: missing app4 payload $app4 (ADR-062; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$app5" ]; then
    echo "qemu-smoke: missing app5 payload $app5 (ADR-068; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$app6" ]; then
    echo "qemu-smoke: missing app6 payload $app6 (ADR-071; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$app7" ]; then
    echo "qemu-smoke: missing app7 payload $app7 (ADR-075; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$app8" ]; then
    echo "qemu-smoke: missing app8 payload $app8 (ADR-076; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$app9" ]; then
    echo "qemu-smoke: missing app9 payload $app9 (ADR-114 R2b; cargo build publishes it)" >&2
    exit 1
fi
if [ ! -f "$workin" ] || [ ! -f "$workout_golden" ]; then
    echo "qemu-smoke: missing ADR-114 R1 golden files under tests/fixtures/adr114" >&2
    exit 1
fi
# ADR-114 R1 oracle: the golden output must still follow from the golden input.
if ! python3 "$ROOT/scripts/adr114-golden.py" --check; then
    echo "qemu-smoke: ADR-114 R1 golden files disagree with the spec oracle" >&2
    exit 1
fi
app_bytes=$(wc -c < "$app" | tr -d ' ')
app2_bytes=$(wc -c < "$app2" | tr -d ' ')
app3_bytes=$(wc -c < "$app3" | tr -d ' ')
app4_bytes=$(wc -c < "$app4" | tr -d ' ')
app5_bytes=$(wc -c < "$app5" | tr -d ' ')
app6_bytes=$(wc -c < "$app6" | tr -d ' ')
app7_bytes=$(wc -c < "$app7" | tr -d ' ')
app8_bytes=$(wc -c < "$app8" | tr -d ' ')
app9_bytes=$(wc -c < "$app9" | tr -d ' ')
if [ -z "$app_bytes" ] || [ "$app_bytes" -lt 64 ]; then
    echo "qemu-smoke: app ELF implausibly small ($app_bytes)" >&2
    exit 1
fi
if [ -z "$app2_bytes" ] || [ "$app2_bytes" -lt 64 ]; then
    echo "qemu-smoke: app2 ELF implausibly small ($app2_bytes)" >&2
    exit 1
fi
if [ -z "$app3_bytes" ] || [ "$app3_bytes" -lt 64 ]; then
    echo "qemu-smoke: app3 ELF implausibly small ($app3_bytes)" >&2
    exit 1
fi
if [ -z "$app4_bytes" ] || [ "$app4_bytes" -lt 64 ]; then
    echo "qemu-smoke: app4 ELF implausibly small ($app4_bytes)" >&2
    exit 1
fi
if [ -z "$app5_bytes" ] || [ "$app5_bytes" -lt 64 ]; then
    echo "qemu-smoke: app5 ELF implausibly small ($app5_bytes)" >&2
    exit 1
fi
if [ -z "$app6_bytes" ] || [ "$app6_bytes" -lt 64 ]; then
    echo "qemu-smoke: app6 ELF implausibly small ($app6_bytes)" >&2
    exit 1
fi
if [ -z "$app7_bytes" ] || [ "$app7_bytes" -lt 64 ]; then
    echo "qemu-smoke: app7 ELF implausibly small ($app7_bytes)" >&2
    exit 1
fi
if [ -z "$app8_bytes" ] || [ "$app8_bytes" -lt 64 ]; then
    echo "qemu-smoke: app8 ELF implausibly small ($app8_bytes)" >&2
    exit 1
fi
if [ -z "$app9_bytes" ] || [ "$app9_bytes" -lt 64 ]; then
    echo "qemu-smoke: app9 ELF implausibly small ($app9_bytes)" >&2
    exit 1
fi
if cmp -s "$elf" "$app"; then
    echo "qemu-smoke: OS image and app payload are the same file" >&2
    exit 1
fi
if cmp -s "$app" "$app2"; then
    echo "qemu-smoke: hello and fsdemo payloads are the same file" >&2
    exit 1
fi
if cmp -s "$app" "$app3" || cmp -s "$app2" "$app3"; then
    echo "qemu-smoke: fatdemo payload duplicates hello or fsdemo" >&2
    exit 1
fi
if cmp -s "$app" "$app4" || cmp -s "$app2" "$app4" || cmp -s "$app3" "$app4"; then
    echo "qemu-smoke: yldemo payload duplicates hello, fsdemo, or fatdemo" >&2
    exit 1
fi
if cmp -s "$app" "$app5" || cmp -s "$app2" "$app5" || cmp -s "$app3" "$app5" || cmp -s "$app4" "$app5"; then
    echo "qemu-smoke: netdemo payload duplicates hello, fsdemo, fatdemo, or yldemo" >&2
    exit 1
fi
if cmp -s "$app" "$app6" || cmp -s "$app2" "$app6" || cmp -s "$app3" "$app6" || cmp -s "$app4" "$app6" || cmp -s "$app5" "$app6"; then
    echo "qemu-smoke: udpdemo payload duplicates hello, fsdemo, fatdemo, yldemo, or netdemo" >&2
    exit 1
fi
if cmp -s "$app" "$app7" || cmp -s "$app2" "$app7" || cmp -s "$app3" "$app7" || cmp -s "$app4" "$app7" || cmp -s "$app5" "$app7" || cmp -s "$app6" "$app7"; then
    echo "qemu-smoke: mkdemo payload duplicates hello, fsdemo, fatdemo, yldemo, netdemo, or udpdemo" >&2
    exit 1
fi
if cmp -s "$app" "$app8" || cmp -s "$app2" "$app8" || cmp -s "$app3" "$app8" || cmp -s "$app4" "$app8" || cmp -s "$app5" "$app8" || cmp -s "$app6" "$app8" || cmp -s "$app7" "$app8"; then
    echo "qemu-smoke: tcpdemo payload duplicates hello, fsdemo, fatdemo, yldemo, netdemo, udpdemo, or mkdemo" >&2
    exit 1
fi
if cmp -s "$app" "$app9" || cmp -s "$app2" "$app9" || cmp -s "$app3" "$app9" || cmp -s "$app4" "$app9" || cmp -s "$app5" "$app9" || cmp -s "$app6" "$app9" || cmp -s "$app7" "$app9" || cmp -s "$app8" "$app9"; then
    echo "qemu-smoke: workapp payload duplicates a catalog sample" >&2
    exit 1
fi
echo "qemu-smoke: OS image $elf ($elf_bytes bytes) + app payload $app ($app_bytes bytes) + app2 $app2 ($app2_bytes bytes) + app3 $app3 ($app3_bytes bytes) + app4 $app4 ($app4_bytes bytes) + app5 $app5 ($app5_bytes bytes) + app6 $app6 ($app6_bytes bytes) + app7 $app7 ($app7_bytes bytes) + app8 $app8 ($app8_bytes bytes)"
echo "qemu-smoke: kernel rebuild compiled app payload (build.rs published $app)"
echo "qemu-smoke: kernel rebuild compiled fsdemo payload (build.rs published $app2)"
echo "qemu-smoke: kernel rebuild compiled fatdemo payload (build.rs published $app3)"
echo "qemu-smoke: kernel rebuild compiled yldemo payload (build.rs published $app4)"
echo "qemu-smoke: kernel rebuild compiled netdemo payload (build.rs published $app5)"
echo "qemu-smoke: kernel rebuild compiled udpdemo payload (build.rs published $app6)"
echo "qemu-smoke: kernel rebuild compiled mkdemo payload (build.rs published $app7)"
echo "qemu-smoke: kernel rebuild compiled tcpdemo payload (build.rs published $app8)"
echo "qemu-smoke: kernel rebuild compiled workapp payload (build.rs published $app9, $app9_bytes bytes)"

# ADR-039: standing/EL0 trampoline path must not TLBI VMALLE1.
if grep -n 'tlbi vmalle1' src/exception.rs; then
    echo "qemu-smoke: src/exception.rs still has tlbi vmalle1 (ADR-039)" >&2
    exit 1
fi
echo "qemu-smoke: exception.rs has no tlbi vmalle1"

# Embed honesty: A2–A4 must prove markers via FAT /hello, not include_bytes!.
# ADR-046 allows probe-only include_bytes! in src/slot.rs for CNTPCT compare.
if grep -n 'include_bytes!.*hello-libctos' src/libctos.rs src/loader.rs 2>/dev/null; then
    echo "qemu-smoke: A2/A3 still embeds hello-libctos (must load FAT /hello)" >&2
    exit 1
fi
if ! grep -n 'include_bytes!.*hello-libctos' src/slot.rs >/dev/null; then
    echo "qemu-smoke: missing ADR-046 probe-only include_bytes! in src/slot.rs" >&2
    exit 1
fi
echo "qemu-smoke: A2/A3 do not include_bytes! hello-libctos (slot.rs probe-only OK)"

# A7 host-visible FAT16 (ADR-028) + A9 /hello app slot.
img="${CTOS_BLK_IMAGE:-$ROOT/target/fat16.img}"
# ADR-114 R2d: the smoke image starts with a stale /worktmp and a stale complete /workout.
inferapp="${CTOS_INFERAPP_ELF:-$ROOT/target/infer-libctos.elf}"
lmapp="${CTOS_LMAPP_ELF:-$ROOT/target/lm-libctos.elf}"
inferin="${CTOS_INFERIN:-$ROOT/tests/fixtures/step4a/inferin}"
inferout_golden="$ROOT/tests/fixtures/step4a/inferout"
modelq4="${CTOS_MODELQ4:-$ROOT/tests/fixtures/step4b/tiny_lm_q4_0.gguf}"
modelq8="${CTOS_MODELQ8:-$ROOT/tests/fixtures/step4b/tiny_lm_q8_0.gguf}"
stories="${CTOS_STORIES:-$ROOT/tests/fixtures/adr126/stories260K-q4_0-2d.gguf}"
python3 "$ROOT/scripts/mkfat16.py" --app "$app" --app2 "$app2" --app3 "$app3" --app4 "$app4" --app5 "$app5" --app6 "$app6" --app7 "$app7" --app8 "$app8" --app9 "$app9" --workin "$workin" --inferapp "$inferapp" --inferin "$inferin" --modelq4 "$modelq4" --modelq8 "$modelq8" --stories "$stories" --lmapp "$lmapp" --stale-work "$img"
python3 "$ROOT/scripts/mkfat16.py" --check --require-app --require-app2 --require-app3 --require-app4 --require-app5 --require-app6 --require-app7 --require-app8 --require-app9 "$img"
export CTOS_BLK_IMAGE="$img"
export CTOS_APP_ELF="$app"
export CTOS_APP2_ELF="$app2"
export CTOS_APP3_ELF="$app3"
export CTOS_APP4_ELF="$app4"
export CTOS_APP5_ELF="$app5"
export CTOS_APP6_ELF="$app6"
export CTOS_APP7_ELF="$app7"
export CTOS_APP8_ELF="$app8"
export CTOS_APP9_ELF="$app9"
export CTOS_WORKIN="$workin"
echo "qemu-smoke: FAT16 image $img (host-visible; not a guest probe)"

log=$(mktemp)
trap 'rm -f "$log"' EXIT

if ! command -v python3 >/dev/null 2>&1; then
    echo "qemu-smoke: python3 not on PATH (needed to inject UART RX)" >&2
    exit 1
fi

echo "qemu-smoke: QEMU virt serial + RX inject (timeout ${TIMEOUT_SECS}s)"
set +e
CTOS_QEMU_TIMEOUT="$TIMEOUT_SECS" python3 "$ROOT/scripts/qemu-serial-inject.py" \
    "$elf" >"$log" 2>&1
qemu_ec=$?
set -e

cat "$log"
# 124 = timeout(1) killed the looping hello kernel. That is expected.
# Any other hang/crash without the string is a fail.
if ! grep -q "$HELLO" "$log"; then
    echo "qemu-smoke: missing '$HELLO' on serial (qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: hello string present (qemu exit $qemu_ec)"
if ! grep -q "$PAGING" "$log"; then
    echo "qemu-smoke: missing '$PAGING' on serial (FR-09 paging path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "paging: probe missed" "$log"; then
    echo "qemu-smoke: paging probe missed (MMU / map-unmap path did not run)" >&2
    exit 1
fi
echo "qemu-smoke: paging string present"
if ! grep -q "$HEAP" "$log"; then
    echo "qemu-smoke: missing '$HEAP' on serial (FR-10 heap path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "heap: probe missed" "$log"; then
    echo "qemu-smoke: heap probe missed (Box/Vec path did not run)" >&2
    exit 1
fi
echo "qemu-smoke: heap string present"
if ! grep -q "$SCHED_A" "$log"; then
    echo "qemu-smoke: missing '$SCHED_A' on serial (FR-11 task a, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "$SCHED_B" "$log"; then
    echo "qemu-smoke: missing '$SCHED_B' on serial (FR-11 task b, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "$SCHED" "$log"; then
    echo "qemu-smoke: missing '$SCHED' on serial (FR-11 scheduler path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "sched: probe missed" "$log"; then
    echo "qemu-smoke: sched probe missed (two-task path did not run)" >&2
    exit 1
fi
echo "qemu-smoke: scheduler strings present"
if ! grep -q "$WX" "$log"; then
    echo "qemu-smoke: missing '$WX' on serial (NFR-10 W^X path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "wx: probe missed" "$log"; then
    echo "qemu-smoke: wx probe missed (heap PXN / execute-from-heap did not run)" >&2
    exit 1
fi
echo "qemu-smoke: W^X string present"
if ! grep -q "$GUARD" "$log"; then
    echo "qemu-smoke: missing '$GUARD' on serial (NFR-10 guard-page path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "guard: probe missed" "$log"; then
    echo "qemu-smoke: guard probe missed (linker-stack guard store did not fault)" >&2
    exit 1
fi
echo "qemu-smoke: stack-guard string present"
if ! grep -q "$RO" "$log"; then
    echo "qemu-smoke: missing '$RO' on serial (NFR-10 RO+NX path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "ro: probe missed" "$log"; then
    echo "qemu-smoke: ro probe missed (execute-from-.data or write-to-RO-text did not run)" >&2
    exit 1
fi
if ! grep -q "ro: nx data" "$log"; then
    echo "qemu-smoke: missing 'ro: nx data' on serial (execute-from-.data, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ro: write fault" "$log"; then
    echo "qemu-smoke: missing 'ro: write fault' on serial (write-to-RO-text, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: RO+NX string present"
if ! grep -q "$EL0" "$log"; then
    echo "qemu-smoke: missing '$EL0' on serial (NFR-10 EL0 first-mile path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "el0: probe missed" "$log"; then
    echo "qemu-smoke: el0 probe missed (SVC round-trip or UXN IABORT did not run)" >&2
    exit 1
fi
if ! grep -q "el0: svc" "$log"; then
    echo "qemu-smoke: missing 'el0: svc' on serial (lower-EL SVC slot, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: nx kernel" "$log"; then
    echo "qemu-smoke: missing 'el0: nx kernel' on serial (EL0 UXN IABORT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: no kernel read" "$log"; then
    echo "qemu-smoke: missing 'el0: no kernel read' on serial (EL0 kernel-data load, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: standing" "$log"; then
    echo "qemu-smoke: missing 'el0: standing' on serial (standing EL0 context, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: restored" "$log"; then
    echo "qemu-smoke: missing 'el0: restored' on serial (standing EL0 teardown, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: irq" "$log"; then
    echo "qemu-smoke: missing 'el0: irq' on serial (ADR-040 lower-EL IRQ while standing, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: irq-default" "$log"; then
    echo "qemu-smoke: missing 'el0: irq-default' on serial (ADR-041 IRQ-unmasked default ERET, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: fiq" "$log"; then
    echo "qemu-smoke: missing 'el0: fiq' on serial (ADR-043 lower-EL FIQ while standing, qemu exit $qemu_ec)" >&2
    exit 1
fi
# ADR-083: opt-in pinned QEMU (CTOS_QEMU + CTOS_REQUIRE_TAKEN_SERROR=1) fail-closed
# requires taken `el0: serror`. Stock distro QEMU keeps park honesty (ADR-053/081/082).
if [ "${CTOS_REQUIRE_TAKEN_SERROR:-0}" = "1" ]; then
    # Bare taken marker only (not serror-arm / serror-park). Allow optional CR.
    if ! grep -E -q '^el0: serror[[:space:]]*$' "$log"; then
        echo "qemu-smoke: missing taken 'el0: serror' on serial (ADR-083 pinned QEMU EXPECT path, qemu exit $qemu_ec)" >&2
        exit 1
    fi
    echo "qemu-smoke: taken 'el0: serror' present (ADR-083 pinned QEMU)"
else
    if ! grep -q "el0: serror-park" "$log"; then
        echo "qemu-smoke: missing 'el0: serror-park' on serial (ADR-053/081/082 taken SError hard-stopped; park honesty, qemu exit $qemu_ec)" >&2
        exit 1
    fi
    # Soft-note if taken appears without requiring it (stock QEMU should not).
    if grep -E -q '^el0: serror[[:space:]]*$' "$log"; then
        echo "qemu-smoke: note: taken 'el0: serror' present (set CTOS_REQUIRE_TAKEN_SERROR=1 to fail-closed require)"
    fi
fi
if grep -q "qemu-serial-inject: qmp" "$log" && grep -q "inject-nmi" "$log"; then
    echo "qemu-smoke: QMP inject-nmi attempt logged (ADR-045/083)"
fi
if ! grep -q "el0: no-vmalle1" "$log"; then
    echo "qemu-smoke: missing 'el0: no-vmalle1' on serial (ADR-039 EL0 entry without VMALLE1, qemu exit $qemu_ec)" >&2
    exit 1
fi
if [ "${CTOS_REQUIRE_TAKEN_SERROR:-0}" = "1" ]; then
    echo "qemu-smoke: EL0 first-mile + read-mile + standing + irq + irq-default + fiq + serror-taken + no-vmalle1 strings present (ADR-083)"
else
    echo "qemu-smoke: EL0 first-mile + read-mile + standing + irq + irq-default + fiq + serror-park + no-vmalle1 strings present (taken SError deferred/hard-stopped on stock QEMU (ADR-053/081/082); pin via ADR-083)"
fi
if grep -q "svc: probe missed" "$log"; then
    echo "qemu-smoke: svc probe missed (EL0 ABI trip did not run)" >&2
    exit 1
fi
if ! grep -q "svc: yield" "$log"; then
    echo "qemu-smoke: missing 'svc: yield' on serial (SYS_YIELD, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "svc: user-hi" "$log"; then
    echo "qemu-smoke: missing 'svc: user-hi' on serial (SYS_UART_WRITE user buffer, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "svc: uart" "$log"; then
    echo "qemu-smoke: missing 'svc: uart' on serial (SYS_UART_WRITE dispatch, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "svc: exit" "$log"; then
    echo "qemu-smoke: missing 'svc: exit' on serial (SYS_EXIT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "svc: ok" "$log"; then
    echo "qemu-smoke: missing 'svc: ok' on serial (ADR-021 ABI mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: SVC ABI strings present"
if grep -q "libctos: probe missed" "$log"; then
    echo "qemu-smoke: libctos probe missed (linked hello trip did not run)" >&2
    exit 1
fi
if ! grep -q "libctos: hi" "$log"; then
    echo "qemu-smoke: missing 'libctos: hi' on serial (libctos uart_write, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: ok" "$log"; then
    echo "qemu-smoke: missing 'libctos: ok' on serial (libctos uart_write, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: linked" "$log"; then
    echo "qemu-smoke: missing 'libctos: linked' on serial (A2 CRT mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: libctos CRT strings present"
if grep -q "loader: probe missed" "$log"; then
    echo "qemu-smoke: loader probe missed (guest ELF PT_LOAD trip did not run)" >&2
    exit 1
fi
if ! grep -q "loader: mapped" "$log"; then
    echo "qemu-smoke: missing 'loader: mapped' on serial (guest PT_LOAD map, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "loader: ok" "$log"; then
    echo "qemu-smoke: missing 'loader: ok' on serial (A3 guest loader mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: guest ELF loader strings present"
if grep -q "el0: task missed" "$log"; then
    echo "qemu-smoke: standing-task probe missed (A4 loaded-app trip did not run)" >&2
    exit 1
fi
if ! grep -q "el0: task-enter" "$log"; then
    echo "qemu-smoke: missing 'el0: task-enter' on serial (A4 standing task enter, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: task-active" "$log"; then
    echo "qemu-smoke: missing 'el0: task-active' on serial (is_active while standing, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: task-exit" "$log"; then
    echo "qemu-smoke: missing 'el0: task-exit' on serial (SYS_EXIT from standing task, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: task-restored" "$log"; then
    echo "qemu-smoke: missing 'el0: task-restored' on serial (A4 exit restore, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: restore-fail" "$log"; then
    echo "qemu-smoke: missing 'el0: restore-fail' on serial (A4 fail-closed fault restore, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "el0: task-ok" "$log"; then
    echo "qemu-smoke: missing 'el0: task-ok' on serial (A4 standing-as-normal mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: standing-task (A4) strings present"
if grep -q "fs: probe missed" "$log"; then
    echo "qemu-smoke: fs probe missed (memfs create/read/write trip did not run)" >&2
    exit 1
fi
if ! grep -q "fs: create" "$log"; then
    echo "qemu-smoke: missing 'fs: create' on serial (kernel memfs create, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fs: write" "$log"; then
    echo "qemu-smoke: missing 'fs: write' on serial (kernel memfs write, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fs: read" "$log"; then
    echo "qemu-smoke: missing 'fs: read' on serial (kernel memfs read-back, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fs: el0" "$log"; then
    echo "qemu-smoke: missing 'fs: el0' on serial (EL0 memfs SVC trip, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fs: ok" "$log"; then
    echo "qemu-smoke: missing 'fs: ok' on serial (A6 thin VFS + memfs mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "vfs: mount" "$log"; then
    echo "qemu-smoke: missing 'vfs: mount' on serial (ADR-058 prefix mounts, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "vfs: mounts" "$log"; then
    echo "qemu-smoke: missing 'vfs: mounts' on serial (ADR-058 mount table, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: thin VFS + memfs (A6) strings present"
if grep -q "blk: probe missed" "$log"; then
    echo "qemu-smoke: blk probe missed (virtio-mmio sector R/W did not run)" >&2
    exit 1
fi
if ! grep -q "blk: virtio" "$log"; then
    echo "qemu-smoke: missing 'blk: virtio' on serial (virtio-mmio discover, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "blk: cap" "$log"; then
    echo "qemu-smoke: missing 'blk: cap' on serial (virtio-blk capacity, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "blk: rw" "$log"; then
    echo "qemu-smoke: missing 'blk: rw' on serial (sector write/read, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "blk: ok" "$log"; then
    echo "qemu-smoke: missing 'blk: ok' on serial (A7 virtio-blk mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: virtio-blk (A7) strings present"
if grep -q "net: probe missed" "$log"; then
    echo "qemu-smoke: net probe missed (virtio-net discover/TX/RX did not run)" >&2
    exit 1
fi
if ! grep -q "net: virtio" "$log"; then
    echo "qemu-smoke: missing 'net: virtio' on serial (virtio-net discover, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: mac" "$log"; then
    echo "qemu-smoke: missing 'net: mac' on serial (virtio-net MAC config, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: tx" "$log"; then
    echo "qemu-smoke: missing 'net: tx' on serial (virtio-net TX ARP, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: rx" "$log"; then
    echo "qemu-smoke: missing 'net: rx' on serial (virtio-net RX ARP reply, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: ok" "$log"; then
    echo "qemu-smoke: missing 'net: ok' on serial (N1 virtio-net first frame, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: icmp-tx" "$log"; then
    echo "qemu-smoke: missing 'net: icmp-tx' on serial (N2 ICMP echo TX, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: icmp-rx" "$log"; then
    echo "qemu-smoke: missing 'net: icmp-rx' on serial (N2 ICMP echo RX, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: ping-ok" "$log"; then
    echo "qemu-smoke: missing 'net: ping-ok' on serial (N2 ICMP ping, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: udp-tx" "$log"; then
    echo "qemu-smoke: missing 'net: udp-tx' on serial (N3 UDP TX, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: udp-rx" "$log"; then
    echo "qemu-smoke: missing 'net: udp-rx' on serial (N3 UDP RX, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: udp-ok" "$log"; then
    echo "qemu-smoke: missing 'net: udp-ok' on serial (N3 UDP transport, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: tcp-syn" "$log"; then
    echo "qemu-smoke: missing 'net: tcp-syn' on serial (N5 TCP SYN, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: tcp-est" "$log"; then
    echo "qemu-smoke: missing 'net: tcp-est' on serial (N5 TCP established, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: tcp-tx" "$log"; then
    echo "qemu-smoke: missing 'net: tcp-tx' on serial (N5 TCP payload TX, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: tcp-rx" "$log"; then
    echo "qemu-smoke: missing 'net: tcp-rx' on serial (N5 TCP echo RX, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "net: tcp-ok" "$log"; then
    echo "qemu-smoke: missing 'net: tcp-ok' on serial (N5 thin TCP, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: virtio-net (N1+N2+N3+N5) strings present"
# ADR-109: inbound TCP over QEMU hostfwd (guest listen/accept on 8080).
# Fail closed on both sides: guest markers in order of the exchange, the host
# client's own verdict (exact reply bytes, then EOF), and the negative (a
# connect to guest port 8081, where nothing listens, must be reset with no
# bytes; the guest must log the RST).
if grep -q "net: tcp-in-fail\|net: tcp-in probe missed" "$log"; then
    echo "qemu-smoke: inbound TCP failed: $(grep -m1 'net: tcp-in-fail\|net: tcp-in probe missed' "$log") (ADR-109)" >&2
    exit 1
fi
for m in "net: tcp-in-listen port=8080 closed=8081" "net: tcp-in-rst port=8081" \
         "net: tcp-in-syn sport=" "net: tcp-in-est" "net: tcp-in-rx bytes=11" \
         "net: tcp-in-tx bytes=19" "net: tcp-in-fin closed" "net: tcp-in-ok"; do
    if ! grep -q "^$m" "$log"; then
        echo "qemu-smoke: missing '$m' on serial (ADR-109 inbound TCP, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
if ! grep -q "^hostfwd-client: neg=reset pos=ok rx=19 eof=yes" "$log"; then
    echo "qemu-smoke: host client verdict not ok: $(grep -m1 '^hostfwd-client:' "$log" || echo none) (ADR-109)" >&2
    exit 1
fi
echo "qemu-smoke: inbound TCP (ADR-109) guest + host strings present; closed-port negative reset"
# ADR-121 T2: inbound UDP on guest port 9000 only, over QEMU user-net
# hostfwd=udp: on host loopback. The host sends 4 datagrams to 9000 (the last
# is "end") and 2 to the second forwarded port 9001. Fail closed: the guest
# counts must match exactly, the negative (9001) must be dropped and counted,
# and the host must report what it sent.
if grep -q "net: udp-in-fail\|net: udp-in probe missed" "$log"; then
    echo "qemu-smoke: inbound UDP failed: $(grep -m1 'net: udp-in-fail\|net: udp-in probe missed' "$log") (ADR-121 T2)" >&2
    exit 1
fi
for m in "net: udp-in-listen port=9000 closed=9001" \
         "net: udp-in-counts accepted=4 bytes=57 drop-port=2 drop-len=0 drop-csum=0 drop-frag=0 drop-other=0 end=yes" \
         "net: udp-in-ok port=9000 accepted=4 drop-port=2" \
         "udp-in-client: sent-open=4 sent-closed=2"; do
    if ! tr -d "\r" < "$log" | grep -qx "$m"; then
        echo "qemu-smoke: missing exact '$m' (ADR-121 T2 inbound UDP, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
echo "qemu-smoke: inbound UDP (ADR-121 T2) guest + host counts exact; port 9001 negative dropped and counted"
# ADR-121 T3: receive-only EL0 calls net_udp_bind (SVC 32) and net_udp_recv
# (SVC 33), proved by the embedded libctos sample. Fail closed: every line is
# matched exactly, the negatives must carry their named errors, and the
# binding must be free after exit and after crash.
if tr -d "\r" < "$log" | grep -q "libctos: udp-in-fail\|udpin-el0: probe missed"; then
    echo "qemu-smoke: EL0 UDP receive failed: $(tr -d '\r' < "$log" | grep -m1 'libctos: udp-in-fail\|udpin-el0: probe missed') (ADR-121 T3)" >&2
    exit 1
fi
for m in "libctos: udp-in-bind other=-1 h=1 again=-2" \
         "libctos: udp-in-neg handle=-3 handle0=-3" \
         "libctos: udp-in-neg2 ptr=-4 len0=-5 len215=-5 timeout1001=-6" \
         "libctos: udp-in-timeout ret=0" \
         "libctos: udp-in-ready" \
         "libctos: udp-in-rx n1=19 n2=26 long=-7 empty=-8 max=214 tail=0" \
         "libctos: udp-in-p1 seq=1 id=1 value=11" \
         "libctos: udp-in-p2 seq=2 id=00000002 value=-7" \
         "libctos: udp-in-ok h=1 bytes=259" \
         "udpin-el0: run1 ok=true ms=" \
         "udpin-el0: crash-run returned-ok=false fault=true ms=" \
         "udpin-el0: crash-run2 fault=true ms=" \
         "udpin-el0: ok" \
         "udp-in3-client: sent-open=5 sent-closed=1"; do
    case "$m" in
        *"ms=") if ! tr -d "\r" < "$log" | grep -q "^$m[0-9]*\( \|$\)"; then
            echo "qemu-smoke: missing '$m' (ADR-121 T3 EL0 UDP receive, qemu exit $qemu_ec)" >&2
            exit 1
        fi ;;
        *) if ! tr -d "\r" < "$log" | grep -qx "$m"; then
            echo "qemu-smoke: missing exact '$m' (ADR-121 T3 EL0 UDP receive, qemu exit $qemu_ec)" >&2
            exit 1
        fi ;;
    esac
done
for m in " binding-free-after-exit=true$" " binding-free-after-crash=true$"; do
    if ! tr -d "\r" < "$log" | grep -q "$m"; then
        echo "qemu-smoke: missing '$m' (ADR-121 T3 binding release, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
if [ "$(tr -d "\r" < "$log" | grep -c -x "libctos: udp-in-crash bind=1")" != 2 ]; then
    echo "qemu-smoke: crash variant did not bind port 9000 twice (ADR-121 T3)" >&2
    exit 1
fi
echo "qemu-smoke: EL0 UDP receive (ADR-121 T3) sample lines exact; negatives refused; binding freed after exit and crash"
if grep -q "fat: probe missed" "$log"; then
    echo "qemu-smoke: fat probe missed (FAT16 VFS /probe read did not run)" >&2
    exit 1
fi
if ! grep -q "fat: mount" "$log"; then
    echo "qemu-smoke: missing 'fat: mount' on serial (FAT16 BPB, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: read" "$log"; then
    echo "qemu-smoke: missing 'fat: read' on serial (VFS open/read /probe, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: write" "$log"; then
    echo "qemu-smoke: missing 'fat: write' on serial (VFS write /probe, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: rewrite" "$log"; then
    echo "qemu-smoke: missing 'fat: rewrite' on serial (restore /probe fat-hi, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: create" "$log"; then
    echo "qemu-smoke: missing 'fat: create' on serial (FAT create+/fwr, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: readdir" "$log"; then
    echo "qemu-smoke: missing 'fat: readdir' on serial (FAT16 root listing, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: entries" "$log"; then
    echo "qemu-smoke: missing 'fat: entries' on serial (FAT16 readdir count, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: delete" "$log"; then
    echo "qemu-smoke: missing 'fat: delete' on serial (FAT16 unlink /fdel, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: grow" "$log"; then
    echo "qemu-smoke: missing 'fat: grow' on serial (FAT16 multi-cluster grow /fgrow, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: mkdir" "$log"; then
    echo "qemu-smoke: missing 'fat: mkdir' on serial (FAT16 mkdir /fdir, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: nested" "$log"; then
    echo "qemu-smoke: missing 'fat: nested' on serial (FAT16 nested /fdir/nest, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: rmdir" "$log"; then
    echo "qemu-smoke: missing 'fat: rmdir' on serial (FAT16 empty rmdir, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fat: ok" "$log"; then
    echo "qemu-smoke: missing 'fat: ok' on serial (A7 FAT16 mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: FAT16 (A7) strings present"
echo "qemu-smoke: FAT16 readdir (ADR-056) strings present"
echo "qemu-smoke: FAT16 delete (ADR-057) strings present"
echo "qemu-smoke: FAT16 multi-cluster grow (ADR-064) strings present"
echo "qemu-smoke: FAT16 mkdir (ADR-073) strings present"
echo "qemu-smoke: FAT16 nested+rmdir (ADR-077) strings present"
# ADR-107: FAT32 on a second read-only virtio-blk (mkfs.fat -F 32 image).
# Fail closed: every marker, a fragmented BIG.BIN chain (jumps>=1), a root
# directory of >= 2 clusters, and no fat32: fail / probe missed.
if grep -q "fat32: fail\|fat32: probe missed" "$log"; then
    echo "qemu-smoke: FAT32 probe failed: $(grep -m1 'fat32: fail\|fat32: probe missed' "$log") (ADR-107)" >&2
    exit 1
fi
if ! grep -Eq "^fat32: mount clusters=[0-9]+ root=[0-9]+ fsinfo=ok" "$log"; then
    echo "qemu-smoke: missing 'fat32: mount' on serial (ADR-107 FAT32 BPB/FSInfo, qemu exit $qemu_ec)" >&2
    exit 1
fi
f32_clusters=$(sed -n 's/^fat32: mount clusters=\([0-9]*\) .*/\1/p' "$log" | head -1)
if [ "${f32_clusters:-0}" -lt 65525 ]; then
    echo "qemu-smoke: FAT32 cluster count ${f32_clusters:-?} is below 65525 (not FAT32, ADR-107)" >&2
    exit 1
fi
if ! grep -q "^fat32: read /probe32.txt bytes=9" "$log"; then
    echo "qemu-smoke: missing 'fat32: read /probe32.txt bytes=9' (ADR-107, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -Eq "^fat32: chain /big.bin clusters=6 jumps=[1-9][0-9]* bytes=3000" "$log"; then
    echo "qemu-smoke: missing fragmented 'fat32: chain /big.bin' (ADR-107 FAT32 table walk, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -Eq "^fat32: root-chain clusters=([2-9]|[1-9][0-9]+) last=found" "$log"; then
    echo "qemu-smoke: missing 'fat32: root-chain' with >=2 clusters (ADR-107, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "^fat32: ok" "$log"; then
    echo "qemu-smoke: missing 'fat32: ok' on serial (ADR-107, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: FAT32 (ADR-107) strings present (clusters=$f32_clusters)"
# ADR-107 negative: same kernel, FAT32 image with the root chain broken
# (FAT[root] = free). The guest must say bad-chain and never fat32: ok.
f32_bad=$(mktemp)
"$ROOT/scripts/mkfat32.sh" "$f32_bad.good"
"$ROOT/scripts/mkfat32.sh" --corrupt "$f32_bad.good" "$f32_bad"
neg_log=$(mktemp)
# Own FAT16 copy: the main boot's FAT16 image is host-checked later (ADR-050).
neg_blk=$(mktemp)
set +e
CTOS_BLK_IMAGE="$neg_blk" CTOS_FAT32_IMAGE="$f32_bad" CTOS_QEMU_STOP_AT="fat32: probe missed" \
    CTOS_QEMU_TIMEOUT="$TIMEOUT_SECS" python3 "$ROOT/scripts/qemu-serial-inject.py" \
    "$elf" >"$neg_log" 2>&1
set -e
rm -f "$f32_bad" "$f32_bad.good" "$neg_blk"
if grep -q "^fat32: ok" "$neg_log"; then
    echo "qemu-smoke: FAT32 negative printed fat32: ok on a broken root chain (ADR-107)" >&2
    rm -f "$neg_log"; exit 1
fi
if ! grep -q "^fat32: fail reason=bad-chain" "$neg_log"; then
    echo "qemu-smoke: FAT32 negative missing 'fat32: fail reason=bad-chain' (ADR-107)" >&2
    grep "fat32:" "$neg_log" >&2 || true
    rm -f "$neg_log"; exit 1
fi
if ! grep -q "^fat: ok" "$neg_log"; then
    echo "qemu-smoke: FAT32 negative boot lost FAT16 'fat: ok' (ADR-107: FAT16 must still work)" >&2
    rm -f "$neg_log"; exit 1
fi
rm -f "$neg_log"
echo "qemu-smoke: FAT32 negative (broken root chain) fails closed; FAT16 still ok (ADR-107)"
# ADR-065: FAT-vs-memfs read CNTPCT pair (raw ticks; not a bench / percent).
if grep -q "perf: fat-read missed" "$log"; then
    echo "qemu-smoke: fat-read probe missed (CNTPCT around FAT VFS read did not advance)" >&2
    exit 1
fi
if ! grep -q "perf: fat-read" "$log"; then
    echo "qemu-smoke: missing 'perf: fat-read' on serial (ADR-065 FAT read CNTPCT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "perf: memfs-read missed" "$log"; then
    echo "qemu-smoke: memfs-read probe missed (CNTPCT around memfs read did not advance)" >&2
    exit 1
fi
if ! grep -q "perf: memfs-read" "$log"; then
    echo "qemu-smoke: missing 'perf: memfs-read' on serial (ADR-065 memfs read CNTPCT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "perf: fs-read-delta" "$log"; then
    echo "qemu-smoke: missing 'perf: fs-read-delta' on serial (ADR-065 compared pair, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -E -q 'perf: fs-read-delta.*(faster|slower|percent|%)' "$log"; then
    echo "qemu-smoke: fs-read-delta must not claim faster/slower/percent" >&2
    exit 1
fi
echo "qemu-smoke: ADR-065 FAT-vs-memfs read CNTPCT pair present"
# ADR-051: FAT-vs-memfs write CNTPCT pair (raw ticks; not a bench / percent).
if grep -q "perf: fat-write missed" "$log"; then
    echo "qemu-smoke: fat-write probe missed (CNTPCT around FAT VFS write did not advance)" >&2
    exit 1
fi
if ! grep -q "perf: fat-write" "$log"; then
    echo "qemu-smoke: missing 'perf: fat-write' on serial (ADR-051 FAT write CNTPCT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "perf: memfs-write missed" "$log"; then
    echo "qemu-smoke: memfs-write probe missed (CNTPCT around memfs write did not advance)" >&2
    exit 1
fi
if ! grep -q "perf: memfs-write" "$log"; then
    echo "qemu-smoke: missing 'perf: memfs-write' on serial (ADR-051 memfs write CNTPCT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "perf: fs-write-delta" "$log"; then
    echo "qemu-smoke: missing 'perf: fs-write-delta' on serial (ADR-051 compared pair, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -E -q 'perf: fs-write-delta.*(faster|slower|percent|%)' "$log"; then
    echo "qemu-smoke: fs-write-delta must not claim faster/slower/percent" >&2
    exit 1
fi
echo "qemu-smoke: ADR-051 FAT-vs-memfs write CNTPCT pair present"
# Host-visible write: guest left /fwr = fat-nw on the raw image (ADR-050).
if ! python3 "$ROOT/scripts/mkfat16.py" --check-write "$img"; then
    echo "qemu-smoke: host FAT write check failed (guest /fwr not on image)" >&2
    exit 1
fi
echo "qemu-smoke: FAT16 write (ADR-050) host-check ok"
if grep -q "slot: probe missed" "$log"; then
    echo "qemu-smoke: slot probe missed (FAT /hello load path did not run)" >&2
    exit 1
fi
if grep -q "slot: embed" "$log"; then
    echo "qemu-smoke: slot used the A3 embed (A9 path must be FAT /hello)" >&2
    exit 1
fi
if ! grep -q "slot: fat" "$log"; then
    echo "qemu-smoke: missing 'slot: fat' on serial (A9 FAT /hello read, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "slot: mapped" "$log"; then
    echo "qemu-smoke: missing 'slot: mapped' on serial (A9 PT_LOAD map, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "slot: ok" "$log"; then
    echo "qemu-smoke: missing 'slot: ok' on serial (A9 OS/app slot first cut, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "fsdemo: probe missed" "$log"; then
    echo "qemu-smoke: fsdemo probe missed (FAT /fsdemo load path did not run)" >&2
    exit 1
fi
if ! grep -q "fsdemo: fat" "$log"; then
    echo "qemu-smoke: missing 'fsdemo: fat' on serial (ADR-059 FAT /fsdemo read, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fsdemo: mapped" "$log"; then
    echo "qemu-smoke: missing 'fsdemo: mapped' on serial (ADR-059 PT_LOAD map, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: fs-hi" "$log"; then
    echo "qemu-smoke: missing 'libctos: fs-hi' on serial (fs-libctos uart_write, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: fs-ok" "$log"; then
    echo "qemu-smoke: missing 'libctos: fs-ok' on serial (fs-libctos VFS trip, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "libctos: fs-fail" "$log"; then
    echo "qemu-smoke: saw 'libctos: fs-fail' on serial (fs-libctos VFS trip failed, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fsdemo: ok" "$log"; then
    echo "qemu-smoke: missing 'fsdemo: ok' on serial (ADR-059 second sample, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-059 fs-libctos /fsdemo strings present"

if grep -q "fatdemo: probe missed" "$log"; then
    echo "qemu-smoke: fatdemo probe missed (FAT /fatdemo load path did not run)" >&2
    exit 1
fi
if ! grep -q "fatdemo: fat" "$log"; then
    echo "qemu-smoke: missing 'fatdemo: fat' on serial (ADR-061 FAT /fatdemo read, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fatdemo: mapped" "$log"; then
    echo "qemu-smoke: missing 'fatdemo: mapped' on serial (ADR-061 PT_LOAD map, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: fat-hi" "$log"; then
    echo "qemu-smoke: missing 'libctos: fat-hi' on serial (fat-libctos uart_write, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: fat-ok" "$log"; then
    echo "qemu-smoke: missing 'libctos: fat-ok' on serial (fat-libctos FAT VFS trip, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: fat-grow" "$log"; then
    echo "qemu-smoke: missing 'libctos: fat-grow' on serial (fat-libctos multi-cluster write, qemu exit $qemu_ec)" >&2
    exit 1
fi
# ADR-114 R2a: EL0 fs_unlink (SYS 29) deletes /egrow, a re-open fails, a second
# unlink says Missing, a bad path says BadPath. fat-libctos prints fat-unlink
# only when all four hold; any miss prints fat-fail (rejected just below).
if ! grep -q "libctos: fat-unlink" "$log"; then
    echo "qemu-smoke: missing 'libctos: fat-unlink' on serial (fat-libctos EL0 fs_unlink, ADR-114 R2a, qemu exit $qemu_ec)" >&2
    exit 1
fi
# ADR-114 R2d: EL0 fs_sync (SYS 31) + fs_rename (SYS 30): write+sync+rename moves the
# bytes, a rename onto an existing file replaces it, and missing source / bad paths /
# rename onto itself / sync of a bad or closed fd are all refused. fat-libctos prints
# fat-rename only when every one of those holds.
if ! grep -q "libctos: fat-rename" "$log"; then
    echo "qemu-smoke: missing 'libctos: fat-rename' on serial (fat-libctos EL0 fs_rename + fs_sync, ADR-114 R2d, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "libctos: fat-fail" "$log"; then
    echo "qemu-smoke: saw 'libctos: fat-fail' on serial (fat-libctos FAT VFS trip failed, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "fatdemo: ok" "$log"; then
    echo "qemu-smoke: missing 'fatdemo: ok' on serial (ADR-061 third sample, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-061 fat-libctos /fatdemo strings present"

if grep -q "yldemo: probe missed" "$log"; then
    echo "qemu-smoke: yldemo probe missed (FAT /yldemo load path did not run)" >&2
    exit 1
fi
if ! grep -q "yldemo: fat" "$log"; then
    echo "qemu-smoke: missing 'yldemo: fat' on serial (ADR-062 FAT /yldemo read, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "yldemo: mapped" "$log"; then
    echo "qemu-smoke: missing 'yldemo: mapped' on serial (ADR-062 PT_LOAD map, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: yld-hi" "$log"; then
    echo "qemu-smoke: missing 'libctos: yld-hi' on serial (yield-libctos uart_write, qemu exit $qemu_ec)" >&2
    exit 1
fi
# Several cooperative beats (more than hello's single yield).
beat_n=$(grep -c "libctos: beat" "$log" || true)
if [ "${beat_n:-0}" -lt 3 ]; then
    echo "qemu-smoke: expected >=3 'libctos: beat' on serial (got ${beat_n:-0}; ADR-062 yield rounds, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: yld-ok" "$log"; then
    echo "qemu-smoke: missing 'libctos: yld-ok' on serial (yield-libctos yield rounds, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "yldemo: ok" "$log"; then
    echo "qemu-smoke: missing 'yldemo: ok' on serial (ADR-062 fourth sample, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-062 yield-libctos /yldemo strings present"
if grep -q "netdemo: probe missed" "$log"; then
    echo "qemu-smoke: netdemo probe missed (FAT /netdemo load path did not run)" >&2
    exit 1
fi
if ! grep -q "netdemo: fat" "$log"; then
    echo "qemu-smoke: missing 'netdemo: fat' on serial (ADR-068 FAT /netdemo read, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "netdemo: mapped" "$log"; then
    echo "qemu-smoke: missing 'netdemo: mapped' on serial (ADR-068 PT_LOAD map, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: net-hi" "$log"; then
    echo "qemu-smoke: missing 'libctos: net-hi' on serial (net-libctos uart_write, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: net-mac" "$log"; then
    echo "qemu-smoke: missing 'libctos: net-mac' on serial (net-libctos net_mac SVC, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: net-ok" "$log"; then
    echo "qemu-smoke: missing 'libctos: net-ok' on serial (net-libctos net_ping SVC, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "netdemo: ok" "$log"; then
    echo "qemu-smoke: missing 'netdemo: ok' on serial (ADR-068 fifth sample, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-068 net-libctos /netdemo strings present"
if grep -q "udpdemo: probe missed" "$log"; then
    echo "qemu-smoke: udpdemo probe missed (FAT /udpdemo load path did not run)" >&2
    exit 1
fi
if ! grep -q "udpdemo: fat" "$log"; then
    echo "qemu-smoke: missing 'udpdemo: fat' on serial (ADR-071 FAT /udpdemo read, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "udpdemo: mapped" "$log"; then
    echo "qemu-smoke: missing 'udpdemo: mapped' on serial (ADR-071 PT_LOAD map, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: udp-hi" "$log"; then
    echo "qemu-smoke: missing 'libctos: udp-hi' on serial (udp-libctos uart_write, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: udp-ok" "$log"; then
    echo "qemu-smoke: missing 'libctos: udp-ok' on serial (udp-libctos net_udp_dns SVC, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "libctos: udp-fail" "$log"; then
    echo "qemu-smoke: saw 'libctos: udp-fail' on serial (udp-libctos net_udp_dns failed, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "udpdemo: ok" "$log"; then
    echo "qemu-smoke: missing 'udpdemo: ok' on serial (ADR-071 sixth sample, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-071 udp-libctos /udpdemo strings present"
if grep -q "mkdemo: probe missed" "$log"; then
    echo "qemu-smoke: mkdemo probe missed (FAT /mkdemo load path did not run)" >&2
    exit 1
fi
if ! grep -q "mkdemo: fat" "$log"; then
    echo "qemu-smoke: missing 'mkdemo: fat' on serial (ADR-075 FAT /mkdemo read, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "mkdemo: mapped" "$log"; then
    echo "qemu-smoke: missing 'mkdemo: mapped' on serial (ADR-075 PT_LOAD map, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: mkdir-hi" "$log"; then
    echo "qemu-smoke: missing 'libctos: mkdir-hi' on serial (mkdir-libctos uart_write, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: mkdir-ok" "$log"; then
    echo "qemu-smoke: missing 'libctos: mkdir-ok' on serial (mkdir-libctos fs_mkdir SVC, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "libctos: mkdir-fail" "$log"; then
    echo "qemu-smoke: saw 'libctos: mkdir-fail' on serial (mkdir-libctos fs_mkdir failed, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "mkdemo: ok" "$log"; then
    echo "qemu-smoke: missing 'mkdemo: ok' on serial (ADR-075 seventh sample, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-075 mkdir-libctos /mkdemo strings present"
if grep -q "tcpdemo: probe missed" "$log"; then
    echo "qemu-smoke: tcpdemo probe missed (FAT /tcpdemo load path did not run)" >&2
    exit 1
fi
if ! grep -q "tcpdemo: fat" "$log"; then
    echo "qemu-smoke: missing 'tcpdemo: fat' on serial (ADR-076 FAT /tcpdemo read, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "tcpdemo: mapped" "$log"; then
    echo "qemu-smoke: missing 'tcpdemo: mapped' on serial (ADR-076 PT_LOAD map, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: tcp-hi" "$log"; then
    echo "qemu-smoke: missing 'libctos: tcp-hi' on serial (tcp-libctos uart_write, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "libctos: tcp-ok" "$log"; then
    echo "qemu-smoke: missing 'libctos: tcp-ok' on serial (tcp-libctos net_tcp_echo SVC, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "libctos: tcp-fail" "$log"; then
    echo "qemu-smoke: saw 'libctos: tcp-fail' on serial (tcp-libctos net_tcp_echo failed, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "tcpdemo: ok" "$log"; then
    echo "qemu-smoke: missing 'tcpdemo: ok' on serial (ADR-076 eighth sample, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-076 tcp-libctos /tcpdemo strings present"
# ADR-114 R2b + R2c: first target workload app (R1 record spec + CNTPCT ticks).
# Markers, then a byte-for-byte host compare of the guest-written /workout.
if grep -q "workapp: probe missed" "$log"; then
    echo "qemu-smoke: workapp probe missed (FAT /workapp run did not pass: wrong marker, nonzero exit, or load fail)" >&2
    exit 1
fi
if grep -q "work: fail reason=" "$log"; then
    echo "qemu-smoke: saw 'work: fail reason=' on serial (ADR-114 R2b app whole-run failure, qemu exit $qemu_ec)" >&2
    exit 1
fi
for need in "workapp: fat" "libctos: work-hi" "workapp: mapped" "workapp: ok"; do
    if ! grep -q "$need" "$log"; then
        echo "qemu-smoke: missing '$need' on serial (ADR-114 R2b /workapp, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
work_prefix=$(tail -n 1 "$workout_golden" | sed 's/^ok=\([0-9]*\) rejected=\([0-9]*\)$/work: ok records=\1 rejected=\2 ticks=/')
if ! grep -E -q "^${work_prefix}[1-9][0-9]*[[:space:]]*$" "$log"; then
    echo "qemu-smoke: missing '$work_prefix<n>' with n>0 on serial (ADR-114 R2c ticks, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -E -q '^work: ok .*(faster|slower|percent|%)' "$log"; then
    echo "qemu-smoke: work: ok must not claim faster/slower/percent" >&2
    exit 1
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-workout "$workout_golden" "$img"; then
    echo "qemu-smoke: guest /workout differs from $workout_golden (ADR-114 R2b byte compare)" >&2
    exit 1
fi
# Step 4a (ADR-122): bare-metal engine-core GGUF Q8_0 probe + EL0 /inferapp parity.
if grep -E -q 'infer: (fail|engine-core fail|engine-core mismatch|probe missed)|inferapp: (fail|probe missed)' "$log"; then
    echo "qemu-smoke: saw Step 4a inference failure marker on serial (qemu exit $qemu_ec)" >&2
    exit 1
fi
for need in "infer: engine-core ok quant=q8_0 backend=scalar tokens=0,9,15,10,9,15 " "inferapp: fat" "libctos: infer-hi" "infer: ok samples=10 matched=10 ticks=" "inferapp: ok pages=3 "; do
    if ! grep -q "$need" "$log"; then
        echo "qemu-smoke: missing '$need' on serial (Step 4a / ADR-122, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
if ! python3 "$ROOT/scripts/mkfat16.py" --check-inferout "$inferout_golden" "$img"; then
    echo "qemu-smoke: guest /inferout differs from $inferout_golden (Step 4a byte compare)" >&2
    exit 1
fi
echo "qemu-smoke: Step 4a bare-metal engine-core (Q8_0) + EL0 /inferapp (/inferout exact) ok"

# Step 4b (ADR-123): hardware FP/NEON enable + FAT16 >64 KiB RO model (/modelq4) simd-neon parity.
if grep -E -q 'infer4b: (fail|probe missed)' "$log"; then
    echo "qemu-smoke: saw Step 4b inference failure marker on serial (qemu exit $qemu_ec)" >&2
    exit 1
fi
for need in "infer4b: fp fpen=1 simd=simd-neon" "infer4b: ok model=/modelq4 bytes=111520 backend=simd-neon tokens=224,224,221,221,221,221 "; do
    if ! grep -F -q "$need" "$log"; then
        echo "qemu-smoke: missing '$need' on serial (Step 4b / ADR-123, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
echo "qemu-smoke: Step 4b FP/NEON + FAT16 RO model (/modelq4, 111520 B) simd-neon parity ok"

# Step 4b follow-up (ADR-124): EL0 tiny LM (/lmapp + /modelq4) simd-neon parity.
if grep -E -q "lmapp: fail|lm: fail" "$log"; then
    echo "qemu-smoke: saw EL0 tiny LM failure marker on serial (qemu exit $qemu_ec)" >&2
    exit 1
fi
for need in "libctos: lm-hi" "lm: ok t=224,224,221,221,221,221 l=0x" " b=143520" "lmapp: ok model=/modelq4 bytes=111520 backend=simd-neon tokens=224,224,221,221,221,221 " " budget=143520 " " parity=exact"; do
    if ! grep -F -q "$need" "$log"; then
        echo "qemu-smoke: missing $need on serial (ADR-124 EL0 tiny LM, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
echo "qemu-smoke: ADR-124 EL0 tiny LM (/lmapp + /modelq4, 111520 B) simd-neon parity ok"

# ADR-125: EL0 /lmapp decodes its generated tokens to text with engine-core's
# no_std Tokenizer (model GGUF tokenizer.ggml.tokens, skip_special) and emits
# "lm: text=<utf-8>" before the unchanged "lm: ok" parity line. Both Step 4b
# fixtures decode to six U+FFFD (EF BF BD); the kernel probe requires the EL0
# bytes to equal its own engine-core decode and logs text_parity=exact.
lm_text_line=$(printf 'lm: text=\357\277\275\357\277\275\357\277\275\357\277\275\357\277\275\357\277\275')
for need in "$lm_text_line" "text_bytes=18 text_parity=exact"; do
    if ! grep -F -q "$need" "$log"; then
        echo "qemu-smoke: missing ADR-125 EL0 decoded-text marker on serial (qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
if grep -E -q "lm: fail reason=(tokenizer|decode|text_len)" "$log"; then
    echo "qemu-smoke: saw ADR-125 EL0 decoded-text failure marker on serial (qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-125 EL0 tiny LM decoded text (/lmapp + /modelq4, text_bytes=18) host parity ok"

# ADR-126: EL0 /lmapp runs the real trained stories260K Q4_0 model (/stories,
# 277,024 B) at bounded ctx 32 on "Once upon a time" with host parity.
for need in "lm: text=, there was a little g" "lm: ok t=432,383,286,261,376,298 l=0x" " b=309568" "lmapp: ok model=/stories bytes=277024 backend=simd-neon tokens=432,383,286,261,376,298 " " budget=309568 " " parity=exact text_bytes=22 text_parity=exact"; do
    if ! grep -F -q "$need" "$log"; then
        echo "qemu-smoke: missing $need on serial (ADR-126 EL0 stories260K, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
echo "qemu-smoke: ADR-126 EL0 stories260K (/lmapp + /stories, 277024 B, text_bytes=22) host parity ok"
# ADR-127: EL0 /lmapp built with +dotprod keeps bit-exact host logits.
for need in "lmapp: ok model=/modelq4 bytes=111520 backend=simd-neon tokens=224,224,221,221,221,221 logit_bits=0x4039375f budget=143520 " "lmapp: ok model=/stories bytes=277024 backend=simd-neon tokens=432,383,286,261,376,298 logit_bits=0x418c8ff6 budget=309568 "; do
    if ! grep -F -q "$need" "$log"; then
        echo "qemu-smoke: missing $need on serial (ADR-127 EL0 /lmapp +dotprod, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
echo "qemu-smoke: ADR-127 EL0 /lmapp +dotprod bit-exact host logits ok"
# Fail-closed negatives: the compare must catch a one-byte corruption and a
# missing trailer (incomplete output), or it proves nothing.
work_bad=$(mktemp)
cp -f "$workout_golden" "$work_bad"
python3 -c 'import sys; p=sys.argv[1]; b=bytearray(open(p,"rb").read()); b[0]^=1; open(p,"wb").write(b)' "$work_bad"
if python3 "$ROOT/scripts/mkfat16.py" --check-workout "$work_bad" "$img" >/dev/null 2>&1; then
    rm -f "$work_bad"
    echo "qemu-smoke: corrupted golden workout was NOT caught (ADR-114 R2b compare is not fail-closed)" >&2
    exit 1
fi
head -n -1 "$workout_golden" > "$work_bad"
if python3 -B -c 'import sys; sys.path.insert(0, sys.argv[1]); import mkfat16; sys.exit(0 if mkfat16.workout_complete(open(sys.argv[2],"rb").read()) else 1)' "$ROOT/scripts" "$work_bad"; then
    rm -f "$work_bad"
    echo "qemu-smoke: /workout without a trailer counted as complete (ADR-114 R1 rule not enforced)" >&2
    exit 1
fi
rm -f "$work_bad"
# ADR-114 R2d: the image started with a stale /worktmp and a stale complete /workout.
# `--check-workout` above already required /worktmp gone and /workout == golden, so
# both were handled. Prove the leftover check itself is live: a freshly built
# stale-work image (a /worktmp present, /workout stale) must be rejected, and the
# message must name WORKTMP (the temp check fires first).
stale_img=$(mktemp)
python3 "$ROOT/scripts/mkfat16.py" --app "$app" --app9 "$app9" --workin "$workin" --stale-work "$stale_img" >/dev/null
if python3 "$ROOT/scripts/mkfat16.py" --check-workout "$workout_golden" "$stale_img" >/dev/null 2>"$stale_img.err"; then
    rm -f "$stale_img" "$stale_img.err"
    echo "qemu-smoke: stale /worktmp + stale /workout image was NOT rejected (ADR-114 R2d leftover check is not fail-closed)" >&2
    exit 1
fi
if ! grep -q "WORKTMP still present" "$stale_img.err"; then
    cat "$stale_img.err" >&2
    rm -f "$stale_img" "$stale_img.err"
    echo "qemu-smoke: stale image rejected for the wrong reason (ADR-114 R2d expected 'WORKTMP still present')" >&2
    exit 1
fi
rm -f "$stale_img" "$stale_img.err"
echo "qemu-smoke: ADR-114 R2d work-libctos /workapp ok (write /worktmp, fs_sync, fs_rename over /workout); stale /worktmp removed + stale /workout replaced; /workout == golden ($(wc -c < "$workout_golden" | tr -d ' ') bytes); ticks>0 present; corrupted golden + no-trailer + leftover temp caught"
# ADR-069: EL0 net_ping CNTPCT (prefix only — tick values vary under TCG).
if grep -q "perf: net-ping missed" "$log"; then
    echo "qemu-smoke: net-ping probe missed (CNTPCT around EL0 net_ping did not advance)" >&2
    exit 1
fi
if ! grep -q "perf: net-ping" "$log"; then
    echo "qemu-smoke: missing 'perf: net-ping' on serial (ADR-069 net_ping CNTPCT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -E -q 'perf: net-ping.*(faster|slower|percent|%)' "$log"; then
    echo "qemu-smoke: net-ping must not claim faster/slower/percent" >&2
    exit 1
fi
echo "qemu-smoke: ADR-069 net-ping CNTPCT marker present"
# ADR-072: EL0 net_udp_dns CNTPCT (prefix only — tick values vary under TCG).
if grep -q "perf: udp-dns missed" "$log"; then
    echo "qemu-smoke: udp-dns probe missed (CNTPCT around EL0 net_udp_dns did not advance)" >&2
    exit 1
fi
if ! grep -q "perf: udp-dns" "$log"; then
    echo "qemu-smoke: missing 'perf: udp-dns' on serial (ADR-072 net_udp_dns CNTPCT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -E -q 'perf: udp-dns.*(faster|slower|percent|%)' "$log"; then
    echo "qemu-smoke: udp-dns must not claim faster/slower/percent" >&2
    exit 1
fi
echo "qemu-smoke: ADR-072 udp-dns CNTPCT marker present"
# ADR-078: EL0 net_tcp_echo CNTPCT (prefix only — tick values vary under TCG).
if grep -q "perf: tcp-echo missed" "$log"; then
    echo "qemu-smoke: tcp-echo probe missed (CNTPCT around EL0 net_tcp_echo did not advance)" >&2
    exit 1
fi
if ! grep -q "perf: tcp-echo" "$log"; then
    echo "qemu-smoke: missing 'perf: tcp-echo' on serial (ADR-078 net_tcp_echo CNTPCT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -E -q 'perf: tcp-echo.*(faster|slower|percent|%)' "$log"; then
    echo "qemu-smoke: tcp-echo must not claim faster/slower/percent" >&2
    exit 1
fi
echo "qemu-smoke: ADR-078 tcp-echo CNTPCT marker present"
if grep -q "perf: app-load missed" "$log"; then
    echo "qemu-smoke: app-load probe missed (CNTPCT around FAT load did not advance)" >&2
    exit 1
fi
if ! grep -q "perf: app-load" "$log"; then
    echo "qemu-smoke: missing 'perf: app-load' on serial (A9 load CNTPCT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "perf: embed-load missed" "$log"; then
    echo "qemu-smoke: embed-load probe missed (ADR-046 CNTPCT around linked-in trip)" >&2
    exit 1
fi
if ! grep -q "perf: embed-load" "$log"; then
    echo "qemu-smoke: missing 'perf: embed-load' on serial (ADR-046 probe-only, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "perf: slot-delta" "$log"; then
    echo "qemu-smoke: missing 'perf: slot-delta' on serial (ADR-046 compared pair, qemu exit $qemu_ec)" >&2
    exit 1
fi
# Honesty: pair line is ticks only — reject invented percent marketing.
if grep -E -q 'perf: slot-delta.*(faster|slower|percent|%)' "$log"; then
    echo "qemu-smoke: slot-delta must not claim faster/slower/percent" >&2
    exit 1
fi
echo "qemu-smoke: OS/app slot (A9) + ADR-046 slot-delta strings present"
if ! grep -q "$ASID" "$log"; then
    echo "qemu-smoke: missing '$ASID' on serial (NFR-10 ASID isolation mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "asid: probe missed" "$log"; then
    echo "qemu-smoke: asid probe missed (dual ASID / conflict path did not run)" >&2
    exit 1
fi
if grep -q "asid: stale" "$log"; then
    echo "qemu-smoke: asid stale TLB entry used across ASIDs (isolation Failed)" >&2
    exit 1
fi
if ! grep -q "asid: dual" "$log"; then
    echo "qemu-smoke: missing 'asid: dual' on serial (ASID 1 vs 2 data, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "asid: conflict" "$log"; then
    echo "qemu-smoke: missing 'asid: conflict' on serial (stale-entry fault, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: ASID isolation strings present"
if ! grep -q "$TTBR1" "$log"; then
    echo "qemu-smoke: missing '$TTBR1' on serial (NFR-10 TTBR1 private-page mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "ttbr1: probe missed" "$log"; then
    echo "qemu-smoke: ttbr1 probe missed (high-page EL1/EL0 path did not run)" >&2
    exit 1
fi
if grep -q "ttbr1: leaked" "$log"; then
    echo "qemu-smoke: ttbr1 leaked to EL0 (private page was visible)" >&2
    exit 1
fi
if ! grep -q "ttbr1: el1" "$log"; then
    echo "qemu-smoke: missing 'ttbr1: el1' on serial (EL1 high-page access, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ttbr1: no el0" "$log"; then
    echo "qemu-smoke: missing 'ttbr1: no el0' on serial (EL0 high-page DABORT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "ttbr1: exec missed" "$log"; then
    echo "qemu-smoke: ttbr1 exec missed (EL1 high-VA fetch path did not run)" >&2
    exit 1
fi
if ! grep -q "ttbr1: el1 exec" "$log"; then
    echo "qemu-smoke: missing 'ttbr1: el1 exec' on serial (EL1 TTBR1 fetch, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ttbr1: vbar" "$log"; then
    echo "qemu-smoke: missing 'ttbr1: vbar' on serial (VBAR high alias, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: TTBR1 private-page + high-VA exec strings present"
if ! grep -q "$IDENT" "$log"; then
    echo "qemu-smoke: missing '$IDENT' on serial (NFR-10 identity-tear mile, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "ident: probe missed" "$log"; then
    echo "qemu-smoke: ident probe missed (split / torn-page path did not run)" >&2
    exit 1
fi
if grep -q "ident: leaked" "$log"; then
    echo "qemu-smoke: ident leaked (torn identity page was still usable)" >&2
    exit 1
fi
if grep -q "ident: range missed" "$log"; then
    echo "qemu-smoke: ident range missed (dedicated identity text range stayed mapped)" >&2
    exit 1
fi
if grep -q "ident: reloc missed" "$log"; then
    echo "qemu-smoke: ident reloc missed (vtable / fn-pointer rewrite did not run)" >&2
    exit 1
fi
if grep -q "ident: live missed" "$log"; then
    echo "qemu-smoke: ident live missed (live identity .text after the stub stayed mapped)" >&2
    exit 1
fi
if grep -q "ident: ro-reloc missed" "$log"; then
    echo "qemu-smoke: ident ro-reloc missed (.rodata pointer rewrite did not run)" >&2
    exit 1
fi
if grep -q "ident: rodata missed" "$log"; then
    echo "qemu-smoke: ident rodata missed (identity .rodata stayed mapped)" >&2
    exit 1
fi
if ! grep -q "ident: jump" "$log"; then
    echo "qemu-smoke: missing 'ident: jump' on serial (high-VA continuation, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: reloc" "$log"; then
    echo "qemu-smoke: missing 'ident: reloc' on serial (high-VA vtable rewrite, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: range" "$log"; then
    echo "qemu-smoke: missing 'ident: range' on serial (identity .text range tear, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: live" "$log"; then
    echo "qemu-smoke: missing 'ident: live' on serial (live identity .text tear, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: ro-reloc" "$log"; then
    echo "qemu-smoke: missing 'ident: ro-reloc' on serial (identity .rodata pointer rewrite, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: rodata" "$log"; then
    echo "qemu-smoke: missing 'ident: rodata' on serial (identity .rodata tear, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: rodata-fault" "$log"; then
    echo "qemu-smoke: missing 'ident: rodata-fault' on serial (EL1 identity .rodata DABORT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: rodata-high" "$log"; then
    echo "qemu-smoke: missing 'ident: rodata-high' on serial (EL1 high .rodata load, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: split" "$log"; then
    echo "qemu-smoke: missing 'ident: split' on serial (TTBR1 RAM clone, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: fault" "$log"; then
    echo "qemu-smoke: missing 'ident: fault' on serial (EL1 identity IABORT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: high" "$log"; then
    echo "qemu-smoke: missing 'ident: high' on serial (EL1 high twin after tear, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: text" "$log"; then
    echo "qemu-smoke: missing 'ident: text' on serial (EL1 high fetch of torn .text, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: no el0" "$log"; then
    echo "qemu-smoke: missing 'ident: no el0' on serial (EL0 torn-page DABORT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "ident: data-reloc missed" "$log"; then
    echo "qemu-smoke: ident data-reloc missed (.data pointer rewrite did not run)" >&2
    exit 1
fi
if grep -q "ident: sp-high missed" "$log"; then
    echo "qemu-smoke: ident sp-high missed (SP was not relocated to the high twin)" >&2
    exit 1
fi
if grep -q "ident: data missed" "$log"; then
    echo "qemu-smoke: ident data missed (identity .data/.bss/stacks stayed mapped)" >&2
    exit 1
fi
if grep -q "ident: heap-reloc missed" "$log"; then
    echo "qemu-smoke: ident heap-reloc missed (heap pointer rewrite did not run)" >&2
    exit 1
fi
if grep -q "ident: heap missed" "$log"; then
    echo "qemu-smoke: ident heap missed (identity heap stayed mapped)" >&2
    exit 1
fi
if grep -q "ident: miss heap-ready" "$log"; then
    echo "qemu-smoke: identity heap tear did not publish" >&2
    exit 1
fi
if grep -q "ident: heap-stay" "$log"; then
    echo "qemu-smoke: ident heap-stay still printed (heap should be torn)" >&2
    exit 1
fi
if ! grep -q "ident: data-reloc" "$log"; then
    echo "qemu-smoke: missing 'ident: data-reloc' on serial (identity .data pointer rewrite, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: data lo=" "$log"; then
    echo "qemu-smoke: missing 'ident: data' on serial (identity .data tear, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: data-fault" "$log"; then
    echo "qemu-smoke: missing 'ident: data-fault' on serial (EL1 identity .data DABORT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: data-high" "$log"; then
    echo "qemu-smoke: missing 'ident: data-high' on serial (EL1 high .data load, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: heap-reloc" "$log"; then
    echo "qemu-smoke: missing 'ident: heap-reloc' on serial (identity heap pointer rewrite, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: heap lo=" "$log"; then
    echo "qemu-smoke: missing 'ident: heap' on serial (identity heap tear, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: heap-fault" "$log"; then
    echo "qemu-smoke: missing 'ident: heap-fault' on serial (EL1 identity heap DABORT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: heap-high" "$log"; then
    echo "qemu-smoke: missing 'ident: heap-high' on serial (EL1 high heap load, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: start-stay" "$log"; then
    echo "qemu-smoke: missing 'ident: start-stay' on serial (_start / 0x4008_0000 stay, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "ident: ram missed" "$log"; then
    echo "qemu-smoke: ident ram missed (leftover identity RAM stayed mapped)" >&2
    exit 1
fi
if grep -q "ident: miss ram-ready" "$log"; then
    echo "qemu-smoke: identity RAM tear did not publish" >&2
    exit 1
fi
if grep -q "ident: ram-stay" "$log"; then
    echo "qemu-smoke: ident ram-stay still printed (leftover identity RAM should be torn)" >&2
    exit 1
fi
if ! grep -q "ident: ram lo=" "$log"; then
    echo "qemu-smoke: missing 'ident: ram' on serial (leftover identity RAM tear, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: ram-fault" "$log"; then
    echo "qemu-smoke: missing 'ident: ram-fault' on serial (EL1 identity RAM DABORT, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "ident: ram-high" "$log"; then
    echo "qemu-smoke: missing 'ident: ram-high' on serial (EL1 high leftover RAM load, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: identity-tear strings present"
# ADR-087: RAM-side identity leftovers torn + fail-closed TTBR0 identity
# inventory (allowlist = I1 MMIO block + I3 boot-stub page) + planted-leak
# negative probe. `_start` stays (ident: start-stay above).
for m in "ident: low lo=" "ident: tail lo=" "ident: kend lo=" \
         "ident: low-fault" "ident: tail-fault" "ident: kend-fault" \
         "ident: inv k=" "ident: inv-range k lo=0x40080000 hi=0x40081000" \
         "ident: inv-neg k caught" "ident: inv-neg u caught" "ident: inv-neg clean" \
         "ident: inv-ok allow=stub" "ident: mmio-high gic=0xffffff8008000000 uart=0xffffff8009000000 virtio=0xffffff800a000000" \
         "ident: mmio lo=0x0 hi=0x40000000" "ident: mmio-fault va=0x9000018"; do
    if ! grep -q "$m" "$log"; then
        echo "qemu-smoke: missing '$m' on serial (ADR-087 identity inventory, qemu exit $qemu_ec)" >&2
        exit 1
    fi
done
for m in "ident: mmio missed" "ident: mmio-high missed" "ident: miss mmio-ready" "ident: miss mmio-fault" \
         "ident: inv-range k lo=0x0 " "ident: inv-range a lo=0x0 " "ident: left missed" "ident: inv missed" "ident: inv-leak" "ident: inv-neg missed" \
         "ident: miss left-ready" "ident: miss low-fault" "ident: miss tail-fault" "ident: miss kend-fault"; do
    if grep -q "$m" "$log"; then
        echo "qemu-smoke: '$m' on serial (ADR-087 identity leftover / leak, qemu exit $qemu_ec)" >&2
        grep "ident: inv" "$log" >&2 || true
        exit 1
    fi
done
if ! grep -E -q '^ident: inv k=1 u=1 a=1 leaks=0' "$log"; then
    echo "qemu-smoke: 'ident: inv' did not report k=1 u=1 a=1 leaks=0 (ADR-087/088: only the _start stub page)" >&2
    exit 1
fi
# ADR-100: the default kernel is one core (ADR-091 rev 4 scope). No `smp:`
# line may appear on the default serial; the opt-in path is separate.
if tr -d '\r' <"$log" | grep -a -q '^smp:'; then
    echo "qemu-smoke: 'smp:' marker on the default one-core serial (ADR-100)" >&2
    exit 1
fi
echo "qemu-smoke: default one-core (no smp: markers, ADR-100)"
# ADR-092 (G1): fail-closed EL0-reachability walk over kernel / user /
# ASID-B TTBR0 + TTBR1. Live (hello-libctos standing at EL0) must see user
# pages and no leak; steady state must be empty; four planted leaves must be
# caught under their rule. (G2): EL0 stores to kernel data (TTBR1) and to an
# EL0-RO page must permission-fault with WnR=1 and FAR = target.
for re in '^el0-reach: live k=[1-9][0-9]* u=[1-9][0-9]* a=[0-9]+ h=0 pages=[1-9][0-9]* leaks=0[[:space:]]*$' \
          '^el0-reach: steady k=0 u=0 a=0 h=0 pages=0 leaks=0[[:space:]]*$' \
          '^el0-reach: neg kernel-pa caught va=0x80007000 roots=k,u why=kernel-pa[[:space:]]*$' \
          '^el0-reach: neg va caught va=0x80190000 roots=k,u why=va[[:space:]]*$' \
          '^el0-reach: neg ttbr1 caught va=0xffffff8000100000 roots=h why=ttbr1[[:space:]]*$' \
          '^el0-reach: neg el0-wx caught va=0x80002000 roots=k,u why=el0-wx[[:space:]]*$' \
          '^el0-reach: neg clean[[:space:]]*$' \
          '^el0-reach: ok allow=app-hdr\[0x80000000,0x80001000\),app-text\[0x80002000,0x80003000\),crt-stack-pan\[0x80003000,0x80004000\),user-stack\[0x80007000,0x80008000\),store-ro\[0x80009000,0x8000a000\),lm-ro\[0x80010000,0x80020000\),lm-text\[0x80020000,0x80058000\),lm-rw\[0x80058000,0x800f8000\),lm-model\[0x800f8000,0x80178000\)[[:space:]]*$' \
          '^el0: write-fault kernel va=(0xffffff80[0-9a-f]+) esr=0x9200004[def] far=\1 ec=0x24 wnr=1 dfsc=perm-l[123][[:space:]]*$' \
          '^el0: write-fault user-ro va=0x80009000 esr=0x9200004[def] far=0x80009000 ec=0x24 wnr=1 dfsc=perm-l[123][[:space:]]*$' \
          '^el0: write-ok kernel,user-ro[[:space:]]*$'; do
    if ! grep -E -q "$re" "$log"; then
        echo "qemu-smoke: missing /$re/ on serial (ADR-092 EL0 reach walk / EL0 write fault, qemu exit $qemu_ec)" >&2
        grep -E "el0-reach:|el0: write" "$log" >&2 || true
        exit 1
    fi
done
for m in "el0-reach: leak" "el0-reach: probe missed" "el0-reach: live missed" "el0-reach: live bad" \
         "missed slot-busy" "el0-reach: neg unclean" "el0: write-succeeded" "el0: write-bad"; do
    if grep -q "$m" "$log"; then
        echo "qemu-smoke: '$m' on serial (ADR-092 fail-closed, qemu exit $qemu_ec)" >&2
        grep -E "el0-reach:|el0: write" "$log" >&2 || true
        exit 1
    fi
done
if grep -E -q '^el0-reach: neg [a-z0-9-]+ missed' "$log"; then
    echo "qemu-smoke: an ADR-092 planted EL0-reachable leaf was not caught" >&2
    exit 1
fi
echo "qemu-smoke: EL0 reach walk + EL0 write-fault strings present (ADR-092)"
# ADR-094 (G4): syscall user pointers need EL0 permission on every page.
# Control: copy_to_user into an EL0-RW page lands 6 bytes. Then EL0 asks
# SYS_UART_WRITE to read the `_start` stub and a kernel-only window page, and
# SYS_NET_MAC (copy_to_user) to write its own execute-only text and an EL0-RO
# page: each must be refused (return 0, target unchanged).
for re in '^el0: sys-ptr control rw-data n=6[[:space:]]*$' \
          '^el0: sys-ptr denied kernel-stub[[:space:]]*$' \
          '^el0: sys-ptr denied kernel-window[[:space:]]*$' \
          '^el0: sys-ptr denied xo-text[[:space:]]*$' \
          '^el0: sys-ptr denied write-ro[[:space:]]*$' \
          '^el0: sys-ptr denied straddle[[:space:]]*$' \
          '^el0: sys-ptr denied sys=uart_write nr=17 read kernel-stub[[:space:]]*$' \
          '^el0: sys-ptr denied sys=fs_create nr=19 read kernel-stub[[:space:]]*$' \
          '^el0: sys-ptr denied sys=fs_open nr=20 read kernel-stub[[:space:]]*$' \
          '^el0: sys-ptr denied sys=fs_mkdir nr=27 read kernel-stub[[:space:]]*$' \
          '^el0: sys-ptr denied sys=fs_unlink nr=29 read kernel-stub[[:space:]]*$' \
          '^el0: sys-ptr denied sys=fs_rename nr=30 read kernel-stub[[:space:]]*$' \
          '^el0: sys-ptr denied sys=fs_rename_new nr=30 read kernel-stub[[:space:]]*$' \
          '^el0: sys-ptr denied sys=fs_write nr=22 read kernel-stub[[:space:]]*$' \
          '^el0: sys-ptr denied sys=fs_read nr=21 write xo-text[[:space:]]*$' \
          '^el0: sys-ptr denied sys=net_mac nr=24 write xo-text[[:space:]]*$' \
          '^el0: sys-ptr sweep syscalls=9 denied=9[[:space:]]*$' \
          '^el0: sys-ptr ok[[:space:]]*$'; do
    if ! grep -E -q "$re" "$log"; then
        echo "qemu-smoke: missing /$re/ on serial (ADR-094 syscall pointer permission, qemu exit $qemu_ec)" >&2
        grep -E "sys-ptr" "$log" >&2 || true
        exit 1
    fi
done
for m in "el0: sys-ptr leaked" "el0: sys-ptr bad" "el0: sys-ptr skip" "el0: sys-ptr probe missed"; do
    if grep -q "$m" "$log"; then
        echo "qemu-smoke: '$m' on serial (ADR-094 fail-closed, qemu exit $qemu_ec)" >&2
        grep -E "sys-ptr" "$log" >&2 || true
        exit 1
    fi
done
echo "qemu-smoke: syscall pointer EL0-permission strings present (ADR-094)"
# ADR-096: task-to-task EL0 isolation. Task B (ASID-B TTBR0, ASID 2) writes a
# sentinel to its private page at 0x80007000; task A (user TTBR0, ASID 1)
# then loads / stores the same VA with no TLBI of it in between and must take
# a translation fault without seeing B's sentinel, B's frame intact; A's
# TTBR0 has no leaf for B's frame. Same VA with A's own frame: each task sees
# and writes only its own frame.
for re in '^t2t: walk b-frame u-refs=0 u-el0=0 a-el0=1[[:space:]]*$' \
          '^t2t: b-own ok asid=2 va=0x80007000 val=0x7a5cb0b0[[:space:]]*$' \
          '^t2t: a-read fault asid=1 va=0x80007000 esr=0x9200000[4-7] far=0x80007000 ec=0x24 wnr=0 dfsc=trans-l[0-3] got=0x0 after-b no-tlbi[[:space:]]*$' \
          '^t2t: a-write fault asid=1 va=0x80007000 esr=0x9200004[4-7] far=0x80007000 ec=0x24 wnr=1 dfsc=trans-l[0-3] b-intact=true[[:space:]]*$' \
          '^t2t: walk same-va a-frame u-el0=1 a-el0=0 b-frame u-el0=0 a-el0=1[[:space:]]*$' \
          '^t2t: same-va a-sees-own asid=1 got=0x7a5ca0a0 b=0x7a5cb0b0[[:space:]]*$' \
          '^t2t: same-va a-write-own got=0x7a5ca2a2 b-intact=true[[:space:]]*$' \
          '^t2t: same-va b-sees-own asid=2 got=0x7a5cb0b0 a-intact=true[[:space:]]*$' \
          '^t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va[[:space:]]*$'; do
    if ! grep -E -q "$re" "$log"; then
        echo "qemu-smoke: missing /$re/ on serial (ADR-096 task-to-task isolation, qemu exit $qemu_ec)" >&2
        grep -E "t2t:" "$log" >&2 || true
        exit 1
    fi
done
for m in "t2t: leak" "t2t: bad" "t2t: probe missed"; do
    if grep -q "$m" "$log"; then
        echo "qemu-smoke: '$m' on serial (ADR-096 fail-closed, qemu exit $qemu_ec)" >&2
        grep -E "t2t:" "$log" >&2 || true
        exit 1
    fi
done
# Task B's sentinel must never appear on a task-A line.
if grep -E -q '^t2t: (a-|same-va a-).*got=0x7a5cb0b0' "$log"; then
    echo "qemu-smoke: task A observed task B's sentinel (ADR-096)" >&2
    exit 1
fi
echo "qemu-smoke: task-to-task EL0 isolation strings present (ADR-096)"
# ADR-097: EL0 app text is execute-only. Every app's `.rodata` lives on the
# ELF-header page (0x80000000, `app-hdr` slot, EL0 RO + NX) and `.text` alone
# on 0x80002000 (`app-text` slot, EL1 RO / EL0 none, UXN=0). EL0 must still
# execute its text and read its rodata, but an EL0 load of its own text must
# take a permission fault and a syscall given a text pointer must be refused.
# The EL0-reachability inventory must count the UXN=0 page (reach=uxn). The
# EL1 lines record facts: with PAN set the kernel still faults on the EL0-RO
# app-hdr page after EL0 trips, but QEMU cortex-a76 has no FEAT_EPAN
# (ID_AA64MMFR1_EL1.PAN=2), so an EL1 load of the XO text page does NOT fault
# (it reads the code word); an EL1 store faults (AP[2]=1). If the CPU model
# changes, this block fails and ADR-097 must be revisited.
for re in '^xo: pan live-syscall pstate-pan=1 sctlr-span=0[[:space:]]*$' \
          '^xo: live app=hello text va=0x80002000 ap=2 uxn=0 pxn=1 el0=x reach=1 hdr va=0x80000000 ap=3 uxn=1 el0=r rodata=0x80000[0-9a-f]{3} in-text=0 sys-read text=deny rodata=allow[[:space:]]*$' \
          '^xo: layout loader app-hdr va=0x80000000 ap=3 uxn=1 el0=r app-text va=0x80002000 ap=2 uxn=0 pxn=1 el0=x reach=uxn[[:space:]]*$' \
          '^xo: el0-exec ok entry=0x80002000 el0-rodata va=0x80000800 got=0x584f524441544131[[:space:]]*$' \
          '^xo: el0-read-text fault va=0x80002000 esr=0x9200000[c-f] far=0x80002000 ec=0x24 wnr=0 dfsc=perm-l[0-3] got=0x0[[:space:]]*$' \
          '^xo: el0-uart rodata-str ok[[:space:]]*$' \
          '^xo: sys-read rodata ok va=0x80000810 n=27[[:space:]]*$' \
          '^xo: sys-read text denied sys=uart_write nr=17 va=0x80002000 n=0 checks=1[[:space:]]*$' \
          '^xo: el1-pan control app-hdr va=0x80000800 mrs-pan=1 fault=yes spsr-pan=1 after-el0-trips[[:space:]]*$' \
          '^xo: el1-pan text va=0x80002000 fault=no match=true mmfr1-pan=2 epan=no[[:space:]]*$' \
          '^xo: el1-write text va=0x80002f00 fault=yes intact=true[[:space:]]*$' \
          '^xo: reach xo-plant caught va=0x80190000 roots=k,u why=va ap-el0=0 uxn=0[[:space:]]*$' \
          '^xo: ok text=el0-xo rodata=app-hdr el0-read=fault sys-read=deny slots=5[[:space:]]*$'; do
    if ! grep -a -E -q "$re" "$log"; then
        echo "qemu-smoke: missing /$re/ on serial (ADR-097 execute-only app text, qemu exit $qemu_ec)" >&2
        grep -a -E "xo:" "$log" >&2 || true
        exit 1
    fi
done
for m in "xo: leak" "xo: bad" "xo: probe missed" "xo: live missed"; do
    if grep -a -q "$m" "$log"; then
        echo "qemu-smoke: '$m' on serial (ADR-097 fail-closed, qemu exit $qemu_ec)" >&2
        grep -a -E "xo:" "$log" >&2 || true
        exit 1
    fi
done
# EL0 must never read a code word from its own text (the fault line carries got=0x0).
if grep -a -E -q '^xo: el0-read-text .*got=0x[0-9a-f]*[1-9a-f]' "$log"; then
    echo "qemu-smoke: EL0 read a nonzero word from its execute-only text (ADR-097)" >&2
    exit 1
fi
echo "qemu-smoke: EL0 execute-only text strings present (ADR-097)"
echo "qemu-smoke: ADR-087/088 identity inventory allowlist-only (stub) + MMIO high alias + plant caught"
if grep -q "pan: probe missed" "$log"; then
    echo "qemu-smoke: pan probe missed (ID_AA64MMFR1_EL1.PAN was not published)" >&2
    exit 1
fi
if grep -q "pan: enable missed" "$log"; then
    echo "qemu-smoke: pan enable missed (PSTATE.PAN / EL1-vs-EL0 fault did not land, ADR-080)" >&2
    exit 1
fi
# ADR-079/080: default -cpu cortex-a76 → pan: present + enable + el1-fault.
# Historical a57 pan: absent remains in the ledger only.
if ! grep -q "pan: id=" "$log"; then
    echo "qemu-smoke: missing 'pan: id=' on serial (PAN capability ID field, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "pan: present" "$log"; then
    echo "qemu-smoke: missing 'pan: present' on serial (FEAT_PAN on -cpu cortex-a76 / ADR-079, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "pan: absent" "$log"; then
    echo "qemu-smoke: unexpected 'pan: absent' on default -cpu cortex-a76 (ADR-079 expects present)" >&2
    exit 1
fi
if ! grep -q "pan: enabled" "$log"; then
    echo "qemu-smoke: missing 'pan: enabled' on serial (PSTATE.PAN / ADR-080, qemu exit $qemu_ec)" >&2
    exit 1
fi
if ! grep -q "pan: el1-fault" "$log"; then
    echo "qemu-smoke: missing 'pan: el1-fault' on serial (EL1-vs-EL0 permission fault / ADR-080, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: PAN capability + enable + el1-fault strings present"
# ADR-098: PAN must stay set while the kernel handles EL0 exceptions and after
# EL0 trips, not only at the ADR-080 boot probe (which runs before any EL0
# trip). Live: in the loaded app's SYS_YIELD handler, MRS PAN = 1 and
# SCTLR_EL1.SPAN = 0. After the app exits: MRS PAN = 1 and an EL1 load of an
# EL0-readable page takes a permission fault with SPSR.PAN set.
for re in '^pan: live-syscall pstate-pan=1 sctlr-span=0[[:space:]]*$' \
          '^pan: after-el0 trips=[1-9][0-9]* mrs-pan=1 el1-load va=0x80003000 fault=yes spsr-pan=1[[:space:]]*$' \
          '^pan: ok held boot,live-syscall,after-el0[[:space:]]*$'; do
    if ! grep -a -E -q "$re" "$log"; then
        echo "qemu-smoke: missing /$re/ on serial (ADR-098 PAN held during EL0 exceptions, qemu exit $qemu_ec)" >&2
        grep -a -E "pan:" "$log" >&2 || true
        exit 1
    fi
done
for m in "pan: lost" "pan: bad after-el0" "pan: held missed" "pan: held probe missed"; do
    if grep -a -q "$m" "$log"; then
        echo "qemu-smoke: '$m' on serial (ADR-098 fail-closed, qemu exit $qemu_ec)" >&2
        grep -a -E "pan:" "$log" >&2 || true
        exit 1
    fi
done
echo "qemu-smoke: PAN held during EL0 exception handling + after EL0 trips (ADR-098)"
if ! grep -q "$PERF" "$log"; then
    echo "qemu-smoke: missing '$PERF' on serial (NFR-07 CNTPCT path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "perf: probe missed" "$log"; then
    echo "qemu-smoke: perf probe missed (CNTPCT loop did not advance)" >&2
    exit 1
fi
echo "qemu-smoke: CNTPCT perf string present"
if ! grep -q "$BOOTDELTA" "$log"; then
    echo "qemu-smoke: missing '$BOOTDELTA' on serial (NFR-08 boot-delta path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "perf: boot-delta missed" "$log"; then
    echo "qemu-smoke: boot-delta probe missed (CNTPCT did not advance from early to ready)" >&2
    exit 1
fi
echo "qemu-smoke: boot-delta perf string present"
if ! grep -q "$IRQDELTA" "$log"; then
    echo "qemu-smoke: missing '$IRQDELTA' on serial (NFR-07 IRQ-delta path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "perf: irq-delta missed" "$log"; then
    echo "qemu-smoke: irq-delta probe missed (no CNTPCT−CVAL samples)" >&2
    exit 1
fi
echo "qemu-smoke: IRQ-delta perf string present"
if ! grep -q "$TICK" "$log"; then
    echo "qemu-smoke: missing '$TICK' on serial (FR-08 timer path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "timer: tick missed" "$log"; then
    echo "qemu-smoke: timer tick missed (CNTP/GIC path did not run)" >&2
    exit 1
fi
echo "qemu-smoke: timer tick string present"
if ! grep -q "$INPUT" "$log"; then
    echo "qemu-smoke: missing '$INPUT' on serial (FR-08 UART RX path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "input: rx missed" "$log"; then
    echo "qemu-smoke: UART RX missed (injected byte did not arrive)" >&2
    exit 1
fi
if grep -q "input: rx .*unexpected" "$log"; then
    echo "qemu-smoke: UART RX byte was not the injected probe" >&2
    exit 1
fi
echo "qemu-smoke: UART RX string present"
if ! grep -q "$BRK" "$log"; then
    echo "qemu-smoke: missing '$BRK' on serial (VBAR/BRK path, qemu exit $qemu_ec)" >&2
    exit 1
fi
echo "qemu-smoke: BRK handler string present"
if ! grep -q "$FATAL" "$log"; then
    echo "qemu-smoke: missing '$FATAL' on serial (FR-07 fatal path, qemu exit $qemu_ec)" >&2
    exit 1
fi
if grep -q "exception: fatal probe missed" "$log"; then
    echo "qemu-smoke: fatal probe missed (nested path did not run)" >&2
    exit 1
fi
echo "qemu-smoke: fatal nested string present"

# A9 leftover: same published app ELF on this OS (already grepped) and
# documented prior OS ba6541c (A9 merge; earliest main tip with FAT /hello).
# Invent nothing: that SHA is real and has the slot path. File presence of
# a stored kernel blob is not this probe — we build that commit.
PRIOR_OS_SHA="${CTOS_PRIOR_OS_SHA:-ba6541c8e17c75c89c42451cd721735eddb36c2f}"
if ! command -v git >/dev/null 2>&1; then
    echo "qemu-smoke: git not on PATH (needed to build prior OS $PRIOR_OS_SHA)" >&2
    exit 1
fi
this_os=$(git rev-parse HEAD)
if [ "$this_os" = "$PRIOR_OS_SHA" ]; then
    echo "qemu-smoke: cross-update needs this OS != prior $PRIOR_OS_SHA" >&2
    exit 1
fi
if ! git cat-file -e "${PRIOR_OS_SHA}^{commit}" 2>/dev/null; then
    echo "qemu-smoke: prior OS $PRIOR_OS_SHA not in this clone; fetching from origin"
    # Shallow fetch of that SHA only. Do not invent a stored kernel blob.
    if ! git fetch --depth=1 origin "$PRIOR_OS_SHA"; then
        echo "qemu-smoke: missing prior OS commit $PRIOR_OS_SHA (do not invent a kernel blob)" >&2
        exit 1
    fi
fi
if ! git cat-file -e "${PRIOR_OS_SHA}^{commit}"; then
    echo "qemu-smoke: missing prior OS commit $PRIOR_OS_SHA (do not invent a kernel blob)" >&2
    exit 1
fi
cross_app=$(mktemp)
cross_img=$(mktemp)
cross_log=$(mktemp)
trap 'rm -f "$log" "$cross_app" "$cross_img" "$cross_log"' EXIT
cp -f "$app" "$cross_app"
app_hash=$(sha256_file "$cross_app" || true)
if [ -z "$app_hash" ] || [ "${#app_hash}" -lt 64 ]; then
    echo "qemu-smoke: could not hash app payload $cross_app (need sha256sum, shasum -a 256, or openssl)" >&2
    exit 1
fi
echo "qemu-smoke: cross-update app sha256=$app_hash bytes=$app_bytes"
# Outside this repo so cargo does not pick up *this* `.cargo/config.toml`
# (a nested worktree under target/ applied `-Tlinker.ld` twice and
# overlapped `.ident_tear` with `.text` on the prior OS).
prior_wt="${CTOS_PRIOR_OS_DIR:-/tmp/ctos-prior-os-$PRIOR_OS_SHA}"
if [ ! -f "$prior_wt/.git" ] && [ ! -d "$prior_wt/.git" ]; then
    # A Docker COPY of host `.git` can still carry worktree metadata
    # for this path without the /tmp directory. Prune the stale
    # registration, then add. Do not invent a kernel blob.
    git worktree prune
    echo "qemu-smoke: git worktree add prior OS $PRIOR_OS_SHA"
    git worktree add --detach "$prior_wt" "$PRIOR_OS_SHA"
fi
if [ "$(git -C "$prior_wt" rev-parse HEAD)" != "$PRIOR_OS_SHA" ]; then
    echo "qemu-smoke: prior worktree HEAD is not $PRIOR_OS_SHA" >&2
    exit 1
fi
echo "qemu-smoke: cargo build prior OS $PRIOR_OS_SHA"
(cd "$prior_wt" && cargo build)
prior_elf="$prior_wt/target/aarch64-ctos/debug/ctos"
if [ ! -x "$prior_elf" ]; then
    echo "qemu-smoke: missing prior kernel $prior_elf" >&2
    exit 1
fi
if cmp -s "$elf" "$prior_elf"; then
    echo "qemu-smoke: this OS and prior OS produced the same kernel ELF" >&2
    exit 1
fi
echo "qemu-smoke: QEMU virt serial + RX inject prior OS (timeout ${TIMEOUT_SECS}s)"
set +e
CTOS_QEMU_TIMEOUT="$TIMEOUT_SECS" CTOS_BLK_IMAGE="$cross_img" CTOS_APP_ELF="$cross_app" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$prior_elf" >"$cross_log" 2>&1
prior_ec=$?
set -e
cat "$cross_log"
if grep -q "slot: probe missed" "$cross_log"; then
    echo "qemu-smoke: prior OS slot probe missed (same app on $PRIOR_OS_SHA)" >&2
    exit 1
fi
if grep -q "slot: embed" "$cross_log"; then
    echo "qemu-smoke: prior OS slot used the A3 embed (must be FAT /hello)" >&2
    exit 1
fi
if ! grep -q "slot: fat" "$cross_log"; then
    echo "qemu-smoke: missing 'slot: fat' on prior OS $PRIOR_OS_SHA (qemu exit $prior_ec)" >&2
    exit 1
fi
if ! grep -q "slot: mapped" "$cross_log"; then
    echo "qemu-smoke: missing 'slot: mapped' on prior OS $PRIOR_OS_SHA (qemu exit $prior_ec)" >&2
    exit 1
fi
if ! grep -q "slot: ok" "$cross_log"; then
    echo "qemu-smoke: missing 'slot: ok' on prior OS $PRIOR_OS_SHA (qemu exit $prior_ec)" >&2
    exit 1
fi
echo "qemu-smoke: cross-update prior-os=$PRIOR_OS_SHA slot:ok"
echo "qemu-smoke: cross-update this-os=$this_os slot:ok"
echo "qemu-smoke: A9 cross-update (same app sha256=$app_hash) strings present"
# cargo test rebuilds target/fat16.img from the published apps.
export CTOS_APP_ELF="$app"
export CTOS_APP2_ELF="$app2"
export CTOS_APP3_ELF="$app3"
export CTOS_APP4_ELF="$app4"
export CTOS_APP5_ELF="$app5"
export CTOS_APP6_ELF="$app6"
export CTOS_APP7_ELF="$app7"
export CTOS_APP8_ELF="$app8"
export CTOS_BLK_IMAGE="$img"

echo "qemu-smoke: cargo test (semihosting exit)"
# The cargo runner is scripts/qemu-aarch64.sh. Tests must exit themselves.
# Belt: do not let a missed SYS_EXIT hang CI.
test_log=$(mktemp)
set +e
# ADR-114 R3b: the two read-error sweeps (250 faults each, plus a recovery run)
# outgrew the old 30 s wall on CI (cargo test exit 124). Belt against a hang only.
# Step 4b (ADR-123): eager FP/SIMD save/restore adds TCG vector-helper overhead
# across workfault/worksoak's thousands of syscalls; keep belt well above ~290s.
TEST_TIMEOUT_SECS="${CTOS_TEST_TIMEOUT:-360}"
timeout "$TEST_TIMEOUT_SECS" cargo test -- --nocapture >"$test_log" 2>&1
test_ec=$?
set -e
cat "$test_log"
if [ "$test_ec" -ne 0 ]; then
    rm -f "$test_log"
    echo "qemu-smoke: cargo test failed (exit $test_ec)" >&2
    exit "$test_ec"
fi
# ADR-114 R3 (first slice): fail-closed fault tests (src/workfault.rs). Each
# test prints one exact line only after every check passed; a missing line,
# a changed shape or any `workfault: crash-sweep FAIL` fails the smoke.
# (Group 1 is the leading anchor, so the write count is back-reference 2.)
if grep -q "workfault: crash-sweep FAIL" "$test_log"; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R3 crash sweep reported a non-fail-closed stop point" >&2
    exit 1
fi
for r3_re in \
    'workfault: checkers reject half-written, cut, flipped, exit-0-fail, ok-exit-1' \
    'workfault: injector stop refused=[1-9][0-9]* landed=0' \
    'workfault: crash-sweep writes=([1-9][0-9]*) stops=\2 old=[1-9][0-9]* new=[0-9]+ torn=0 recovered=\2' \
    'workfault: no-flush status=1 marker=io workout=old worktmp=gone' \
    'workfault: input missing=input_missing empty=input_empty workout=old worktmp=gone'; do
    if ! grep -E -q "(^|[[:space:]])${r3_re}[[:space:]]*\$" "$test_log"; then
        rm -f "$test_log"
        echo "qemu-smoke: missing exact ADR-114 R3 line matching '$r3_re'" >&2
        exit 1
    fi
done
# Negative control for the grep itself: a sweep line with torn=1 must not match.
if echo "workfault: crash-sweep writes=26 stops=26 old=24 new=1 torn=1 recovered=26" | grep -E -q '(^|[[:space:]])workfault: crash-sweep writes=([1-9][0-9]*) stops=\2 old=[1-9][0-9]* new=[0-9]+ torn=0 recovered=\2[[:space:]]*$'; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R3 sweep check accepted torn=1 (check is not fail-closed)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-114 R3 fault tests ok ($(grep -E -o 'workfault: crash-sweep writes=[0-9]+ stops=[0-9]+ old=[0-9]+ new=[0-9]+ torn=0' "$test_log" | head -n 1); no-flush + missing/empty input fail closed; checker + injector negative controls)"
# ADR-114 R3b: read I/O errors during the work app run (src/workfault.rs).
# One refused read (once) or that read and every later one (sticky), for every
# read the run makes. Each sweep line is exact: faults = reads, ok=0 (never
# `work: ok` / exit 0), dup=0 (exactly one live WORKOUT dirent), recovered = reads.
# missing_old=0: a read error is never reported as `input_missing` (user, 2026-12-16 13:05 CET).
if grep -q "workfault: read-sweep FAIL" "$test_log"; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R3b read sweep reported a non-fail-closed read fault" >&2
    exit 1
fi
for r3b_re in \
    'workfault: read injector refused=[1-9][0-9]* opened=0 reopened=1' \
    'workfault: open read-error=io missing=missing present=fd' \
    'workfault: read-once-sweep reads=([1-9][0-9]*) faults=\2 io_old=[0-9]+ io_new=[0-9]+ missing_old=0 ok=0 dup=0 tmp_left=[0-9]+ recovered=\2' \
    'workfault: read-sticky-sweep reads=([1-9][0-9]*) faults=\2 io_old=[0-9]+ io_new=[0-9]+ missing_old=0 ok=0 dup=0 tmp_left=[0-9]+ recovered=\2'; do
    if ! grep -E -q "(^|[[:space:]])${r3b_re}[[:space:]]*\$" "$test_log"; then
        rm -f "$test_log"
        echo "qemu-smoke: missing exact ADR-114 R3b line matching '$r3b_re'" >&2
        exit 1
    fi
done
# Negative control for the grep itself: a sweep line with ok=1 must not match.
if echo "workfault: read-once-sweep reads=250 faults=250 io_old=245 io_new=3 missing_old=0 ok=1 dup=0 tmp_left=2 recovered=250" | grep -E -q '(^|[[:space:]])workfault: read-once-sweep reads=([1-9][0-9]*) faults=\2 io_old=[0-9]+ io_new=[0-9]+ missing_old=0 ok=0 dup=0 tmp_left=[0-9]+ recovered=\2[[:space:]]*$'; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R3b sweep check accepted ok=1 (check is not fail-closed)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-114 R3b read-error tests ok ($(grep -E -o 'workfault: read-(once|sticky)-sweep reads=[0-9]+ faults=[0-9]+ io_old=[0-9]+ io_new=[0-9]+ missing_old=0 ok=0 dup=0 tmp_left=[0-9]+ recovered=[0-9]+' "$test_log" | tr '\n' ';'))"
# ADR-114 R3c: a virtual SError during the work app run. EL0 and EL1 run
# with PSTATE.A masked, so the kernel checks ISR_EL1.A before every public
# SVC and after an EL0 run. Containable (choice 1 = B: DFSC 0x11, AET CE/UEO/
# UER) kills only that app; anything else parks (hard stop). The default boot
# cannot raise one; here: no false kill or stop, the classification table
# (exact line), and the two checks must still be wired. The positive sweep
# (EL2 shim) is the opt-in scripts/workapp-vserror-smoke.sh.
if ! grep -E -q '(^|[[:space:]])workfault: serror-pending idle=0 clean-run=golden killed=0 classify=contain:ce,ueo,uer park:uc,ueu,ids,dfsc[[:space:]]*$' "$test_log"; then
    rm -f "$test_log"
    echo "qemu-smoke: missing exact ADR-114 R3c line 'workfault: serror-pending idle=0 clean-run=golden killed=0 classify=contain:ce,ueo,uer park:uc,ueu,ids,dfsc'" >&2
    exit 1
fi
if ! grep -q '^    if crate::exception::serror_at_svc(nr) {$' "$ROOT/src/syscall.rs" \
    || [ "$(grep -c '^    if exception::serror_at_el0_return() {$' "$ROOT/src/loader.rs")" -lt 3 ] \
    || [ "$(grep -c '^    syscall::app_run_begin();$' "$ROOT/src/loader.rs")" -lt 3 ]; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R3c pending-SError checks are not wired (src/syscall.rs dispatch + src/loader.rs el0 runs)" >&2
    exit 1
fi
if grep -q '^default = .*workapp-vserror' "$ROOT/Cargo.toml"; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R3c test feature workapp-vserror must stay opt-in" >&2
    exit 1
fi
echo "qemu-smoke: ADR-114 R3c virtual SError checks wired (svc + el0-return: contain = app killed, else hard stop); workfault: serror-pending idle=0 clean-run=golden killed=0 classify=contain:ce,ueo,uer park:uc,ueu,ids,dfsc"
# ADR-114 R3d (R3.2): memory exhaustion tests (src/loader.rs + src/workfault.rs).
# Oversized ELF images (> 8 load segments or > 8 load pages) fail with
# TooManyLoads and 0 leaked frames; valid /workin whose output exceeds
# FILE_MAX (65,536 B, both mid-stream and at the trailer boundary) fails closed
# with output_too_big and keeps previous /workout; over-long lines (> LINE_MAX
# and > IO_MAX) are bounded and rejected cleanly.
for r3d_re in \
    'workfault: mem-exhaust too-many-loads segs9=TooManyLoads pages9=TooManyLoads multi3x3=TooManyLoads filesz9=TooManyLoads frames_leaked=0 recovered=1' \
    'workfault: mem-exhaust output-too-big stream=output_too_big trailer=output_too_big workout=old worktmp=gone leaks=0 recovered=1' \
    'workfault: mem-exhaust overlong-lines valid=2 rejected=3 max_line=1200 worktmp=gone leaks=0 recovered=1'; do
    if ! grep -E -q "(^|[[:space:]])${r3d_re}[[:space:]]*\$" "$test_log"; then
        rm -f "$test_log"
        echo "qemu-smoke: missing exact ADR-114 R3d line matching '$r3d_re'" >&2
        exit 1
    fi
done
# Negative control for the grep itself: frames_leaked=1 must not match.
if echo "workfault: mem-exhaust too-many-loads segs9=TooManyLoads pages9=TooManyLoads multi3x3=TooManyLoads filesz9=TooManyLoads frames_leaked=1 recovered=1" | grep -E -q '(^|[[:space:]])workfault: mem-exhaust too-many-loads segs9=TooManyLoads pages9=TooManyLoads multi3x3=TooManyLoads filesz9=TooManyLoads frames_leaked=0 recovered=1[[:space:]]*$'; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R3d check accepted frames_leaked=1 (check is not fail-closed)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-114 R3d memory-exhaustion tests ok (TooManyLoads segs9/pages9/multi3x3/filesz9 frames_leaked=0; output_too_big stream+trailer workout=old; overlong-lines max=1200 leaks=0)"
# ADR-114 R3e (R3.3): app-crash survival tests (src/el0.rs + src/exception.rs +
# src/loader.rs + src/workfault.rs). Deliberate bad-pointer data aborts (load
# and store), deliberate BRK #0x42, and a mid-run crash while holding an open
# /worktmp FAT16 handle record (esr, elr, far), tear the app down with 0 leaked
# frames/handles/clusters, keep previous /workout intact, and let both /hello
# and /workapp complete cleanly afterwards.
if ! grep -E -q '(^|[[:space:]])el0: app-fault esr=0x[0-9a-f]+ elr=0x80002004 far=0x1234[[:space:]]*$' "$test_log"; then
    rm -f "$test_log"
    echo "qemu-smoke: missing ADR-114 R3e kernel fault line 'el0: app-fault esr=... elr=0x80002004 far=0x1234'" >&2
    exit 1
fi
for r3e_re in \
    'workfault: app-crash dabort load_ec=0x24 load_far=0x1234 store_ec=0x24 store_far=0x2345 leaks=0 hello_ok=1 workapp_ok=1' \
    'workfault: app-crash brk ec=0x3c imm=0x42 elr=0x80002004 leaks=0 hello_ok=1 workapp_ok=1' \
    'workfault: app-crash mid-run ec=0x24 far=0x5678 handles_leaked=0 frames_leaked=0 workout=old hello_ok=1 workapp_ok=1'; do
    if ! grep -E -q "(^|[[:space:]])${r3e_re}[[:space:]]*\$" "$test_log"; then
        rm -f "$test_log"
        echo "qemu-smoke: missing exact ADR-114 R3e line matching '$r3e_re'" >&2
        exit 1
    fi
done
# Negative control for the R3e grep: leaks=1 must not match.
if echo "workfault: app-crash dabort load_ec=0x24 load_far=0x1234 store_ec=0x24 store_far=0x2345 leaks=1 hello_ok=1 workapp_ok=1" | grep -E -q '(^|[[:space:]])workfault: app-crash dabort load_ec=0x24 load_far=0x1234 store_ec=0x24 store_far=0x2345 leaks=0 hello_ok=1 workapp_ok=1[[:space:]]*$'; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R3e check accepted leaks=1 (check is not fail-closed)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-114 R3e app-crash survival tests ok (dabort load+store, brk 0x42, mid-run open-handle crash; esr/elr/far recorded; leaks=0; /hello + /workapp survive)"
# ADR-114 R4b: per-app resource limits (src/el0.rs + src/exception.rs +
# src/loader.rs + src/syscall.rs + src/timer.rs + src/workfault.rs).
# Enforces per-app concurrent handle cap (default 2, spanning FAT16+memfs),
# explicit per-app total page/frame budget (complementary to R3d TooManyLoads),
# and lower-EL CNTP timer CPU budget (preempts runaway spin loops, releases
# open handles and frames with 0 leaks, and lets /hello and /workapp survive).
for r4b_k_re in \
    'el0: app-limit kind=handles open=2 max=2' \
    'el0: app-limit kind=pages need=3 max=2' \
    'el0: app-limit kind=cpu ticks=4 max=4 elr=0x80002004' \
    'el0: app-limit kind=cpu ticks=4 max=4 elr=0x8000201c'; do
    if ! grep -E -q "(^|[[:space:]])$r4b_k_re[[:space:]]*\$" "$test_log"; then
        rm -f "$test_log"
        echo "qemu-smoke: missing ADR-114 R4b kernel limit line matching '$r4b_k_re'" >&2
        exit 1
    fi
done
for r4b_re in \
    'workfault: r4b-limit handles max=2 refused=1 reopen_ok=1 leaks=0 hello_ok=1 workapp_ok=1' \
    'workfault: r4b-limit pages fit2=1 reject3_at2=1 fit3_at3=1 reject2_at1=1 frames_leaked=0 hello_ok=1 workapp_ok=1' \
    'workfault: r4b-limit cpu spin_ticks=4 max=4 spin_elr=0x80002004 mid_elr=0x8000201c handles_leaked=0 frames_leaked=0 workout=old hello_ok=1 workapp_ok=1'; do
    if ! grep -E -q "(^|[[:space:]])$r4b_re[[:space:]]*\$" "$test_log"; then
        rm -f "$test_log"
        echo "qemu-smoke: missing exact ADR-114 R4b line matching '$r4b_re'" >&2
        exit 1
    fi
done
# Negative controls for the R4b grep checks: any leak must not match.
if echo "workfault: r4b-limit handles max=2 refused=1 reopen_ok=1 leaks=1 hello_ok=1 workapp_ok=1" | grep -E -q '(^|[[:space:]])workfault: r4b-limit handles max=2 refused=1 reopen_ok=1 leaks=0 hello_ok=1 workapp_ok=1[[:space:]]*$'; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R4b handles check accepted leaks=1 (check is not fail-closed)" >&2
    exit 1
fi
if echo "workfault: r4b-limit pages fit2=1 reject3_at2=1 fit3_at3=1 reject2_at1=1 frames_leaked=1 hello_ok=1 workapp_ok=1" | grep -E -q '(^|[[:space:]])workfault: r4b-limit pages fit2=1 reject3_at2=1 fit3_at3=1 reject2_at1=1 frames_leaked=0 hello_ok=1 workapp_ok=1[[:space:]]*$'; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R4b pages check accepted frames_leaked=1 (check is not fail-closed)" >&2
    exit 1
fi
if echo "workfault: r4b-limit cpu spin_ticks=4 max=4 spin_elr=0x80002004 mid_elr=0x8000201c handles_leaked=1 frames_leaked=0 workout=old hello_ok=1 workapp_ok=1" | grep -E -q '(^|[[:space:]])workfault: r4b-limit cpu spin_ticks=4 max=4 spin_elr=0x80002004 mid_elr=0x8000201c handles_leaked=0 frames_leaked=0 workout=old hello_ok=1 workapp_ok=1[[:space:]]*$'; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R4b cpu check accepted handles_leaked=1 (check is not fail-closed)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-114 R4b per-app resource limits ok (handles max=2 refused+reopen; pages fit2/reject3_at2/fit3_at3/reject2_at1; cpu ticks=4 preempts spin+mid-run; leaks=0; /hello + /workapp survive)"

# ADR-114 R4c: per-app cumulative output-bytes quota (src/syscall.rs + src/loader.rs + src/workfault.rs).
for r4c_k_re in \
    'el0: app-limit kind=output written=32 want=16 max=32' \
    'el0: app-limit kind=output written=32 want=1 max=32' \
    'el0: app-limit kind=output written=0 want=447 max=256'; do
    if ! grep -E -q "(^|[[:space:]])$r4c_k_re[[:space:]]*$" "$test_log"; then
        rm -f "$test_log"
        echo "qemu-smoke: missing ADR-114 R4c kernel output-limit line matching '$r4c_k_re'" >&2
        exit 1
    fi
done
r4c_re='workfault: r4c-limit output max=32 written=32 refused=2 workapp_refused=1 workout=old leaks=0 hello_ok=1 workapp_ok=1'
if ! grep -E -q "(^|[[:space:]])$r4c_re[[:space:]]*$" "$test_log"; then
    rm -f "$test_log"
    echo "qemu-smoke: missing exact ADR-114 R4c line matching '$r4c_re'" >&2
    exit 1
fi
# Negative control: any leak must not match.
if echo "workfault: r4c-limit output max=32 written=32 refused=2 workapp_refused=1 workout=old leaks=1 hello_ok=1 workapp_ok=1" | grep -E -q "(^|[[:space:]])$r4c_re[[:space:]]*$"; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R4c output check accepted leaks=1 (check is not fail-closed)" >&2
    exit 1
fi
echo "qemu-smoke: ADR-114 R4c per-app output-bytes quota ok (max=32 FAT16+memfs refused=2; /workapp under 256B refused fail-closed; workout=old; leaks=0; /hello + /workapp survive)"
# ADR-114 R4: soak and restart tests (src/worksoak.rs). Default CI runs 100
# consecutive golden runs + 20 restart-recovery cycles (write-stop, read-error,
# stale /worktmp, missing/empty /workin), checking zero frame/handle/cluster/
# dirent leaks and byte-for-byte golden /workout. Opt-in 1,000-run soak is
# scripts/workapp-soak.sh (--features worksoak-1000).
if grep -q -E 'worksoak: (soak|restart) FAIL' "$test_log"; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R4 soak or restart test reported a failure" >&2
    exit 1
fi
for r4_re in \
    'worksoak: checkers reject frame-leak, handle-leak, cluster-leak, dirent-leak, fat-mirror, tmp-left, mismatch' \
    'worksoak: soak runs=([1-9][0-9]*) mismatches=0 frame_leaks=0 handle_leaks=0 cluster_leaks=0 dirent_leaks=0 fat_mirror_err=0 tmp_left=0' \
    'worksoak: restart cycles=([1-9][0-9]*) write_stop=[1-9][0-9]* read_err=[1-9][0-9]* stale_tmp=[1-9][0-9]* bad_input=[1-9][0-9]* recovered=\2 leaks=0'; do
    if ! grep -E -q "(^|[[:space:]])${r4_re}[[:space:]]*\$" "$test_log"; then
        rm -f "$test_log"
        echo "qemu-smoke: missing exact ADR-114 R4 line matching '$r4_re'" >&2
        exit 1
    fi
done
# Negative controls for the R4 grep checks: leaked frame, mismatch, or short recovery must not match.
if echo "worksoak: soak runs=100 mismatches=0 frame_leaks=1 handle_leaks=0 cluster_leaks=0 dirent_leaks=0 fat_mirror_err=0 tmp_left=0" | grep -E -q '(^|[[:space:]])worksoak: soak runs=([1-9][0-9]*) mismatches=0 frame_leaks=0 handle_leaks=0 cluster_leaks=0 dirent_leaks=0 fat_mirror_err=0 tmp_left=0[[:space:]]*$'; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R4 soak check accepted frame_leaks=1 (check is not fail-closed)" >&2
    exit 1
fi
if echo "worksoak: restart cycles=20 write_stop=5 read_err=5 stale_tmp=5 bad_input=5 recovered=19 leaks=0" | grep -E -q '(^|[[:space:]])worksoak: restart cycles=([1-9][0-9]*) write_stop=[1-9][0-9]* read_err=[1-9][0-9]* stale_tmp=[1-9][0-9]* bad_input=[1-9][0-9]* recovered=\2 leaks=0[[:space:]]*$'; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R4 restart check accepted recovered=19 for cycles=20 (check is not fail-closed)" >&2
    exit 1
fi
if grep -q '^default = .*worksoak-1000' "$ROOT/Cargo.toml"; then
    rm -f "$test_log"
    echo "qemu-smoke: ADR-114 R4 test feature worksoak-1000 must stay opt-in" >&2
    exit 1
fi
echo "qemu-smoke: ADR-114 R4 soak and restart tests ok ($(grep -E -o 'worksoak: soak runs=[0-9]+ mismatches=0 frame_leaks=0 handle_leaks=0 cluster_leaks=0 dirent_leaks=0 fat_mirror_err=0 tmp_left=0' "$test_log" | head -n 1); $(grep -E -o 'worksoak: restart cycles=[0-9]+ write_stop=[0-9]+ read_err=[0-9]+ stale_tmp=[0-9]+ bad_input=[0-9]+ recovered=[0-9]+ leaks=0' "$test_log" | head -n 1))"
# ADR-115: 64 KiB FAT16 file-size cap tests and targeted fault stops (src/fat64k.rs).
for f64_re in \
    'fat64k: full bytes=65536 remount=ok mirror=ok leaks=0' \
    'fat64k: over-cap max=65536 refused=TooBig leaks=0' \
    'fat64k: overwrite-shrink old_clusters=80 new_clusters=3 mirror=ok leaks=0' \
    'fat64k: el0-workapp in=28000 out=63019 records=7000 io_max=512 leaks=0' \
    'fat64k: faults stops=5 writes=[1-9][0-9]* recovered=true undo_ok=true leaks=0'; do
    if ! grep -E -q "(^|[[:space:]])${f64_re}[[:space:]]*\$" "$test_log"; then
        rm -f "$test_log"
        echo "qemu-smoke: missing exact ADR-115 line matching '$f64_re'" >&2
        exit 1
    fi
done
echo "qemu-smoke: ADR-115 64 KiB FAT16 cap + EL0 512 B I/O + 5 fault stops ok ($(grep -E -o 'fat64k: faults stops=5 writes=[0-9]+ recovered=true undo_ok=true leaks=0' "$test_log" | head -n 1))"
rm -f "$test_log"

# Force-fail rebuilds ctos with --features force-fail. On ubuntu-24.04-arm GHA
# that recompile alone can take ~30s, and ADR-059 /fsdemo + ADR-061 /fatdemo + ADR-062 /yldemo + ADR-068 /netdemo + ADR-071 /udpdemo + ADR-075 /mkdemo + ADR-076 /tcpdemo also lengthen boot —
# so the old 30s / 120s walls expired before semihosting exit (eighth sample tipped arm past 120s). Override via env.
FORCE_FAIL_TIMEOUT_SECS="${CTOS_FORCE_FAIL_TIMEOUT:-180}"
# Build before the timed run: a slow GHA runner spent the whole 180s compiling
# (ADR-121 T3 adds two user crates to every rebuild), so the test never booted.
# The wall now covers only the boot and the semihosting exit.
cargo test --features force-fail --no-run
echo "qemu-smoke: force-fail must be non-zero (timeout ${FORCE_FAIL_TIMEOUT_SECS}s)"
set +e
timeout "$FORCE_FAIL_TIMEOUT_SECS" cargo test --features force-fail -- --nocapture
fail_ec=$?
set -e
if [ "$fail_ec" -eq 0 ]; then
    echo "qemu-smoke: force-fail unexpectedly passed" >&2
    exit 1
fi
if [ "$fail_ec" -eq 124 ]; then
    echo "qemu-smoke: force-fail timed out (semihosting exit missing?)" >&2
    exit 1
fi
echo "qemu-smoke: force-fail exited $fail_ec (fail-closed ok)"

# ADR-118: opt-in PSCI SYSTEM_OFF exit path (no -semihosting) + fail-closed
# host-side serial-marker decision.
echo "qemu-smoke: ADR-118 psci-exit checker self-tests + TCG positive/negative"
psci_tmp=$(mktemp)
: >"$psci_tmp"
if "$ROOT/scripts/qemu-aarch64.sh" --check-psci-log "$psci_tmp" 2>/dev/null; then
    echo "qemu-smoke: psci-exit checker PASSED on empty log" >&2; rm -f "$psci_tmp"; exit 1
fi
printf 'Hello World!\n' >"$psci_tmp"
if "$ROOT/scripts/qemu-aarch64.sh" --check-psci-log "$psci_tmp" 2>/dev/null; then
    echo "qemu-smoke: psci-exit checker PASSED on missing status marker" >&2; rm -f "$psci_tmp"; exit 1
fi
printf 'Hello World!\nctos: psci-exit status=fail\n' >"$psci_tmp"
if "$ROOT/scripts/qemu-aarch64.sh" --check-psci-log "$psci_tmp" 2>/dev/null; then
    echo "qemu-smoke: psci-exit checker PASSED on status=fail" >&2; rm -f "$psci_tmp"; exit 1
fi
printf 'ctos: psci-exit status=ok\nctos: psci-exit status=fail\n' >"$psci_tmp"
if "$ROOT/scripts/qemu-aarch64.sh" --check-psci-log "$psci_tmp" 2>/dev/null; then
    echo "qemu-smoke: psci-exit checker PASSED on mixed ok+fail" >&2; rm -f "$psci_tmp"; exit 1
fi
printf 'Hello World!\nctos: psci-exit status=ok\n' >"$psci_tmp"
if ! "$ROOT/scripts/qemu-aarch64.sh" --check-psci-log "$psci_tmp"; then
    echo "qemu-smoke: psci-exit checker FAILED on valid status=ok" >&2; rm -f "$psci_tmp"; exit 1
fi
rm -f "$psci_tmp"

cargo test --features force-fail,psci-exit --no-run
psci_neg_log=$(mktemp)
set +e
CTOS_PSCI_EXIT=1 timeout "$FORCE_FAIL_TIMEOUT_SECS" cargo test --features force-fail,psci-exit -- --nocapture >"$psci_neg_log" 2>&1
psci_neg_ec=$?
set -e
if [ "$psci_neg_ec" -eq 0 ]; then
    tail -n 30 "$psci_neg_log" >&2
    echo "qemu-smoke: force-fail,psci-exit unexpectedly passed" >&2
    rm -f "$psci_neg_log"; exit 1
fi
if [ "$psci_neg_ec" -eq 124 ]; then
    tail -n 30 "$psci_neg_log" >&2
    echo "qemu-smoke: force-fail,psci-exit timed out (PSCI SYSTEM_OFF exit missing?)" >&2
    rm -f "$psci_neg_log"; exit 1
fi
if ! tr -d '\r' <"$psci_neg_log" | grep -a -E -q '^ctos: psci-exit status=fail[[:space:]]*$'; then
    tail -n 30 "$psci_neg_log" >&2
    echo "qemu-smoke: force-fail,psci-exit missing status=fail marker" >&2
    rm -f "$psci_neg_log"; exit 1
fi
if tr -d '\r' <"$psci_neg_log" | grep -a -E -q '^ctos: psci-exit status=ok[[:space:]]*$'; then
    tail -n 30 "$psci_neg_log" >&2
    echo "qemu-smoke: force-fail,psci-exit unexpectedly emitted status=ok" >&2
    rm -f "$psci_neg_log"; exit 1
fi
rm -f "$psci_neg_log"

cargo build --features psci-exit --target-dir target/psci-exit
psci_pos_log=$(mktemp)
set +e
CTOS_PSCI_EXIT=1 timeout "$TIMEOUT_SECS" "$ROOT/scripts/qemu-aarch64.sh" target/psci-exit/aarch64-ctos/debug/ctos >"$psci_pos_log" 2>&1
psci_pos_ec=$?
set -e
if [ "$psci_pos_ec" -ne 0 ]; then
    tail -n 40 "$psci_pos_log" >&2
    echo "qemu-smoke: psci-exit positive boot failed (exit $psci_pos_ec)" >&2
    rm -f "$psci_pos_log"; exit 1
fi
for psci_re in \
    '^work: ok records=33 rejected=22 ticks=[1-9][0-9]*[[:space:]]*$' \
    '^exception: fatal nested[[:space:]]*$' \
    '^ctos: psci-exit status=ok[[:space:]]*$'; do
    if ! tr -d '\r' <"$psci_pos_log" | grep -a -E -q "$psci_re"; then
        tail -n 40 "$psci_pos_log" >&2
        echo "qemu-smoke: psci-exit positive boot missing marker matching '$psci_re'" >&2
        rm -f "$psci_pos_log"; exit 1
    fi
done
rm -f "$psci_pos_log"
echo "qemu-smoke: ADR-118 psci-exit ok (checker self-tests + force-fail,psci-exit exited $psci_neg_ec + positive PSCI SYSTEM_OFF boot exited 0 without -semihosting)"

# ADR-087 negative probe: a kernel with one planted identity page must make
# the TTBR0 identity inventory report the leak and withhold inv-ok / ident: ok.
INV_LEAK_TIMEOUT_SECS="${CTOS_INV_LEAK_TIMEOUT:-$TIMEOUT_SECS}"
echo "qemu-smoke: inv-leak-probe must be caught (timeout ${INV_LEAK_TIMEOUT_SECS}s)"
cargo build --features inv-leak-probe --target-dir target/inv-leak-probe
leak_elf="target/inv-leak-probe/aarch64-ctos/debug/ctos"
leak_log=$(mktemp)
set +e
CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" python3 "$ROOT/scripts/qemu-serial-inject.py" \
    "$leak_elf" >"$leak_log" 2>&1
set -e
if ! inv_leak_check "$leak_log"; then
    rm -f "$leak_log"; exit 1
fi
rm -f "$leak_log"
echo "qemu-smoke: inv-leak-probe caught (fail-closed ok)"

# ADR-092 negative build: one persistent EL0-readable mapping of kernel
# `.data` (G1) and an EL0 store target that is really EL0-RW (G2). The walk
# must report the leak and withhold `el0-reach: ok`; the store probe must
# report the completed store and withhold `el0: write-ok`. ADR-094 (G4): the
# same kernel skips the EL0-permission part of the syscall pointer check, so
# EL0 makes the kernel read the stub / a kernel-only page and write its
# execute-only text; the probe must report each leak and withhold
# `el0: sys-ptr ok`.
# ADR-096: the same kernel also maps task B's private frame into task A's
# TTBR0 (a shared-frame bug); the walk, the read and the write must each be
# reported as a leak and `t2t: ok` withheld.
# ADR-098: the same kernel undoes the PAN fix (SCTLR_EL1.SPAN stays 1, the
# kernel resumes from EL0 trips with SPSR.PAN clear). The ADR-080 boot probe
# still passes in it; the live checks must report `pan: lost …` and withhold
# `pan: ok held …`.
# ADR-097: the same kernel maps app text EL0-readable again (AP=EL0 RO, UXN=0).
# The xo probe must report the readable text, the EL0 read of a code word and
# the syscall that read text, echo the ADR-098 PAN loss, and withhold `xo: ok`.
# Each probe is checked individually below (t2t, xo and PAN blocks).
echo "qemu-smoke: el0-leak-probe (reach + write + sys-ptr + t2t + xo + pan) must be caught (timeout ${INV_LEAK_TIMEOUT_SECS}s)"
cargo build --features reach-leak-probe,write-leak-probe,sysptr-leak-probe,t2t-leak-probe,xo-leak-probe,pan-keep-leak-probe --target-dir target/el0-leak-probe
el0leak_elf="target/el0-leak-probe/aarch64-ctos/debug/ctos"
el0leak_log=$(mktemp)
set +e
CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" python3 "$ROOT/scripts/qemu-serial-inject.py" \
    "$el0leak_elf" >"$el0leak_log" 2>&1
set -e
if ! el0_leak_check "$el0leak_log" "^xo: probe missed[[:space:]]*$"; then
    rm -f "$el0leak_log"; exit 1
fi
echo "qemu-smoke: el0-leak-probe PAN loss caught (ADR-098)"
rm -f "$el0leak_log"
echo "qemu-smoke: el0-leak-probe caught (fail-closed ok; reach + write + sys-ptr + t2t + xo + pan)"

if [ "${CTOS_SMP2_SMOKE:-0}" = 1 ]; then
    smp2_smoke
fi

# ADR-114 R4c / R3.4: host-side mid-write power-cut recovery on a real FAT16 disk.
# Uses a 2x doubled workin (~1010 B -> >512 B output = 2 fs_write calls) so
# killing QEMU after fs_write #1 cuts literally between fs_write calls, leaving
# a genuinely half-written 512 B /worktmp (no trailer) while old /workout stays
# intact. Then checks FAT16 consistency on the host and reboots the normal
# default kernel on the exact same disk image to verify recovery to golden.
echo "qemu-smoke: ADR-114 R4c / R3.4 host-side mid-write power-cut recovery"
cargo build --features workapp-powercut-cue --target-dir target/workapp-powercut-cue
pc_cut_elf="target/workapp-powercut-cue/aarch64-ctos/debug/ctos"
pc_dir=$(mktemp -d)
pc_in="$pc_dir/workin2"
pc_golden="$pc_dir/workout2"
pc_img="$pc_dir/fat16-powercut.img"
pc_log1="$pc_dir/cut.log"
pc_log2="$pc_dir/reboot.log"
python3 - "$ROOT" "$workin" "$pc_in" "$pc_golden" <<'PY'
import importlib.util, pathlib, sys
root, src_in, dst_in, dst_out = sys.argv[1:5]
spec = importlib.util.spec_from_file_location("adr114_golden", pathlib.Path(root) / "scripts" / "adr114-golden.py")
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
w1 = pathlib.Path(src_in).read_bytes()
w2 = w1 + b"\n" + w1
out2 = mod.process(w2)
assert len(out2) > 512, f"expected >512 B output for 2 fs_write calls, got {len(out2)}"
pathlib.Path(dst_in).write_bytes(w2)
pathlib.Path(dst_out).write_bytes(out2)
PY
python3 "$ROOT/scripts/mkfat16.py" --app "$app" --app2 "$app2" --app3 "$app3" --app4 "$app4" --app5 "$app5" --app6 "$app6" --app7 "$app7" --app8 "$app8" --app9 "$app9" --workin "$pc_in" --stale-work "$pc_img" >/dev/null
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$pc_img" CTOS_QEMU_STOP_AT="workcut: mid-write writes=1 bytes=512" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$pc_cut_elf" >"$pc_log1" 2>&1
pc_ec1=$?
set -e
if [ "$pc_ec1" -ne 124 ]; then
    tail -n 30 "$pc_log1" >&2
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 mid-write kill expected exit 124 (SIGKILL), got $pc_ec1" >&2
    exit 1
fi
if ! grep -E -q '^workcut: mid-write writes=1 bytes=512[[:space:]]*$' "$pc_log1"; then
    tail -n 30 "$pc_log1" >&2
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 missing 'workcut: mid-write writes=1 bytes=512' before SIGKILL" >&2
    exit 1
fi
if grep -E -q '^work: ok ' "$pc_log1"; then
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 unexpectedly printed work: ok before SIGKILL" >&2
    exit 1
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-fat "$pc_img"; then
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 FAT16 structural check failed after mid-write SIGKILL" >&2
    exit 1
fi
if command -v fsck.fat >/dev/null 2>&1; then
    # mkfat16.py sets BPB label 'CTOSFAT16' without a root-dir volume-label
    # entry (PROBE is fixed at dirent 0); reject any other fsck.fat finding.
    fsck_out=$(fsck.fat -n "$pc_img" 2>&1 || true)
    fsck_err=$(printf '%s
' "$fsck_out" | grep -Ev '^(fsck\.fat |Label in boot sector is .CTOSFAT16., but there is no volume label in root directory\.|  Auto-removing label from boot sector\.|Leaving filesystem unchanged\.|/.*: [0-9]+ files, [0-9]+/[0-9]+ clusters|$)' || true)
    if [ -n "$fsck_err" ]; then
        printf '%s
' "$fsck_out" >&2
        rm -rf "$pc_dir"
        echo "qemu-smoke: ADR-114 R3.4 fsck.fat -n reported structural error after mid-write SIGKILL" >&2
        exit 1
    fi
fi
pc_ws=$(python3 "$ROOT/scripts/mkfat16.py" --work-state "$pc_golden" "$pc_img")
if ! echo "$pc_ws" | grep -E -q '^mkfat16: work-state workout=old live=1 tmp=1$'; then
    echo "$pc_ws" >&2
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 expected workout=old live=1 tmp=1 after mid-write SIGKILL" >&2
    exit 1
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-worktmp-partial 512 "$pc_img"; then
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 /worktmp after mid-write SIGKILL was not 512 B incomplete" >&2
    exit 1
fi
if python3 "$ROOT/scripts/mkfat16.py" --check-workout "$pc_golden" "$pc_img" >/dev/null 2>&1; then
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 --check-workout accepted incomplete mid-write image" >&2
    exit 1
fi
# Reboot normal default kernel on the exact same disk image.
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$pc_img" CTOS_QEMU_STOP_AT="workapp: ok" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$pc_log2" 2>&1
set -e
pc_prefix=$(tail -n 1 "$pc_golden" | sed 's/^ok=\([0-9]*\) rejected=\([0-9]*\)$/work: ok records=\1 rejected=\2 ticks=/')
if ! grep -E -q "^${pc_prefix}[1-9][0-9]*[[:space:]]*$" "$pc_log2"; then
    tail -n 30 "$pc_log2" >&2
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 reboot recovery missing '${pc_prefix}<n>'" >&2
    exit 1
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-fat "$pc_img"; then
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 FAT16 structural check failed after reboot recovery" >&2
    exit 1
fi
if command -v fsck.fat >/dev/null 2>&1; then
    # mkfat16.py sets BPB label 'CTOSFAT16' without a root-dir volume-label
    # entry (PROBE is fixed at dirent 0); reject any other fsck.fat finding.
    fsck_out=$(fsck.fat -n "$pc_img" 2>&1 || true)
    fsck_err=$(printf '%s
' "$fsck_out" | grep -Ev '^(fsck\.fat |Label in boot sector is .CTOSFAT16., but there is no volume label in root directory\.|  Auto-removing label from boot sector\.|Leaving filesystem unchanged\.|/.*: [0-9]+ files, [0-9]+/[0-9]+ clusters|$)' || true)
    if [ -n "$fsck_err" ]; then
        printf '%s
' "$fsck_out" >&2
        rm -rf "$pc_dir"
        echo "qemu-smoke: ADR-114 R3.4 fsck.fat -n reported structural error after reboot recovery" >&2
        exit 1
    fi
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-workout "$pc_golden" "$pc_img"; then
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 reboot recovery /workout != golden or /worktmp still present" >&2
    exit 1
fi
# Negative controls for --check-fat: FAT2 mirror corruption and cluster cycle must fail closed.
cp -f "$pc_img" "$pc_dir/bad-mirror.img"
python3 -c 'import sys; p=sys.argv[1]; b=bytearray(open(p,"rb").read()); b[512+32*512+4]^=0xFF; open(p,"wb").write(b)' "$pc_dir/bad-mirror.img"
if python3 "$ROOT/scripts/mkfat16.py" --check-fat "$pc_dir/bad-mirror.img" >/dev/null 2>&1; then
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 --check-fat failed to catch FAT1!=FAT2 mirror corruption" >&2
    exit 1
fi
cp -f "$pc_img" "$pc_dir/bad-cycle.img"
python3 -c 'import sys; p=sys.argv[1]; b=bytearray(open(p,"rb").read()); b[512+2*2:512+2*2+2]=b"\x02\x00"; b[512+32*512+2*2:512+32*512+2*2+2]=b"\x02\x00"; open(p,"wb").write(b)' "$pc_dir/bad-cycle.img"
if python3 "$ROOT/scripts/mkfat16.py" --check-fat "$pc_dir/bad-cycle.img" >/dev/null 2>&1; then
    rm -rf "$pc_dir"
    echo "qemu-smoke: ADR-114 R3.4 --check-fat failed to catch cluster cycle corruption" >&2
    exit 1
fi
cp -f "$pc_log2" "${TMPDIR:-/tmp}/ctos-adr120-r4c-reboot-$$.log"
rm -rf "$pc_dir"
echo "qemu-smoke: ADR-114 R4c / R3.4 host-side mid-write power-cut recovery ok (SIGKILL after fs_write#1 512B partial /worktmp, old /workout intact, FAT16 consistent, reboot recovered golden /workout, mirror+cycle negatives caught)"


# ADR-120: FAT16 orphan-cluster reclaim at mount.
or_r4c_log="${TMPDIR:-/tmp}/ctos-adr120-r4c-reboot-$$.log"
# 1. default boot marker on a clean image: freed=0.
# 2. host-made image with 4 known orphan clusters (a 2-cluster chain and two
#    single clusters), plus the same with one orphan recorded in only one FAT
#    copy (interrupted allocation / interrupted free). Boot, stop at
#    `fat: mount`, and check on the host: marker counts, --check-fat ok,
#    exact free-cluster count, every file byte-identical, nothing outside the
#    two FATs changed, and a second boot writes nothing.
# 3. the R4c mid-write SIGKILL image leaves 0 orphans; its reboot reports 0.
# 4. host-side SIGKILL right after /worktmp's dirent is marked deleted and
#    before its chain is freed (fat-unlink-cut-cue) leaves orphan clusters;
#    the reboot reclaims them and still reaches the golden /workout.
# 5. negatives: cross-linked and looping images are refused and unchanged;
#    the negative build that also frees a reached cluster is caught.
echo "qemu-smoke: ADR-120 FAT16 orphan-cluster reclaim at mount"
if ! grep -E -q '^fat: orphan-reclaim ok orphans=0 freed=0 mirror_fixed=0 ticks=[0-9]+[[:space:]]*$' "$log"; then
    echo "qemu-smoke: ADR-120 default boot missing 'fat: orphan-reclaim ok orphans=0 freed=0 mirror_fixed=0 ticks=<n>'" >&2
    exit 1
fi
or_dir=$(mktemp -d)
or_apps="--app $app --app2 $app2 --app3 $app3 --app4 $app4 --app5 $app5 --app6 $app6 --app7 $app7 --app8 $app8 --app9 $app9"
or_fail() {
    rm -rf "$or_dir"
    echo "qemu-smoke: ADR-120 $1" >&2
    exit 1
}
# Host helper: free clusters in FAT1, and compare files + non-FAT bytes.
cat >"$or_dir/orcheck.py" <<'PY'
import sys
def ent(img, c, copy=0):
    off = 512 + copy * 32 * 512 + c * 2
    return int.from_bytes(img[off:off + 2], "little")
def free_count(img):
    return sum(1 for c in range(2, 8192 - 97 + 2) if ent(img, c) == 0)
def files(img):
    first = 97
    res = {}
    def chain(c):
        out = []
        while True:
            out.append(c)
            n = ent(img, c)
            if n >= 0xFFF8 or n < 2 or len(out) > 8192:
                return out
            c = n
    def walk(buf, prefix):
        for i in range(0, len(buf), 32):
            e = buf[i:i + 32]
            if e[0] == 0:
                break
            if e[0] == 0xE5:
                continue
            a = e[11]
            if a == 0x0F or a & 0x08:
                continue
            nm = e[:11]
            if nm in (b".          ", b"..         "):
                continue
            cl = int.from_bytes(e[26:28], "little")
            sz = int.from_bytes(e[28:32], "little")
            name = prefix + nm.decode("ascii", "replace").strip()
            if a & 0x10:
                if cl < 2:
                    continue
                sub = b"".join(img[(first + c - 2) * 512:(first + c - 1) * 512] for c in chain(cl))
                res[name + "/"] = b"dir"
                walk(sub, name + "/")
            else:
                res[name] = b"".join(img[(first + c - 2) * 512:(first + c - 1) * 512] for c in chain(cl))[:sz] if sz and cl >= 2 else b""
    walk(img[65 * 512:65 * 512 + 32 * 512], "/")
    return res
cmd = sys.argv[1]
if cmd == "free":
    print(free_count(open(sys.argv[2], "rb").read()))
elif cmd == "compare":
    a = open(sys.argv[2], "rb").read()
    b = open(sys.argv[3], "rb").read()
    fa, fb = files(a), files(b)
    if fa != fb:
        bad = sorted(k for k in set(fa) | set(fb) if fa.get(k) != fb.get(k))
        raise SystemExit(f"adr120: files differ: {bad}")
    fat_lo, fat_hi = 512, 512 + 64 * 512
    outside = [i for i in range(len(a)) if a[i] != b[i] and not (fat_lo <= i < fat_hi)]
    if outside:
        raise SystemExit(f"adr120: {len(outside)} byte(s) changed outside the FATs, first at {outside[0]}")
    print(f"adr120: compare ok files={len(fa)} outside_fat_changes=0")
PY
python3 "$ROOT/scripts/mkfat16.py" $or_apps --workin "$workin" "$or_dir/base.img" >/dev/null
or_base_free=$(python3 "$or_dir/orcheck.py" free "$or_dir/base.img")
# known orphans: 300->301 EOC, 310 EOC, 311 EOC
or_plant() {
    python3 -c '
import sys
src, dst, mode = sys.argv[1:4]
img = bytearray(open(src, "rb").read())
def put(c, v, copies=(0, 1)):
    for cp in copies:
        off = 512 + cp * 32 * 512 + c * 2
        img[off:off + 2] = v.to_bytes(2, "little")
put(300, 301); put(301, 0xFFFF); put(310, 0xFFFF); put(311, 0xFFFF)
if mode == "fat1only":
    put(311, 0, (1,))
elif mode == "fat2only":
    put(311, 0, (0,))
open(dst, "wb").write(img)
' "$1" "$2" "$3"
}
for or_mode in both fat1only fat2only; do
    or_plant "$or_dir/base.img" "$or_dir/orph-$or_mode.img" "$or_mode"
    if python3 "$ROOT/scripts/mkfat16.py" --check-fat "$or_dir/orph-$or_mode.img" >/dev/null 2>&1; then
        or_fail "planted orphan image ($or_mode) passed --check-fat before boot"
    fi
    set +e
    CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/orph-$or_mode.img" CTOS_QEMU_STOP_AT="fat: mount" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
        python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$or_dir/orph-$or_mode.log" 2>&1
    set -e
    if ! grep -E -q '^fat: orphan-reclaim ok orphans=4 freed=4 mirror_fixed=0 ticks=[0-9]+[[:space:]]*$' "$or_dir/orph-$or_mode.log"; then
        grep -a 'orphan-reclaim' "$or_dir/orph-$or_mode.log" >&2 || true
        or_fail "orphan image ($or_mode) did not report 'orphans=4 freed=4 mirror_fixed=0'"
    fi
    if ! python3 "$ROOT/scripts/mkfat16.py" --check-fat "$or_dir/orph-$or_mode.img"; then
        or_fail "orphan image ($or_mode) fails --check-fat after reclaim"
    fi
    or_free=$(python3 "$or_dir/orcheck.py" free "$or_dir/orph-$or_mode.img")
    if [ "$or_free" -ne "$or_base_free" ]; then
        or_fail "orphan image ($or_mode) free clusters $or_free != base $or_base_free after reclaim"
    fi
    if ! python3 "$or_dir/orcheck.py" compare "$or_dir/base.img" "$or_dir/orph-$or_mode.img"; then
        or_fail "orphan image ($or_mode) files or non-FAT bytes differ from the base after reclaim"
    fi
    # second boot on the reclaimed image: nothing to do, nothing written
    cp -f "$or_dir/orph-$or_mode.img" "$or_dir/orph-$or_mode.before2"
    set +e
    CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/orph-$or_mode.img" CTOS_QEMU_STOP_AT="fat: mount" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
        python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$or_dir/orph-$or_mode.2.log" 2>&1
    set -e
    if ! grep -E -q '^fat: orphan-reclaim ok orphans=0 freed=0 mirror_fixed=0 ticks=[0-9]+[[:space:]]*$' "$or_dir/orph-$or_mode.2.log"; then
        or_fail "second boot on reclaimed image ($or_mode) did not report freed=0"
    fi
    if ! cmp -s "$or_dir/orph-$or_mode.before2" "$or_dir/orph-$or_mode.img"; then
        or_fail "second boot on reclaimed image ($or_mode) wrote to the disk"
    fi
done
# R4c mid-write SIGKILL (between fs_write calls): the cut image has no
# orphan, so its reboot must report freed=0.
if ! grep -E -q '^fat: orphan-reclaim ok orphans=0 freed=0 mirror_fixed=0 ticks=[0-9]+[[:space:]]*$' "$or_r4c_log"; then
    grep -a 'orphan-reclaim' "$or_r4c_log" >&2 || true
    or_fail "R4c reboot after the mid-write SIGKILL did not report orphan-reclaim freed=0"
fi
echo "qemu-smoke: ADR-120 R4c mid-write SIGKILL leaves 0 orphans; reboot reports freed=0"

# Host-side SIGKILL right after /worktmp's dirent is marked deleted and
# before its chain is freed.
cargo build --features fat-unlink-cut-cue --target-dir target/fat-unlink-cut-cue
python3 - "$ROOT" "$workin" "$or_dir/workin2" "$or_dir/workout2" <<'PY'
import importlib.util, pathlib, sys
root, src_in, dst_in, dst_out = sys.argv[1:5]
spec = importlib.util.spec_from_file_location("adr114_golden", pathlib.Path(root) / "scripts" / "adr114-golden.py")
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
w1 = pathlib.Path(src_in).read_bytes()
w2 = w1 + b"\n" + w1
pathlib.Path(dst_in).write_bytes(w2)
pathlib.Path(dst_out).write_bytes(mod.process(w2))
PY
python3 "$ROOT/scripts/mkfat16.py" $or_apps --workin "$or_dir/workin2" --stale-work "$or_dir/ucut.img" >/dev/null
or_u_free0=$(python3 "$or_dir/orcheck.py" free "$or_dir/ucut.img")
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/ucut.img" CTOS_QEMU_STOP_AT="fatcut: unlink-dirent-deleted /worktmp" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" target/fat-unlink-cut-cue/aarch64-ctos/debug/ctos >"$or_dir/ucut.log" 2>&1
or_u_ec=$?
set -e
if [ "$or_u_ec" -ne 124 ]; then
    or_fail "unlink cut expected exit 124 (SIGKILL), got $or_u_ec"
fi
if ! grep -E -q '^fatcut: unlink-dirent-deleted /worktmp[[:space:]]*$' "$or_dir/ucut.log"; then
    or_fail "unlink cut missing 'fatcut: unlink-dirent-deleted /worktmp'"
fi
or_u_cut=$(python3 "$ROOT/scripts/mkfat16.py" --check-fat "$or_dir/ucut.img" 2>&1 || true)
case "$or_u_cut" in
    *" orphan cluster(s)"*) ;;
    *) echo "$or_u_cut" >&2; or_fail "unlink cut image did not show orphan clusters" ;;
esac
or_u_orphans=$(printf '%s\n' "$or_u_cut" | sed -n 's/^mkfat16: check-fat \([0-9][0-9]*\) orphan cluster(s).*/\1/p')
or_u_freecut=$(python3 "$or_dir/orcheck.py" free "$or_dir/ucut.img")
cp -f "$or_dir/ucut.img" "$or_dir/ucut-cut.img"
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/ucut.img" CTOS_QEMU_STOP_AT="workapp: ok" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$or_dir/ureboot.log" 2>&1
set -e
if ! grep -E -q "^fat: orphan-reclaim ok orphans=$or_u_orphans freed=$or_u_orphans mirror_fixed=0 ticks=[0-9]+[[:space:]]*$" "$or_dir/ureboot.log"; then
    grep -a 'orphan-reclaim' "$or_dir/ureboot.log" >&2 || true
    or_fail "reboot after the unlink cut did not report orphans=$or_u_orphans freed=$or_u_orphans"
fi
if ! grep -E -q '^work: ok records=67 rejected=43 ticks=[1-9][0-9]*[[:space:]]*$' "$or_dir/ureboot.log"; then
    or_fail "reboot after the unlink cut did not reach the golden work: ok"
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-fat "$or_dir/ucut.img"; then
    or_fail "image after the unlink-cut reboot fails --check-fat"
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-workout "$or_dir/workout2" "$or_dir/ucut.img"; then
    or_fail "image after the unlink-cut reboot: /workout != golden or /worktmp left"
fi
# stop right after the reclaim, before the app runs, and compare with the cut image
cp -f "$or_dir/ucut-cut.img" "$or_dir/ureclaim.img"
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/ureclaim.img" CTOS_QEMU_STOP_AT="fat: mount" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$or_dir/ureclaim.log" 2>&1
set -e
if ! grep -E -q "^fat: orphan-reclaim ok orphans=$or_u_orphans freed=$or_u_orphans mirror_fixed=0 ticks=[0-9]+[[:space:]]*$" "$or_dir/ureclaim.log"; then
    or_fail "reclaim-only boot on the unlink cut image did not report freed=$or_u_orphans"
fi
or_u_freerec=$(python3 "$or_dir/orcheck.py" free "$or_dir/ureclaim.img")
if [ "$or_u_freerec" -ne $((or_u_freecut + or_u_orphans)) ]; then
    or_fail "free clusters after reclaim $or_u_freerec != $or_u_freecut + $or_u_orphans"
fi
if ! python3 "$or_dir/orcheck.py" compare "$or_dir/ucut-cut.img" "$or_dir/ureclaim.img"; then
    or_fail "unlink cut image: files or non-FAT bytes changed by the reclaim"
fi
echo "qemu-smoke: ADR-120 unlink-cut SIGKILL left $or_u_orphans orphan cluster(s) (free $or_u_freecut); reboot reclaimed them (free $or_u_freerec), files byte-identical, golden /workout recovered"

echo "qemu-smoke: ADR-120 host-made orphan images reclaimed (both copies, FAT1-only, FAT2-only: orphans=4 freed=4, free count $or_base_free restored, files byte-identical, second boot freed=0 and wrote nothing)"

# Cross-linked and looping images: refused, nothing written.
python3 -c '
import sys
src, dst, mode = sys.argv[1:4]
img = bytearray(open(src, "rb").read())
def put(c, v):
    for cp in (0, 1):
        off = 512 + cp * 32 * 512 + c * 2
        img[off:off + 2] = v.to_bytes(2, "little")
root = 65 * 512
hello = None
for i in range(512):
    if img[root + i * 32:root + i * 32 + 8] == b"HELLO   ":
        hello = root + i * 32
        break
assert hello is not None
put(400, 0xFFFF)  # an orphan that must stay because the volume is inconsistent
if mode == "cross":
    img[hello + 26:hello + 28] = (2).to_bytes(2, "little")  # HELLO starts on PROBE cluster 2
else:
    put(2, 2)  # PROBE cluster 2 points to itself
open(dst, "wb").write(img)
' "$or_dir/base.img" "$or_dir/cross.img" cross
python3 -c '
import sys
src, dst, mode = sys.argv[1:4]
img = bytearray(open(src, "rb").read())
def put(c, v):
    for cp in (0, 1):
        off = 512 + cp * 32 * 512 + c * 2
        img[off:off + 2] = v.to_bytes(2, "little")
put(400, 0xFFFF)
put(2, 2)
open(dst, "wb").write(img)
' "$or_dir/base.img" "$or_dir/loop.img" loop
for or_bad in cross loop; do
    cp -f "$or_dir/$or_bad.img" "$or_dir/$or_bad.before"
    set +e
    CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/$or_bad.img" CTOS_QEMU_STOP_AT="fat: mount" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
        python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$or_dir/$or_bad.log" 2>&1
    set -e
    or_want=crosslink
    [ "$or_bad" = loop ] && or_want=loop
    if ! grep -E -q "^fat: orphan-reclaim refused reason=$or_want freed=0[[:space:]]*$" "$or_dir/$or_bad.log"; then
        grep -a 'orphan-reclaim' "$or_dir/$or_bad.log" >&2 || true
        or_fail "$or_bad image was not refused with reason=$or_want freed=0"
    fi
    if ! cmp -s "$or_dir/$or_bad.before" "$or_dir/$or_bad.img"; then
        or_fail "$or_bad image was modified although the reclaim refused"
    fi
done
echo "qemu-smoke: ADR-120 cross-linked and looping images refused (freed=0, disk unchanged)"

# Negative build: also frees the first reached cluster; --check-fat must catch it.
cargo build --features orphan-reclaim-neg-free-reachable --target-dir target/orphan-neg
cp -f "$or_dir/base.img" "$or_dir/neg.img"
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/neg.img" CTOS_QEMU_STOP_AT="fat: mount" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" target/orphan-neg/aarch64-ctos/debug/ctos >"$or_dir/neg.log" 2>&1
set -e
if python3 "$ROOT/scripts/mkfat16.py" --check-fat "$or_dir/neg.img" >/dev/null 2>&1; then
    or_fail "negative build (frees a reached cluster) was not caught by --check-fat"
fi
if cmp -s "$or_dir/base.img" "$or_dir/neg.img"; then
    or_fail "negative build did not change the image"
fi
echo "qemu-smoke: ADR-120 negative build caught (reached cluster freed, --check-fat fails)"

# 6. interrupt the repair itself: host SIGKILL right after the first FAT
#    sector pair the reclaim wrote (orphan-reclaim-cut-cue) on an image with
#    8 planted orphans spread over several FAT sectors. The cut image must
#    still hold some orphans; the next boot finishes the repair and the
#    image must be byte-identical to an uninterrupted repair of the same
#    planted image, with every file byte-identical to the base.
cargo build --features orphan-reclaim-cut-cue --target-dir target/orphan-reclaim-cut-cue
python3 -c '
import sys
src, dst = sys.argv[1:3]
img = bytearray(open(src, "rb").read())
def put(c, v):
    for cp in (0, 1):
        off = 512 + cp * 32 * 512 + c * 2
        img[off:off + 2] = v.to_bytes(2, "little")
put(300, 301); put(301, 0xFFFF); put(310, 0xFFFF); put(311, 0xFFFF)
for c in (1000, 3000, 5000, 7000):
    put(c, 0xFFFF)
open(dst, "wb").write(img)
' "$or_dir/base.img" "$or_dir/rp-planted.img"
cp -f "$or_dir/rp-planted.img" "$or_dir/rp-full.img"
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/rp-full.img" CTOS_QEMU_STOP_AT="fat: mount" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$or_dir/rp-full.log" 2>&1
set -e
if ! grep -E -q '^fat: orphan-reclaim ok orphans=8 freed=8 mirror_fixed=0 ticks=[0-9]+[[:space:]]*$' "$or_dir/rp-full.log"; then
    or_fail "uninterrupted repair of the 8-orphan image did not report orphans=8 freed=8"
fi
cp -f "$or_dir/rp-planted.img" "$or_dir/rp-cut.img"
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/rp-cut.img" CTOS_QEMU_STOP_AT="fatcut: reclaim-first-sector-written" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" target/orphan-reclaim-cut-cue/aarch64-ctos/debug/ctos >"$or_dir/rp-cut.log" 2>&1
or_rp_ec=$?
set -e
if [ "$or_rp_ec" -ne 124 ]; then
    or_fail "repair cut expected exit 124 (SIGKILL), got $or_rp_ec"
fi
if ! grep -E -q '^fatcut: reclaim-first-sector-written[[:space:]]*$' "$or_dir/rp-cut.log"; then
    or_fail "repair cut missing 'fatcut: reclaim-first-sector-written'"
fi
or_rp_cut=$(python3 "$ROOT/scripts/mkfat16.py" --check-fat "$or_dir/rp-cut.img" 2>&1 || true)
or_rp_left=$(printf '%s\n' "$or_rp_cut" | sed -n 's/^mkfat16: check-fat \([0-9][0-9]*\) orphan cluster(s).*/\1/p')
if [ -z "$or_rp_left" ] || [ "$or_rp_left" -eq 0 ] || [ "$or_rp_left" -ge 8 ]; then
    echo "$or_rp_cut" >&2
    or_fail "repair cut image should keep some but not all of the 8 orphans"
fi
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$or_dir/rp-cut.img" CTOS_QEMU_STOP_AT="fat: mount" CTOS_QEMU_TIMEOUT="$INV_LEAK_TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$or_dir/rp-rerun.log" 2>&1
set -e
if ! grep -E -q "^fat: orphan-reclaim ok orphans=$or_rp_left freed=$or_rp_left mirror_fixed=0 ticks=[0-9]+[[:space:]]*$" "$or_dir/rp-rerun.log"; then
    grep -a 'orphan-reclaim' "$or_dir/rp-rerun.log" >&2 || true
    or_fail "boot after the interrupted repair did not report orphans=$or_rp_left freed=$or_rp_left"
fi
if ! cmp -s "$or_dir/rp-full.img" "$or_dir/rp-cut.img"; then
    or_fail "image after the interrupted repair + rerun differs from the uninterrupted repair"
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-fat "$or_dir/rp-cut.img" >/dev/null; then
    or_fail "image after the interrupted repair + rerun fails --check-fat"
fi
if ! python3 "$or_dir/orcheck.py" compare "$or_dir/base.img" "$or_dir/rp-cut.img" >/dev/null; then
    or_fail "image after the interrupted repair + rerun: files or non-FAT bytes differ from the base"
fi
echo "qemu-smoke: ADR-120 interrupted repair: SIGKILL after the first FAT sector written left $or_rp_left of 8 orphans; next boot freed them; image byte-identical to the uninterrupted repair"
rm -rf "$or_dir"
rm -f "$or_r4c_log"

# ADR-121 T4: /telapp golden run. Own FAT16 image with /telapp (opt-in), so the
# default smoke image is unchanged. The host sends the 31 datagrams of
# tests/fixtures/adr121/telscript, one per datagram, paced, after "tel: ready".
tel_elf="${CTOS_TELAPP_ELF:-$ROOT/target/tel-libctos.elf}"
tel_golden="$ROOT/tests/fixtures/adr121/telout"
tel_script="$ROOT/tests/fixtures/adr121/telscript"
tel_pace="${CTOS_TEL_PACE_S:-0.15}"
tel_dir=$(mktemp -d /tmp/ctos-tel-XXXXXX)
tel_fail() {
    echo "qemu-smoke: ADR-121 T4 $1" >&2
    rm -rf "$tel_dir"
    exit 1
}
if [ ! -s "$tel_elf" ]; then
    tel_fail "/telapp ELF missing: $tel_elf (build.rs publishes target/tel-libctos.elf)"
fi
python3 "$ROOT/scripts/mkfat16.py" --app "$app" --app2 "$app2" --app3 "$app3" --app4 "$app4" --app5 "$app5" --app6 "$app6" --app7 "$app7" --app8 "$app8" --app9 "$app9" --workin "$workin" --stale-work --telapp "$tel_elf" "$tel_dir/golden.img" >/dev/null
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$tel_dir/golden.img" CTOS_TEL_SCRIPT="$tel_script" CTOS_TEL_PACE_S="$tel_pace" \
    CTOS_QEMU_STOP_AT="telapp: ok" CTOS_QEMU_TIMEOUT="$TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$tel_dir/golden.log" 2>&1
set -e
tel_ser="$tel_dir/golden.ser"
tr -d '\r' <"$tel_dir/golden.log" >"$tel_ser"
if grep -a -q "telapp: probe missed\|^tel: fail" "$tel_ser"; then
    grep -a "^tel" "$tel_ser" >&2 || true
    tel_fail "/telapp run failed (ADR-121 T4)"
fi
for re in '^telapp: fat bytes=[0-9]+$' \
          '^tel: ready$' \
          '^tel: ok ok=9 rejected=16 dup=3 lost=3 ticks=[1-9][0-9]*$' \
          '^telapp: run ok=true pages=3 cpu_ticks=[0-9]+ frames_before=([0-9]+) frames_after=\1 open_handles=0 binding_free=true killed=false$' \
          '^telapp: ok$' \
          '^tel-client: sent=31 pace_ms=[0-9]+$'; do
    if ! grep -a -E -q "$re" "$tel_ser"; then
        grep -a "^tel" "$tel_ser" >&2 || true
        tel_fail "golden run missing /$re/ (ADR-121 T4)"
    fi
done
tel_ticks=$(sed -n -E 's/^telapp: run ok=true pages=3 cpu_ticks=([0-9]+) .*/\1/p' "$tel_ser" | head -1)
if [ -z "$tel_ticks" ] || [ "$tel_ticks" -gt 200 ]; then
    tel_fail "golden run cpu_ticks=$tel_ticks is not within the R4b cap of 200"
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-telout "$tel_golden" "$tel_dir/golden.img"; then
    tel_fail "guest /telout differs from tests/fixtures/adr121/telout (ADR-121 T4)"
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-fat "$tel_dir/golden.img" >/dev/null; then
    tel_fail "image after the /telapp golden run fails --check-fat"
fi
# Negative control 1: a golden with one trailer digit changed must be rejected.
sed 's/rejected=16/rejected=15/' "$tel_golden" >"$tel_dir/bad-golden"
if cmp -s "$tel_golden" "$tel_dir/bad-golden"; then
    tel_fail "negative control 1 did not change the golden"
fi
if python3 "$ROOT/scripts/mkfat16.py" --check-telout "$tel_dir/bad-golden" "$tel_dir/golden.img" >/dev/null 2>&1; then
    tel_fail "negative control 1 failed: /telout matched a corrupted golden"
fi
# Negative control 2: the image before the run has no /telout, so the check must fail.
python3 "$ROOT/scripts/mkfat16.py" --app "$app" --app2 "$app2" --app3 "$app3" --app4 "$app4" --app5 "$app5" --app6 "$app6" --app7 "$app7" --app8 "$app8" --app9 "$app9" --workin "$workin" --stale-work --telapp "$tel_elf" "$tel_dir/fresh.img" >/dev/null
if python3 "$ROOT/scripts/mkfat16.py" --check-telout "$tel_golden" "$tel_dir/fresh.img" >/dev/null 2>&1; then
    tel_fail "negative control 2 failed: an image without /telout passed --check-telout"
fi
echo "qemu-smoke: ADR-121 T4 /telapp golden run ok (/telout == golden $(wc -c < "$tel_golden" | tr -d ' ') bytes, trailer ok=9 rejected=16 dup=3 lost=3; pages=3 cpu_ticks=$tel_ticks; frames unchanged, open_handles=0, binding free; pace $tel_pace s; corrupted golden + image without /telout caught)"
# ADR-121 T4 negative: the golden script without "end" (and without the two
# datagrams after it) must end by the idle deadline with the named result
# "tel: idle ...", not hang, and write the same /telout.
awk '{ if ($0 == "end") exit; print }' "$tel_script" >"$tel_dir/noend"
cp "$tel_dir/fresh.img" "$tel_dir/noend.img"
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$tel_dir/noend.img" CTOS_TEL_SCRIPT="$tel_dir/noend" CTOS_TEL_PACE_S="$tel_pace" \
    CTOS_QEMU_STOP_AT="telapp: ok" CTOS_QEMU_TIMEOUT="$TIMEOUT_SECS" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$tel_dir/noend.log" 2>&1
set -e
tel_nser="$tel_dir/noend.ser"
tr -d '\r' <"$tel_dir/noend.log" >"$tel_nser"
for re in '^tel: ready$' \
          '^tel: idle ok=9 rejected=16 dup=3 lost=3 ticks=[1-9][0-9]*$' \
          '^telapp: run ok=true pages=3 cpu_ticks=[0-9]+ frames_before=([0-9]+) frames_after=\1 open_handles=0 binding_free=true killed=false$' \
          '^telapp: ok$'; do
    if ! grep -a -E -q "$re" "$tel_nser"; then
        grep -a "^tel" "$tel_nser" >&2 || true
        tel_fail "no-end run missing /$re/ (ADR-121 T4 idle deadline)"
    fi
done
if grep -a -E -q '^tel: ok ' "$tel_nser"; then
    tel_fail "no-end run printed 'tel: ok' (ADR-121 T4 idle deadline)"
fi
if ! python3 "$ROOT/scripts/mkfat16.py" --check-telout "$tel_golden" "$tel_dir/noend.img"; then
    tel_fail "no-end run /telout differs from tests/fixtures/adr121/telout (ADR-121 T4)"
fi
tel_idle_ticks=$(sed -n -E 's/^telapp: run ok=true pages=3 cpu_ticks=([0-9]+) .*/\1/p' "$tel_nser" | head -1)
echo "qemu-smoke: ADR-121 T4 idle deadline ok (script without end: $(wc -l < "$tel_dir/noend" | tr -d ' ') datagrams, named result 'tel: idle', /telout == golden; cpu_ticks=$tel_idle_ticks)"
# ADR-121 sample store: 100 valid samples in seq order, sent with no pacing
# (pace 0), /telout compared with the T1 oracle (scripts/adr121-golden.py).
# CTOS_TEL_SCALE_999=1 adds the same check with the T1 maximum of 999 samples
# (on-prem opt-in; not run in CI).
tel_scale_counts="100"
if [ "${CTOS_TEL_SCALE_999:-0}" = 1 ]; then
    tel_scale_counts="100 999"
fi
for tel_n in $tel_scale_counts; do
    python3 - "$tel_dir/scale$tel_n" "$tel_n" "$ROOT/scripts/adr121-golden.py" <<'PY'
import importlib.util, sys
base, n, oracle = sys.argv[1], int(sys.argv[2]), sys.argv[3]
script = b"".join(b"seq=%d id=%d value=%d\n" % (i, i, i) for i in range(1, n + 1)) + b"end\n"
open(base + ".script", "wb").write(script)
spec = importlib.util.spec_from_file_location("adr121_golden", oracle)
g = importlib.util.module_from_spec(spec)
spec.loader.exec_module(g)
open(base + ".expected", "wb").write(g.process(script))
PY
    cp "$tel_dir/fresh.img" "$tel_dir/scale$tel_n.img"
    set +e
    CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$tel_dir/scale$tel_n.img" CTOS_TEL_SCRIPT="$tel_dir/scale$tel_n.script" CTOS_TEL_PACE_S=0 \
        CTOS_QEMU_STOP_AT="telapp: ok||telapp: probe missed" CTOS_QEMU_TIMEOUT="$TIMEOUT_SECS" \
        python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$tel_dir/scale$tel_n.log" 2>&1
    set -e
    tr -d '\r' <"$tel_dir/scale$tel_n.log" >"$tel_dir/scale$tel_n.ser"
    tel_sser="$tel_dir/scale$tel_n.ser"
    if grep -a -q "telapp: probe missed\|^tel: fail" "$tel_sser"; then
        grep -a "^tel\|app-limit" "$tel_sser" >&2 || true
        tel_fail "$tel_n-sample run failed (ADR-121 sample store)"
    fi
    for re in '^tel: ready$' \
              "^tel: ok ok=$tel_n rejected=0 dup=0 lost=0 ticks=[1-9][0-9]*$" \
              '^telapp: run ok=true pages=3 cpu_ticks=[0-9]+ frames_before=([0-9]+) frames_after=\1 open_handles=0 binding_free=true killed=false$' \
              '^telapp: ok$' \
              "^tel-client: sent=$((tel_n + 1)) pace_ms=0$"; do
        if ! grep -a -E -q "$re" "$tel_sser"; then
            grep -a "^tel" "$tel_sser" >&2 || true
            tel_fail "$tel_n-sample run missing /$re/ (ADR-121 sample store)"
        fi
    done
    tel_scale_ticks=$(sed -n -E 's/^telapp: run ok=true pages=3 cpu_ticks=([0-9]+) .*/\1/p' "$tel_sser" | head -1)
    if [ -z "$tel_scale_ticks" ] || [ "$tel_scale_ticks" -gt 200 ]; then
        tel_fail "$tel_n-sample run cpu_ticks=$tel_scale_ticks is not within the R4b cap of 200"
    fi
    if ! python3 "$ROOT/scripts/mkfat16.py" --check-telout "$tel_dir/scale$tel_n.expected" "$tel_dir/scale$tel_n.img"; then
        tel_fail "$tel_n-sample run /telout differs from the T1 oracle (ADR-121 sample store)"
    fi
    echo "qemu-smoke: ADR-121 sample store $tel_n-sample run ok (/telout == T1 oracle $(wc -c < "$tel_dir/scale$tel_n.expected" | tr -d ' ') bytes, trailer ok=$tel_n rejected=0 dup=0 lost=0; pages=3 cpu_ticks=$tel_scale_ticks; pace 0 ms)"
done

# ADR-121 T5: negatives for /telapp. Four class scripts (malformed, oversized,
# duplicate, lost) sent at pace 0, each checked for its exact named counts and
# /telout == T1 oracle; then a host burst of 20,000 valid datagrams and a burst
# of 20,000 invalid datagrams, checked by invariants because dropped datagrams
# make the exact counts nondeterministic. Each checker has negative controls.
# CTOS_TEL_T5_REPEAT=N repeats the two burst checks N times (default 1).
t5_dir="$tel_dir"
t5_fix="$ROOT/tests/fixtures/adr121/t5"
t5_chk="$ROOT/scripts/adr121-t5-check.py"
t5_fail() {
    echo "qemu-smoke: ADR-121 T5 $1" >&2
    rm -rf "$t5_dir"
    exit 1
}
t5_boot() {
    # t5_boot NAME SCRIPT PACE BURST
    cp "$tel_dir/fresh.img" "$t5_dir/$1.img"
    set +e
    CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$t5_dir/$1.img" CTOS_TEL_SCRIPT="$2" CTOS_TEL_PACE_S="$3" CTOS_TEL_BURST="$4" \
        CTOS_QEMU_STOP_AT="read,write,same-va" CTOS_QEMU_TIMEOUT="$TIMEOUT_SECS" \
        python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$t5_dir/$1.log" 2>&1
    set -e
    tr -d '\r' <"$t5_dir/$1.log" >"$t5_dir/$1.ser"
}
# The two burst scripts are generated, not committed (byte-identical to the
# scripts measured during development; see the T5 page for the sha256).
for t5_k in valid invalid; do
    python3 "$t5_chk" gen-flood "$t5_k" "$t5_dir/flood-$t5_k.script" || t5_fail "could not generate the $t5_k burst script"
done
t5_start=$(date +%s)
for t5_c in malformed oversized duplicate lost; do
    t5_boot "$t5_c" "$t5_fix/$t5_c" 0 0
    if ! t5_out=$(python3 "$t5_chk" class "$t5_dir/$t5_c.ser" "$t5_dir/$t5_c.img" "$t5_fix/$t5_c" 2>&1); then
        grep -a "^tel\|^el0: app" "$t5_dir/$t5_c.ser" >&2 || true
        t5_fail "$t5_c: $t5_out"
    fi
    echo "qemu-smoke: ADR-121 T5 $t5_c ok (${t5_out#adr121-t5-check: class ok: }; pace 0 ms)"
done
# Negative controls for the class checker, on the malformed run:
# 1. serial counts changed (rejected=20 -> rejected=19) must fail.
sed -E 's/^tel: ok ok=6 rejected=20 /tel: ok ok=6 rejected=19 /' "$t5_dir/malformed.ser" >"$t5_dir/nc1.ser"
if cmp -s "$t5_dir/malformed.ser" "$t5_dir/nc1.ser"; then
    t5_fail "negative control 1 did not change the serial counts"
fi
if python3 "$t5_chk" class "$t5_dir/nc1.ser" "$t5_dir/malformed.img" "$t5_fix/malformed" >/dev/null 2>&1; then
    t5_fail "negative control 1 failed: changed serial counts passed the class checker"
fi
# 2. /telout with one stored line changed must fail.
cp "$t5_dir/malformed.img" "$t5_dir/nc2.img"
python3 - "$t5_dir/nc2.img" <<'PY' || t5_fail "negative control 2 could not change /telout"
import sys
p = sys.argv[1]
d = open(p, "rb").read()
old = b"seq=3 id=3 value=3\n"
if d.count(old) != 1:
    sys.exit(1)
open(p, "wb").write(d.replace(old, b"seq=3 id=3 value=4\n"))
PY
if python3 "$t5_chk" class "$t5_dir/malformed.ser" "$t5_dir/nc2.img" "$t5_fix/malformed" >/dev/null 2>&1; then
    t5_fail "negative control 2 failed: a changed /telout passed the class checker"
fi
# 3. a run line that kept a handle must fail.
sed -E 's/^(telapp: run ok=true pages=3 cpu_ticks=[0-9]+ frames_before=[0-9]+ frames_after=[0-9]+ open_handles=)0/\11/' "$t5_dir/malformed.ser" >"$t5_dir/nc3.ser"
if cmp -s "$t5_dir/malformed.ser" "$t5_dir/nc3.ser"; then
    t5_fail "negative control 3 did not change the run line"
fi
if python3 "$t5_chk" class "$t5_dir/nc3.ser" "$t5_dir/malformed.img" "$t5_fix/malformed" >/dev/null 2>&1; then
    t5_fail "negative control 3 failed: a leaked handle passed the class checker"
fi
echo "qemu-smoke: ADR-121 T5 class negative controls ok (changed serial counts, changed /telout, leaked handle: all rejected)"

t5_reps="${CTOS_TEL_T5_REPEAT:-1}"
for t5_k in valid invalid; do
    t5_i=1
    while [ "$t5_i" -le "$t5_reps" ]; do
        t5_boot "flood-$t5_k" "$t5_dir/flood-$t5_k.script" 0 1
        if ! t5_out=$(python3 "$t5_chk" flood "$t5_k" "$t5_dir/flood-$t5_k.ser" "$t5_dir/flood-$t5_k.img" "$t5_dir/flood-$t5_k.script" 2>&1); then
            grep -a "^tel\|^el0: app" "$t5_dir/flood-$t5_k.ser" >&2 || true
            t5_fail "flood-$t5_k repeat $t5_i: $t5_out"
        fi
        echo "qemu-smoke: ADR-121 T5 ${t5_out#adr121-t5-check: } (repeat $t5_i/$t5_reps)"
        t5_i=$((t5_i + 1))
    done
done
# Negative controls for the burst checker, on the valid burst (finished runs only):
if grep -a -q '^tel: idle ' "$t5_dir/flood-valid.ser"; then
    # 4. a stored line that was never sent must fail.
    cp "$t5_dir/flood-valid.img" "$t5_dir/nc4.img"
    python3 - "$t5_dir/nc4.img" <<'PY' || t5_fail "negative control 4 could not change /telout"
import sys
p = sys.argv[1]
d = open(p, "rb").read()
old = b"seq=5 id=5 value=4\n"  # sent lines for seq=5 carry value 4 + 999k
if d.count(old) != 1:
    sys.exit(1)
open(p, "wb").write(d.replace(old, b"seq=5 id=5 value=5\n"))
PY
    if python3 "$t5_chk" flood valid "$t5_dir/flood-valid.ser" "$t5_dir/nc4.img" "$t5_dir/flood-valid.script" >/dev/null 2>&1; then
        t5_fail "negative control 4 failed: a stored line that was never sent passed the burst checker"
    fi
    # 5. a stored invalid line must fail.
    cp "$t5_dir/flood-valid.img" "$t5_dir/nc5.img"
    python3 - "$t5_dir/nc5.img" <<'PY' || t5_fail "negative control 5 could not change /telout"
import sys
p = sys.argv[1]
d = open(p, "rb").read()
old = b"seq=5 id=5 value=4\n"
if d.count(old) != 1:
    sys.exit(1)
open(p, "wb").write(d.replace(old, b"seq=5 id=5 value=x\n"))
PY
    if python3 "$t5_chk" flood valid "$t5_dir/flood-valid.ser" "$t5_dir/nc5.img" "$t5_dir/flood-valid.script" >/dev/null 2>&1; then
        t5_fail "negative control 5 failed: a stored invalid line passed the burst checker"
    fi
    # 6. serial counts that differ from the trailer must fail.
    sed -E 's/^tel: idle ok=999 rejected=0 /tel: idle ok=999 rejected=1 /' "$t5_dir/flood-valid.ser" >"$t5_dir/nc6.ser"
    if cmp -s "$t5_dir/flood-valid.ser" "$t5_dir/nc6.ser"; then
        t5_fail "negative control 6 did not change the serial counts"
    fi
    if python3 "$t5_chk" flood valid "$t5_dir/nc6.ser" "$t5_dir/flood-valid.img" "$t5_dir/flood-valid.script" >/dev/null 2>&1; then
        t5_fail "negative control 6 failed: serial counts differing from the trailer passed the burst checker"
    fi
    echo "qemu-smoke: ADR-121 T5 burst negative controls ok (never-sent line, invalid line, serial counts differing from trailer: all rejected)"
else
    echo "qemu-smoke: ADR-121 T5 burst negative controls skipped (valid burst ended at the 200-tick cap)"
fi
# 7. invalid burst: a stored sample must fail (finished runs only).
if grep -a -q '^tel: idle ' "$t5_dir/flood-invalid.ser"; then
    sed -E 's/^tel: idle ok=0 /tel: idle ok=1 /' "$t5_dir/flood-invalid.ser" >"$t5_dir/nc7.ser"
    if cmp -s "$t5_dir/flood-invalid.ser" "$t5_dir/nc7.ser"; then
        t5_fail "negative control 7 did not change the serial counts"
    fi
    if python3 "$t5_chk" flood invalid "$t5_dir/nc7.ser" "$t5_dir/flood-invalid.img" "$t5_dir/flood-invalid.script" >/dev/null 2>&1; then
        t5_fail "negative control 7 failed: ok=1 on the invalid burst passed the burst checker"
    fi
    echo "qemu-smoke: ADR-121 T5 invalid-burst negative control ok (ok=1 rejected)"
fi
# 8. a serial log cut right after the /telapp lines, with the runner's host
# lines kept, must fail both checkers: the guest lines after /telapp are missing.
python3 - "$t5_dir" <<'PY' || t5_fail "negative control 8 could not cut the serial logs"
import sys
d = sys.argv[1]
for name in ("malformed", "flood-valid"):
    lines = open(f"{d}/{name}.ser", "rb").read().split(b"\n")
    idx = max(i for i, l in enumerate(lines) if l.startswith(b"telapp: ok") or l.startswith(b"telapp: probe missed"))
    host = [l for l in lines[idx + 1:] if l.startswith((b"hostfwd-client:", b"udp-in-client:", b"udp-in3-client:", b"tel-client:"))]
    open(f"{d}/nc8-{name}.ser", "wb").write(b"\n".join(lines[:idx + 1] + host) + b"\n")
PY
grep -a -q '^hostfwd-client:' "$t5_dir/nc8-malformed.ser" || t5_fail "negative control 8 lost the host lines"
if python3 "$t5_chk" class "$t5_dir/nc8-malformed.ser" "$t5_dir/malformed.img" "$t5_fix/malformed" >/dev/null 2>&1; then
    t5_fail "negative control 8 failed: a serial log cut after the /telapp lines passed the class checker"
fi
if grep -a -q '^tel: idle ' "$t5_dir/flood-valid.ser"; then
    if python3 "$t5_chk" flood valid "$t5_dir/nc8-flood-valid.ser" "$t5_dir/flood-valid.img" "$t5_dir/flood-valid.script" >/dev/null 2>&1; then
        t5_fail "negative control 8 failed: a serial log cut after the /telapp lines passed the burst checker"
    fi
fi
echo "qemu-smoke: ADR-121 T5 guest-continues negative control ok (serial cut after the /telapp lines, host lines kept: rejected)"
echo "qemu-smoke: ADR-121 T5 negatives done in $(( $(date +%s) - t5_start )) s"

# ADR-121 T6: storage and crash negatives for /telapp. Each run starts from
# the T4 golden image, which holds the previous /telout (248 B).
# Full disk: a filler file leaves 0, 20 or 60 free clusters; the host then
# sends 999 valid samples, so the new /telout would be 24,682 B.
# App crash: a copy of the published /telapp ELF with the instruction right
# after a write replaced (BRK after the first /telstg append, BRK after the
# first /teltmp write, or a bad-pointer store after the first /teltmp write).
# Pass: named failure, previous /telout byte for byte, guest went on.
# CTOS_TEL_T6_REPEAT=N repeats every T6 run N times (default 1).
t6_chk="$ROOT/scripts/adr121-t6-check.py"
t6_fail() {
    echo "qemu-smoke: ADR-121 T6 $1" >&2
    rm -rf "$tel_dir"
    exit 1
}
python3 "$ROOT/scripts/mkfat16.py" --check-telout "$tel_golden" "$tel_dir/golden.img" >/dev/null || t6_fail "the T4 golden image has no golden /telout to use as the previous /telout"
for t6_k in store output output-abort; do
    python3 "$t6_chk" patch "$t6_k" "$tel_elf" "$tel_dir/t6-$t6_k.elf" >/dev/null || t6_fail "could not patch the /telapp ELF ($t6_k)"
done
t6_timeout="${CTOS_TEL_T6_TIMEOUT:-120}"
t6_boot() {
    # t6_boot NAME
    set +e
    CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$tel_dir/$1.img" CTOS_TEL_SCRIPT="$tel_dir/t6-999.script" CTOS_TEL_PACE_S=0 \
        CTOS_QEMU_STOP_AT="read,write,same-va" CTOS_QEMU_TIMEOUT="$t6_timeout" \
        python3 "$ROOT/scripts/qemu-serial-inject.py" "$elf" >"$tel_dir/$1.log" 2>&1
    set -e
    tr -d '\r' <"$tel_dir/$1.log" >"$tel_dir/$1.ser"
}
python3 - "$tel_dir/t6-999.script" <<'PY'
import sys
open(sys.argv[1], "wb").write(b"".join(b"seq=%d id=%d value=%d\n" % (i, i, i) for i in range(1, 1000)) + b"end\n")
PY
t6_start=$(date +%s)
t6_reps="${CTOS_TEL_T6_REPEAT:-1}"
t6_i=1
while [ "$t6_i" -le "$t6_reps" ]; do
    for t6_f in 0 20 60; do
        t6_n="t6-full$t6_f"
        cp "$tel_dir/golden.img" "$tel_dir/$t6_n.img"
        python3 "$t6_chk" fill "$tel_dir/$t6_n.img" "$t6_f" >/dev/null || t6_fail "could not fill the image ($t6_f free clusters)"
        cp "$tel_dir/$t6_n.img" "$tel_dir/$t6_n.prev"
        t6_boot "$t6_n"
        if ! t6_out=$(python3 "$t6_chk" full "$tel_dir/$t6_n.ser" "$tel_dir/$t6_n.img" "$tel_dir/$t6_n.prev" 2>&1); then
            grep -a "^tel\|^el0: app\|^telapp" "$tel_dir/$t6_n.ser" >&2 || true
            t6_fail "full disk, $t6_f free clusters, repeat $t6_i: $t6_out"
        fi
        echo "qemu-smoke: ADR-121 T6 full disk, $t6_f free clusters: ${t6_out#adr121-t6-check: } (repeat $t6_i/$t6_reps)"
    done
    for t6_k in store output output-abort; do
        t6_n="t6-crash-$t6_k"
        cp "$tel_dir/golden.img" "$tel_dir/$t6_n.img"
        python3 "$t6_chk" put-telapp "$tel_dir/$t6_n.img" "$tel_dir/t6-$t6_k.elf" >/dev/null || t6_fail "could not put the crash ELF ($t6_k)"
        cp "$tel_dir/$t6_n.img" "$tel_dir/$t6_n.prev"
        t6_boot "$t6_n"
        if ! t6_out=$(python3 "$t6_chk" crash "$tel_dir/$t6_n.ser" "$tel_dir/$t6_n.img" "$tel_dir/$t6_n.prev" 2>&1); then
            grep -a "^tel\|^el0: app\|^telapp" "$tel_dir/$t6_n.ser" >&2 || true
            t6_fail "crash $t6_k, repeat $t6_i: $t6_out"
        fi
        echo "qemu-smoke: ADR-121 T6 crash $t6_k: ${t6_out#adr121-t6-check: } (repeat $t6_i/$t6_reps)"
    done
    t6_i=$((t6_i + 1))
done
# Negative controls, on the last repeat:
# 1. full disk: the 'tel: fail reason=io' line removed must fail.
grep -a -v '^tel: fail reason=' "$tel_dir/t6-full20.ser" >"$tel_dir/t6-nc1.ser"
if cmp -s "$tel_dir/t6-full20.ser" "$tel_dir/t6-nc1.ser"; then
    t6_fail "negative control 1 did not remove the fail line"
fi
if python3 "$t6_chk" full "$tel_dir/t6-nc1.ser" "$tel_dir/t6-full20.img" "$tel_dir/t6-full20.prev" >/dev/null 2>&1; then
    t6_fail "negative control 1 failed: a full-disk run without 'tel: fail' passed"
fi
# 2. full disk: previous /telout with one byte changed in the image after the run must fail.
cp "$tel_dir/t6-full20.img" "$tel_dir/t6-nc2.img"
python3 - "$tel_dir/t6-nc2.img" <<'PY' || t6_fail "negative control 2 could not change /telout"
import sys
p = sys.argv[1]
d = open(p, "rb").read()
old = b"seq=2 id=2 value=42\n"
if d.count(old) != 1:
    sys.exit(1)
open(p, "wb").write(d.replace(old, b"seq=2 id=2 value=43\n"))
PY
if python3 "$t6_chk" full "$tel_dir/t6-full20.ser" "$tel_dir/t6-nc2.img" "$tel_dir/t6-full20.prev" >/dev/null 2>&1; then
    t6_fail "negative control 2 failed: a changed previous /telout passed"
fi
# 3. crash: the app-fault line removed must fail.
awk '/^tel: ready$/ {r=1} !(r && /^el0: app-fault /)' "$tel_dir/t6-crash-output.ser" >"$tel_dir/t6-nc3.ser"
if cmp -s "$tel_dir/t6-crash-output.ser" "$tel_dir/t6-nc3.ser"; then
    t6_fail "negative control 3 did not remove the app-fault line"
fi
if python3 "$t6_chk" crash "$tel_dir/t6-nc3.ser" "$tel_dir/t6-crash-output.img" "$tel_dir/t6-crash-output.prev" >/dev/null 2>&1; then
    t6_fail "negative control 3 failed: a crash run without its app-fault line passed"
fi
# 4. serial cut right after the /telapp lines, host lines kept, must fail.
python3 - "$tel_dir" <<'PY' || t6_fail "negative control 4 could not cut the serial logs"
import sys
d = sys.argv[1]
for name in ("t6-full0", "t6-crash-store"):
    lines = open(f"{d}/{name}.ser", "rb").read().split(b"\n")
    idx = max(i for i, l in enumerate(lines) if l.startswith(b"telapp: ok") or l.startswith(b"telapp: probe missed"))
    host = [l for l in lines[idx + 1:] if l.startswith((b"hostfwd-client:", b"udp-in-client:", b"udp-in3-client:", b"tel-client:"))]
    open(f"{d}/t6-nc4-{name}.ser", "wb").write(b"\n".join(lines[:idx + 1] + host) + b"\n")
PY
if python3 "$t6_chk" full "$tel_dir/t6-nc4-t6-full0.ser" "$tel_dir/t6-full0.img" "$tel_dir/t6-full0.prev" >/dev/null 2>&1; then
    t6_fail "negative control 4 failed: a serial log cut after the /telapp lines passed the full-disk checker"
fi
if python3 "$t6_chk" crash "$tel_dir/t6-nc4-t6-crash-store.ser" "$tel_dir/t6-crash-store.img" "$tel_dir/t6-crash-store.prev" >/dev/null 2>&1; then
    t6_fail "negative control 4 failed: a serial log cut after the /telapp lines passed the crash checker"
fi
echo "qemu-smoke: ADR-121 T6 negative controls ok (missing fail line, changed previous /telout, missing app-fault line, serial cut after the /telapp lines: all rejected)"
echo "qemu-smoke: ADR-121 T6 storage and crash negatives done in $(( $(date +%s) - t6_start )) s"
# ADR-121 T7: 100-run consecutive soak of /telapp under unchanged R4b/R4c
# caps (2 handles, 3 mapped pages, 200 CPU ticks, 65,536 B output) over real
# hostfwd=udp: in one QEMU boot, plus fail-closed negative controls.
# Opt-in 1,000-run on-prem soak: scripts/telapp-soak.sh (--features telsoak-1000).
t7_start=$(date +%s)
t7_chk="$ROOT/scripts/adr121-t7-check.py"
t7_fail() {
    rm -rf "$tel_dir"
    echo "qemu-smoke: ADR-121 T7 $1" >&2
    exit 1
}
if grep -E -q '^default = .*(telsoak-100|telsoak-1000)' "$ROOT/Cargo.toml"; then
    t7_fail "test features telsoak-100 / telsoak-1000 must stay opt-in"
fi
echo "qemu-smoke: ADR-121 T7 building --features telsoak-100"
if ! cargo build --features telsoak-100 >/dev/null 2>&1; then
    t7_fail "cargo build --features telsoak-100 failed"
fi
t7_elf="$ROOT/target/aarch64-ctos/debug/ctos"
awk '{ print; if ($0 == "end") exit }' "$tel_script" >"$tel_dir/t7-soak.script"
cp "$tel_dir/fresh.img" "$tel_dir/t7-soak100.img"
set +e
CTOS_BLK_KEEP=1 CTOS_BLK_IMAGE="$tel_dir/t7-soak100.img" \
    CTOS_TEL_SCRIPT="$tel_dir/t7-soak.script" \
    CTOS_TEL_REPEAT=1 CTOS_TEL_PACE_S=0 CTOS_TEL_SETTLE_S=0.005 \
    CTOS_QEMU_STOP_AT="t2t: ok asid-a=1 asid-b=2 va=0x80007000 read,write,same-va" \
    CTOS_QEMU_TIMEOUT="${CTOS_TEL_T7_TIMEOUT:-120}" \
    python3 "$ROOT/scripts/qemu-serial-inject.py" "$t7_elf" >"$tel_dir/t7-soak100.log" 2>&1
set -e
tr -d '\r' <"$tel_dir/t7-soak100.log" >"$tel_dir/t7-soak100.ser"
if ! t7_out=$(python3 "$t7_chk" 100 "$tel_dir/t7-soak100.ser" "$tel_dir/t7-soak100.img" "$tel_golden"); then
    grep -a -E "^(telsoak:|tel-client:)" "$tel_dir/t7-soak100.ser" >&2 || true
    t7_fail "100-run soak check failed"
fi
echo "qemu-smoke: ADR-121 T7 100-run soak ok (${t7_out#adr121-t7-check: ok })"
# T7 negative controls for adr121-t7-check.py (fail-closed):
# 1. non-zero leak or mismatch must fail.
for t7_mut in "frame_leaks=0/frame_leaks=1" "binding_leaks=0/binding_leaks=1" "scratch_left=0/scratch_left=1" "mismatches=0/mismatches=1"; do
    sed "s/$t7_mut/" "$tel_dir/t7-soak100.ser" >"$tel_dir/t7-nc1.ser"
    if cmp -s "$tel_dir/t7-soak100.ser" "$tel_dir/t7-nc1.ser"; then
        t7_fail "negative control 1 did not mutate $t7_mut"
    fi
    if python3 "$t7_chk" 100 "$tel_dir/t7-nc1.ser" "$tel_dir/t7-soak100.img" "$tel_golden" >/dev/null 2>&1; then
        t7_fail "negative control 1 failed: $t7_mut passed"
    fi
done
# 2. short run count (runs=99 when expecting 100) must fail.
sed 's/telsoak: soak runs=100 /telsoak: soak runs=99 /' "$tel_dir/t7-soak100.ser" >"$tel_dir/t7-nc2.ser"
if python3 "$t7_chk" 100 "$tel_dir/t7-nc2.ser" "$tel_dir/t7-soak100.img" "$tel_golden" >/dev/null 2>&1; then
    t7_fail "negative control 2 failed: short run count runs=99 passed"
fi
# 3. cpu_ticks max over the R4b cap (201 > 200) must fail.
sed -E 's/(^telsoak: cpu_ticks runs=100 cap=200 min=[0-9]+ p50=[0-9]+ p95=[0-9]+ max=)[0-9]+$/\1201/' "$tel_dir/t7-soak100.ser" >"$tel_dir/t7-nc3.ser"
if cmp -s "$tel_dir/t7-soak100.ser" "$tel_dir/t7-nc3.ser"; then
    t7_fail "negative control 3 did not mutate cpu_ticks max"
fi
if python3 "$t7_chk" 100 "$tel_dir/t7-nc3.ser" "$tel_dir/t7-soak100.img" "$tel_golden" >/dev/null 2>&1; then
    t7_fail "negative control 3 failed: cpu_ticks max=201 passed"
fi
# 4. corrupted golden /telout must fail.
sed 's/lost=3/lost=2/' "$tel_golden" >"$tel_dir/t7-bad-golden"
if python3 "$t7_chk" 100 "$tel_dir/t7-soak100.ser" "$tel_dir/t7-soak100.img" "$tel_dir/t7-bad-golden" >/dev/null 2>&1; then
    t7_fail "negative control 4 failed: corrupted golden /telout passed"
fi
# 5. serial cut right after telsoak: ok (host lines kept, guest continuation removed) must fail.
python3 - "$tel_dir" <<'PY' || t7_fail "negative control 5 could not cut serial log"
import sys
d = sys.argv[1]
lines = open(f"{d}/t7-soak100.ser", "rb").read().split(b"\n")
idx = next(i for i, l in enumerate(lines) if l == b"telsoak: ok")
host = [l for l in lines[idx + 1:] if l.startswith((b"hostfwd-client:", b"udp-in-client:", b"udp-in3-client:", b"tel-client:"))]
open(f"{d}/t7-nc5.ser", "wb").write(b"\n".join(lines[:idx + 1] + host) + b"\n")
PY
if python3 "$t7_chk" 100 "$tel_dir/t7-nc5.ser" "$tel_dir/t7-soak100.img" "$tel_golden" >/dev/null 2>&1; then
    t7_fail "negative control 5 failed: serial cut after telsoak: ok passed"
fi
echo "qemu-smoke: ADR-121 T7 negative controls ok (leaks/mismatch, short runs, cpu_ticks>200, bad golden, serial cut: all rejected)"
echo "qemu-smoke: ADR-121 T7 soak and limits done in $(( $(date +%s) - t7_start )) s"
rm -rf "$tel_dir"

echo "qemu-smoke: ok"
