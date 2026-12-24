//! ADR-121 T3: boot probe for the receive-only EL0 UDP calls.
//!
//! Runs the embedded libctos sample (user/udpin-libctos) twice and the crash
//! variant (user/udpin-crash-libctos) once, as KIND_APP runs under the
//! unchanged R4b/R4c caps. Run 1 does the negatives, a timeout, then receives
//! the host datagrams. The crash variant binds and takes BRK. Run 2 binds
//! again, which shows the binding was released after exit and after crash.
//! Not "has networking". No send call. No sockets.

use core::fmt::Write;

use crate::loader;
use crate::uart;

static SAMPLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/udpin-libctos.elf"));
static CRASH: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/udpin-crash-libctos.elf"));

fn ticks_now() -> u64 {
    crate::timer::cntpct()
}

fn ms_between(a: u64, b: u64) -> u64 {
    let f: u64;
    unsafe {
        core::arch::asm!("mrs {f}, cntfrq_el0", f = out(reg) f);
    }
    let f = if f == 0 { 62_500_000 } else { f };
    b.saturating_sub(a).saturating_mul(1000) / f
}

fn binding_is_free() -> bool {
    // A fresh bind succeeds only if no binding is held. Do it through the
    // kernel API directly (no EL0), then release it again.
    let r = crate::udpin::el0_bind(9000);
    crate::udpin::release_binding();
    r == crate::udpin::BIND_HANDLE
}

pub fn observe_probe() -> bool {
    let mut w = uart::raw();
    if !crate::paging::mmu_enabled() || !crate::paging::user_map_ready() {
        uart::write_str_raw("udpin-el0: probe missed\n");
        return false;
    }
    let t0 = ticks_now();
    let run1 = loader::run_image_expecting_uart_range(SAMPLE, 1, 64);
    let t1 = ticks_now();
    let free_after_exit = binding_is_free();
    let c = crate::udpin::el0_counts();
    let _ = writeln!(
        w,
        "udpin-el0: counts accepted={} bytes={} drop-port={} drop-len={} drop-csum={} drop-frag={} drop-other={}",
        c.accepted, c.bytes, c.port, c.len, c.csum, c.frag, c.other
    );
    let _ = writeln!(
        w,
        "udpin-el0: run1 ok={} ms={} binding-free-after-exit={}",
        run1,
        ms_between(t0, t1),
        free_after_exit
    );

    let c0 = ticks_now();
    let crash_ok = loader::run_image_expecting_uart_range(CRASH, 1, 64);
    let c1 = ticks_now();
    let fault = crate::el0::last_app_fault();
    let free_after_crash = binding_is_free();
    let _ = writeln!(
        w,
        "udpin-el0: crash-run returned-ok={} fault={} ms={} binding-free-after-crash={}",
        crash_ok,
        fault.is_some(),
        ms_between(c0, c1),
        free_after_crash
    );

    let r0 = ticks_now();
    let _ = loader::run_image_expecting_uart_range(CRASH, 1, 64);
    let r1 = ticks_now();
    let fault2 = crate::el0::last_app_fault();
    let _ = writeln!(w, "udpin-el0: crash-run2 fault={} ms={}", fault2.is_some(), ms_between(r0, r1));
    let ok = run1 && free_after_exit && !crash_ok && fault.is_some() && free_after_crash && fault2.is_some();
    if ok {
        uart::write_str_raw("udpin-el0: ok\n");
    } else {
        uart::write_str_raw("udpin-el0: probe missed\n");
    }
    ok
}
