// SPDX-License-Identifier: GPL-3.0-or-later
//! An accepted signal wait owns at most one input or output record.
//! Copy faults never reinstall a suspend mask or consume a second signal.
use super::{Delivery, Duration, Wait, WaitOutput};
use crate::user_access::{Cursor, Failure, UserMemory};

enum Phase<D> {
    Input {
        number: u32,
        args: [u64; 6],
        set: [u8; 8],
        time: [u8; 16],
        have_set: bool,
    },
    Waiting {
        request: Wait<D>,
        installed: bool,
    },
    Output(WaitOutput),
    Complete(Result<u64, u32>),
}
pub struct WaitOperation<D> {
    phase: Phase<D>,
    cursor: Cursor,
}
impl<D: Copy> WaitOperation<D> {
    pub fn new(number: u32, args: [u64; 6]) -> Self {
        Self {
            phase: Phase::Input {
                number,
                args,
                set: [0; 8],
                time: [0; 16],
                have_set: false,
            },
            cursor: Cursor::default(),
        }
    }
    pub fn accepted(request: Wait<D>) -> Self {
        Self {
            phase: Phase::Waiting {
                request,
                installed: false,
            },
            cursor: Cursor::default(),
        }
    }
    pub fn request(&self) -> Option<Wait<D>> {
        match self.phase {
            Phase::Waiting { request, .. } => Some(request),
            _ => None,
        }
    }
    pub fn interruptible(&self) -> bool {
        matches!(self.phase, Phase::Input { .. } | Phase::Waiting { .. })
    }
    pub fn progress<M: UserMemory, S>(
        &mut self,
        memory: &mut M,
        after: impl FnOnce(Duration) -> Option<D>,
        suspend: impl FnOnce(u64),
        dequeue: impl FnOnce(u64) -> Option<(u32, Delivery<S>)>,
        local: impl FnOnce(u32) -> u32,
        expired: impl FnOnce(D) -> bool,
    ) -> Result<Option<u64>, Failure<M::Fault>> {
        if let Phase::Complete(result) = self.phase {
            return result.map(Some).map_err(Failure::Error);
        }
        let result = (|| {
            if let Phase::Input {
                number,
                args,
                set,
                time,
                have_set,
            } = &mut self.phase
            {
                let request = Wait::import(
                    *number,
                    *args,
                    |at, timeout| {
                        if !*have_set {
                            self.cursor.load(memory, at, set)?;
                            *have_set = true;
                        }
                        if let Some(address) = timeout {
                            self.cursor.load(memory, address, time)?;
                        }
                        Ok((u64::from_le_bytes(*set), timeout.map(|_| *time)))
                    },
                    after,
                    || Failure::Error(22),
                )?;
                self.phase = Phase::Waiting {
                    request,
                    installed: false,
                };
            }
            if let Phase::Waiting { request, installed } = &mut self.phase {
                if let Wait::Suspend { mask } = request {
                    if !*installed {
                        suspend(*mask);
                        *installed = true;
                    }
                    return Ok(None);
                }
                let Some(output) = request
                    .select(dequeue, local, expired)
                    .map_err(Failure::Error)?
                else {
                    return Ok(None);
                };
                self.phase = Phase::Output(output);
            }
            let Phase::Output(output) = &self.phase else {
                unreachable!()
            };
            if output.address != 0 {
                self.cursor.store(memory, output.address, &output.bytes)?;
            }
            Ok(Some(u64::from(output.signal)))
        })();
        match &result {
            Ok(Some(signal)) => self.phase = Phase::Complete(Ok(*signal)),
            Err(Failure::Error(errno)) => self.phase = Phase::Complete(Err(*errno)),
            _ => {}
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::Info;

    #[derive(Default)]
    struct Pages {
        mapped: u64,
        reads: usize,
        writes: usize,
        deny: bool,
    }
    impl UserMemory for Pages {
        type Fault = u64;
        fn load(&mut self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<u64>> {
            if at >= self.mapped {
                return Err(Failure::Page(at));
            }
            bytes.fill(0);
            match at {
                0x1ffc => bytes.copy_from_slice(&(1u32 << 9).to_le_bytes()),
                0x2ff8 => bytes.copy_from_slice(&4u64.to_le_bytes()),
                0x2000 | 0x3000 => {}
                _ => panic!(),
            }
            self.reads += bytes.len();
            Ok(())
        }
        fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<u64>> {
            if at >= self.mapped {
                return Err(Failure::Page(at));
            }
            if self.deny {
                return Err(Failure::Error(14));
            }
            if at == 0x3ff8 {
                assert_eq!(bytes[..4], 10u32.to_le_bytes());
            }
            self.writes += bytes.len();
            Ok(())
        }
    }

    #[test]
    fn mask_time_and_selected_info_suspend_independently() {
        for deny in [false, true] {
            let mut pages = Pages::default();
            let mut call = WaitOperation::new(137, [0x1ffc, 0x3ff8, 0x2ff8, 8, 0, 0]);
            let mut deadlines = 0;
            let mut attempts = 0;
            let mut progress = |call: &mut WaitOperation<u32>, pages: &mut Pages| {
                call.progress(
                    pages,
                    |delay| {
                        deadlines += 1;
                        assert_eq!(delay, Duration::from_secs(4));
                        Some(77)
                    },
                    |_| panic!(),
                    |mask| {
                        assert_eq!(mask, 1 << 9);
                        attempts += 1;
                        (attempts > 1).then(|| (10, Delivery::<()>::unretained(Info::default())))
                    },
                    |id| id,
                    |deadline| {
                        assert_eq!(deadline, 77);
                        false
                    },
                )
            };
            for at in [0x2000, 0x3000] {
                pages.mapped = at;
                assert_eq!(progress(&mut call, &mut pages), Err(Failure::Page(at)));
                assert!(call.request().is_none());
            }
            pages.mapped = 0x4000;
            assert_eq!(progress(&mut call, &mut pages), Ok(None));
            assert_eq!(call.request().unwrap().deadline(), Some(77));
            for _ in 0..2 {
                assert_eq!(progress(&mut call, &mut pages), Err(Failure::Page(0x4000)));
                assert!(call.request().is_none());
                assert!(!call.interruptible());
            }
            pages.mapped = 0x5000;
            pages.deny = deny;
            let expected = if deny {
                Err(Failure::Error(14))
            } else {
                Ok(Some(10))
            };
            assert_eq!(progress(&mut call, &mut pages), expected);
            assert_eq!(progress(&mut call, &mut pages), expected);
            assert_eq!(
                (deadlines, attempts, pages.reads, pages.writes),
                (1, 2, 24, if deny { 8 } else { 128 })
            );
        }
    }
    #[test]
    fn suspend_installs_exactly_one_mask_after_full_import() {
        let mut pages = Pages {
            mapped: 0x2000,
            ..Default::default()
        };
        let mut call = WaitOperation::<u32>::new(133, [0x1ffc, 8, 1, 0, 0, 0]);
        let mut installs = 0;
        let mut run = |pages: &mut Pages| {
            call.progress::<_, ()>(
                pages,
                |_| panic!(),
                |mask| {
                    assert_eq!(mask, 1 << 9);
                    installs += 1;
                },
                |_| panic!(),
                |_| panic!(),
                |_| panic!(),
            )
        };
        assert_eq!(run(&mut pages), Err(Failure::Page(0x2000)));
        pages.mapped = 0x3000;
        assert_eq!(run(&mut pages), Ok(None));
        assert_eq!(run(&mut pages), Ok(None));
        assert_eq!((installs, pages.reads), (1, 8));
    }
}
