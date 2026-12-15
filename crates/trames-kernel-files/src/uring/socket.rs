// SPDX-License-Identifier: GPL-3.0-or-later
//! Socket SQE operands shared by original-resource and retained execution.
use super::*;
use alloc::vec::Vec;

impl UringSqe {
    pub fn socket_op(&self) -> bool {
        matches!(self.opcode(), 13 | 16 | 26 | 27 | 34 | 56 | 57)
    }

    /// Normalized Linux calls, before substituting the retained file. These
    /// numbers use the kernel's internal ABI regardless of the submitting ISA.
    pub fn socket_call(&self) -> Result<(u32, [u64; 6])> {
        let len = u64::from(self.length());
        let flags = u64::from(self.op_flags());
        Ok(match self.opcode() {
            13 if len == 0 && flags & !(0x80000 | 0x800) == 0 => {
                (242, [0, self.address(), self.offset(), flags, 0, 0])
            }
            16 | 56 if flags == 0 && len == 0 => (
                if self.opcode() == 16 { 203 } else { 200 },
                [0, self.address(), self.offset(), 0, 0, 0],
            ),
            26 | 27 if self.offset() == 0 => (
                if self.opcode() == 26 { 206 } else { 207 },
                [0, self.address(), len, flags, 0, 0],
            ),
            34 | 57 if flags == 0 => (
                if self.opcode() == 34 { 210 } else { 201 },
                [0, len, 0, 0, 0, 0],
            ),
            _ => return Err(Errno(22)),
        })
    }

    /// Preserve copied fragments when the next page requires storage I/O.
    pub fn import_address<E: From<Errno>>(
        &self,
        bytes: &mut Vec<u8>,
        mut copy: impl FnMut(u64, &mut [u8]) -> core::result::Result<(), E>,
    ) -> core::result::Result<(), E> {
        if !matches!(self.opcode(), 16 | 56) || !(2..=128).contains(&self.offset()) {
            return Err(Errno(22).into());
        }
        let len = self.offset() as usize;
        while bytes.len() < len {
            let start = bytes.len();
            let at = self.address().checked_add(start as u64).ok_or(Errno(14))?;
            let end = len.min(start + 4096 - (at as usize & 4095));
            bytes
                .try_reserve_exact(end - start)
                .map_err(|_| Errno(12))?;
            bytes.resize(end, 0);
            if let Err(e) = copy(at, &mut bytes[start..]) {
                bytes.truncate(start);
                return Err(e);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn socket_address_resumes_without_reimporting_the_family() {
        for opcode in [16, 56] {
            let mut s = UringSqe([0; 64]);
            s.0[0] = opcode;
            s.0[8] = 6;
            s.0[16..24].copy_from_slice(&4094u64.to_le_bytes());
            let mut address = Vec::new();
            assert_eq!(
                s.import_address(&mut address, |at, out| {
                    if at == 4096 {
                        return Err(Errno(11));
                    }
                    out.copy_from_slice(&[1, 0]);
                    Ok(())
                }),
                Err(Errno(11))
            );
            s.import_address(&mut address, |at, out| {
                assert_eq!(at, 4096);
                out.copy_from_slice(b"sock");
                Ok::<_, Errno>(())
            })
            .unwrap();
            assert_eq!(address, b"\x01\0sock");
            s.0[8] = 129;
            assert_eq!(
                s.import_address::<Errno>(&mut address, |_, _| unreachable!()),
                Err(Errno(22))
            );
        }
    }
    #[test]
    fn socket_fields_and_output_flags_are_operation_specific() {
        for (op, nr) in [
            (13, 242),
            (16, 203),
            (26, 206),
            (27, 207),
            (34, 210),
            (56, 200),
            (57, 201),
        ] {
            let mut s = UringSqe([0; 64]);
            s.0[0] = op;
            assert!(s.socket_op());
            assert_eq!(s.socket_call().unwrap().0, nr);
            s.0[28] = 1;
            assert_eq!(s.socket_call().is_ok(), matches!(op, 26 | 27));
            s.0[28] = 0;
            s.0[24] = 1;
            assert_eq!(s.socket_call().is_err(), matches!(op, 13 | 16 | 56));
        }
    }
}
