//! The signal handler: faults in title code become exceptions.
//!
//! The handler runs on the faulting thread (on its alternate stack, if
//! it has one, else below the signal frame) and does only this: tell title
//! code (GS = the TEB) from host code, copy the thread state into a
//! `CONTEXT` and an `EXCEPTION_RECORD` on the thread's own stack, and set
//! the saved state to enter `victory_exception_entry` there. Returning from
//! the handler is then the thread's jump into the dispatcher. A fault in
//! host code, or any other signal state, goes to the handler that was
//! installed before ours (Rust's stack-overflow handler, then the default).

use std::sync::Once;

use super::context::*;
use super::dispatch::entry_address;
use crate::native::teb::OFF_SELF;

#[repr(C)]
#[derive(Clone, Copy)]
struct SigAction {
    handler: usize,
    mask: u32,
    flags: i32,
}

unsafe extern "C" {
    fn sigaction(signal: i32, action: *const SigAction, old: *mut SigAction) -> i32;
}

const SIGILL: i32 = 4;
const SIGTRAP: i32 = 5;
const SIGFPE: i32 = 8;
const SIGBUS: i32 = 10;
const SIGSEGV: i32 = 11;
const SA_ONSTACK: i32 = 0x1;
const SA_SIGINFO: i32 = 0x40;
const SA_RESETHAND: i32 = 0x4;
const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;
const SIGNALS: [i32; 5] = [SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGTRAP];

/// What each signal was set to before ours, for faults that are not ours.
static mut OLD: [SigAction; 32] = [SigAction {
    handler: 0,
    mask: 0,
    flags: 0,
}; 32];

/// Installs the handler, once per process.
pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for signal in SIGNALS {
            let action = SigAction {
                handler: on_signal as *const () as usize,
                mask: 0,
                flags: SA_SIGINFO | SA_ONSTACK,
            };
            // SAFETY: a valid action; the old one is saved for chaining,
            // before any signal can reach the handler.
            unsafe {
                let old = (&raw mut OLD).cast::<SigAction>().add(signal as usize);
                sigaction(signal, &action, old);
            }
        }
    });
}

/// `siginfo_t` fields we read.
const INFO_CODE: usize = 8;
const INFO_ADDR: usize = 24;
/// `ucontext_t`'s pointer to the machine context.
const UC_MCONTEXT: usize = 48;
// The machine context: exception state (16 bytes), thread state (21
// words), float state (an 8-byte header, then the FXSAVE image).
const MC_ERR: usize = 4;
const MC_FAULT_ADDR: usize = 8;
const MC_THREAD: usize = 16;
const MC_FLOAT: usize = 16 + 168;
// Thread state words.
const T_RDI: usize = 4;
const T_RSI: usize = 5;
const T_RSP: usize = 7;
const T_RIP: usize = 16;
const T_RFLAGS: usize = 17;

/// Whether GS is a TEB: slot 6 of the host's thread-specific data (the
/// TEB's `Self` offset) is zero in a host thread.
fn gs_is_teb() -> bool {
    let teb: usize;
    // SAFETY: reads the word at gs:[0x30], which exists in either layout.
    unsafe {
        std::arch::asm!("mov {}, gs:[0x30]", out(reg) teb, options(nostack, readonly, preserves_flags))
    };
    // SAFETY: a non-zero word there is a TEB, whose `Self` points back.
    teb != 0 && unsafe { ((teb + OFF_SELF) as *const usize).read() } == teb
}

/// For `clzero; add rax, 0x40; cmp rax, <reg>; jb clzero` (12 bytes), the
/// register number of the limit.
fn clzero_loop_limit(code: &[u8]) -> Option<usize> {
    let [
        0x0F,
        0x01,
        0xFC,
        0x48,
        0x83,
        0xC0,
        0x40,
        rex,
        0x39,
        modrm,
        0x72,
        0xF4,
        ..,
    ] = *code
    else {
        return None;
    };
    // `cmp r/m64, r64` with rm = rax and a 64-bit operand.
    let reg = usize::from(rex & 4) << 1 | usize::from(modrm >> 3 & 7);
    (rex & 0xFB == 0x48 && modrm >> 6 == 3 && modrm & 7 == 0 && rex & 1 == 0).then_some(reg)
}

/// The thread-state slot (macOS order: rax rbx rcx rdx rdi rsi rbp rsp r8..r15) of a
/// register by its x86 encoding number.
fn slot(reg: usize) -> usize {
    [0, 2, 3, 1, 7, 6, 5, 4].get(reg).copied().unwrap_or(reg)
}

/// For a cache line write-back loop, `clwb [p]` or `clflushopt [p]`; `add p, 0x40`;
/// `cmp p, limit`; `jbe` or `jb` back: the registers (encoding numbers) of `p` and the
/// limit, whether the limit is inclusive (`jbe`), and the loop's length. The title
/// flushes buffers of many megabytes this way, one signal per line without this.
fn cache_hint_loop(code: &[u8]) -> Option<(usize, usize, bool, usize)> {
    let hint = cache_hint_len(code)?;
    let rex_b = usize::from(hint == 5 && code[1] & 1 != 0);
    let modrm = code[hint - 1];
    if modrm >> 6 != 0 || matches!(modrm & 7, 4 | 5) {
        return None;
    }
    let p = modrm as usize & 7 | rex_b << 3;
    let rest = code.get(hint..hint + 9)?;
    let w = 0x48 | rex_b as u8;
    let [add_rex, 0x83, add, 0x40, cmp_rex, 0x39, cmp, jump, back] = *rest else {
        return None;
    };
    let limit = usize::from(cmp >> 3 & 7) | usize::from(cmp_rex & 4) << 1;
    let ok = add_rex == w
        && add == 0xC0 | (p & 7) as u8
        && cmp_rex & 0xFB == w
        && cmp >> 6 == 3
        && usize::from(cmp & 7) == p & 7
        && matches!(jump, 0x72 | 0x76)
        && back as i8 as isize == -((hint + 9) as isize);
    ok.then_some((p, limit, jump == 0x76, hint + 9))
}

