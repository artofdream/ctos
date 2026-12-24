//! Freestanding `libctos` — wrappers for the A1 EL0 SVC ABI (ADR-021 / ADR-022)
//! plus A6 memfs numbers (ADR-027), Track N net numbers (ADR-068 / ADR-071 / ADR-076),
//! EL0 `fs_mkdir` (ADR-075), EL0 `fs_unlink` (ADR-114 R2a), and EL0
//! `fs_rename` / `fs_sync` (ADR-114 R2d).
//!
//! Public numbers: `exit` = 16, `uart_write` = 17, `yield` = 18,
//! `fs_create` = 19, `fs_open` = 20, `fs_read` = 21, `fs_write` = 22,
//! `fs_close` = 23, `net_mac` = 24, `net_ping` = 25, `net_udp_dns` = 26,
//! `fs_mkdir` = 27, `net_tcp_echo` = 28, `fs_unlink` = 29, `fs_rename` = 30,
//! `fs_sync` = 31.
//! Reserved 0–2 stay ADR-013 probes. This crate must not issue them.
//!
//! Not Linux. Not POSIX. Not glibc. Not a process model. Not a TCP product stack.
//! Not BSD sockets. Not a DNS product. Not POSIX `mkdir`. Not POSIX `unlink`.
//! Not POSIX `rename`. Not POSIX `fsync`.

#![no_std]

use core::arch::global_asm;

global_asm!(include_str!("sys.S"));

/// Halt the EL0 trip. `status` is recorded by the kernel. Does not return.
pub const SYS_EXIT: u64 = 16;
/// Write up to 64 user-mapped bytes to the virt PL011.
pub const SYS_UART_WRITE: u64 = 17;
/// Cooperative hint. Dispatch-only; does not switch EL1 tasks.
pub const SYS_YIELD: u64 = 18;
/// Create an empty memfs path. Returns fd `>= 1`, or `0`.
pub const SYS_FS_CREATE: u64 = 19;
/// Open an existing memfs path. Returns fd `>= 1`, or `0`.
pub const SYS_FS_OPEN: u64 = 20;
/// Read from a memfs handle. Returns byte count, or `u64::MAX` on reject.
pub const SYS_FS_READ: u64 = 21;
/// Write to a memfs handle. Returns byte count, or `0`.
pub const SYS_FS_WRITE: u64 = 22;
/// Close a memfs handle. Returns `0` on success, `u64::MAX` on reject.
pub const SYS_FS_CLOSE: u64 = 23;
/// Copy the guest virtio-net MAC into a user buffer (6 bytes). Returns 6, or 0.
pub const SYS_NET_MAC: u64 = 24;
/// Kernel-path ICMP echo to SLIRP gateway. Returns 0 on success, `u64::MAX` on fail.
pub const SYS_NET_PING: u64 = 25;
/// Kernel-path UDP DNS probe to SLIRP 10.0.2.3:53 (ADR-071). Returns 0, or `u64::MAX`.
pub const SYS_NET_UDP_DNS: u64 = 26;
/// Create a FAT16 root directory via thin VFS (ADR-075). See `FS_MKDIR_*` returns.
pub const SYS_FS_MKDIR: u64 = 27;
/// Kernel-path thin TCP echo vs guestfwd 10.0.2.4:7 (ADR-076). Returns 0, or `u64::MAX`.
pub const SYS_NET_TCP_ECHO: u64 = 28;
/// Delete one flat file via thin VFS (ADR-114 R2a). See `FS_UNLINK_*` returns.
pub const SYS_FS_UNLINK: u64 = 29;
/// Rename one flat file, replacing the target (ADR-114 R2d). See `FS_RENAME_*`.
pub const SYS_FS_RENAME: u64 = 30;
/// Flush one open FAT file to the virtio disk (ADR-114 R2d). See `FS_SYNC_*`.
pub const SYS_FS_SYNC: u64 = 31;
/// ADR-121 T3: bind the one inbound UDP port 9000 (receive-only).
pub const SYS_NET_UDP_BIND: u64 = 32;
/// ADR-121 T3: receive one UDP payload from the bound port.
pub const SYS_NET_UDP_RECV: u64 = 33;

