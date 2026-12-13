// SPDX-License-Identifier: GPL-3.0-or-later
//! A wait result is selected once. Only the output values, addresses and
//! progress survive a fault. No child, register borrow or guard is retained.
use super::{Event, Wait};
use crate::{
    usage::Usage,
    user_access::{Cursor, Failure, UserMemory},
    GuestAbi,
};
use trames_execution::GuestAbi as _;

const OFFSETS: [u64; 6] = [0, 4, 8, 16, 20, 24];

#[derive(Clone, Copy)]
enum Step {
    Status,
    Usage,
    Info(u8),
    Done,
}

pub struct Output {
    result: Result<u64, u32>,
    status: u64,
    info: u64,
    usage_at: u64,
    usage: Usage,
    words: [u32; 6],
    step: Step,
    cursor: Cursor,
}

impl Output {
    pub fn selected(request: Wait, event: Event, local: u32, uid: u32, usage: Usage) -> Self {
        let wait4 = request.number == 260;
        let mut words = [0; 6];
        if wait4 {
            words[0] = event.status as u32;
        } else {
            words = event.siginfo(local, uid);
        }
        Self {
            result: Ok(if wait4 { u64::from(local) } else { 0 }),
            status: if wait4 { request.args[1] } else { 0 },
            info: if wait4 { 0 } else { request.args[2] },
            usage_at: request.usage_pointer(),
            usage,
            words,
            step: Step::Status,
            cursor: Cursor::default(),
        }
    }

    /// No child selected. waitid clears exactly six fields on WNOHANG,
    /// interruption or error. No resource usage or wait4 status is written.
    pub fn empty(number: u32, args: [u64; 6], result: Result<u64, u32>) -> Self {
        Self {
            result,
            status: 0,
            info: if number == 95 { args[2] } else { 0 },
            usage_at: 0,
            usage: Usage::default(),
            words: [0; 6],
            step: Step::Info(0),
            cursor: Cursor::default(),
        }
    }

    /// A resumable call can suspend halfway through a word. A synchronous
    /// caller retains the provider's original single scalar store.
    pub fn progress<M: UserMemory>(&mut self, memory: &mut M) -> Result<u64, Failure<M::Fault>> {
        let result = self.drive::<true, _>(memory);
        if let Err(Failure::Error(errno)) = &result {
            self.result = Err(*errno);
            self.step = Step::Done;
        }
        result
    }

    #[cfg(feature = "hosted")]
    pub(crate) fn synchronous<M: UserMemory>(
        &mut self,
        memory: &mut M,
    ) -> Result<u64, Failure<M::Fault>> {
        self.drive::<false, _>(memory)
    }

    fn word<const RESUME: bool, M: UserMemory>(
        &mut self,
        memory: &mut M,
        address: u64,
        index: usize,
    ) -> Result<(), Failure<M::Fault>> {
        let bytes = self.words[index].to_le_bytes();
        if RESUME {
            self.cursor.store(memory, address, &bytes)
        } else {
            memory.store(address, &bytes)
        }
    }

    fn drive<const RESUME: bool, M: UserMemory>(
        &mut self,
        memory: &mut M,
    ) -> Result<u64, Failure<M::Fault>> {
        loop {
            match self.step {
                Step::Status => {
                    if self.status != 0 {
                        self.word::<RESUME, _>(memory, self.status, 0)?;
                    }
                    self.step = Step::Usage;
                }
                Step::Usage => {
                    if self.usage_at != 0 {
                        self.cursor.store(
                            memory,
                            self.usage_at & GuestAbi::FAULT_ADDRESS_MASK,
                            &self.usage.encode(),
                        )?;
                    }
                    self.step = Step::Info(0);
                }
                Step::Info(i) if self.info != 0 && usize::from(i) < OFFSETS.len() => {
                    // Check the full siginfo range only after rusage. Never
                    // preflight pages or overwrite padding and unused fields.
                    if i == 0
                        && (self.info & GuestAbi::FAULT_ADDRESS_MASK)
                            .checked_add(128)
                            .is_none_or(|end| end > GuestAbi::ADDRESS_LIMIT)
                    {
                        return Err(Failure::Error(14));
                    }
                    let at = self
                        .info
                        .checked_add(OFFSETS[usize::from(i)])
                        .ok_or(Failure::Error(14))?;
                    self.word::<RESUME, _>(memory, at, usize::from(i))?;
                    self.step = Step::Info(i + 1);
                }
                Step::Info(_) => self.step = Step::Done,
                Step::Done => return self.result.map_err(Failure::Error),
            }
        }
    }
}

