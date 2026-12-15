// SPDX-License-Identifier: GPL-3.0-or-later
//! GETEVENTS readiness and the two-stage EXT_ARG timer, independent of
//! the embedding's signal leases, scheduler and clock coordinate.
use super::{Errno, Result};

const FLAGS: u32 = 1 | 2 | 4 | 8 | super::registered::ENTER_REGISTERED | 32;
pub fn normalize(mut args: [u64; 6]) -> Result<[u64; 6]> {
    for arg in &mut args[..4] {
        *arg = *arg as u32 as u64;
    }
    if args[3] as u32 & !FLAGS != 0 {
        return Err(Errno(22));
    }
    Ok(args)
}

pub struct Wait<I> {
    pub deadline: Option<I>,
    pub minimum: Option<I>,
    pub timeouts: u32,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Decision<I> {
    Ready(Result<()>),
    Pending(Option<I>),
}
impl<I: Copy + Ord> Wait<I> {
    pub fn next(&self) -> Option<I> {
        self.minimum.or(self.deadline)
    }
    pub fn poll(
        &mut self,
        count: u32,
        minimum: u32,
        timeouts: u32,
        now: I,
        interrupted: bool,
    ) -> Decision<I> {
        if interrupted {
            return Decision::Ready(if count != 0 { Ok(()) } else { Err(Errno(4)) });
        }
        if count >= minimum || timeouts != self.timeouts {
            return Decision::Ready(Ok(()));
        }
        if let Some(at) = self.minimum.filter(|at| *at <= now) {
            // At the minimum timer, native Linux returns for existing CQEs or
            // a shorter/absent normal timer; otherwise it arms the latter.
            if count != 0 || self.deadline.is_none_or(|deadline| deadline <= at) {
                return Decision::Ready(if count != 0 { Ok(()) } else { Err(Errno(62)) });
            }
            self.minimum = None;
        }
        if self.minimum.is_none() && self.deadline.is_some_and(|at| at <= now) {
            return Decision::Ready(if count != 0 { Ok(()) } else { Err(Errno(62)) });
        }
        Decision::Pending(self.minimum.or(self.deadline))
    }
}
