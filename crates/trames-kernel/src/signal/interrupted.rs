// SPDX-License-Identifier: GPL-3.0-or-later
//! Interruption at handler entry. All numbers and arguments are normalized
//! at the ABI frontend. Only queued futex waits still use the live entry.
use super::Action;
use crate::files::Errno;

const SA_RESTART: u64 = 0x1000_0000;

pub enum IoWait {
    Binder,
    Timed,
    Untimed,
}

enum Restart {
    Never,
    Saved,
    Futex { timed: bool },
}

pub struct Interrupted {
    pub result: Result<u64, Errno>,
    pub args: [u64; 6],
    pub io: Option<u32>,
    restart: Restart,
}

impl Interrupted {
    pub fn error(errno: u32) -> Self {
        Self {
            result: Err(Errno(errno)),
            args: [0; 6],
            io: None,
            restart: Restart::Never,
        }
    }

    fn saved(action: Action, args: [u64; 6], result: Result<u64, Errno>, allowed: bool) -> Self {
        let restart = if allowed && result == Err(Errno(4)) && action.flags & SA_RESTART != 0 {
            Restart::Saved
        } else {
            Restart::Never
        };
        Self {
            result,
            args,
            io: None,
            restart,
        }
    }

    pub fn child(action: Action, args: [u64; 6], result: Result<u64, Errno>) -> Self {
        Self::saved(action, args, result, true)
    }

    pub fn io(
        action: Action,
        number: u32,
        args: [u64; 6],
        result: Result<u64, Errno>,
        wait: IoWait,
    ) -> Self {
        let allowed = matches!(wait, IoWait::Untimed)
            && matches!(number,25|29|32|56|63..=66|71|76..=77|95|260|202|242|206|207|211|212|243|269);
        Self {
            io: Some(number),
            ..Self::saved(action, args, result, allowed)
        }
    }

    pub fn futex(action: Action, timed: bool, result: Result<u64, u32>) -> Self {
        let restart = if result == Err(4) && action.flags & SA_RESTART != 0 {
            Restart::Futex { timed }
        } else {
            Restart::Never
        };
        Self {
            result: result.map_err(Errno),
            args: [0; 6],
            io: None,
            restart,
        }
    }

    /// A fresh syscall imports its user arguments again. Legacy timed waits
    /// use a restart block that cannot survive a caught signal. The newer
    /// wait and waitv use an absolute timeout and can retry either form.
    pub fn restart_args(&self, entry: impl FnOnce() -> (u32, [u64; 6])) -> Option<[u64; 6]> {
        match self.restart {
            Restart::Never => None,
            Restart::Saved => Some(self.args),
            Restart::Futex { timed } => {
                let (number, args) = entry();
                match number {
                    449 | 455 => Some(args),
                    98 if !timed && matches!(args[1] & 127, 0 | 9) => Some(args),
                    _ => None,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn handler(restart: bool) -> Action {
        Action {
            flags: if restart { SA_RESTART } else { 0 },
            ..Default::default()
        }
    }

    #[test]
    fn only_an_accepted_futex_can_retry_the_live_entry() {
        for (number, op) in [
            (98, 128),
            (98, 137),
            (449, 0),
            (455, 0),
            (98, 134),
            (98, 1),
            (101, 0),
        ] {
            let args = [0x1000, op, 1, 2, 3, 4];
            for restart in [false, true] {
                for timed in [false, true] {
                    let call = Interrupted::futex(handler(restart), timed, Err(4));
                    let retry = restart
                        && (matches!(number, 449 | 455)
                            || (number == 98 && matches!(op, 128 | 137) && !timed));
                    assert_eq!(call.restart_args(|| (number, args)), retry.then_some(args));
                }
            }
        }
        for errno in [4, 14] {
            assert_eq!(
                Interrupted::error(errno).restart_args(|| unreachable!()),
                None
            );
        }
    }

    #[test]
    fn only_interrupted_untimed_io_and_child_waits_retry_the_saved_arguments() {
        let args = [17, 18, 19, 20, 21, 22];
        for restart in [false, true] {
            let action = handler(restart);
            for result in [Ok(5), Ok(0), Err(Errno(4)), Err(Errno(14))] {
                let retry = restart && result == Err(Errno(4));
                let child = Interrupted::child(action, args, result);
                assert_eq!(child.restart_args(|| unreachable!()), retry.then_some(args));
                assert_eq!(child.io, None);
                for (number, wait, allowed) in [
                    (63, IoWait::Untimed, true),
                    (63, IoWait::Timed, false),
                    (29, IoWait::Binder, false),
                    (73, IoWait::Untimed, false),
                ] {
                    let io = Interrupted::io(action, number, args, result, wait);
                    assert_eq!(io.io, Some(number));
                    assert_eq!(
                        io.restart_args(|| unreachable!()),
                        (retry && allowed).then_some(args)
                    );
                    assert_eq!(io.result, result);
                }
            }
        }
    }
}
