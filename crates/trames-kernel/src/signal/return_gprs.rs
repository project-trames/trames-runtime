// SPDX-License-Identifier: GPL-3.0-or-later
//! ARM64 restores the mask and individual scalar registers before validating
//! optional records. A failed get_user zeroes that scalar and keeps going.
use super::SignalFrame;
use crate::user_access::InputError;
use trames_execution::{Aarch64Abi, Aarch64State, GuestAbi, Registers};
pub struct Gprs {
    address: u64,
    next: u8,
    failed: bool,
}
impl Gprs {
    pub fn new(address: u64) -> Self {
        Self {
            address,
            next: 0,
            failed: false,
        }
    }

    pub fn resume<L, E: InputError>(
        &mut self,
        frame: &mut SignalFrame<L>,
        state: &mut Aarch64State,
        mut read: impl FnMut(u64) -> Result<[u8; 8], E>,
        mut publish_mask: impl FnMut(u64),
    ) -> Result<(), E> {
        let address = self.address & 0x00ff_ffff_ffff_ffff;
        if self.address & 15 != 0
            || address
                .checked_add(super::aarch64::FRAME_SIZE as u64)
                .is_none_or(|end| end > Aarch64Abi::ADDRESS_LIMIT)
        {
            return Err(E::invalid());
        }
        while self.next < 35 {
            let offset = match self.next {
                0 => 168,
                n @ 1..=31 => 312 + (n as u64 - 1) * 8,
                32 => 560,
                33 => 568,
                34 => 576,
                _ => unreachable!(),
            };
            let value = match read(self.address + offset) {
                Ok(bytes) => Some(u64::from_le_bytes(bytes)),
                Err(error) if error.pending() => return Err(error),
                Err(_) => {
                    self.failed = true;
                    None
                }
            };
            match self.next {
                0 => {
                    if let Some(mask) = value {
                        frame.mask = mask & !super::UNBLOCKABLE;
                        publish_mask(frame.mask);
                    }
                }
                n @ 1..=31 => state.set_x(n as usize - 1, value.unwrap_or(0)),
                32 => state.sp = value.unwrap_or(0),
                33 => state.pc = value.unwrap_or(0),
                34 => {
                    let pstate = value.unwrap_or(0);
                    state.nzcv = pstate as u32 & 0xf0000000;
                    // valid_native_regs clears RES0 bits, then requires EL0t
                    // with AArch32 and the D/A/I/F masks disabled. PC/SP values
                    // themselves are left for normal EL0 fetch/access faults.
                    self.failed |= pstate & 0x3df != 0;
                }
                _ => unreachable!(),
            }
            self.next += 1;
        }
        if self.failed {
            Err(E::invalid())
        } else {
            Ok(())
        }
    }
}

#[cfg(all(feature = "hosted", not(feature = "guest-amd64")))]
impl Gprs {
    pub fn progress(
        &mut self,
        frame: &mut super::FrameState,
        state: &mut Aarch64State,
        task: Option<&super::IoTask>,
        memory: &impl trames_memory::CpuMemory,
    ) -> Result<(), crate::user_copy::CopyError> {
        use crate::user_copy::CopyError;
        self.resume(
            frame,
            state,
            |at| memory.read_array::<8>(at),
            |mask| {
                if let Some(task) = task {
                    task.context.lock().unwrap().mask = mask;
                    task.publish_mask(mask);
                }
            },
        )
        .map_err(|e| match e {
            trames_memory::MemoryError::Pending(fault) => CopyError::Page(fault),
            _ => CopyError::Error(crate::files::Errno(14)),
        })
    }
}
