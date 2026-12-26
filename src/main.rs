#![no_std]
#![no_main]
#![feature(alloc_error_handler)]
#![cfg_attr(test, feature(custom_test_frameworks))]
#![cfg_attr(test, test_runner(crate::test_runner))]
#![cfg_attr(test, reexport_test_harness_main = "test_main")]

extern crate alloc;

mod asid;
mod el0;
#[cfg(any(feature = "el2-vserror", feature = "workapp-vserror", feature = "telapp-vserror"))]
mod el2;
#[cfg(any(feature = "workapp-vserror", feature = "telapp-vserror"))]
mod wvserror;
mod exception;
mod fat;
mod fat32;
mod fatorphan;
mod fsdemo;
mod fatdemo;
mod yldemo;
mod netdemo;
mod udpdemo;
mod mkdemo;
mod tcpdemo;
mod workapp;
#[cfg(test)]
mod workfault;
#[cfg(test)]
mod worksoak;
#[cfg(test)]
mod fat64k;
mod tcpin;
mod udpin;
mod udpinapp;
mod infer;
mod telapp;
#[cfg(any(test, feature = "telsoak-100", feature = "telsoak-1000"))]
mod telsoak;
#[cfg(test)]
mod telstore_test;
mod frame;
mod gic;
mod guard;
mod heap;
mod libctos;
mod loader;
mod paging;
mod percpu;
mod pan;
mod perf;
mod qemu;
mod ro;
mod sched;
mod slot;
#[cfg(feature = "smp2-probe")]
mod asidgen;
#[cfg(feature = "smp2-probe")]
mod runq;
#[cfg(feature = "smp2-probe")]
mod smp;
mod reach;
mod syscall;
mod t2t;
mod xo;
mod teardown;
mod timer;
mod ttbr1;
mod uart;
mod vfs;
mod virtio;
mod wx;

use core::arch::global_asm;
use core::panic::PanicInfo;

global_asm!(
    r#"
    .section .text.boot, "ax"
    .global _start
    _start:
        // Step 4b (ADR-123): enable EL1/EL0 FP/SIMD (CPACR_EL1.FPEN = 0b11)
        // before any Rust code executes.
        mrs x0, cpacr_el1
        orr x0, x0, #(3 << 20)
        msr cpacr_el1, x0
        isb

        ldr x0, =__stack_top
        mov sp, x0

        ldr x0, =__bss_start
        ldr x1, =__bss_end
    1:
        cmp x0, x1
        b.ge 2f
        str xzr, [x0], #8
        b 1b
    2:
        bl kernel_main
    3:
        wfe
        b 3b
    "#
);

#[no_mangle]
pub extern "C" fn kernel_main() -> ! {
    // ADR-085 B2-P (opt-in): raw, lock-free early markers. On real arm64
    // under KVM the image printed nothing (run 2, 2026-09-26); these located
    // the hang after MMU-on (run 3: TTBR1 TG1 reserved encoding).
    #[cfg(feature = "b2-serror")]
    uart::write_str_raw("b2: e0 entry\n");
    uart::init_early();
    #[cfg(feature = "b2-serror")]
    uart::write_str_raw("b2: e1 uart\n");
    exception::init();
    #[cfg(feature = "b2-serror")]
    uart::write_str_raw("b2: e2 exc\n");
    paging::init();
    // After MMU + high VBAR: fetch the rest from the TTBR1 alias
    // (ADR-019). ADR-020 rewrites rustc vtables then unmaps live
    // identity `.text`. ADR-037 rewrites `.data` pointers then
    // ADR-025 unmaps identity `.rodata`; ADR-037 relocates SP and
    // unmaps identity `.data`/stacks. ADR-038 installs the heap at
    // the TTBR1 alias and unmaps identity heap. `_start` stays at
    // 0x40080000. Not “the kernel moved.”
    paging::jump_high(kernel_main_high as *const () as usize as u64);
}

