//! ADR-121 T3 crash variant: binds port 9000, prints the handle, then
//! crashes with BRK. Shows the binding is released when an app crashes.

#![no_std]
#![no_main]

use core::arch::global_asm;
use libctos::{exit, net_udp_bind, uart_write, yield_now};

global_asm!(include_str!("../../../libctos/src/crt0.S"));

#[no_mangle]
pub extern "C" fn main() -> u64 {
    yield_now();
    let h = net_udp_bind(9000);
    if h == 1 {
        let _ = uart_write(b"libctos: udp-in-crash bind=1\n");
    } else {
        let _ = uart_write(b"libctos: udp-in-crash bind=other\n");
    }
    unsafe { core::arch::asm!("brk #0") };
    exit(1)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(1)
}