impl Wait {
    pub fn usage_pointer(&self) -> u64 {
        self.args[if self.number == 260 { 3 } else { 4 }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[derive(Default)]
    struct Sink {
        pause: bool,
        writes: Vec<(u64, Vec<u8>)>,
    }
    impl UserMemory for Sink {
        type Fault = u64;
        fn load(&mut self, _: u64, _: &mut [u8]) -> Result<(), Failure<u64>> {
            panic!()
        }
        fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<u64>> {
            if self.pause {
                self.pause = false;
                return Err(Failure::Page(at));
            }
            self.pause = true;
            self.writes.push((at, bytes.to_vec()));
            Ok(())
        }
    }
    fn selected(number: u32, info: u64) -> Output {
        let args = if number == 260 {
            [42, 0x1ffe, 0, 0x3ff8, 0, 0]
        } else {
            [0, 0, info, 4, 0x3ff8, 0]
        };
        let request = Wait::parse(1, number, args, |_| panic!()).unwrap();
        Output::selected(
            request,
            Event {
                code: 1,
                status: 7 << 8,
                consumed: true,
            },
            42,
            501,
            Usage {
                peak_bytes: 8192,
                ..Default::default()
            },
        )
    }
    #[test]
    fn every_fragment_resumes_at_its_first_unwritten_byte() {
        for (number, addresses, value) in [
            (260, &[0x1ffe, 0x2000, 0x3ff8, 0x4000][..], 42),
            (
                95,
                &[
                    0x3ff8, 0x4000, 0x1ffe, 0x2000, 0x2002, 0x2006, 0x200e, 0x2012, 0x2016,
                ][..],
                0,
            ),
        ] {
            let mut output = selected(number, 0x1ffe);
            let mut sink = Sink {
                pause: true,
                ..Default::default()
            };
            for &at in addresses {
                assert_eq!(output.progress(&mut sink), Err(Failure::Page(at)));
            }
            assert_eq!(output.progress(&mut sink), Ok(value));
            assert_eq!(output.progress(&mut sink), Ok(value));
            assert_eq!(
                sink.writes.iter().map(|w| w.0).collect::<Vec<_>>(),
                addresses
            );
            let writes = &sink.writes;
            let index = if number == 260 { 3 } else { 1 };
            assert_eq!(&writes[index].1[24..32], &8u64.to_le_bytes());
            if number == 95 {
                assert_eq!(writes[6].1, 42u32.to_le_bytes());
                assert_eq!(writes[7].1, 501u32.to_le_bytes());
                assert_eq!(writes[8].1, 7u32.to_le_bytes());
            } else {
                assert_eq!(writes[0].1, [0, 7]);
            }
        }
    }
    #[test]
    fn invalid_siginfo_range_follows_usage_and_latches_fault() {
        let mut output = selected(95, GuestAbi::ADDRESS_LIMIT - 127);
        let mut sink = Sink::default();
        assert_eq!(output.progress(&mut sink), Err(Failure::Page(0x4000)));
        assert_eq!(output.progress(&mut sink), Err(Failure::Error(14)));
        assert_eq!(output.progress(&mut sink), Err(Failure::Error(14)));
        assert_eq!(sink.writes.len(), 2);
    }
    #[test]
    fn empty_waitid_clears_only_the_fields_before_reporting_interruption() {
        let mut output = Output::empty(95, [0, 0, 0x1000, 4, 0x2000, 0], Err(4));
        let mut sink = Sink {
            pause: true,
            ..Default::default()
        };
        for offset in OFFSETS {
            assert_eq!(
                output.progress(&mut sink),
                Err(Failure::Page(0x1000 + offset))
            );
        }
        assert_eq!(output.progress(&mut sink), Err(Failure::Error(4)));
        assert_eq!(sink.writes.len(), 6);
        assert!(sink.writes.iter().all(|w| w.1 == [0; 4]));
    }
}
