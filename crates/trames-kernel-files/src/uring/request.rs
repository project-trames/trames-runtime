// SPDX-License-Identifier: GPL-3.0-or-later
//! Architecture-independent request state. Only the absolute clock coordinate
//! and the retained resources depend on the execution environment.
use super::{
    buffers,
    resources::{Table, Tag},
    *,
};
use core::{ops::DerefMut, time::Duration};

pub trait Clock {
    type Instant: Copy + Ord;
    fn now(&self) -> Self::Instant;
    fn after(&self, base: Self::Instant, delay: Duration) -> Option<Self::Instant>;
    fn realtime(&self, now: Self::Instant) -> Result<Duration>;
}

/// One instance spans import, every retry and every multishot completion.
#[derive(Clone)]
pub struct Request<I> {
    pub owner: u64,
    pub task: u32,
    pub sequence: u64,
    pub sqe: UringSqe,
    pub dependency: Option<(u64, bool)>,
    pub file_tag: Tag,
    pub buffer_tag: Tag,
    pub error: Option<Errno>,
    pub requested: u64,
    pub started: bool,
    pub copy_pending: bool,
    pub import_pending: bool,
    pub deadline: Option<I>,
    pub timeout_count: Option<u64>,
    pub timeout_target: Option<u64>,
    pub timeout_duration: Option<Duration>,
    pub shots: u64,
    pub poll_ready: u16,
    pub poll_epoch: [u64; 2],
}

pub trait Operation: DerefMut<Target = Request<Self::Instant>> {
    type Instant: Copy + Ord;
    fn key(&self) -> Option<usize>;
    fn has_selection(&self) -> bool;
    fn running(&self) -> UringRunning {
        UringRunning {
            task: self.task,
            exiting: false,
            owner: self.owner,
            key: self.key(),
            data: self.sqe.user_data(),
            opcode: self.sqe.opcode(),
        }
    }
    fn busy<D>(&self, pools: &buffers::Pools<D>) -> Option<u64> {
        if !self.has_selection() && (self.selected() || matches!(self.sqe.opcode(), 31 | 32)) {
            pools.busy(self.sqe.buffer_group())
        } else {
            None
        }
    }
}