/// `fs_mkdir` success.
pub const FS_MKDIR_OK: u64 = 0;
/// `fs_mkdir` name already exists (file or directory).
pub const FS_MKDIR_EXISTS: u64 = 1;
/// `fs_mkdir` path rejected (grammar / nested / memfs).
pub const FS_MKDIR_BAD_PATH: u64 = 2;
/// `fs_mkdir` other fail-closed reject (Missing mount, Full, …).
pub const FS_MKDIR_ERR: u64 = u64::MAX;

/// `fs_unlink` success: the file is gone and its open handles were dropped.
pub const FS_UNLINK_OK: u64 = 0;
/// `fs_unlink` no such file. Directories are never matched (use rmdir paths).
pub const FS_UNLINK_MISSING: u64 = 1;
/// `fs_unlink` path rejected (grammar / nested / unreadable pointer).
pub const FS_UNLINK_BAD_PATH: u64 = 2;
/// `fs_unlink` other fail-closed reject (e.g. FAT chain free failed).
pub const FS_UNLINK_ERR: u64 = u64::MAX;

/// `fs_rename` success: `new` now names the file; an old `new` file is gone.
pub const FS_RENAME_OK: u64 = 0;
/// `fs_rename` source file missing. Directories are never matched.
pub const FS_RENAME_MISSING: u64 = 1;
/// `fs_rename` path rejected (grammar / nested / unreadable pointer / memfs /
/// same name for source and target).
pub const FS_RENAME_BAD_PATH: u64 = 2;
/// `fs_rename` other fail-closed reject (target is a directory, I/O error).
pub const FS_RENAME_ERR: u64 = u64::MAX;

/// `fs_sync` success: the dirent matches the handle and the virtio disk
/// completed a `FLUSH` request after every write made so far.
pub const FS_SYNC_OK: u64 = 0;
/// `fs_sync` fail-closed reject (bad handle, memfs fd, dirent mismatch, the
/// device offers no flush, or the flush did not complete). Never "assumed ok".
pub const FS_SYNC_ERR: u64 = u64::MAX;

/// ADR-013 probe immediates. CRT / libctos must not issue these.
pub const SVC_PROBE_RETURN: u64 = 0;
pub const SVC_PROBE_STANDING: u64 = 1;
pub const SVC_PROBE_RESTORE: u64 = 2;

const _: () = assert!(SYS_EXIT == 16 && SYS_UART_WRITE == 17 && SYS_YIELD == 18);
const _: () = assert!(
    SYS_FS_CREATE == 19
        && SYS_FS_OPEN == 20
        && SYS_FS_READ == 21
        && SYS_FS_WRITE == 22
        && SYS_FS_CLOSE == 23
);
const _: () = assert!(SYS_NET_MAC == 24 && SYS_NET_PING == 25 && SYS_NET_UDP_DNS == 26);
const _: () = assert!(SYS_FS_MKDIR == 27);
const _: () = assert!(SYS_NET_TCP_ECHO == 28);
const _: () = assert!(SYS_FS_UNLINK == 29);
const _: () = assert!(SYS_FS_RENAME == 30 && SYS_FS_SYNC == 31);
const _: () = assert!(SYS_NET_UDP_BIND == 32 && SYS_NET_UDP_RECV == 33);
const _: () = assert!(SYS_EXIT != SVC_PROBE_RETURN);
const _: () = assert!(SYS_EXIT != SVC_PROBE_STANDING);
const _: () = assert!(SYS_EXIT != SVC_PROBE_RESTORE);

extern "C" {
    pub fn ctos_exit(status: u64) -> !;
    pub fn ctos_uart_write(ptr: *const u8, len: usize) -> usize;
    pub fn ctos_yield();
    pub fn ctos_fs_create(ptr: *const u8, len: usize) -> u64;
    pub fn ctos_fs_open(ptr: *const u8, len: usize) -> u64;
    pub fn ctos_fs_read(fd: u64, ptr: *mut u8, len: usize) -> u64;
    pub fn ctos_fs_write(fd: u64, ptr: *const u8, len: usize) -> u64;
    pub fn ctos_fs_close(fd: u64) -> u64;
    pub fn ctos_net_mac(ptr: *mut u8, len: usize) -> u64;
    pub fn ctos_net_ping() -> u64;
    pub fn ctos_net_udp_dns() -> u64;
    pub fn ctos_fs_mkdir(ptr: *const u8, len: usize) -> u64;
    pub fn ctos_net_tcp_echo() -> u64;
    pub fn ctos_fs_unlink(ptr: *const u8, len: usize) -> u64;
    pub fn ctos_fs_rename(old: *const u8, old_len: usize, new: *const u8, new_len: usize) -> u64;
    pub fn ctos_fs_sync(fd: u64) -> u64;
    pub fn ctos_net_udp_bind(port: u64) -> u64;
    pub fn ctos_net_udp_recv(h: u64, buf: *mut u8, len: usize, timeout_ms: u64) -> u64;
}

