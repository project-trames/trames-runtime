// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in amd64 media call encoding. This describes guest bytes and registers,
//! not resource authorization or a host calling convention.
use crate::X86_64Registers;
pub const VULKAN: u64 = 0x0001_0006;
pub const VIDEO: u64 = 0x0001_0007;
pub const AUDIO: u64 = 0x0001_0008;
/// UD2 followed by a two-byte TR marker; commit skips the entire four-byte slot.
pub const INSTRUCTION: u32 = 0x5254_0b0f;
pub const CALL_OFFSET: usize = 12;
pub const CALL_BYTES: u64 = 4;
pub const STUB_BYTES: usize = 17;
/// SysV arguments remain in RDI/RSI/RDX. R10/R11 are caller-saved selectors.
/// The marker bytes are data, never executed after a successful committed call.
pub fn stub(module: u32, function: u32) -> [u8; STUB_BYTES] {
    let mut bytes = [0; STUB_BYTES];
    bytes[..2].copy_from_slice(&[0x41, 0xba]); // mov r10d, module
    bytes[2..6].copy_from_slice(&module.to_le_bytes());
    bytes[6..8].copy_from_slice(&[0x41, 0xbb]); // mov r11d, function
    bytes[8..12].copy_from_slice(&function.to_le_bytes());
    bytes[12..16].copy_from_slice(&INSTRUCTION.to_le_bytes());
    bytes[16] = 0xc3; // ret
    bytes
}
/// Compare variable-length guest code through the existing aligned executable
/// word accessor. No read permission or guest data-pointer semantics are added.
pub fn matches_bytes<E>(
    address: u64,
    expected: &[u8],
    mut fetch: impl FnMut(u64) -> Result<u32, E>,
) -> Result<bool, E> {
    let mut done = 0;
    while done < expected.len() {
        let Some(at) = address.checked_add(done as u64) else {
            return Ok(false);
        };
        let word = fetch(at & !3)?;
        let bytes = word.to_le_bytes();
        let offset = (at & 3) as usize;
        let count = (4 - offset).min(expected.len() - done);
        if bytes[offset..offset + count] != expected[done..done + count] {
            return Ok(false);
        }
        done += count;
    }
    Ok(true)
}
#[derive(Clone, Copy, Debug, Default)]
pub struct MediaCalls(u8);
impl MediaCalls {
    pub fn set(&mut self, module: u64, enabled: bool) {
        let bit = match module {
            VULKAN => 1,
            VIDEO => 2,
            AUDIO => 4,
            _ => return,
        };
        self.0 = (self.0 & !bit) | if enabled { bit } else { 0 };
    }
    pub fn accepts(self, regs: &X86_64Registers) -> bool {
        let bit = match regs.r10 {
            VULKAN => 1,
            VIDEO => 2,
            AUDIO => 4,
            _ => return false,
        };
        regs.r11 == 1 && self.0 & bit != 0
    }
}
pub fn arguments(regs: &X86_64Registers) -> [u64; 3] {
    [regs.rdi, regs.rsi, regs.rdx]
}
/// Effects have committed. RAX is the value, RDX the fallback flag. Neither
/// syscall identity nor callee-saved registers change; RET remains hardware-run.
pub fn complete(regs: &mut X86_64Registers, pc: u64, value: u64, fallback: bool) {
    regs.rax = value;
    regs.rdx = u64::from(fallback);
    regs.rip = pc + CALL_BYTES;
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selectors_are_exact_and_enabled_per_media_module() {
        let mut enabled = MediaCalls::default();
        let mut regs = X86_64Registers {
            r10: AUDIO,
            r11: 1,
            ..Default::default()
        };
        assert!(!enabled.accepts(&regs));
        enabled.set(AUDIO, true);
        assert!(enabled.accepts(&regs));
        regs.r10 = VIDEO;
        assert!(!enabled.accepts(&regs));
        enabled.set(VIDEO, true);
        assert!(enabled.accepts(&regs));
        regs.r11 = (1 << 32) | 1;
        assert!(!enabled.accepts(&regs));
        regs.r11 = 1;
        regs.r10 |= 1 << 32;
        assert!(!enabled.accepts(&regs));
        regs.r10 = AUDIO;
        enabled.set(AUDIO, false);
        assert!(!enabled.accepts(&regs));
    }
    #[test]
    fn wire_bytes_and_return_follow_sysv_registers_without_syscall_decode() {
        assert_eq!(
            stub(AUDIO as u32, 1),
            [0x41, 0xba, 8, 0, 1, 0, 0x41, 0xbb, 1, 0, 0, 0, 0x0f, 0x0b, 0x54, 0x52, 0xc3]
        );
        let mut regs = X86_64Registers {
            rdi: 5,
            rsi: 6,
            rdx: 7,
            rbx: 8,
            rsp: 9,
            rcx: 10,
            r11: 1,
            ..Default::default()
        };
        assert_eq!(arguments(&regs), [5, 6, 7]);
        let original = regs;
        complete(&mut regs, 0x100c, 42, true);
        assert_eq!((regs.rax, regs.rdx, regs.rip), (42, 1, 0x1010));
        regs.rax = original.rax;
        regs.rdx = original.rdx;
        regs.rip = original.rip;
        assert_eq!(regs, original);
    }
    #[test]
    fn matches_bytes_propagates_fetch_errors_and_handles_unaligned_spans() {
        let mut bytes = [0u8; 32];
        let stub = stub(VULKAN as u32, 1);
        bytes[5..5 + stub.len()].copy_from_slice(&stub);
        let read = |at: u64| -> Result<u32, &'static str> {
            let i = usize::try_from(at).map_err(|_| "oob")?;
            let slice = bytes.get(i..i + 4).ok_or("oob")?;
            Ok(u32::from_le_bytes(slice.try_into().unwrap()))
        };
        assert_eq!(matches_bytes(5, &stub, read), Ok(true));
        assert_eq!(matches_bytes(6, &stub, read), Ok(false));
        assert_eq!(
            matches_bytes(u64::MAX - 2, &[0x41, 0xba, 0x06, 0x00], |_| Ok::<
                _,
                &'static str,
            >(
                u32::from_le_bytes([0, 0x41, 0xba, 0x06])
            )),
            Ok(false)
        );
        assert_eq!(
            matches_bytes(5, &stub, |at| {
                if at == 16 {
                    Err("pending")
                } else {
                    read(at)
                }
            }),
            Err("pending")
        );
    }
}