/// `rdpru` (`0f 01 fd`): MPERF (`ecx` 0) or APERF (1) into `edx:eax`, as 32-bit halves. The
/// host has no such counters, so the time-stamp counter stands in for both: a caller that takes
/// the difference of two reads sees cycles at one frequency, which is a core that never changes
/// it. A counter it does not know reads 0, as it does on the console.
fn rdpru(ecx: u64) -> (u32, u32) {
    let cycles = if ecx <= 1 {
        // SAFETY: rdtsc reads the core's time-stamp counter; it needs no memory or state.
        unsafe { std::arch::x86_64::_rdtsc() }
    } else {
        0
    };
    (cycles as u32, (cycles >> 32) as u32)
}

/// Instructions emulated so far (`clzero`), for the thread dump.
pub static EMULATED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `rdpid r32` (`f3 [rex] 0f c7 /7`, the only form there is: a register, in r/m, with
/// `/7` as the opcode extension): the thread's TSC_AUX into that register, zero-extended.
/// Rosetta does not run it. Returns its length and the register's encoding number.
fn rdpid(code: &[u8]) -> Option<(usize, usize)> {
    if *code.first()? != 0xF3 {
        return None;
    }
    let mut i = 1;
    let rex = code.get(i).copied().filter(|b| *b & 0xF0 == 0x40);
    if rex.is_some() {
        i += 1;
    }
    if [*code.get(i)?, *code.get(i + 1)?] != [0x0F, 0xC7] {
        return None;
    }
    i += 2;
    let modrm = *code.get(i)?;
    // `mod` 11 (a register operand) and `reg` 7 (the opcode extension).
    (modrm >> 6 == 3 && (modrm >> 3) & 7 == 7).then(|| {
        let reg = usize::from(modrm & 7) | usize::from(rex.unwrap_or(0) & 1) << 3;
        (i + 1, reg)
    })
}

/// Where a two-operand instruction reads or writes: a register (by its encoding number) or a
/// memory operand, as the effective address that naming it computed from the saved registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Reg(usize),
    Mem(u64),
}

/// Reads the `modrm` operand of an instruction whose opcode ends at `at`: its `reg` field as a
/// register's encoding number, and the `r/m` operand as a [`Place`], with a memory operand's
/// effective address computed from `regs` (a register's value by encoding number) and `rip` (the
/// address of the instruction, for a `rip`-relative one). Returns the length past the operands.
fn rm(code: &[u8], at: usize, rex: u8, regs: &[u64; 16], rip: u64) -> Option<(usize, usize, Place)> {
    let modrm = *code.get(at)?;
    let (md, rm_low) = (modrm >> 6, usize::from(modrm & 7));
    let reg = usize::from(modrm >> 3 & 7) | usize::from(rex & 4) << 1;
    let mut len = at + 1;
    if md == 3 {
        return Some((len, reg, Place::Reg(rm_low | usize::from(rex & 1) << 3)));
    }
    // `base` and `index` are registers to add, `index` shifted by the SIB byte's scale.
    let (mut base, mut index, mut rip_relative, mut disp) = (None, None, false, 0usize);
    let mut scale = 0u32;
    if rm_low == 4 {
        let sib = *code.get(len)?;
        len += 1;
        let (scale_bits, index_low, base_low) = (sib >> 6, usize::from(sib >> 3 & 7), usize::from(sib & 7));
        // `index` 4 is "none" unless REX.X makes it r12, and base 5 with no displacement is "none".
        if index_low != 4 || rex & 2 != 0 {
            index = Some(index_low | usize::from(rex & 2) << 2);
            scale = u32::from(scale_bits);
        }
        if base_low == 5 && md == 0 {
            disp = 4;
        } else {
            base = Some(base_low | usize::from(rex & 1) << 3);
        }
    } else if rm_low == 5 && md == 0 {
        rip_relative = true;
        disp = 4;
    } else {
        base = Some(rm_low | usize::from(rex & 1) << 3);
    }
    if disp == 0 {
        disp = [0, 1, 4][md as usize];
    }
    let delta = match disp {
        0 => 0,
        1 => (*code.get(len)? as i8 as i64) as u64,
        _ => u64::from(u32::from_le_bytes(code.get(len..len + 4)?.try_into().ok()?)),
    };
    len += disp;
    let mut addr = delta;
    if let Some(b) = base {
        addr = addr.wrapping_add(regs[b]);
    }
    if let Some(i) = index {
        addr = addr.wrapping_add(regs[i].wrapping_shl(scale));
    }
    if rip_relative {
        addr = addr.wrapping_add(rip + len as u64);
    }
    Some((len, reg, Place::Mem(addr)))
}

/// `rdseed r32|r64` (`0f c7 /7`, register form; `rdrand` is `/6` and Rosetta runs it, and the
/// `f3`-prefixed `/7` is `rdpid`): a hardware seed into the register and CF saying whether it is
/// valid. Returns its length, the register's encoding number, and whether it is the 64-bit form.
fn rdseed(code: &[u8]) -> Option<(usize, usize, bool)> {
    let rex = code.first().copied().filter(|b| *b & 0xF0 == 0x40);
    let i = usize::from(rex.is_some());
    if [*code.get(i)?, *code.get(i + 1)?] != [0x0F, 0xC7] {
        return None;
    }
    let modrm = *code.get(i + 2)?;
    (modrm >> 6 == 3 && (modrm >> 3) & 7 == 7).then(|| {
        let reg = usize::from(modrm & 7) | usize::from(rex.unwrap_or(0) & 1) << 3;
        (i + 3, reg, rex.unwrap_or(0) & 8 != 0)
    })
}

