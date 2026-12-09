// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux LP64 GPR, legacy FXSAVE, and standard user XSAVE tracee regsets.
use super::*;
use trames_execution::{GuestAbi, X86_64AvxState, X86_64FpState};

fn descriptor(
    state: &crate::GuestState,
    kind: u64,
    iov: u64,
    memory: &impl CpuMemory,
) -> Result<(u64, usize), Errno> {
    let size = match kind {
        1 => 216,
        2 => 512,
        0x202 if state.avx.is_some() => X86_64AvxState::XSAVE_SIZE as u64,
        0x202 => return Err(Errno(19)),
        _ => return Err(Errno(22)),
    };
    let desc = memory.read_array::<16>(iov).map_err(|_| Errno(14))?;
    let base = u64::from_le_bytes(desc[..8].try_into().unwrap());
    let requested = u64::from_le_bytes(desc[8..].try_into().unwrap());
    if requested % 8 != 0 {
        return Err(Errno(22));
    }
    Ok((base, requested.min(size) as usize))
}
fn words(state: &crate::GuestState) -> [u64; 27] {
    let r = &state.regs;
    [
        r.r15,
        r.r14,
        r.r13,
        r.r12,
        r.rbp,
        r.rbx,
        r.r11,
        r.r10,
        r.r9,
        r.r8,
        r.rax,
        r.rcx,
        r.rdx,
        r.rsi,
        r.rdi,
        state.orig_rax,
        r.rip,
        u64::from(state.cs),
        r.rflags,
        r.rsp,
        u64::from(state.ss),
        state.fs_base,
        state.gs_base,
        0,
        0,
        u64::from(state.fs_selector),
        u64::from(state.gs_selector),
    ]
}
fn put_word(state: &mut crate::GuestState, index: usize, value: u64) -> Result<(), Errno> {
    let r = &mut state.regs;
    let field = match index {
        0 => &mut r.r15,
        1 => &mut r.r14,
        2 => &mut r.r13,
        3 => &mut r.r12,
        4 => &mut r.rbp,
        5 => &mut r.rbx,
        6 => &mut r.r11,
        7 => &mut r.r10,
        8 => &mut r.r9,
        9 => &mut r.r8,
        10 => &mut r.rax,
        11 => &mut r.rcx,
        12 => &mut r.rdx,
        13 => &mut r.rsi,
        14 => &mut r.rdi,
        15 => &mut state.orig_rax,
        16 => &mut r.rip,
        19 => &mut r.rsp,
        18 => {
            // CF/PF/AF/ZF/SF/TF/DF/OF/RF/AC. NT, compat selectors and
            // descriptor-table TLS are outside the current hardware profile.
            const MASK: u64 = 0x50dd5;
            if value & 0x4000 != 0 {
                return Err(Errno(5));
            }
            r.rflags = (r.rflags & !MASK) | (value & MASK);
            return Ok(());
        }
        21 | 22 => {
            if value >= crate::GuestAbi::ADDRESS_LIMIT {
                return Err(Errno(5));
            }
            if index == 21 {
                state.fs_base = value;
            } else {
                state.gs_base = value;
            }
            return Ok(());
        }
        17 | 20 | 23..=26 => {
            // Segment writes truncate to u16, as Linux putreg does. This
            // LP64 backend currently admits the fixed CS/SS and null TLS.
            let expected = match index {
                17 => 0x33,
                20 => 0x2b,
                _ => 0,
            };
            if value as u16 != expected {
                return Err(Errno(5));
            }
            return Ok(());
        }
        _ => unreachable!(),
    };
    *field = value;
    Ok(())
}
pub(super) fn legacy_read(
    state: &crate::GuestState,
    request: u64,
    address: u64,
    output: u64,
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    let words = words(state);
    if request == 3 {
        if address % 8 != 0 || address >= 216 {
            return Err(Errno(5));
        }
        memory
            .write_array(output, words[address as usize / 8].to_le_bytes())
            .map_err(|_| Errno(14))?;
    } else {
        let mut bytes = [0; 216];
        for (out, word) in bytes.chunks_exact_mut(8).zip(words) {
            out.copy_from_slice(&word.to_le_bytes());
        }
        memory.write(output, &bytes).map_err(|_| Errno(14))?;
    }
    Ok(0)
}
pub(super) fn legacy_write(
    state: &mut crate::GuestState,
    request: u64,
    address: u64,
    input: u64,
    memory: &impl CpuMemory,
) -> Result<(), Errno> {
    if request == 6 {
        if address % 8 != 0 || address >= 216 {
            return Err(Errno(5));
        }
        return put_word(state, address as usize / 8, input);
    }
    for index in 0..27 {
        let at = input.checked_add(index as u64 * 8).ok_or(Errno(14))?;
        let value = u64::from_le_bytes(memory.read_array(at).map_err(|_| Errno(14))?);
        put_word(state, index, value)?;
    }
    Ok(())
}

