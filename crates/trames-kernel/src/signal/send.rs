// SPDX-License-Identifier: GPL-3.0-or-later
//! Import Linux queued signal records before target lookup. A pidfd is
//! retained by the deployment before import and checked again at delivery.
use crate::user_access::{Cursor, Failure, UserMemory};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PidScope {
    Default,
    Thread,
    Process,
    Group,
}
impl PidScope {
    pub fn parse(flags: u64) -> Result<Self, u32> {
        match flags as u32 {
            0 => Ok(Self::Default),
            1 => Ok(Self::Thread),
            2 => Ok(Self::Process),
            4 => Ok(Self::Group),
            _ => Err(22),
        }
    }
    pub fn thread(self, thread_file: bool) -> bool {
        self == Self::Thread || self == Self::Default && thread_file
    }
    pub fn check(self, user: &[u8; 48], signal: u32, same_thread: bool) -> Result<(), u32> {
        if u32::from_le_bytes(user[..4].try_into().unwrap()) != signal {
            return Err(22);
        }
        permission(user, self != Self::Group && same_thread)
    }
}

fn permission(user: &[u8; 48], to_self: bool) -> Result<(), u32> {
    let code = i32::from_le_bytes(user[8..12].try_into().unwrap());
    if (code >= 0 || code == -6) && !to_self {
        Err(1)
    } else {
        Ok(())
    }
}

/// Convert rt_sigqueueinfo and rt_tgsigqueueinfo to the corresponding
/// kill/tgkill lookup only after validating the original user record.
pub fn queued(
    number: u32,
    mut args: [u64; 6],
    user: &[u8; 48],
    local_tid: impl FnOnce() -> u32,
) -> Result<(u32, [u64; 6]), u32> {
    let thread = match number {
        138 => false,
        240 => true,
        _ => return Err(22),
    };
    if thread && (args[0] as i32 <= 0 || args[1] as i32 <= 0) {
        return Err(22);
    }
    let target = args[usize::from(thread)] as u32;
    permission(user, local_tid() == target)?;
    if !thread && args[0] as i32 <= 0 {
        return Err(3);
    }
    args[0] = u64::from(args[0] as u32);
    if thread {
        args[1] = u64::from(args[1] as u32);
    }
    Ok((if thread { 131 } else { 129 }, args))
}

pub struct SendInput {
    address: u64,
    override_signo: Option<u32>,
    user: [u8; 48],
    expansion: [u8; 80],
    cursor: Cursor,
    header: bool,
}
impl SendInput {
    pub fn new(number: u32, args: [u64; 6]) -> Self {
        let index = if number == 240 { 2 } else { 1 };
        Self {
            address: args[index + 1],
            override_signo: (number != 424).then_some(args[index] as u32),
            user: [0; 48],
            expansion: [0; 80],
            cursor: Cursor::default(),
            header: false,
        }
    }
    pub fn progress<M: UserMemory>(
        &mut self,
        memory: &mut M,
    ) -> Result<Option<[u8; 48]>, Failure<M::Fault>> {
        self.load(|at, bytes| memory.load(at, bytes))
    }
    pub(super) fn load<F>(
        &mut self,
        mut read: impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>,
    ) -> Result<Option<[u8; 48]>, Failure<F>> {
        if self.address == 0 && self.override_signo.is_none() {
            return Ok(None);
        }
        if !self.header {
            self.cursor
                .load_with(self.address, &mut self.user, &mut read)?;
            // Queued sends replace si_signo before checking the layout.
            // pidfd_send_signal checks it only after reading any extension.
            if let Some(signal) = self.override_signo {
                self.user[..4].copy_from_slice(&signal.to_le_bytes());
            }
            self.header = true;
        }
        let sig = u32::from_le_bytes(self.user[..4].try_into().unwrap());
        let code = i32::from_le_bytes(self.user[8..12].try_into().unwrap());
        let limit = match sig {
            4 => 11,
            7 => 5,
            8 => 15,
            11 => 10,
            31 => 2,
            _ => 6,
        };
        let known =
            (-7..=0).contains(&code) || code == -60 || code == 128 || code > 0 && code <= limit;
        if !known {
            let at = self.address.checked_add(48).ok_or(Failure::Error(14))?;
            self.cursor.load_with(at, &mut self.expansion, read)?;
            if self.expansion.iter().any(|byte| *byte != 0) {
                return Err(Failure::Error(7));
            }
        }
        Ok(Some(self.user))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_layout_retains_header_and_partial_extension() {
        let mut send = SendInput::new(424, [1, 10, 0x1fc0, 0, 0, 0]);
        let mut copied = 0;
        let first = send.load(|at, bytes| {
            if at >= 0x2000 {
                return Err(Failure::Page(at));
            }
            bytes.fill(0);
            if at == 0x1fc0 {
                bytes[0] = 11;
                bytes[8] = 127;
            }
            copied += bytes.len();
            Ok(())
        });
        assert_eq!(first, Err(Failure::Page(0x2000)));
        assert_eq!(copied, 64);
        let result = send.load::<()>(|at, bytes| {
            assert_eq!(at, 0x2000);
            assert_eq!(bytes.len(), 64);
            bytes[63] = 1;
            Ok(())
        });
        assert_eq!(result, Err(Failure::Error(7)));
    }
    #[test]
    fn queued_signo_precedes_layout_and_permission_precedes_numeric_lookup() {
        let args = [7, 8, 11, 0x1000, 0, 0];
        let user = SendInput::new(240, args)
            .load::<()>(|at, bytes| {
                assert_eq!(at, 0x1000);
                assert_eq!(bytes.len(), 48);
                bytes[0] = 31;
                bytes[8] = 10;
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(user[0], 11);
        assert_eq!(queued(240, args, &user, || 7), Err(1));
        assert_eq!(queued(240, args, &user, || 8), Ok((131, args)));
        assert_eq!(queued(240, [0; 6], &user, || panic!()), Err(22));
        assert_eq!(queued(138, [0; 6], &user, || 8), Err(1));
        assert_eq!(queued(138, [0; 6], &user, || 0), Err(3));
    }
    #[test]
    fn pidfd_keeps_supplied_signal_and_uses_the_retained_thread_flag() {
        assert_eq!(
            SendInput::new(424, [0; 6]).load::<()>(|_, _| panic!()),
            Ok(None)
        );
        let scope = PidScope::parse(0).unwrap();
        assert!(scope.thread(true));
        assert!(!PidScope::parse(2).unwrap().thread(true));
        assert_eq!(PidScope::parse(3), Err(22));
        let mut user = [0; 48];
        user[0] = 11;
        assert_eq!(scope.check(&user, 10, false), Err(22));
        assert_eq!(scope.check(&user, 11, true), Ok(()));
        assert_eq!(PidScope::Group.check(&user, 11, true), Err(1));
    }
}