/// `movntss` (`f3 0f 2b /r`) and `movntsd` (`f2 0f 2b /r`): the low 32 or 64 bits of an XMM
/// register stored to memory, from AMD's SSE4a. Rosetta rejects both (`movntps` and `movntpd`,
/// whose opcode this is without their mandatory prefix, run). Non-temporal is a hint, so a plain
/// store is the whole instruction. Returns its length, where it stores, the register, and the
/// bytes stored.
fn movnt(code: &[u8], regs: &[u64; 16], rip: u64) -> Option<(usize, Place, usize, usize)> {
    let bytes = match code.first()? {
        0xF3 => 4,
        0xF2 => 8,
        _ => return None,
    };
    let rex = code.get(1).copied().filter(|b| *b & 0xF0 == 0x40);
    let i = 1 + usize::from(rex.is_some());
    if [*code.get(i)?, *code.get(i + 1)?] != [0x0F, 0x2B] {
        return None;
    }
    let (len, xmm, dst) = rm(code, i + 2, rex.unwrap_or(0), regs, rip)?;
    // Both store: a register destination is not a form of either.
    matches!(dst, Place::Mem(_)).then_some((len, dst, xmm, bytes))
}

/// Runs an SSE4a `insertq` or `extrq` (AMD, not in Rosetta; register forms
/// only, as the instructions have no others) at the start of `code` on the
/// 16 XMM registers, and returns its length. The upper halves of the
/// destination are undefined after them; they are left as they were.
fn sse4a(code: &[u8], xmm: &mut [[u8; 16]; 16]) -> Option<usize> {
    let insert = match code.first()? {
        0xF2 => true,
        0x66 => false,
        _ => return None,
    };
    let mut i = 1;
    let rex = code
        .get(i)
        .filter(|b| *b & 0xF0 == 0x40)
        .copied()
        .unwrap_or(0);
    i += usize::from(rex != 0);
    let op = match code.get(i..i + 2)? {
        [0x0F, op @ (0x78 | 0x79)] => *op,
        _ => return None,
    };
    let modrm = *code.get(i + 2)?;
    if modrm >> 6 != 3 {
        return None;
    }
    let reg = usize::from(modrm >> 3 & 7 | (rex & 4) << 1);
    let rm = usize::from(modrm & 7 | (rex & 1) << 3);
    let low = |r: &[u8; 16]| u64::from_le_bytes(r[..8].try_into().unwrap());
    let (dst, len, idx, value, size) = match (insert, op) {
        (true, 0x78) => (
            reg,
            *code.get(i + 3)?,
            *code.get(i + 4)?,
            low(&xmm[rm]),
            i + 5,
        ),
        (true, _) => (reg, xmm[rm][8], xmm[rm][9], low(&xmm[rm]), i + 3),
        (false, 0x78) if reg & 7 == 0 => (rm, *code.get(i + 3)?, *code.get(i + 4)?, 0, i + 5),
        (false, 0x79) => (reg, xmm[rm][0], xmm[rm][1], 0, i + 3),
        _ => return None,
    };
    let (len, idx) = (u32::from(len & 63), u32::from(idx & 63));
    let mask = if len == 0 {
        u64::MAX
    } else {
        (1u64 << len) - 1
    };
    let old = low(&xmm[dst]);
    let new = if insert {
        old & !mask.wrapping_shl(idx) | (value & mask).wrapping_shl(idx)
    } else {
        old.wrapping_shr(idx) & mask
    };
    xmm[dst][..8].copy_from_slice(&new.to_le_bytes());
    Some(size)
}

/// Length of a `clwb` or `clflushopt` (66 [REX] 0F AE /6 or /7) at the start
/// of `code`. Rosetta does not implement them; they only write a cache line
/// back, so the title (which flushes memory the GPU reads) loses nothing
/// when they do nothing.
fn cache_hint_len(code: &[u8]) -> Option<usize> {
    let mut i = usize::from(code.first() == Some(&0x66));
    if i == 0 {
        return None;
    }
    if code.get(i).is_some_and(|b| b & 0xF0 == 0x40) {
        i += 1;
    }
    if code.get(i..i + 2) != Some(&[0x0F, 0xAE]) {
        return None;
    }
    let modrm = *code.get(i + 2)?;
    let (md, reg, rm) = (modrm >> 6, modrm >> 3 & 7, modrm & 7);
    if reg != 6 && reg != 7 || md == 3 {
        return None;
    }
    let mut len = i + 3;
    let sib_base = (md != 3 && rm == 4)
        .then(|| code.get(len).map(|s| s & 7))
        .flatten();
    if rm == 4 {
        len += 1;
    }
    len += match md {
        0 if rm == 5 || sib_base == Some(5) => 4,
        1 => 1,
        2 => 4,
        _ => 0,
    };
    Some(len)
}