/// End the EL0 trip. Does not return to the caller.
#[inline]
pub fn exit(status: u64) -> ! {
    unsafe { ctos_exit(status) }
}

/// Write `buf` via `SYS_UART_WRITE`. Returns the kernel count (0 if rejected).
#[inline]
pub fn uart_write(buf: &[u8]) -> usize {
    unsafe { ctos_uart_write(buf.as_ptr(), buf.len()) }
}

/// `SYS_YIELD`. Returns after the kernel `ERET`s back to EL0.
#[inline]
pub fn yield_now() {
    unsafe { ctos_yield() }
}

/// `SYS_FS_CREATE`. Returns fd `>= 1`, or `0`.
#[inline]
pub fn fs_create(path: &[u8]) -> u64 {
    unsafe { ctos_fs_create(path.as_ptr(), path.len()) }
}

/// `SYS_FS_OPEN`. Returns fd `>= 1`, or `0`.
#[inline]
pub fn fs_open(path: &[u8]) -> u64 {
    unsafe { ctos_fs_open(path.as_ptr(), path.len()) }
}

/// ADR-114 R3b: `SYS_FS_OPEN` result for a read error while looking the name
/// up (same `u64::MAX` the other fs calls use for "other" errors).
pub const FS_OPEN_IO: u64 = u64::MAX;

/// `SYS_FS_READ`. Returns bytes copied, or `u64::MAX` if rejected.
#[inline]
pub fn fs_read(fd: u64, buf: &mut [u8]) -> u64 {
    unsafe { ctos_fs_read(fd, buf.as_mut_ptr(), buf.len()) }
}

/// `SYS_FS_WRITE`. Returns bytes stored, or `0` if rejected.
#[inline]
pub fn fs_write(fd: u64, buf: &[u8]) -> u64 {
    unsafe { ctos_fs_write(fd, buf.as_ptr(), buf.len()) }
}

/// `SYS_FS_CLOSE`. Returns `0` on success, `u64::MAX` if rejected.
#[inline]
pub fn fs_close(fd: u64) -> u64 {
    unsafe { ctos_fs_close(fd) }
}

/// `SYS_NET_MAC`. Copies 6 MAC bytes into `buf`. Returns 6, or 0 if rejected.
#[inline]
pub fn net_mac(buf: &mut [u8]) -> u64 {
    unsafe { ctos_net_mac(buf.as_mut_ptr(), buf.len()) }
}

/// `SYS_NET_PING`. Returns 0 on ICMP echo success, `u64::MAX` if rejected.
#[inline]
pub fn net_ping() -> u64 {
    unsafe { ctos_net_ping() }
}

/// `SYS_NET_UDP_DNS`. Returns 0 on UDP DNS probe success, `u64::MAX` if rejected.
#[inline]
pub fn net_udp_dns() -> u64 {
    unsafe { ctos_net_udp_dns() }
}

/// `SYS_FS_MKDIR`. Returns `FS_MKDIR_OK` / `FS_MKDIR_EXISTS` / `FS_MKDIR_BAD_PATH` /
/// `FS_MKDIR_ERR`. Not POSIX `mkdir`.
#[inline]
pub fn fs_mkdir(path: &[u8]) -> u64 {
    unsafe { ctos_fs_mkdir(path.as_ptr(), path.len()) }
}

/// `SYS_NET_TCP_ECHO`. Returns 0 on thin TCP echo success, `u64::MAX` if rejected.
/// Not BSD sockets. Not listen/accept.
#[inline]
pub fn net_tcp_echo() -> u64 {
    unsafe { ctos_net_tcp_echo() }
}

