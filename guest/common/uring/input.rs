// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest ABI inputs. Submission and ring lookup happen once. A storage
//! completion only supplies a page or latches an error for the issuer.
use super::*;
use core::time::Duration;
use trames_kernel::files::{
    iovec::Input,
    uring::enter::{self, Arguments, Decision, Wait},
    Errno,
};
use wait::Progress;

fn copy<'a>(
    files: &'a Files,
    page: &'a mut Option<memory::FileFrame>,
) -> impl FnMut(u64, &mut [u8]) -> Result<(), Errno> + 'a {
    move |at, out| {
        *page = vectors::pending_range(&files.root, at, out.len(), false);
        if page.is_some() {
            return Err(Errno(11));
        }
        memory::read(at, out).map_err(Errno)
    }
}

pub(in crate::files) struct Setup {
    entries: u32,
    address: u64,
    params: Input<120>,
}
impl Setup {
    pub(in crate::files) fn run(&mut self, files: &mut Files) -> Progress {
        let mut page = None;
        let params = self.params.read(self.address, copy(files, &mut page));
        if let Some(page) = page {
            return Progress::Page(page);
        }
        Progress::Ready(params.map_err(|e| e.0).and_then(|params| {
            files.create_ring(self.entries, params, |out| memory::store(self.address, out))
        }))
    }
}

impl Files {
    #[cfg_attr(not(ring_probe), allow(dead_code))]
    pub(in crate::files) fn ring_call(&mut self, n: u32, args: [u64; 6]) -> Outcome {
        let call = match n {
            425 => Ok(wait::Call::RingSetup(Box::new(Setup {
                entries: args[0] as u32,
                address: args[1],
                params: Input::default(),
            }))),
            426 => self.ring_enter(args),
            427 => self.begin_registration(args),
            _ => unreachable!(),
        };
        match call {
            Ok(call) => self.drive(call),
            Err(e) => Outcome::Ready(Err(e)),
        }
    }
}

pub(super) struct Events {
    args: Option<[u64; 6]>,
    input: Arguments,
    start: Option<Duration>,
    minimum: u32,
    timing: Wait<Duration>,
    mask: poll::WaitMask,
    interrupted: bool,
    failed: bool,
}

impl Events {
    pub fn new(args: [u64; 6], submitted: u32, capacity: u32) -> Self {
        let wait = enter::getevents(&args, submitted);
        Self {
            args: wait.then_some(args),
            input: Default::default(),
            start: None,
            minimum: if wait {
                (args[2] as u32).min(capacity)
            } else {
                0
            },
            timing: Wait {
                minimum: None,
                deadline: None,
                timeouts: 0,
            },
            mask: poll::WaitMask::new(None),
            interrupted: false,
            failed: false,
        }
    }

    pub fn fail(&mut self) {
        self.failed = true;
    }

    pub fn finish(&mut self, result: ResultCode) -> ResultCode {
        self.mask.finish_signal(result, self.interrupted)
    }

    pub fn poll(
        &mut self,
        files: &Files,
        count: u32,
        timeouts: u32,
        now: Duration,
    ) -> Result<Decision<Duration>, memory::FileFrame> {
        if self.failed {
            return Ok(Decision::Ready(Err(Errno(14))));
        }
        if let Some(args) = self.args {
            let mut page = None;
            let result = (|| {
                let d = self.input.descriptor(&args, copy(files, &mut page))?;
                if self.start.is_none() {
                    if count >= self.minimum {
                        return Ok(None);
                    }
                    self.timing.timeouts = timeouts;
                    self.start = Some(now);
                }
                let start = self.start.unwrap();
                let params = self.input.parameters(d, start, copy(files, &mut page))?;
                self.timing = params.timing(self.timing.timeouts, |d| start.checked_add(d))?;
                self.mask = poll::WaitMask::new(params.mask);
                self.mask.begin().map_err(Errno)?;
                Ok(Some(()))
            })();
            if let Some(page) = page {
                return Err(page);
            }
            self.args = None;
            match result {
                Err(e) => return Ok(Decision::Ready(Err(e))),
                Ok(None) => return Ok(Decision::Ready(Ok(()))),
                Ok(Some(())) => {}
            }
        }
        self.interrupted = count < self.minimum && process::interruptible();
        Ok(self
            .timing
            .poll(count, self.minimum, timeouts, now, self.interrupted))
    }
}