/// # Safety
/// Called by the kernel with a valid `siginfo_t` and `ucontext_t`.
unsafe extern "C" fn on_signal(signal: i32, info: *mut u8, uc: *mut u8) {
    // A write into a page the diagnostic write watch keeps read-only (`VICTORY_TRACE_DESCRIPTORS
    // =sites`), whoever wrote: the watch reopens the page and the store runs again. Title and host
    // code alike, so a host write there is not fatal. Off, this is one relaxed load.
    if (signal == SIGSEGV || signal == SIGBUS) && victory_platform::watch::active() {
        // SAFETY: the kernel's `siginfo_t` and machine context for this signal.
        let (err, fault, si_addr, rip) = unsafe {
            let mc = uc.add(UC_MCONTEXT).cast::<*mut u8>().read();
            (
                mc.add(MC_ERR).cast::<u32>().read(),
                mc.add(MC_FAULT_ADDR).cast::<u64>().read(),
                info.add(INFO_ADDR).cast::<usize>().read(),
                mc.add(MC_THREAD + T_RIP * 8).cast::<u64>().read(),
            )
        };
        let at = if fault != 0 { fault as usize } else { si_addr };
        if err & 2 != 0 && victory_platform::watch::on_write_fault(at, rip as usize) {
            return;
        }
    }
    if !gs_is_teb() {
        // SAFETY: the same arguments.
        return unsafe { chain(signal, info, uc) };
    }
    // SAFETY: the kernel's machine context for this signal.
    let mc = unsafe { uc.add(UC_MCONTEXT).cast::<*mut u8>().read() };
    let word = |i: usize| -> u64 {
        // SAFETY: inside the thread state.
        unsafe { mc.add(MC_THREAD + i * 8).cast::<u64>().read() }
    };

    let mut ctx = Context::zeroed();
    ctx.context_flags = CONTEXT_FULL;
    let mut thread_state = [0u64; 21];
    for (i, w) in thread_state.iter_mut().enumerate() {
        *w = word(i);
    }
    ctx.set_from_thread_state(&thread_state);
    let rip = word(T_RIP);
    if signal == SIGILL {
        // SAFETY: rip is in the code that just trapped; 15 bytes is the
        // longest instruction and the page after is mapped or the read faults
        // like the instruction would have.
        let code = unsafe { std::slice::from_raw_parts(rip as *const u8, 15) };
        if code.starts_with(&[0x0F, 0x01, 0xFC]) {
            // clzero (AMD, not in Rosetta): zeroes the cache line at rax.
            EMULATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let set = |i: usize, v: u64| {
                // SAFETY: inside the thread state.
                unsafe { mc.add(MC_THREAD + i * 8).cast::<u64>().write(v) }
            };
            let mut next = rip + 3;
            let mut rax = word(0);
            let line = (rax & !63) as *mut u8;
            // SAFETY: the instruction would have written this line.
            unsafe { line.write_bytes(0, 64) };
            // The title's memory clears are `clzero; add rax, 0x40; cmp rax, r;
            // jb back` over thousands of lines: one signal per line is too
            // slow, so the whole loop is done here.
            if let Some(reg) = clzero_loop_limit(code) {
                let limit = word(slot(reg));
                rax += 64;
                while rax < limit {
                    // SAFETY: the loop would have written each line.
                    unsafe { ((rax & !63) as *mut u8).write_bytes(0, 64) };
                    rax += 64;
                }
                set(0, rax);
                next = rip + 12;
                // The flags of its last `cmp rax, limit`: not below.
                let zero = u64::from(rax == limit) << 6;
                set(17, word(17) & !0x8d5 | zero | 0x2);
            }
            set(16, next);
            return;
        }
        if code.starts_with(&[0x0F, 0x01, 0xFA]) || code.starts_with(&[0x0F, 0x01, 0xFB]) {
            // monitorx and mwaitx (AMD, not in Rosetta) wait for a write to a
            // watched line, and may wake for any reason: the caller rereads
            // its flag, so yielding is a wait.
            if code[2] == 0xFB {
                std::thread::yield_now();
            }
            // SAFETY: the saved rip, past the instruction.
            unsafe { mc.add(MC_THREAD + T_RIP * 8).cast::<u64>().write(rip + 3) };
            return;
        }
        if let Some((len, reg)) = rdpid(code) {
            // rdpid (AMD, not in Rosetta): TSC_AUX into the register. Nothing here pins a
            // thread to a core, so every thread reports processor 0: a valid number, and the
            // same one for as long as the thread runs, which is what the title's per-processor
            // state is indexed by.
            EMULATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // SAFETY: inside the thread state.
            unsafe {
                let set = |i: usize, v: u64| mc.add(MC_THREAD + i * 8).cast::<u64>().write(v);
                set(slot(reg), 0);
                set(T_RIP, rip + len as u64);
            }
            return;
        }
        if code.starts_with(&[0x0F, 0x01, 0xFD]) {
            // rdpru (AMD, not in Rosetta): a performance counter into edx:eax (see `rdpru`).
            EMULATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (lo, hi) = rdpru(word(slot(1)));
            // SAFETY: inside the thread state.
            unsafe {
                let set = |i: usize, v: u64| mc.add(MC_THREAD + i * 8).cast::<u64>().write(v);
                set(0, u64::from(lo)); // eax, zero-extended
                set(3, u64::from(hi)); // edx
                set(T_RIP, rip + 3);
            }
            return;
        }
        // The XMM registers in the float state's FXSAVE image (after its 8-byte header).
        // SAFETY: 16 registers of 16 bytes at offset 160 of the image.
        let xmm = unsafe { &mut *mc.add(MC_FLOAT + 8 + 160).cast::<[[u8; 16]; 16]>() };
        if let Some(len) = sse4a(code, xmm) {
            EMULATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // SAFETY: the saved rip, past the instruction.
            unsafe {
                mc.add(MC_THREAD + T_RIP * 8)
                    .cast::<u64>()
                    .write(rip + len as u64)
            };
            return;
        }
        if let Some((len, reg, wide)) = rdseed(code) {
            // rdseed (not in Rosetta): a hardware seed, which the host's `rdrand` supplies. CF says
            // it is valid; OF, ZF, SF, PF and AF are cleared, as the instruction does.
            EMULATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut seed = 0u64;
            // SAFETY: `rdrand` runs under Rosetta and needs no memory; a host without it gets a
            // value built from the time-stamp counter instead, which is a seed of the same kind.
            let valid = std::arch::is_x86_feature_detected!("rdrand")
                && unsafe { std::arch::x86_64::_rdrand64_step(&mut seed) } == 1;
            if !valid {
                // SAFETY: reads the core's counter.
                seed = unsafe { std::arch::x86_64::_rdtsc() }.wrapping_mul(0x2545_F491_4F6C_DD1D);
            }
            // SAFETY: inside the thread state.
            unsafe {
                let set = |i: usize, v: u64| mc.add(MC_THREAD + i * 8).cast::<u64>().write(v);
                set(slot(reg), if wide { seed } else { u64::from(seed as u32) });
                set(T_RFLAGS, word(T_RFLAGS) & !0x8d5 | 1 | 0x2);
                set(T_RIP, rip + len as u64);
            }
            return;
        }
        // The registers by their encoding numbers: the store's address names them.
        let regs: [u64; 16] = std::array::from_fn(|r| word(slot(r)));
        if let Some((len, dst, xmm_reg, bytes)) = movnt(code, &regs, rip) {
            // movntss/movntsd (SSE4a stores, not in Rosetta): the low bytes of the register, stored
            // plainly. The non-temporal part is a cache hint and changes no value.
            EMULATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Place::Mem(at) = dst {
                // SAFETY: `xmm` is the float state's 16 registers; the destination is the range the
                // store would have written.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        (*xmm).get_unchecked(xmm_reg).as_ptr(),
                        at as *mut u8,
                        bytes,
                    )
                };
            }
            // SAFETY: the saved rip, past the store.
            unsafe {
                mc.add(MC_THREAD + T_RIP * 8)
                    .cast::<u64>()
                    .write(rip + len as u64)
            };
            return;
        }
        if let Some((p, limit, inclusive, len)) = cache_hint_loop(code) {
            // Write-backs do nothing here: the loop ends where it would have.
            let (start, limit) = (word(slot(p)), word(slot(limit)));
            let mut end = start.wrapping_add(64);
            if inclusive && limit >= end {
                end += (limit - end) / 64 * 64 + 64;
            } else if !inclusive && limit > end {
                end += (limit - end).div_ceil(64) * 64;
            }
            // SAFETY: inside the thread state.
            unsafe {
                let set = |i: usize, v: u64| mc.add(MC_THREAD + i * 8).cast::<u64>().write(v);
                set(slot(p), end);
                // The flags of its last `cmp p, limit`: not below, equal or above.
                set(
                    T_RFLAGS,
                    word(T_RFLAGS) & !0x8d5 | u64::from(end == limit) << 6 | 0x2,
                );
                set(T_RIP, rip + len as u64);
            }
            return;
        }
        if let Some(len) = cache_hint_len(code) {
            // SAFETY: the saved rip, past the hint.
            unsafe {
                mc.add(MC_THREAD + T_RIP * 8)
                    .cast::<u64>()
                    .write(rip + len as u64)
            };
            return;
        }
    }
    // The float state's FXSAVE image is `XMM_SAVE_AREA32`.
    // SAFETY: 512 bytes of float state follow the 8-byte header.
    unsafe {
        std::ptr::copy_nonoverlapping(mc.add(MC_FLOAT + 8), ctx.flt.as_mut_ptr().cast::<u8>(), 512)
    };
    let mxcsr = u32::from_le_bytes([ctx.flt[1][8], ctx.flt[1][9], ctx.flt[1][10], ctx.flt[1][11]]);
    ctx.mx_csr = mxcsr;

    // SAFETY: fields of the signal's own records.
    let (code, err, fault_addr, si_addr) = unsafe {
        (
            info.add(INFO_CODE).cast::<i32>().read(),
            mc.add(MC_ERR).cast::<u32>().read(),
            mc.add(MC_FAULT_ADDR).cast::<u64>().read(),
            info.add(INFO_ADDR).cast::<usize>().read(),
        )
    };
    let mut rec = ExceptionRecord::new(0, 0, rip as usize);
    match signal {
        SIGSEGV | SIGBUS => {
            let at = if fault_addr != 0 {
                fault_addr as usize
            } else {
                si_addr
            };
            rec.code = EXCEPTION_ACCESS_VIOLATION;
            rec.number_parameters = 2;
            // 0 read, 1 write (bit 1 of the page-fault error code), 8 execute.
            rec.information[0] = if at == rip as usize {
                8
            } else {
                usize::from(err & 2 != 0)
            };
            rec.information[1] = at;
        }
        SIGILL => rec.code = EXCEPTION_ILLEGAL_INSTRUCTION,
        SIGFPE => {
            // macOS's `si_code` values (not Linux's).
            rec.code = match code {
                7 => EXCEPTION_INT_DIVIDE_BY_ZERO,
                8 => EXCEPTION_INT_OVERFLOW,
                1 => EXCEPTION_FLT_DIVIDE_BY_ZERO,
                2 => EXCEPTION_FLT_OVERFLOW,
                3 => EXCEPTION_FLT_UNDERFLOW,
                4 => EXCEPTION_FLT_INEXACT_RESULT,
                6 => EXCEPTION_ARRAY_BOUNDS_EXCEEDED,
                _ => EXCEPTION_FLT_INVALID_OPERATION,
            };
        }
        _ => {
            // `int3` leaves rip after it; Windows reports its address.
            // SAFETY: rip-1 is in the code that just trapped.
            let int3 = rip != 0 && unsafe { ((rip - 1) as *const u8).read() } == 0xCC;
            if int3 {
                rec.code = EXCEPTION_BREAKPOINT;
                rec.address = rip as usize - 1;
                // Windows x64 reports the int3 itself in the CONTEXT too; a
                // handler that continues must step past it.
                ctx.rip = rip - 1;
                rec.number_parameters = 1;
            } else {
                rec.code = EXCEPTION_SINGLE_STEP;
            }
        }
    }

    // Where to put them: below the interrupted rsp (Windows code has no red
    // zone, but ours might), and below this handler's own frame if it runs
    // on that stack.
    let rsp = word(T_RSP) as usize;
    let marker = 0u8;
    let here = std::ptr::from_ref(&marker) as usize;
    let mut top = rsp.wrapping_sub(0x100);
    if here < rsp && rsp - here < 0x2_0000 {
        top = top.min(here - 0x2000);
    }
    let ctx_at = (top - size_of::<Context>()) & !0xF;
    let rec_at = (ctx_at - size_of::<ExceptionRecord>()) & !0xF;
    let entry_rsp = (rec_at - 0x20) & !0xF;
    // SAFETY: the thread's own stack below its rsp.
    unsafe {
        (ctx_at as *mut Context).write(ctx);
        (rec_at as *mut ExceptionRecord).write(rec);
        let set = |i: usize, v: u64| mc.add(MC_THREAD + i * 8).cast::<u64>().write(v);
        set(T_RIP, entry_address() as u64);
        set(T_RSP, entry_rsp as u64);
        set(T_RDI, ctx_at as u64);
        set(T_RSI, rec_at as u64);
        // Direction flag clear, as the ABI wants at an entry.
        set(T_RFLAGS, word(T_RFLAGS) & !0x400);
    }
}

