// SPDX-License-Identifier: GPL-3.0-or-later
//! The active record, including any retained SCM_RIGHTS, survives parking.
//! SO_RCVTIMEO applies to one receive. The recvmmsg timeout is sampled
//! between records and does not itself wake an empty socket.
use super::*;
use net::batch::{self, BatchProgress, Direction};

pub(super) struct Batch {
    direction: Direction,
    base: u64,
    flags: u32,
    count: u64,
    timeout: Option<(u64, Duration)>,
    cursor: BatchProgress,
    current: Option<Message>,
    import: message::Import,
    finished: bool,
    failure: Option<u32>,
}

impl Batch {
    pub(super) fn new(socket: &Socket, n: u32, a: [u64; 6]) -> Result<Self, u32> {
        let direction = if n == 243 {
            Direction::Receive
        } else {
            Direction::Send
        };
        batch::check_flags(a[3] as u32).map_err(|e| e.0)?;
        let timeout = if n == 243 && a[4] != 0 {
            let mut bytes = [0; 16];
            memory::read(a[4], &mut bytes)?;
            let delay = trames_kernel::clock::timespec_duration(bytes)?;
            Some((a[4], time::monotonic().checked_add(delay).ok_or(22u32)?))
        } else {
            None
        };
        if direction == Direction::Receive {
            let err = socket.with_data(|d, s| d.take_error(s));
            if err != 0 {
                return Err(err);
            }
        }
        Ok(Self {
            direction,
            base: a[1],
            flags: a[3] as u32,
            count: direction.count(a[2]),
            timeout,
            cursor: BatchProgress::default(),
            current: None,
            import: message::Import::default(),
            finished: false,
            failure: None,
        })
    }
    // Finish errors in the issuing address space. A stream may already
    // have transferred a prefix of the active record before a page wait.
    pub(super) fn fail(&mut self, error: u32) {
        self.failure = Some(error);
    }
    pub(super) fn completed(&self) -> u64 {
        self.cursor.completed()
    }
    pub(super) fn flags(&self) -> u32 {
        self.direction.flags(self.flags, self.cursor.completed())
    }
    fn transfer(
        &mut self,
        files: &mut Files,
        socket: &Rc<Socket>,
        immediate: bool,
        wait: &mut Option<Rc<Notify>>,
        pages: &mut Pages,
    ) -> Result<Option<bool>, u32> {
        let header = self.cursor.header(self.base).ok_or(14u32)?;
        let send = self.direction == Direction::Send;
        let flags = self.flags();
        let failure = self.failure.take();
        if let Some(e) = failure {
            if self.current.is_none() {
                return Err(e);
            }
        }
        // A wait for msg_len must never replay a completed transport.
        if self.cursor.pending().is_none() {
            if self.current.is_none() {
                let msg = self.import.load(
                    files,
                    socket,
                    if send { 211 } else { 212 },
                    header,
                    flags,
                    pages,
                )?;
                if send {
                    self.cursor.set_requested(msg.buffers.remaining as u64);
                }
                self.current = Some(msg);
            }
            let msg = self.current.as_mut().unwrap();
            let nowait = immediate || flags & net::MSG_DONTWAIT != 0;
            let result = match failure {
                Some(e) => Err(e),
                None => msg.progress(files, socket, nowait, wait, pages),
            };
            if pages.0.is_some() || files.root.query_needed() {
                return Ok(None);
            }
            let n = match result {
                Err(11) if !nowait && self.cursor.retry(self.direction, flags, || false) => {
                    return Ok(None)
                }
                Err(_) if msg.done != 0 => msg.done as u64,
                Err(32) if send && flags & net::MSG_NOSIGNAL == 0 && socket.kind != 2 => {
                    process::broken_pipe();
                    return Err(32);
                }
                other => other?,
            };
            self.cursor.transferred(n);
            self.current = None;
            *wait = None;
        }
        let at = header.checked_add(56).ok_or(14u32)?;
        pages.range(files, at, 4, true)?;
        memory::store(at, &(self.cursor.pending().unwrap() as u32).to_le_bytes())?;
        Ok(Some(self.cursor.published(self.direction, || {
            self.timeout
                .is_some_and(|(_, end)| time::monotonic() >= end)
        })))
    }
    pub(super) fn progress(
        &mut self,
        files: &mut Files,
        socket: &Rc<Socket>,
        immediate: bool,
        wait: &mut Option<Rc<Notify>>,
        deadline: &mut Option<u64>,
        pages: &mut Pages,
    ) -> ResultCode {
        if self.finished && self.failure.is_some() {
            return Ok(self.cursor.completed());
        }
        while !self.finished && self.cursor.completed() < self.count {
            match self.transfer(files, socket, immediate, wait, pages) {
                Err(_) if pages.0.is_some() || files.root.query_needed() => return Err(11),
                Ok(None) => return Err(11),
                Err(e) if self.cursor.completed() == 0 => return Err(e),
                Err(e) => {
                    if self.direction == Direction::Receive && e != 11 {
                        socket.with_data(|d, s| d.set_error(s, e));
                        socket.notify.wake();
                    }
                    break;
                }
                Ok(Some(true)) => break,
                Ok(Some(false)) => {}
            }
            if self.cursor.completed() < self.count {
                let rx = usize::from(self.direction == Direction::Receive);
                if let Some(delay) = socket.options.timeouts[rx].get() {
                    let Ok(next) = time::deadline(trames_kernel::futex::Timeout::Relative(delay))
                    else {
                        break;
                    };
                    *deadline = Some(next);
                }
            }
        }
        self.finished = true;
        if self.cursor.completed() != 0 {
            if let Some((at, end)) = self.timeout {
                pages.range(files, at, 16, true)?;
                let left = end.saturating_sub(time::monotonic());
                let words = [left.as_secs(), u64::from(left.subsec_nanos())];
                memory::store(at, words.map(u64::to_le_bytes).as_flattened())?;
            }
        }
        Ok(self.cursor.completed())
    }
}
