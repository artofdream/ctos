//! Fail-closed QEMU exit for `virt` via ARM semihosting (default) or
//! opt-in PSCI 0.2+ `SYSTEM_OFF` (`--features psci-exit`, ADR-118).
//!
//! Default (TCG): ARM semihosting A64 `SYS_EXIT` (0x18) with reason
//! `ADP_Stopped_ApplicationExit` (0x20026) and a host exit status. QEMU
//! must be started with `-semihosting` (or `-semihosting-config enable=on`).
//! Without that flag, `hlt #0xf000` does not stop the VM.
//! See ARM "Semihosting for AArch32 and AArch64" and QEMU
//! `semihosting/arm-compat-semi.c`.
//!
//! Opt-in `psci-exit` (KVM and TCG without `-semihosting`): under arm64 KVM,
//! `hlt #0xf000` is not trapped as semihosting and instead raises an EL1
//! undefined-instruction exception. `PSCI_SYSTEM_OFF` (0x8400_0008) over the
//! same `hvc #0` conduit as `src/smp.rs::psci_cpu_on` stops QEMU cleanly, but
//! carries no exit status (QEMU always exits 0). Therefore `exit()` emits an
//! explicit lock-free serial marker (`ctos: psci-exit status=ok` or
//! `ctos: psci-exit status=fail`) before invoking `hvc #0`, and the host
//! runner (`scripts/qemu-aarch64.sh` with `CTOS_PSCI_EXIT=1` or `CTOS_KVM=1`)
//! fails closed whenever `status=ok` is absent or `status=fail` is present.
//!
//! Semantics of `ctos: psci-exit status=ok`:
//! - `#[cfg(test)]`: every `#[test_case]` returned without panic/OOM/fault.
//! - `smp2-probe`: S1-S7 and `finish_cpu1_fatal` all returned `true` (any
//!   miss emits `status=fail`); callers must still run `smp2_check` on the
//!   serial log.
//! - Non-test hello kernel: reached the end of boot (`trigger_fatal_nested`)
//!   without panic/OOM/unexpected fault. Without `qemu-serial-inject.py`,
//!   `input: rx missed` is expected, so callers must verify per-probe
//!   markers (such as `work: ok` and `/workout`) in addition to `status=ok`.

#![allow(dead_code)] // used from `cfg(test)` / `force-fail` / `psci-exit`; kept in the default crate.

#[cfg(not(feature = "psci-exit"))]
const SYS_EXIT: u64 = 0x18;
#[cfg(not(feature = "psci-exit"))]
const ADP_STOPPED_APPLICATION_EXIT: u64 = 0x20026;

/// PSCI 0.2+ SYSTEM_OFF, SMC32/HVC32 calling convention (ADR-118).
#[cfg(feature = "psci-exit")]
const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;

/// Host process exit status for a passing test suite.
pub const SUCCESS: u64 = 0;
/// Host process exit status for a failing test / panic.
pub const FAILURE: u64 = 1;

pub fn exit_success() -> ! {
    exit(SUCCESS)
}

pub fn exit_failure() -> ! {
    exit(FAILURE)
}

#[cfg(not(feature = "psci-exit"))]
pub fn exit(code: u64) -> ! {
    let block = [ADP_STOPPED_APPLICATION_EXIT, code];
    unsafe {
        // Do not mark this `nomem`: QEMU reads the parameter block.
        core::arch::asm!(
            "hlt #0xf000",
            in("x0") SYS_EXIT,
            in("x1") block.as_ptr(),
        );
    }
    loop {
        unsafe {
            core::arch::asm!("wfe", options(nomem, nostack));
        }
    }
}

#[cfg(feature = "psci-exit")]
pub fn exit(code: u64) -> ! {
    if code == SUCCESS {
        crate::uart::write_str_raw("ctos: psci-exit status=ok\n");
    } else {
        crate::uart::write_str_raw("ctos: psci-exit status=fail\n");
    }
    unsafe {
        // PSCI 0.2+ SYSTEM_OFF over HVC conduit (same as src/smp.rs::psci_cpu_on
        // on QEMU `virt` TCG and KVM booted at EL1 without virtualization=on).
        core::arch::asm!(
            "hvc #0",
            in("x0") PSCI_SYSTEM_OFF,
            options(nomem, nostack),
        );
    }
    loop {
        unsafe {
            core::arch::asm!("wfe", options(nomem, nostack));
        }
    }
}
