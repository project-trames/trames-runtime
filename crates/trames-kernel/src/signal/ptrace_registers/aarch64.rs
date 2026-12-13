// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

pub(super) fn read_regset(
    cpu: &trames_execution::Aarch64State,
    kind: u64,
    iov: u64,
    memory: &mut impl trames_memory::CpuMemory,
) -> Result<u64, Errno> {
    let (width, size) = match kind {
        1 => (8, 272),   // NT_PRSTATUS
        0x401 => (8, 8), // NT_ARM_TLS
        2 => (4, 528),   // NT_FPREGSET, including the ABI tail padding
        _ => return Err(Errno(22)),
    };
    let desc = memory.read_array::<16>(iov).map_err(|_| Errno(14))?;
    let base = u64::from_le_bytes(desc[..8].try_into().unwrap());
    let requested = u64::from_le_bytes(desc[8..].try_into().unwrap());
    if requested % width != 0 {
        return Err(Errno(22));
    }
    let len = requested.min(size) as usize;
    let out = iov.checked_add(8).ok_or(Errno(14))?;
    let mut bytes = [0; 528];
    if kind == 1 {
        let words = cpu
            .registers
            .iter()
            .copied()
            .chain([cpu.sp, cpu.pc, cpu.nzcv as u64]);
        for (dst, word) in bytes.chunks_exact_mut(8).zip(words) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
    } else if kind == 0x401 {
        bytes[..8].copy_from_slice(&cpu.tpidr_el0.to_le_bytes());
    } else {
        for (dst, vector) in bytes.chunks_exact_mut(16).zip(cpu.vectors.iter()) {
            dst.copy_from_slice(&vector.to_le_bytes());
        }
        bytes[512..516].copy_from_slice(&cpu.fpsr.to_le_bytes());
        bytes[516..520].copy_from_slice(&cpu.fpcr.to_le_bytes());
    }
    if len != 0 {
        memory.write(base, &bytes[..len]).map_err(|_| Errno(14))?;
    }
    memory
        .write_array(out, (len as u64).to_le_bytes())
        .map_err(|_| Errno(14))?;
    Ok(0)
}

pub(super) fn write_regset(
    mut state: trames_execution::Aarch64State,
    kind: u64,
    iov: u64,
    memory: &mut impl trames_memory::CpuMemory,
) -> Result<trames_execution::Aarch64State, Errno> {
    let (width, size) = match kind {
        1 => (8, 272),
        2 => (4, 528),
        0x401 => (8, 8),
        _ => return Err(Errno(22)),
    };
    let desc = memory.read_array::<16>(iov).map_err(|_| Errno(14))?;
    let base = u64::from_le_bytes(desc[..8].try_into().unwrap());
    let requested = u64::from_le_bytes(desc[8..].try_into().unwrap());
    if requested % width != 0 {
        return Err(Errno(22));
    }
    let len = requested.min(size) as usize;
    let mut bytes = [0; 528];
    // Partial regsets preserve the bytes beyond the supplied prefix.
    if kind == 1 {
        for (dst, word) in bytes
            .chunks_exact_mut(8)
            .zip(
                state
                    .registers
                    .iter()
                    .copied()
                    .chain([state.sp, state.pc, state.nzcv as u64]),
            )
        {
            dst.copy_from_slice(&word.to_le_bytes());
        }
    } else if kind == 0x401 {
        bytes[..8].copy_from_slice(&state.tpidr_el0.to_le_bytes());
    } else {
        for (dst, vector) in bytes.chunks_exact_mut(16).zip(state.vectors) {
            dst.copy_from_slice(&vector.to_le_bytes());
        }
        bytes[512..516].copy_from_slice(&state.fpsr.to_le_bytes());
        bytes[516..520].copy_from_slice(&state.fpcr.to_le_bytes());
    }
    if len != 0 {
        memory
            .read(base, &mut bytes[..len])
            .map_err(|_| Errno(14))?;
    }
    if kind == 1 {
        for (value, src) in state
            .registers
            .iter_mut()
            .chain([&mut state.sp, &mut state.pc])
            .zip(bytes.chunks_exact(8))
        {
            *value = u64::from_le_bytes(src.try_into().unwrap());
        }
        let pstate = u64::from_le_bytes(bytes[264..272].try_into().unwrap());
        // Only EL0t is a valid user mode; privileged execution bits never reach a backend.
        if pstate & 0x1f != 0 {
            return Err(Errno(22));
        }
        state.nzcv = (pstate as u32) & 0xf0000000;
    } else if kind == 0x401 {
        state.tpidr_el0 = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    } else {
        for (value, src) in state.vectors.iter_mut().zip(bytes.chunks_exact(16)) {
            *value = u128::from_le_bytes(src.try_into().unwrap());
        }
        // Match Linux's complete FPSIMD user regset, including newer FP controls.
        state.fpsr = u32::from_le_bytes(bytes[512..516].try_into().unwrap());
        state.fpcr = u32::from_le_bytes(bytes[516..520].try_into().unwrap());
    }
    memory
        .write_array(
            iov.checked_add(8).ok_or(Errno(14))?,
            (len as u64).to_le_bytes(),
        )
        .map_err(|_| Errno(14))?;
    Ok(state)
}
