// SPDX-License-Identifier: GPL-3.0-or-later
//! One accepted signal set and deadline. The embedding supplies the clock,
//! atomic dequeue on the original inbox, and faultable ABI input/output.
use super::{write_siginfo, Delivery, UNBLOCKABLE};
use core::time::Duration;

#[derive(Clone, Copy, Debug)]
pub enum Wait<D> {
    #[cfg(feature = "guest-amd64")]
    Pause,
    Timed {
        mask: u64,
        info: u64,
        deadline: Option<D>,
    },
    Suspend {
        mask: u64,
    },
}

pub struct WaitOutput {
    pub signal: u32,
    pub address: u64,
    pub bytes: [u8; 128],
}

impl<D: Copy> Wait<D> {
    pub fn parse(
        number: u32,
        a: [u64; 6],
        read_set: impl FnOnce(u64) -> Result<u64, u32>,
        read_time: impl FnOnce(u64) -> Result<[u8; 16], u32>,
        after: impl FnOnce(Duration) -> Option<D>,
    ) -> Result<Self, u32> {
        #[cfg(feature = "guest-amd64")]
        if number == 133 && a[5] == 1 {
            return Ok(Self::Pause);
        }
        if a[if number == 133 { 1 } else { 3 }] != 8 {
            return Err(22);
        }
        let mask = read_set(a[0])? & !UNBLOCKABLE;
        if number == 133 {
            return Ok(Self::Suspend { mask });
        }
        let deadline = if a[2] == 0 {
            None
        } else {
            let bytes = read_time(a[2])?;
            let sec = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            let ns = u64::from_le_bytes(bytes[8..].try_into().unwrap());
            if sec > i64::MAX as u64 || ns >= 1_000_000_000 {
                return Err(22);
            }
            Some(after(Duration::new(sec, ns as u32)).ok_or(22u32)?)
        };
        Ok(Self::Timed {
            mask,
            info: a[1],
            deadline,
        })
    }
    pub fn deadline(&self) -> Option<D> {
        if let Self::Timed { deadline, .. } = *self {
            deadline
        } else {
            None
        }
    }
    pub fn is_ready(
        &self,
        pending: impl FnOnce() -> u64,
        expired: impl FnOnce(D) -> bool,
        interrupted: impl FnOnce() -> bool,
    ) -> bool {
        match *self {
            Self::Timed { mask, deadline, .. } => {
                pending() & mask != 0 || deadline.is_some_and(expired)
            }
            _ => interrupted(),
        }
    }
    /// Consume before copyout, even for a timeout racing a pending signal.
    /// Retain the sender until after translation. Subsequent copy retries
    /// need only this immutable output, never another dequeue.
    pub fn select<S>(
        &self,
        dequeue: impl FnOnce(u64) -> Option<(u32, Delivery<S>)>,
        local: impl FnOnce(u32) -> u32,
        expired: impl FnOnce(D) -> bool,
    ) -> Result<Option<WaitOutput>, u32> {
        let Self::Timed {
            mask,
            info,
            deadline,
        } = *self
        else {
            return Ok(None);
        };
        if let Some((signal, mut value)) = dequeue(mask) {
            let mut bytes = [0; 128];
            if info != 0 {
                value.translate_sender(local);
                write_siginfo(&mut bytes, signal, *value);
            }
            return Ok(Some(WaitOutput {
                signal,
                address: info,
                bytes,
            }));
        }
        if deadline.is_some_and(expired) {
            Err(11)
        } else {
            Ok(None)
        }
    }
}

#[cfg(feature = "hosted")]
mod hosted {
    use super::super::{CpuMemory, Errno, IoTask};
    use super::{Wait, WaitOutput};
    use std::time::Instant;
    pub type SignalWait = Wait<Instant>;
    impl SignalWait {
        pub fn prepare(number: u32, a: [u64; 6], memory: &impl CpuMemory) -> Result<Self, Errno> {
            Self::parse(
                number,
                a,
                |ptr| {
                    memory
                        .read_array::<8>(ptr)
                        .map(u64::from_le_bytes)
                        .map_err(|_| 14u32)
                },
                |ptr| memory.read_array::<16>(ptr).map_err(|_| 14u32),
                |duration| Instant::now().checked_add(duration),
            )
            .map_err(Errno)
        }
        pub fn ready(&self, task: &IoTask) -> bool {
            self.is_ready(
                || task.pending_bits(),
                |d| d <= Instant::now(),
                || task.ready(),
            )
        }
        pub(in crate::signal) fn consume(
            &self,
            task: &IoTask,
            namespace: &trames_vfs::PidNamespace,
        ) -> Result<Option<WaitOutput>, Errno> {
            self.select(
                |mask| task.dequeue(mask),
                |pid| namespace.local(pid),
                |d| d <= Instant::now(),
            )
            .map_err(Errno)
        }
        pub fn check(
            &self,
            task: &IoTask,
            memory: &mut impl CpuMemory,
            namespace: &trames_vfs::PidNamespace,
        ) -> Option<Result<u64, Errno>> {
            let out = match self.consume(task, namespace) {
                Ok(output) => output?,
                Err(error) => return Some(Err(error)),
            };
            if out.address != 0 && memory.write_array(out.address, out.bytes).is_err() {
                return Some(Err(Errno(14)));
            }
            Some(Ok(out.signal as u64))
        }
    }
}
#[cfg(feature = "hosted")]
pub use hosted::SignalWait;