pub(super) fn read_regset(
    state: &crate::GuestState,
    kind: u64,
    iov: u64,
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    let (base, len) = descriptor(state, kind, iov, memory)?;
    let mut bytes = [0; X86_64AvxState::XSAVE_SIZE];
    if kind == 1 {
        for (out, word) in bytes.chunks_exact_mut(8).zip(words(state)) {
            out.copy_from_slice(&word.to_le_bytes());
        }
    } else if kind == 2 {
        bytes[..512].copy_from_slice(&state.fp.0);
    } else {
        bytes = state.avx.as_ref().unwrap().to_xsave(&state.fp);
        // NT_X86_XSTATE exports XCR0 in the first software-reserved word;
        // this is not the signal frame's magic/size descriptor.
        bytes[464..472].copy_from_slice(&X86_64AvxState::XFEATURES.to_le_bytes());
    }
    if len != 0 {
        memory.write(base, &bytes[..len]).map_err(|_| Errno(14))?;
    }
    memory
        .write_array(
            iov.checked_add(8).ok_or(Errno(14))?,
            (len as u64).to_le_bytes(),
        )
        .map_err(|_| Errno(14))?;
    Ok(0)
}
pub(super) fn write_regset(
    state: &mut crate::GuestState,
    kind: u64,
    iov: u64,
    memory: &mut impl CpuMemory,
) -> Result<(), Errno> {
    let (base, len) = descriptor(state, kind, iov, memory)?;
    if kind == 1 {
        for index in 0..len / 8 {
            let address = base.checked_add(index as u64 * 8).ok_or(Errno(14))?;
            let value = u64::from_le_bytes(memory.read_array(address).map_err(|_| Errno(14))?);
            put_word(state, index, value)?;
        }
    } else if kind == 2 {
        // Linux xfpregs_set accepts one complete FXSAVE image only, validates
        // MXCSR before modifying the tracee and preserves all 16 XMM banks.
        if len != 512 {
            return Err(Errno(22));
        }
        let mut fp = X86_64FpState(memory.read_array(base).map_err(|_| Errno(14))?);
        if !fp.valid() {
            return Err(Errno(22));
        }
        fp.sanitize();
        state.fp = fp;
        // Linux legacy FP writes do not reset the upper YMM component.
    } else {
        if len != X86_64AvxState::XSAVE_SIZE {
            return Err(Errno(14));
        }
        let bytes = memory.read_array(base).map_err(|_| Errno(14))?;
        let (fp, avx) =
            X86_64AvxState::from_xsave(&bytes, X86_64AvxState::XFEATURES).ok_or(Errno(22))?;
        state.fp = fp;
        state.avx = Some(avx);
    }
    memory
        .write_array(
            iov.checked_add(8).ok_or(Errno(14))?,
            (len as u64).to_le_bytes(),
        )
        .map_err(|_| Errno(14))?;
    Ok(())
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[path = "x86_64/native_tests.rs"]
mod native_tests;
#[cfg(test)]
#[path = "x86_64/tests.rs"]
mod tests;
