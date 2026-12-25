// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold stopped-vCPU boundaries shared by same-ISA hardware transports.
use crate::monitor;
use trames_execution::{GuestAbi, X86_64Abi, X86_64UserState};

pub const KERNEL_CS: u16 = 8;
pub const USER_CS: u16 = 0x33;
pub const USER_SS: u16 = 0x2b;

/// A transport must complete pending emulated I/O and settle pending hardware
/// events before using this classification. RIP alone never authenticates an
/// OUT or a completed syscall. The transport checks its exit reason and payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    /// Live general registers belong to user mode, not the old mailbox.
    User,
    /// The full mailbox is intact; restarting its IRETQ loses no user work.
    Restoring,
    /// General registers/mailbox may each be partial. Finish this trusted save
    /// to its OUT before exposing any state or assigning a different task.
    Saving,
    /// Completed exception mailbox, before the deliberate terminal HLT.
    Exception,
}

pub fn location(rip: u64, cs: u16) -> Option<Location> {
    if cs == USER_CS {
        return (rip < X86_64Abi::ADDRESS_LIMIT).then_some(Location::User);
    }
    if cs != KERNEL_CS {
        return None;
    }
    let offset = rip.checked_sub(monitor::VIRTUAL_BASE)?;
    if offset == 0
        || (monitor::RESUME_OFFSET..monitor::RETURN_LIMIT_OFFSET).contains(&offset)
        || (monitor::CONTEXT_RESTORE_OFFSET..monitor::CONTEXT_LIMIT_OFFSET).contains(&offset)
    {
        Some(Location::Restoring)
    } else if (monitor::SYSCALL_OFFSET..monitor::RESUME_OFFSET).contains(&offset)
        || (0x500..monitor::EXCEPTION_OFFSET).contains(&offset)
        || (monitor::CONTEXT_SAVE_OFFSET..monitor::CONTEXT_RESTORE_OFFSET).contains(&offset)
    {
        Some(Location::Saving)
    } else if offset == monitor::EXCEPTION_OFFSET {
        Some(Location::Exception)
    } else {
        None
    }
}

/// Admission for the current fixed LP64, x87/SSE2, zero-selector TLS profile.
/// This is a cold context operation; ordinary instructions/accesses add no check.
pub fn restorable(state: &X86_64UserState) -> bool {
    state.regs.rip < X86_64Abi::ADDRESS_LIMIT
        && state.regs.rsp < X86_64Abi::ADDRESS_LIMIT
        && restorable_context(state)
}

/// A bad instruction or stack pointer can come from ptrace or sigreturn.
/// Other invalid checkpoint fields remain transport failures.
pub fn return_vector(state: &X86_64UserState) -> Option<u64> {
    let vector = if state.regs.rip >= X86_64Abi::ADDRESS_LIMIT {
        13
    } else if state.regs.rsp >= X86_64Abi::ADDRESS_LIMIT {
        12
    } else {
        return None;
    };
    restorable_context(state).then_some(vector)
}

fn restorable_context(state: &X86_64UserState) -> bool {
    state.fp.valid()
        && state.cs == USER_CS
        && state.ss == USER_SS
        && state.fs_selector == 0
        && state.gs_selector == 0
        && [state.fs_base, state.gs_base]
            .iter()
            .all(|address| *address < X86_64Abi::ADDRESS_LIMIT)
        && state.regs.rflags & (0x3000 | 0x4000 | 0x20000) == 0
        && state.regs.rflags & 2 != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bad_return_address_does_not_hide_a_broken_checkpoint() {
        let mut s = X86_64UserState {
            cs: USER_CS,
            ss: USER_SS,
            ..Default::default()
        };
        s.regs.rflags = 2;
        assert!(restorable(&s));
        assert_eq!(return_vector(&s), None);
        s.regs.rsp = X86_64Abi::ADDRESS_LIMIT;
        assert!(!restorable(&s));
        assert_eq!(return_vector(&s), Some(12));
        s.regs.rip = X86_64Abi::ADDRESS_LIMIT;
        assert_eq!(return_vector(&s), Some(13));
        s.regs.rflags = 0;
        assert_eq!(return_vector(&s), None);
        assert!(!restorable(&s));
    }
    #[test]
    fn private_context_helpers_preserve_checkpoint_direction() {
        for (start, end, expected) in [
            (
                monitor::CONTEXT_SAVE_OFFSET,
                monitor::CONTEXT_RESTORE_OFFSET,
                Location::Saving,
            ),
            (
                monitor::CONTEXT_RESTORE_OFFSET,
                monitor::CONTEXT_LIMIT_OFFSET,
                Location::Restoring,
            ),
        ] {
            for offset in start..end {
                assert_eq!(
                    location(monitor::VIRTUAL_BASE + offset, KERNEL_CS),
                    Some(expected)
                );
                assert_eq!(location(monitor::VIRTUAL_BASE + offset, USER_CS), None);
            }
        }
        assert_eq!(
            location(
                monitor::VIRTUAL_BASE + monitor::CONTEXT_LIMIT_OFFSET,
                KERNEL_CS
            ),
            None
        );
        assert_eq!(
            location(
                monitor::VIRTUAL_BASE + monitor::KERNEL_FAULT_OFFSET,
                KERNEL_CS
            ),
            None
        );
    }
}
