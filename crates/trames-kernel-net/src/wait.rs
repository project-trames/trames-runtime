// SPDX-License-Identifier: GPL-3.0-or-later
//! Socket readiness policy after the syscall ABI has been normalized.
//! Only failed, retryable attempts consult live endpoint state or the clock.
use crate::{MSG_DONTWAIT, MSG_ERRQUEUE, MSG_NOSIGNAL, MSG_OOB};

#[derive(Clone, Copy)]
pub struct SocketCall {
    number: u32,
    pub flags: u32,
}
impl SocketCall {
    pub fn new(number: u32, args: &[u64; 6]) -> Self {
        let flags = match number {
            206 | 207 | 243 | 269 => args[3] as u32,
            211 | 212 => args[2] as u32,
            _ => 0,
        };
        Self { number, flags }
    }
    pub fn receive_timeout(self) -> bool {
        matches!(self.number, 63 | 65 | 202 | 207 | 212 | 242 | 243 | 286)
    }
    pub fn events(self) -> u16 {
        match self.number {
            64 | 66 | 203 | 206 | 211 | 269 | 287 => 4,
            207 | 212 | 243 if self.flags & MSG_OOB != 0 => 2,
            _ => 1,
        }
    }
    pub fn signals_pipe(self) -> bool {
        matches!(self.number, 64 | 66 | 287)
            || matches!(self.number, 206 | 211 | 269) && self.flags & MSG_NOSIGNAL == 0
    }
    pub fn waits(
        self,
        errno: Option<u32>,
        message: bool,
        blocking: impl FnOnce() -> bool,
        expired: impl FnOnce() -> bool,
    ) -> bool {
        if errno != Some(11) && !(self.number == 203 && errno == Some(115)) {
            return false;
        }
        if message {
            if self.flags & (MSG_DONTWAIT | MSG_ERRQUEUE) != 0 {
                return false;
            }
        } else if !matches!(self.number, 202 | 203 | 242) {
            return false;
        }
        blocking() && !expired()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_and_terminal_attempts_never_query_live_state() {
        for number in [63, 64, 202, 203, 206, 207, 211, 212, 242, 243, 269] {
            for error in [None, Some(9), Some(14), Some(32), Some(110)] {
                let call = SocketCall::new(number, &[0; 6]);
                assert!(!call.waits(error, true, || panic!(), || panic!()));
                assert!(!call.waits(error, false, || panic!(), || panic!()));
            }
        }
    }

    #[test]
    fn reads_flags_from_the_original_slot_and_never_waits_on_error_queue() {
        for number in [207, 212, 243] {
            let mut args = [0; 6];
            args[if number == 212 { 2 } else { 3 }] = u64::from(MSG_OOB | MSG_ERRQUEUE);
            let call = SocketCall::new(number, &args);
            assert_eq!(call.events(), 2);
            assert!(call.receive_timeout());
            assert!(!call.waits(Some(11), true, || panic!(), || panic!()));
        }
        let call = SocketCall::new(203, &[0; 6]);
        assert_eq!(call.events(), 4);
        assert!(!call.receive_timeout());
        for error in [Some(11), Some(115)] {
            assert!(call.waits(error, false, || true, || false));
            assert!(!call.waits(error, false, || false, || panic!()));
            assert!(!call.waits(error, false, || true, || true));
        }
        assert!(!SocketCall::new(202, &[0; 6]).waits(Some(115), false, || panic!(), || panic!()));
        assert!(!SocketCall::new(211, &[0, 0, MSG_NOSIGNAL as u64, 0, 0, 0]).signals_pipe());
        assert!(SocketCall::new(287, &[0; 6]).signals_pipe());
    }
}