impl<I> Request<I> {
    pub fn new(
        sqe: UringSqe,
        sequence: u64,
        owner: u64,
        task: u32,
        dependency: Option<(u64, bool)>,
        access: impl FnOnce(u64, usize) -> bool,
    ) -> Self {
        let error = sqe
            .validate()
            .and_then(|()| match sqe.opcode() {
                31 | 32 => buffers::validate(&sqe, access),
                6 if sqe.length() & !9 != 0
                    || sqe.length() & 8 != 0 && !sqe.multishot()
                    || sqe.op_flags() & !crate::poll_mask::SUPPORTED != 0 =>
                {
                    Err(Errno(22))
                }
                14 => Cancel::validate(&sqe),
                7 if sqe.length() & !7 != 0
                    || sqe.length() == 1
                    || sqe.length() & 4 == 0 && sqe.offset() != 0
                    || sqe.length() & 2 == 0 && sqe.op_flags() != 0 =>
                {
                    Err(Errno(22))
                }
                _ => Ok(()),
            })
            .err();
        Self {
            owner,
            task,
            sequence,
            dependency,
            requested: sqe.length() as u64,
            sqe,
            file_tag: Tag::default(),
            buffer_tag: Tag::default(),
            error,
            started: false,
            copy_pending: false,
            import_pending: false,
            deadline: None,
            timeout_count: None,
            timeout_target: None,
            timeout_duration: None,
            shots: 0,
            poll_ready: 0,
            poll_epoch: [0; 2],
        }
    }
    pub fn entry(&self) -> Entry<'_> {
        Entry {
            sqe: &self.sqe,
            sequence: self.sequence,
            dependency: self.dependency,
            timeout_target: self.timeout_target,
            started: self.started,
        }
    }
    pub fn selected(&self) -> bool {
        self.sqe.flags() & 32 != 0
    }
    pub fn events(&self) -> u16 {
        match self.sqe.opcode() {
            2 | 5 | 16 | 23 | 26 => 4,
            6 => self.sqe.op_flags() as u16,
            _ => 1,
        }
    }
    pub fn observe_poll(&mut self, events: u16, epoch: [u64; 2]) -> Result<i32> {
        let fresh = !self.sqe.multishot()
            || self.sqe.length() & 8 != 0
            || crate::poll_mask::new_edges(events, self.poll_ready, epoch, self.poll_epoch) != 0;
        if events != 0 && !fresh {
            return Err(Errno(11));
        }
        self.poll_ready = events;
        self.poll_epoch = epoch;
        if events == 0 {
            Err(Errno(11))
        } else {
            Ok(events.into())
        }
    }
    pub fn nowait(&self) -> bool {
        !self.copy_pending
            && match self.sqe.opcode() {
                1 | 2 | 4 | 5 | 22 | 23 => self.sqe.op_flags() & 8 != 0,
                26 | 27 => self.sqe.op_flags() & 0x40 != 0,
                _ => false,
            }
    }
    pub fn retain_tags<F, B>(&mut self, files: Option<&Table<F>>, buffers: Option<&Table<B>>) {
        let s = &self.sqe;
        if s.flags() & 1 != 0 || s.opcode() == 14 && s.op_flags() & 8 != 0 {
            if let Some(table) = files {
                table.acquire(s.fd() as usize, &mut self.file_tag);
            }
        }
        if let Some(table) = buffers {
            table.acquire(s.buffer_group() as usize, &mut self.buffer_tag);
        }
    }
    pub(super) fn post(
        &mut self,
        queue: &mut Queue,
        result: Result<i32>,
        flags: u32,
        terminal: Option<bool>,
    ) {
        queue.post(self.entry(), result, flags, terminal);
        if terminal.is_some() {
            self.file_tag.release(queue);
            self.buffer_tag.release(queue);
        }
    }

    /// Validate the command before touching user memory. Capture both the
    /// initial deadline and repeat interval from a single timespec read.
    pub fn import_timer<E: From<Errno>>(
        &mut self,
        clock: &impl Clock<Instant = I>,
        elapsed: impl FnOnce(I) -> Duration,
        read: impl FnOnce(u64) -> core::result::Result<[u8; 16], E>,
    ) -> core::result::Result<(), E>
    where
        I: Copy,
    {
        let s = &self.sqe;
        let flags = s.op_flags();
        let addr = match s.opcode() {
            11 | 15 => {
                if s.length() != 1
                    || flags & !(1 | 4 | 8 | 32 | 64) != 0
                    || flags & 12 == 12
                    || flags & 65 == 65
                {
                    return Err(Errno(22).into());
                }
                if s.opcode() == 15 {
                    if s.timeout_offset() != 0 || self.dependency.is_none() {
                        return Err(Errno(22).into());
                    }
                    self.timeout_target = self.dependency.map(|d| d.0);
                }
                s.address()
            }
            12 => {
                if s.length() != 0 || flags & !19 != 0 || flags == 1 {
                    return Err(Errno(22).into());
                }
                if flags == 0 {
                    return Ok(());
                }
                s.offset()
            }
            _ => return Ok(()),
        };
        let bytes = read(addr)?;
        let sec = i64::from_le_bytes(bytes[..8].try_into().unwrap());
        let ns = i64::from_le_bytes(bytes[8..].try_into().unwrap());
        if sec < 0 || ns < 0 {
            return Err(Errno(22).into());
        }
        let duration = Duration::from_nanos(
            (sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ns as u64)
                .min(i64::MAX as u64),
        );
        self.timeout_duration = Some(duration);
        if flags & 1 != 0 {
            let now = clock.now();
            let delta = duration.saturating_sub(if flags & 8 != 0 {
                clock.realtime(now)?
            } else {
                elapsed(now)
            });
            self.deadline = Some(clock.after(now, delta).ok_or(Errno(22))?);
        }
        Ok(())
    }
}
impl UringSqe {
    /// Decode after structural validation. FSYNC requests may name a
    /// subrange. Both storage adapters can satisfy it with a full sync.
    pub fn file_control(&self) -> Option<crate::io::FileControl> {
        use crate::io::FileControl::*;
        Some(match self.opcode() {
            3 => Sync {
                data_only: self.op_flags() & 1 != 0,
            },
            8 => SyncRange {
                offset: self.offset(),
                length: self.length().into(),
                flags: self.op_flags(),
            },
            17 => Allocate {
                offset: self.offset(),
                length: self.address(),
                mode: self.length(),
            },
            55 => Truncate(self.offset()),
            _ => return None,
        })
    }
    pub fn byte_io(&self) -> bool {
        matches!(self.opcode(), 1 | 2 | 4 | 5 | 22 | 23)
    }
    pub fn byte_write(&self) -> bool {
        matches!(self.opcode(), 2 | 5 | 23)
    }
    pub fn byte_flags(&self) -> Result<()> {
        if self.op_flags() & !8 != 0 {
            Err(Errno(95))
        } else {
            Ok(())
        }
    }
    pub fn byte_position(&self, stream: bool) -> Result<Option<u64>> {
        match self.offset() {
            u64::MAX => Ok(None),
            0 if stream => Ok(None),
            _ if stream => Err(Errno(29)),
            n if n > i64::MAX as u64 => Err(Errno(22)),
            n => Ok(Some(n)),
        }
    }
    pub fn path_op(&self) -> bool {
        matches!(self.opcode(), 18 | 21 | 28)
    }
    pub fn empty_stat_path(&self) -> bool {
        self.opcode() == 21 && self.address() == 0 && self.op_flags() & 0x1000 != 0
    }
    pub fn path_how<E: From<Errno>>(
        &self,
        normalize: impl FnOnce(u32) -> u32,
        extended: impl FnOnce(u64, u64) -> core::result::Result<crate::open::OpenHow, E>,
    ) -> core::result::Result<Option<crate::open::OpenHow>, E> {
        let how = match self.opcode() {
            18 => crate::open::OpenHow::legacy(normalize(self.op_flags()), self.length())
                .map_err(Errno::open)?,
            28 => extended(self.offset(), self.length().into())?,
            _ => return Ok(None),
        };
        if self.file_index() != 0 && how.flags() & crate::open::O_CLOEXEC != 0 {
            return Err(Errno(22).into());
        }
        Ok(Some(how))
    }
    pub fn path_base(&self, how: Option<crate::open::OpenHow>, name: &[u8]) -> bool {
        let absolute = name.first() == Some(&b'/');
        self.fd() != -100 && how.map_or(!absolute, |h| h.resolve().needs_base(absolute))
    }
    pub fn takes_file(&self) -> bool {
        matches!(
            self.opcode(),
            1 | 2 | 4 | 5 | 6 | 13 | 16 | 22 | 23 | 26 | 27 | 34 | 54 | 56 | 57
        ) || self.file_control().is_some()
            || self.opcode() == 14 && self.op_flags() & 2 != 0
    }
    // io_timeout.off is a u32 even on the 64-bit SQE ABI.
    pub(super) fn timeout_offset(&self) -> u32 {
        self.u32(8)
    }
}

pub use crate::iovec::Input16 as TimerInput;