/// `SYS_FS_UNLINK`. Returns `FS_UNLINK_OK` / `FS_UNLINK_MISSING` /
/// `FS_UNLINK_BAD_PATH` / `FS_UNLINK_ERR`. Drops open handles to that name.
/// Not POSIX `unlink`. No durability promise by itself (see `fs_sync`).
#[inline]
pub fn fs_unlink(path: &[u8]) -> u64 {
    unsafe { ctos_fs_unlink(path.as_ptr(), path.len()) }
}

/// `SYS_FS_RENAME`. Renames one flat FAT file in the root directory and
/// replaces `new` if it exists. Returns `FS_RENAME_OK` / `FS_RENAME_MISSING` /
/// `FS_RENAME_BAD_PATH` / `FS_RENAME_ERR`. Drops open handles to either name.
/// Not POSIX `rename`. **Not crash-atomic on FAT**: see ADR-114 R2d.
#[inline]
pub fn fs_rename(old: &[u8], new: &[u8]) -> u64 {
    unsafe { ctos_fs_rename(old.as_ptr(), old.len(), new.as_ptr(), new.len()) }
}

/// `SYS_FS_SYNC`. Durability point for one open FAT file. Returns
/// `FS_SYNC_OK` only when the virtio disk completed a flush after every write
/// so far; otherwise `FS_SYNC_ERR`. Not POSIX `fsync`: no journal, no
/// rename atomicity, no power-loss claim beyond what the device's flush gives.
#[inline]
pub fn fs_sync(fd: u64) -> u64 {
    unsafe { ctos_fs_sync(fd) }
}

/// ADR-121 T3: `net_udp_bind` refused: port is not 9000.
pub const UDP_BIND_BAD_PORT: u64 = u64::MAX;
/// ADR-121 T3: `net_udp_bind` refused: this app run already has a binding.
pub const UDP_BIND_ALREADY: u64 = u64::MAX - 1;
/// ADR-121 T3: `net_udp_recv` refused: handle is not this run's binding.
pub const UDP_RECV_BAD_HANDLE: u64 = u64::MAX - 2;
/// ADR-121 T3: `net_udp_recv` refused: `buf`/`len` is not writable EL0 memory.
pub const UDP_RECV_BAD_PTR: u64 = u64::MAX - 3;
/// ADR-121 T3: `net_udp_recv` refused: `len` is 0 or above 214.
pub const UDP_RECV_BAD_LEN: u64 = u64::MAX - 4;
/// ADR-121 T3: `net_udp_recv` refused: `timeout_ms` is above 1,000.
pub const UDP_RECV_BAD_TIMEOUT: u64 = u64::MAX - 5;
/// ADR-121 T3: the datagram's payload is longer than `len`; dropped, not copied.
pub const UDP_RECV_TOO_LONG: u64 = u64::MAX - 6;
/// ADR-121 T3: an empty datagram (0-byte payload) arrived; 0 means timeout.
pub const UDP_RECV_EMPTY: u64 = u64::MAX - 7;
/// ADR-121 T3: largest `len` for `net_udp_recv`.
pub const UDP_RECV_LEN_MAX: usize = 214;
/// ADR-121 T3: largest `timeout_ms` for `net_udp_recv`.
pub const UDP_RECV_TIMEOUT_MAX_MS: u64 = 1000;

/// `SYS_NET_UDP_BIND`. Returns a handle `>= 1`, or `UDP_BIND_BAD_PORT` /
/// `UDP_BIND_ALREADY`. Only port 9000, one binding per app run. Receive-only.
#[inline]
pub fn net_udp_bind(port: u64) -> u64 {
    unsafe { ctos_net_udp_bind(port) }
}

/// `SYS_NET_UDP_RECV`. Returns payload bytes copied (`>= 1`), `0` on timeout,
/// or a `UDP_RECV_*` error. Copies only the payload, never headers.
#[inline]
pub fn net_udp_recv(h: u64, buf: &mut [u8], len: usize, timeout_ms: u64) -> u64 {
    unsafe { ctos_net_udp_recv(h, buf.as_mut_ptr(), len, timeout_ms) }
}

/// Raw `SYS_NET_UDP_RECV` for negative tests with a chosen pointer.
///
/// # Safety
/// The kernel validates the range; the caller may pass an invalid pointer.
#[inline]
pub unsafe fn net_udp_recv_raw(h: u64, ptr: u64, len: usize, timeout_ms: u64) -> u64 {
    ctos_net_udp_recv(h, ptr as *mut u8, len, timeout_ms)
}