#[inline(never)]
#[no_mangle]
extern "C" fn kernel_main_high() -> ! {
    uart::write_str_raw("ident: jump\n");
    // ADR-088: drivers switch to the TTBR1 Device alias before any
    // identity MMIO is torn (identity L1 block stays until then).
    if !paging::enable_mmio_high() {
        uart::write_str_raw("ident: mmio-high missed\n");
    }
    if !paging::rewrite_identity_fn_ptrs() {
        uart::write_str_raw("ident: reloc missed\n");
    }
    if !paging::tear_identity_text_range() {
        uart::write_str_raw("ident: range missed\n");
    }
    if !paging::tear_live_identity_text() {
        uart::write_str_raw("ident: live missed\n");
    }
    // ADR-037 pointer rewrite before ADR-025 so identity `.rodata`
    // is still walkable for ABS64 words that point into `.data`.
    if !paging::rewrite_identity_data_ptrs() {
        uart::write_str_raw("ident: data-reloc missed\n");
    }
    if !paging::rewrite_identity_rodata_ptrs() {
        uart::write_str_raw("ident: ro-reloc missed\n");
    }
    if !paging::tear_identity_rodata() {
        uart::write_str_raw("ident: rodata missed\n");
    }
    if !paging::relocate_stacks_high() {
        uart::write_str_raw("ident: sp-high missed\n");
    }
    if !paging::tear_identity_data() {
        uart::write_str_raw("ident: data missed\n");
    }
    // ADR-026 / ADR-079: read ID_AA64MMFR1_EL1.PAN. Prints `pan: id=` /
    // `pan: present` on `-cpu cortex-a76`. Historical a57: `pan: absent`.
    // Enable + EL1-vs-EL0 fault is ADR-080 (`observe_enable` after frames).
    if !pan::observe_probe() {
        uart::write_str_raw("pan: probe missed\n");
    }
    // After MMU + D-cache (SCTLR.C). A pre-MMU store to .bss can be
    // invisible to later cached reads (PR #20 test image; arm64 workstation Docker
    // hello lost `frame::ALLOC` / `USER_MAP_OK` the same way).
    perf::mark_early();
    frame::init();
    // ADR-080: MSR PAN + EL1 load of EL0-accessible page must fault.
    // Leave PSTATE.PAN set; syscall uaccess clears it around copies.
    if !pan::observe_enable() {
        uart::write_str_raw("pan: enable missed\n");
    }
    heap::init();
    // ADR-038: high GlobalAlloc VAs, then unmap identity heap.
    // Must run after heap::init and after the `.data` tear.
    if !paging::rewrite_identity_heap_ptrs() {
        uart::write_str_raw("ident: heap-reloc missed\n");
    }
    if !paging::tear_identity_heap() {
        uart::write_str_raw("ident: heap missed\n");
    }
    // ADR-049: unmap leftover identity frames after the heap.
    // Keep `_start` mapped. High twins stay.
    if !paging::tear_identity_ram() {
        uart::write_str_raw("ident: ram missed\n");
    }
    // ADR-087: unmap the remaining RAM-side identity leftovers (low RAM
    // below the image, image padding tail, pre-heap frames) from kernel and
    // user TTBR0. `_start` / boot stub stays; MMIO stays (M2).
    if !paging::tear_identity_leftovers() {
        uart::write_str_raw("ident: left missed\n");
    }
    // ADR-088: clear the identity MMIO L1 block (I1). Only the `_start`
    // stub page stays identity-mapped (sponsor D2 exception).
    if !paging::tear_identity_mmio() {
        uart::write_str_raw("ident: mmio missed\n");
    }
    // ADR-104: core 0's PerCpu block (TPIDR_EL1; saved kernel TTBR0 at
    // offset 0 for the lower-EL trampolines). After every identity tear and
    // the ADR-037 pointer rewrite, before the first EL0 entry.
    let _ = percpu::install(0, paging::kernel_ttbr0());
    // ADR-100 S1 (opt-in `smp2-probe`, QEMU `-smp 2` only): PSCI CPU_ON
    // one secondary at `_secondary_entry` (S2/S3 probes on core 1; ADR-104
    // S4 then runs the EL0 isolation probes on core 1). Default build never
    // takes it.
    #[cfg(feature = "smp2-probe")]
    {
        uart::write_str_raw("smp: boot (ADR-100 opt-in)\n");
        #[cfg(feature = "psci-exit")]
        let mut smp_all_ok = false;
        if smp::observe_probe() {
            // ADR-104 (S4): drivers / FAT / scheduler / GIC distributor on
            // core 0 (no timer on core 0), then core 1 runs the EL0
            // isolation probes with its own GIC CPU interface and timer.
            vfs::init();
            virtio::init();
            virtio::init_net();
            fat::init();
            sched::init();
            gic::init();
            if smp::observe_s4() {
                let s5_ok = smp::observe_s5();
                let s6_ok = s5_ok && smp::observe_s6();
                let s7_ok = s6_ok && smp::observe_s7();
                #[cfg(feature = "workapp-smp2")]
                let wa_ok = s7_ok && smp::observe_workapp_smp2();
                #[cfg(not(feature = "workapp-smp2"))]
                let wa_ok = s7_ok;
                let fatal_ok = smp::finish_cpu1_fatal();
                #[cfg(feature = "psci-exit")]
                {
                    smp_all_ok = wa_ok && fatal_ok;
                }
                #[cfg(not(feature = "psci-exit"))]
                let _ = (wa_ok, fatal_ok);
            }
        }
        uart::UART.lock().write_string("smp: done\n");
        #[cfg(feature = "psci-exit")]
        if smp_all_ok {
            qemu::exit_success();
        } else {
            qemu::exit_failure();
        }
        #[cfg(not(feature = "psci-exit"))]
        loop {
            unsafe {
                core::arch::asm!("wfe", options(nomem, nostack));
            }
        }
    }
    // ADR-085 B2-P: KVM on real arm64. Skip GIC/timer/virtio/FAT/samples
    // (a KVM host may not offer GICv2). Run only the standing-EL0 SError
    // probe, then park. Default build never takes this branch.
    #[cfg(feature = "b2-serror")]
    {
        uart::write_str_raw("b2: boot (ADR-085 KVM SError profile)\n");
        let _ = el0::observe_b2_serror();
        uart::write_str_raw("b2: done\n");
        loop {
            unsafe {
                core::arch::asm!("wfe", options(nomem, nostack));
            }
        }
    }
    #[allow(unreachable_code)]
    vfs::init();
    virtio::init();
    // ADR-107: optional second virtio-blk (read-only FAT32 volume).
    virtio::init2();
    virtio::init_net();
    fat::init();
    sched::init();
    gic::init();
    timer::init();
    println!("Hello World!");
    let _ = perf::mark_ready();

    #[cfg(feature = "force-fail")]
    panic!("force-fail");

    #[cfg(all(test, not(feature = "force-fail")))]
    {
        test_main();
        qemu::exit_success();
    }

    #[cfg(not(any(test, feature = "force-fail")))]
    {
        // Serial proof for qemu-smoke (FR-09 / M7): MMU on + map/unmap.
        if !paging::observe_probe() {
            uart::write_str_raw("paging: probe missed\n");
        }
        // Serial proof for qemu-smoke (FR-10 / M8): Box + Vec on the heap.
        if !heap::observe_probe() {
            uart::write_str_raw("heap: probe missed\n");
        }
        // Serial proof for qemu-smoke (FR-11 / M9): two cooperative tasks.
        if !sched::observe_probe() {
            uart::write_str_raw("sched: probe missed\n");
        }
        // Serial proof for qemu-smoke (NFR-10 / ADR-012): heap PXN + IABORT.
        if !wx::observe_probe() {
            uart::write_str_raw("wx: probe missed\n");
        }
        // Serial proof for qemu-smoke (NFR-10 / ADR-014): linker-stack guards.
        if !guard::observe_probe() {
            uart::write_str_raw("guard: probe missed\n");
        }
        // Serial proof for qemu-smoke (NFR-10 / ADR-015): RO+NX text/data.
        if !ro::observe_probe() {
            uart::write_str_raw("ro: probe missed\n");
        }
        // Serial proof for qemu-smoke (NFR-10 / ADR-013): EL0 first mile + read.
        if !el0::observe_probe() {
            uart::write_str_raw("el0: probe missed\n");
        }
        // Serial proof for qemu-smoke (Track A / A1 / ADR-021): SVC ABI.
        // Not app hosting. Not a Linux ABI.
        if !syscall::observe_probe() {
            uart::write_str_raw("svc: probe missed\n");
        }
        // ADR-094 (G4): syscall user pointers need EL0 permission on every
        // page. EL0 asks the kernel to read the `_start` stub and a
        // kernel-only window page, and to write its own execute-only text and
        // an EL0-RO page; each must be refused (`el0: sys-ptr ok`).
        if !syscall::observe_sys_ptr_probe() {
            uart::write_str_raw("el0: sys-ptr probe missed\n");
        }
        // Serial proof for qemu-smoke (Track A / A2 / ADR-022): libctos CRT.
        // Bytes from FAT `/hello` (ADR-032). Not an ELF loader. Not app hosting.
        if !libctos::observe_probe() {
            uart::write_str_raw("libctos: probe missed\n");
        }
        // Serial proof for qemu-smoke (Track A / A3 / ADR-023): guest ELF
        // PT_LOAD into user TTBR0. Same FAT `/hello`. Not a Linux ABI.
        if !loader::observe_probe() {
            uart::write_str_raw("loader: probe missed\n");
        }
        // ADR-098: PAN stays set while the kernel handles EL0 exceptions
        // (checked live in the loaded app's SYS_YIELD handler, above) and
        // after EL0 trips return (checked here, right after the loaded app
        // exited). The ADR-080 boot probe runs before any EL0 trip.
        let pan_after = pan::observe_after_el0();
        if !pan::observe_held(pan_after) {
            uart::write_str_raw("pan: held probe missed\n");
        }
        // Serial proof for qemu-smoke (Track A / A4 / ADR-024): standing
        // EL0 as normal mode for a loaded image until exit. Fail-closed
        // restore. Not isolation. Not app hosting.
        if !el0::observe_standing_task() {
            uart::write_str_raw("el0: task missed\n");
        }
        // Serial proof for qemu-smoke (Track A / A6 / ADR-027 + ADR-058):
        // prefix mount table + memfs create/write/read/close. Not mount(2).
        // Not app hosting.
        if !vfs::observe_probe() {
            uart::write_str_raw("fs: probe missed\n");
        }
        // Serial proof for qemu-smoke (Track A / A7 / ADR-028): virtio-blk
        // sector R/W. Host `-drive` without this guest path is not a probe.
        if !virtio::observe_probe() {
            uart::write_str_raw("blk: probe missed\n");
        }
        // Serial proof for qemu-smoke (Track N / N1–N3 / ADR-066 / ADR-067 /
        // ADR-070): virtio-net discover + ARP + ICMP + UDP DNS vs SLIRP.
        // Host `-netdev` alone is not a probe. Not BSD sockets / TCP product stack /
        // DHCP/DNS product.
        if !virtio::observe_net_probe() {
            uart::write_str_raw("net: probe missed\n");
        }
        // Serial proof for qemu-smoke (Track N / ADR-109): inbound TCP. The
        // host connects through QEMU `hostfwd` after `net: tcp-in-listen`;
        // one accept → line → reply → close, plus RST on a closed port.
        // Not a sockets API.
        if !tcpin::observe_probe() {
            uart::write_str_raw("net: tcp-in probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-121 T2): inbound UDP on guest port
        // 9000 only, through QEMU hostfwd=udp: on host loopback. Datagrams
        // to the second forwarded port 9001 are dropped and counted.
        // Kernel path only; no EL0 receive call. Not "has networking".
        // Not in the opt-in `psci-exit` build (ADR-118): its runner has no UDP
        // hostfwd, and the ADR-109 probe already waits out its 15 s there.
        #[cfg(not(feature = "psci-exit"))]
        if !udpin::observe_probe() {
            uart::write_str_raw("net: udp-in probe missed\n");
        }
        // ADR-121 T3: EL0 net_udp_bind / net_udp_recv sample (embedded libctos app).
        #[cfg(not(feature = "psci-exit"))]
        if !udpinapp::observe_probe() {
            uart::write_str_raw("udpin-el0: probe missed\n");
        }
        // Serial proof for qemu-smoke (Track A / A7 / ADR-028 + ADR-050 +
        // ADR-056): FAT16 `/probe` read + write/restore + create `/fwr` +
        // root readdir. Same VFS. Not POSIX getdents.
        if !fat::observe_probe() {
            uart::write_str_raw("fat: probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-107): FAT32 BPB + FSInfo, chains
        // through the FAT32 table, root directory as a cluster chain, on a
        // second virtio-blk disk (`mkfs.fat -F 32`). Read-only. Not a mount.
        if !fat32::observe_probe() {
            uart::write_str_raw("fat32: probe missed\n");
        }
        // Serial proof for qemu-smoke (Track A / A9 / ADR-030): FAT
        // `/hello` app slot + A3 PT_LOAD. No embed fallback. ADR-046
        // also prints probe-only embed-load + slot-delta. Host
        // cross-update is a second QEMU (ADR-032). Not app hosting.
        if !slot::observe_probe() {
            uart::write_str_raw("slot: probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-059): second freestanding sample
        // from FAT `/fsdemo` exercises libctos VFS. Keep `/hello` path intact.
        if !fsdemo::observe_probe() {
            uart::write_str_raw("fsdemo: probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-061): third freestanding sample
        // from FAT `/fatdemo` exercises FAT via thin VFS. Keep `/hello` + `/fsdemo`.
        if !fatdemo::observe_probe() {
            uart::write_str_raw("fatdemo: probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-062): fourth freestanding sample
        // from FAT `/yldemo` exercises cooperative yield rounds. Keep prior three.
        if !yldemo::observe_probe() {
            uart::write_str_raw("yldemo: probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-068 / Track N N4): fifth freestanding
        // sample from FAT `/netdemo` exercises EL0 net SVCs. Keep prior four.
        if !netdemo::observe_probe() {
            uart::write_str_raw("netdemo: probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-071 / Track N N3.x): sixth freestanding
        // sample from FAT `/udpdemo` exercises EL0 net_udp_dns. Keep prior five.
        if !udpdemo::observe_probe() {
            uart::write_str_raw("udpdemo: probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-075): seventh freestanding sample
        // from FAT `/mkdemo` exercises EL0 fs_mkdir. Keep prior six.
        if !mkdemo::observe_probe() {
            uart::write_str_raw("mkdemo: probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-076): eighth freestanding sample
        // from FAT `/tcpdemo` exercises EL0 net_tcp_echo. Keep prior seven.
        if !tcpdemo::observe_probe() {
            uart::write_str_raw("tcpdemo: probe missed\n");
        }
        // Serial proof for qemu-smoke (ADR-114 R2b): first target workload.
        // FAT `/workapp` reads `/workin` and writes `/workout` per the R1
        // record spec; the host compares `/workout` byte for byte.
        if !workapp::observe_probe() {
            uart::write_str_raw("workapp: probe missed\n");
        }
        // ADR-121 T4: /telapp golden run, only when the FAT image has /telapp.
        if !telapp::observe_probe() {
            uart::write_str_raw("telapp: probe missed\n");
        }
        // Step 4a: bare-metal engine-core GGUF Q8_0 probe + EL0 /inferapp slot.
        if !infer::observe_probe() {
            uart::write_str_raw("infer: probe missed\n");
        }
        // Serial proof for qemu-smoke (NFR-10 / ADR-013): ASID isolation mile.
        if !asid::observe_probe() {
            uart::write_str_raw("asid: probe missed\n");
        }
        // ADR-096: task-to-task EL0 isolation. Task A (user TTBR0, ASID 1)
        // must not read or write task B's private page (ASID-B TTBR0,
        // ASID 2) at the same VA, right after B ran (no TLBI in between).
        if !t2t::observe_probe() {
            uart::write_str_raw("t2t: probe missed\n");
        }
        // ADR-097: app text is EL0 execute-only; `.rodata` is on the app-hdr
        // page. EL0 load of its own text faults, a syscall given a text
        // pointer is refused, rodata still reads, and the facts about EL1 /
        // PAN on the execute-only page are printed.
        if !xo::observe_probe() {
            uart::write_str_raw("xo: probe missed\n");
        }
        // Serial proof for qemu-smoke (NFR-10 / ADR-016 + ADR-017):
        // TTBR1 private page + EL1 high-VA fetch.
        if !ttbr1::observe_probe() {
            uart::write_str_raw("ttbr1: probe missed\n");
        }
        // Serial proof for qemu-smoke (NFR-10 / ADR-018 + ADR-019 + ADR-020
        // + ADR-025 + ADR-037 + ADR-038): split tables + 16 KiB dedicated
        // range + high jump + vtable reloc + live identity `.text` tear +
        // identity `.rodata` tear + identity `.data`/stack tear + identity
        // heap tear. Not “the kernel moved.”
        if !teardown::observe_probe() {
            uart::write_str_raw("ident: probe missed\n");
        }
        // ADR-092 (G1): live (armed in the loader probe) + steady + negative
        // EL0-reachability walks over kernel / user / ASID-B TTBR0 + TTBR1.
        if !reach::observe_probe() {
            uart::write_str_raw("el0-reach: probe missed\n");
        }
        // PAN ID was printed in kernel_main_high (ADR-026). Fail-closed
        // if that cut did not publish the ID field (`absent` or `present`).
        if !pan::pan_probe_ready() {
            uart::write_str_raw("pan: probe missed\n");
        }
        // Serial proof for qemu-smoke (NFR-07 / ADR-011): CNTPCT advances.
        if !perf::observe_probe() {
            uart::write_str_raw("perf: probe missed\n");
        }
        // Serial proof for qemu-smoke (NFR-08): boot-to-ready CNTPCT.
        if !perf::observe_boot_delta() {
            uart::write_str_raw("perf: boot-delta missed\n");
        }
        // Serial proof for qemu-smoke (FR-08): several CNTP ticks, then remask
        // so the M3/M4 probes are not interrupted. First tick still prints
        // `timer: tick`. Samples feed the IRQ-to-handler CNTPCT probe.
        if !timer::observe_ticks(8) {
            uart::write_str_raw("timer: tick missed\n");
        }
        if !perf::observe_irq_delta() {
            uart::write_str_raw("perf: irq-delta missed\n");
        }
        // Serial proof for qemu-smoke (FR-08 input / M6): host-injected RX.
        // QEMU 8.2 has no PL011 LBE; scripts/qemu-smoke.sh writes PROBE_BYTE
        // after Hello World! DAIF.I stays masked (timer already remasked).
        if !uart::observe_probe_byte() {
            uart::write_str_raw("input: rx missed\n");
        }
        // Serial proof for qemu-smoke (FR-06): handler must print and return.
        exception::breakpoint();
        // FR-07: near-empty thread SP + nested BRK → fatal stack + marker.
        exception::trigger_fatal_nested();
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // Lock-free: a panic may fire pre-MMU (where `spin::Mutex` exclusives fail
    // on real hardware) or while the interrupted context holds `UART`.
    let _ = core::fmt::Write::write_fmt(&mut uart::raw(), format_args!("{}\n", info));
    #[cfg(any(test, feature = "force-fail", feature = "psci-exit"))]
    qemu::exit_failure();
    #[cfg(not(any(test, feature = "force-fail", feature = "psci-exit")))]
    loop {
        unsafe {
            core::arch::asm!("wfe", options(nomem, nostack));
        }
    }
}

#[alloc_error_handler]
fn alloc_error(_layout: core::alloc::Layout) -> ! {
    // Do not format — formatting an OOM could allocate again.
    uart::write_str_raw("heap: oom\n");
    #[cfg(any(test, feature = "force-fail", feature = "psci-exit"))]
    qemu::exit_failure();
    #[cfg(not(any(test, feature = "force-fail", feature = "psci-exit")))]
    loop {
        unsafe {
            core::arch::asm!("wfe", options(nomem, nostack));
        }
    }
}

#[cfg(test)]
pub(crate) trait Testable {
    #[allow(dead_code)] // invoked via high vtable (ADR-019), not `test.run()`.
    fn run(&self);
}

#[cfg(test)]
impl<T: Fn()> Testable for T {
    fn run(&self) {
        print!("{}...\t", core::any::type_name::<T>());
        self();
        println!("[ok]");
    }
}

/// rustc `dyn` vtable: drop, size, align, then methods. After ADR-019
/// the method address is an identity VA — BLR it through the high alias.
#[cfg(test)]
#[repr(C)]
struct DynFat {
    data: *const (),
    vtable: *const usize,
}

#[cfg(test)]
fn call_testable_run_high(test: &dyn Testable) {
    let fat: DynFat = unsafe { core::mem::transmute_copy(&(test as *const dyn Testable)) };
    let run = unsafe { *fat.vtable.add(3) } as u64;
    let f: fn(*const ()) = unsafe { core::mem::transmute(paging::to_high_va(run)) };
    f(fat.data);
}

#[cfg(test)]
fn test_runner(tests: &[&dyn Testable]) {
    println!("Running {} tests", tests.len());
    for test in tests {
        call_testable_run_high(*test);
    }
    qemu::exit_success();
}

#[cfg(test)]
#[test_case]
fn trivial_eq() {
    assert_eq!(1 + 1, 2);
}

#[cfg(test)]
#[test_case]
fn println_once() {
    println!("test println");
}