/// Hands a signal that is not ours to the handler that was there before.
///
/// # Safety
/// Called from `on_signal` with its arguments.
unsafe fn chain(signal: i32, info: *mut u8, uc: *mut u8) {
    // SAFETY: written once at install, before any signal.
    let old = unsafe {
        (&raw const OLD)
            .cast::<SigAction>()
            .add(signal as usize)
            .read()
    };
    let to_default = || {
        let default = SigAction {
            handler: SIG_DFL,
            mask: 0,
            flags: 0,
        };
        // SAFETY: a valid action.
        unsafe { sigaction(signal, &default, std::ptr::null_mut()) };
    };
    // A handler installed with `SA_RESETHAND` counts on the kernel having put the default back
    // before it runs, as delivery does: it logs and raises the signal again to die by it (the
    // app's fatal-signal logger). Called from here instead, that raise came back to this handler
    // and to it again, for good: a host fault wrote the same line 15.6 million times, 1 GB of log,
    // at full speed until the run's time ran out. So the default is put back first, as the
    // kernel would.
    if old.flags & SA_RESETHAND != 0 && old.handler != SIG_DFL && old.handler != SIG_IGN {
        to_default();
    }
    match old.handler {
        // Back to the default and return: the fault happens again and ends
        // the process.
        SIG_DFL => to_default(),
        SIG_IGN => {}
        handler if old.flags & SA_SIGINFO != 0 => {
            // SAFETY: the previous handler, called as the kernel would.
            let f: unsafe extern "C" fn(i32, *mut u8, *mut u8) =
                unsafe { std::mem::transmute(handler) };
            // SAFETY: as above.
            unsafe { f(signal, info, uc) };
        }
        handler => {
            // SAFETY: a plain handler.
            let f: unsafe extern "C" fn(i32) = unsafe { std::mem::transmute(handler) };
            // SAFETY: as above.
            unsafe { f(signal) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Place, cache_hint_len, cache_hint_loop, clzero_loop_limit, movnt, rdpid, rdpru, rdseed,
        sse4a,
    };

    #[test]
    fn rdpid_is_recognised_in_its_register_form() {
        // rdpid rax: f3 0f c7 f8, mod 11 /7, r/m 0.
        assert_eq!(rdpid(&[0xF3, 0x0F, 0xC7, 0xF8]), Some((4, 0)));
        // rdpid rdi: r/m 7.
        assert_eq!(rdpid(&[0xF3, 0x0F, 0xC7, 0xFF]), Some((4, 7)));
        // rdpid r9: the same r/m 1 with REX.B, one byte longer.
        assert_eq!(rdpid(&[0xF3, 0x41, 0x0F, 0xC7, 0xF9]), Some((5, 9)));
        // A memory operand (mod 00) is not the register form, nor is /6 another extension.
        assert_eq!(rdpid(&[0xF3, 0x0F, 0xC7, 0x38]), None);
        assert_eq!(rdpid(&[0xF3, 0x0F, 0xC7, 0xF0]), None);
        // Truncated, or not rdpid at all.
        assert_eq!(rdpid(&[0xF3, 0x0F, 0xC7]), None);
        assert_eq!(rdpid(&[0x0F, 0xC7, 0xF8]), None);
    }

    #[test]
    fn rdpru_reads_a_counter_for_the_counters_it_knows_and_zero_otherwise() {
        // MPERF (ecx 0) and APERF (1) are the counters it knows; anything else reads 0, as on
        // the console, including a counter named in the upper half of ecx.
        assert_eq!(rdpru(2), (0, 0));
        assert_eq!(rdpru(0x1_0000_0000), (0, 0));
        // The two it knows read the time-stamp counter, split into edx:eax.
        for ecx in [0, 1] {
            let (lo, hi) = rdpru(ecx);
            assert!(lo != 0 || hi != 0, "ecx {ecx}: a counter, not silence");
        }
    }

    #[test]
    fn cache_hint_loops_are_recognised() {
        // clwb [rax]; add rax, 0x40; cmp rax, rcx; jbe back
        let rax = [
            0x66, 0x0F, 0xAE, 0x30, 0x48, 0x83, 0xC0, 0x40, 0x48, 0x39, 0xC8, 0x76, 0xF3,
        ];
        assert_eq!(cache_hint_loop(&rax), Some((0, 1, true, 13)));
        // clwb [r9]; add r9, 0x40; cmp r9, rax; jbe back
        let r9 = [
            0x66, 0x41, 0x0F, 0xAE, 0x31, 0x49, 0x83, 0xC1, 0x40, 0x49, 0x39, 0xC1, 0x76, 0xF2,
        ];
        assert_eq!(cache_hint_loop(&r9), Some((9, 0, true, 14)));
        let mut other = rax;
        other[12] = 0xF0; // jumps elsewhere
        assert_eq!(cache_hint_loop(&other), None);
        assert_eq!(cache_hint_loop(&rax[..12]), None);
    }

    #[test]
    fn sse4a_inserts_and_extracts() {
        let mut xmm = [[0u8; 16]; 16];
        xmm[0] = [0xFF; 16];
        xmm[1][..8].copy_from_slice(&0x1234u64.to_le_bytes());
        // insertq xmm0, xmm1, 0x10, 0x10: bits 16..32 of xmm0 = low 16 of xmm1.
        assert_eq!(
            sse4a(&[0xF2, 0x0F, 0x78, 0xC1, 0x10, 0x10, 0x90], &mut xmm),
            Some(6)
        );
        assert_eq!(xmm[0][..8], 0xFFFF_FFFF_1234_FFFFu64.to_le_bytes());
        assert_eq!(xmm[0][8..], [0xFF; 8]);
        // extrq xmm0, 8, 16 (66 0F 78 /0): bits 16..24 to the bottom.
        assert_eq!(
            sse4a(&[0x66, 0x0F, 0x78, 0xC0, 0x08, 0x10], &mut xmm),
            Some(6)
        );
        assert_eq!(xmm[0][..8], 0x34u64.to_le_bytes());
        // insertq xmm9, xmm2 (F2 44 0F 79 CA): length and index from xmm2[64..80].
        xmm[2] = [0; 16];
        xmm[2][..8].copy_from_slice(&0xABu64.to_le_bytes());
        xmm[2][8] = 8;
        xmm[2][9] = 4;
        assert_eq!(sse4a(&[0xF2, 0x44, 0x0F, 0x79, 0xCA], &mut xmm), Some(5));
        assert_eq!(xmm[9][..8], 0xAB0u64.to_le_bytes());
        // A length of 0 means 64.
        assert_eq!(
            sse4a(&[0xF2, 0x0F, 0x78, 0xD9, 0x00, 0x00], &mut xmm),
            Some(6)
        );
        assert_eq!(xmm[3][..8], 0x1234u64.to_le_bytes());
        assert_eq!(sse4a(&[0xF2, 0x0F, 0x78, 0x01, 0x10, 0x10], &mut xmm), None); // memory form
        assert_eq!(sse4a(&[0x66, 0x0F, 0x78, 0xC8, 0x10, 0x10], &mut xmm), None); // extrq /1
    }

    #[test]
    fn rdseed_is_told_apart_from_rdpid_by_its_prefix() {
        // rdseed eax: 0f c7 f8, mod 11 /7 with r/m 0.
        assert_eq!(rdseed(&[0x0F, 0xC7, 0xF8]), Some((3, 0, false)));
        // rdseed r9: REX.W with REX.B, 64 bits into r9.
        assert_eq!(rdseed(&[0x49, 0x0F, 0xC7, 0xF9]), Some((4, 9, true)));
        // The same opcode with `f3` is rdpid, not a seed.
        assert_eq!(rdseed(&[0xF3, 0x0F, 0xC7, 0xF8]), None);
        // /6 is rdrand, which Rosetta runs, and a memory operand is not the register form.
        assert_eq!(rdseed(&[0x0F, 0xC7, 0xF1]), None);
        assert_eq!(rdseed(&[0x0F, 0xC7, 0x38]), None);
    }

    #[test]
    fn movntss_and_movntsd_store_the_low_bytes_of_a_register() {
        let mut regs = [0u64; 16];
        regs[3] = 0x2000;
        // movntss [rbx], xmm0: f3 0f 2b 03.
        assert_eq!(movnt(&[0xF3, 0x0F, 0x2B, 0x03], &regs, 0), Some((4, Place::Mem(0x2000), 0, 4)));
        // movntsd [rbx+0x10], xmm1: f2 0f 2b 4b 10.
        assert_eq!(movnt(&[0xF2, 0x0F, 0x2B, 0x4B, 0x10], &regs, 0), Some((5, Place::Mem(0x2010), 1, 8)));
        // Both store, so a register destination is neither.
        assert_eq!(movnt(&[0xF3, 0x0F, 0x2B, 0xC1], &regs, 0), None);
        // `movntps` (no prefix) is a different instruction and runs under Rosetta.
        assert_eq!(movnt(&[0x0F, 0x2B, 0x03], &regs, 0), None);
    }

    #[test]
    fn the_clzero_loop_is_recognised() {
        let code = [
            0x0F, 0x01, 0xFC, 0x48, 0x83, 0xC0, 0x40, 0x4C, 0x39, 0xD0, 0x72, 0xF4,
        ];
        assert_eq!(clzero_loop_limit(&code), Some(10)); // r10
        let rdx = [
            0x0F, 0x01, 0xFC, 0x48, 0x83, 0xC0, 0x40, 0x48, 0x39, 0xD0, 0x72, 0xF4,
        ];
        assert_eq!(clzero_loop_limit(&rdx), Some(2));
        assert_eq!(clzero_loop_limit(&code[..3]), None);
    }

    #[test]
    fn cache_hints_are_measured() {
        assert_eq!(
            cache_hint_len(&[0x66, 0x41, 0x0F, 0xAE, 0x31, 0x49]),
            Some(5)
        ); // clwb [r9]
        assert_eq!(
            cache_hint_len(&[0x66, 0x0F, 0xAE, 0x74, 0x24, 0x08]),
            Some(6)
        ); // clwb [rsp+8]
        assert_eq!(
            cache_hint_len(&[0x66, 0x0F, 0xAE, 0xB0, 1, 0, 0, 0]),
            Some(8)
        ); // disp32
        assert_eq!(
            cache_hint_len(&[0x66, 0x0F, 0xAE, 0x35, 1, 0, 0, 0]),
            Some(8)
        ); // rip+disp32
        assert_eq!(cache_hint_len(&[0x0F, 0xAE, 0x31]), None); // no 66: not ours
        assert_eq!(cache_hint_len(&[0x66, 0x0F, 0xAE, 0xF0]), None); // register form
    }
}

/// The write watch through the real handler: a host (Rust) store into a watched page lands, the
/// page is writable after it, and only a store inside a watched range counts as a site.
#[cfg(all(test, not(windows)))]
mod watch_tests {
    use victory_platform::mem::{self, Protect};
    use victory_platform::watch;

    fn protection(at: usize) -> Protect {
        mem::query(at).expect("mapped").protect
    }

    fn stores() -> u64 {
        watch::sites().0.iter().map(|s| s.1).sum()
    }

    /// The watch is one per process: its tests take turns.
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_store_into_a_watched_page_lands_and_reopens_it() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        super::install();
        let page = mem::page_size();
        // SAFETY: fresh memory of this test's.
        let p = unsafe { mem::alloc(None, 2 * page, Protect::READ_WRITE) }.unwrap() as usize;
        // Any instruction counts as the title's here, so this test's own stores are sites.
        watch::set_image(0, usize::MAX);
        let range = (p + 16, p + 48);
        watch::watch(&[range]);
        assert_eq!(protection(p), Protect::READ);
        let before = stores();
        // SAFETY: inside the allocation; the watch reopens the page for the store.
        unsafe { ((p + 16) as *mut u64).write_volatile(0x1122_3344) };
        // SAFETY: as above.
        assert_eq!(
            unsafe { ((p + 16) as *const u64).read_volatile() },
            0x1122_3344
        );
        assert_eq!(protection(p), Protect::READ_WRITE, "reopened by the store");
        assert_eq!(stores(), before + 1, "a store into the range is a site");
        // The page stays open until the next watch: no second fault, no second count.
        // SAFETY: as above.
        unsafe { ((p + 24) as *mut u64).write_volatile(1) };
        assert_eq!(stores(), before + 1);

        // Closed again: a store to the same page outside the range only reopens it.
        watch::watch(&[range]);
        assert_eq!(protection(p), Protect::READ);
        // SAFETY: as above.
        unsafe { ((p + 104) as *mut u64).write_volatile(7) };
        // SAFETY: as above.
        assert_eq!(unsafe { ((p + 104) as *const u64).read_volatile() }, 7);
        assert_eq!(protection(p), Protect::READ_WRITE);
        assert_eq!(stores(), before + 1, "outside the range: not a site");

        // The end of the watch leaves the pages writable.
        watch::watch(&[range]);
        watch::watch(&[]);
        assert!(!watch::active());
        assert_eq!(protection(p), Protect::READ_WRITE);
        // SAFETY: the allocation above.
        unsafe { mem::release(p as *mut u8, 2 * page) }.unwrap();
    }

    /// A fault the handler takes while an update is in flight is still the watch's: the table
    /// `CURRENT` named can be the one the writer is writing by the time it is read, and a fault
    /// called someone else's leaves its page read-only — which the store's second fault dies on.
    /// Nothing here faults (no handler would save the process), so the rule is asked directly
    /// while another thread swaps the sets as fast as it can.
    #[test]
    fn a_fault_during_an_update_is_the_watchs() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        super::install();
        let page = mem::page_size();
        // SAFETY: fresh memory of this test's.
        let p = unsafe { mem::alloc(None, 2 * page, Protect::READ_WRITE) }.unwrap() as usize;
        watch::set_image(0, usize::MAX);
        let sets = [
            [(p, p + 64), (p + page, p + page + 64)],
            [(p + 128, p + 192), (p + page + 128, p + page + 192)],
        ];
        watch::watch(&sets[0]);
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut i = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    watch::watch(&sets[i % 2]);
                    i += 1;
                }
            });
            for _ in 0..20_000 {
                for at in [p + 8, p + 136, p + page + 8, p + page + 136] {
                    assert!(
                        watch::on_write_fault(at, 0x1000),
                        "a store at {at:#x} during an update is the watch's"
                    );
                }
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        watch::watch(&[]);
        assert!(!watch::active());
        // SAFETY: the allocation above.
        unsafe { mem::release(p as *mut u8, 2 * page) }.unwrap();
    }

    /// Stores into pages two alternating range sets share, while another thread swaps the sets
    /// as fast as it can: every fault must be the watch's. One that is not goes down the
    /// exception chain, which ends this test process (an update used to empty the published
    /// ranges while their pages were still read-only).
    #[test]
    fn stores_during_updates_never_escape_the_watch() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        super::install();
        let page = mem::page_size();
        // SAFETY: fresh memory of this test's.
        let p = unsafe { mem::alloc(None, 2 * page, Protect::READ_WRITE) }.unwrap() as usize;
        watch::set_image(0, usize::MAX);
        let sets = [
            [(p, p + 64), (p + page, p + page + 64)],
            [(p + 128, p + 192), (p + page + 128, p + page + 192)],
        ];
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 0..20_000 {
                    watch::watch(&sets[i % 2]);
                }
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let mut n = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for at in [p + 8, p + 136, p + page + 8, p + page + 136] {
                    // SAFETY: inside the allocation; a fault reopens the page.
                    unsafe { (at as *mut u64).write_volatile(n) };
                }
                n += 1;
            }
        });
        watch::watch(&[]);
        assert!(!watch::active());
        assert_eq!(protection(p), Protect::READ_WRITE);
        assert_eq!(protection(p + page), Protect::READ_WRITE);
        // SAFETY: the allocation above.
        unsafe { mem::release(p as *mut u8, 2 * page) }.unwrap();
    }

    /// A fatal-signal handler installed before ours with `SA_RESETHAND` (the app's logger, which
    /// logs and raises the signal again) ends the process when a host-code signal is chained to
    /// it, once: called by us rather than by the kernel, its raise came back through our handler
    /// and to it again, without end. The scenario runs in a child (this test binary again) that
    /// must die by SIGSEGV within a few seconds, having logged once.
    #[test]
    fn a_resethand_handler_before_ours_ends_the_process_once() {
        use std::io::Read;
        use std::os::unix::process::ExitStatusExt;
        const CHILD: &str = "VICTORY_TEST_SIGNAL_CHAIN_CHILD";
        const LINE: &[u8] = b"the earlier fatal handler ran\n";
        unsafe extern "C" {
            fn raise(signal: i32) -> i32;
            fn write(fd: i32, buf: *const u8, len: usize) -> isize;
        }
        if std::env::var_os(CHILD).is_some() {
            unsafe extern "C" fn fatal(signal: i32, _: *mut u8, _: *mut u8) {
                // SAFETY: a fixed line, then the signal again, as the app's logger does.
                unsafe {
                    write(2, LINE.as_ptr(), LINE.len());
                    raise(signal);
                }
            }
            let earlier = super::SigAction {
                handler: fatal as *const () as usize,
                mask: 0,
                flags: super::SA_SIGINFO | super::SA_RESETHAND,
            };
            // SAFETY: a valid action, set before ours is installed (so it is the one ours keeps).
            unsafe { super::sigaction(super::SIGSEGV, &earlier, std::ptr::null_mut()) };
            super::install();
            // SAFETY: a signal on a host thread: ours chains it to the earlier handler.
            unsafe { raise(super::SIGSEGV) };
            std::process::exit(0);
        }
        let module = module_path!().split_once("::").map_or(module_path!(), |(_, m)| m);
        let name = format!("{module}::a_resethand_handler_before_ours_ends_the_process_once");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name.as_str(), "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let mut err = Vec::new();
        child.stderr.take().unwrap().read_to_end(&mut err).unwrap();
        let lines = err.windows(LINE.len()).filter(|w| *w == LINE).count();
        let status = status.expect("the child was still running after 20 s: the signal looped");
        assert_eq!(status.signal(), Some(super::SIGSEGV), "dies by the signal: {status:?}");
        assert_eq!(lines, 1, "the earlier handler ran once");
    }
}
