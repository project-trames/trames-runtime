// SPDX-License-Identifier: GPL-3.0-or-later
//! Only resident queue links and bounded state moves. No allocation,
//! destruction, provider calls or scheduler callbacks under these guards.
use crate::{
    spin::{current, SpinLock},
    Lock,
};
use core::ops::DerefMut;

pub struct Gate<T>(SpinLock<T>);
impl<T: Default> Default for Gate<T> {
    fn default() -> Self {
        Self::from(T::default())
    }
}
impl<T> From<T> for Gate<T> {
    fn from(value: T) -> Self {
        Self(SpinLock::new(value))
    }
}

impl<T> Gate<T> {
    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }
    /// Opportunistic reclaim must not wait for a preempted owner.
    pub(crate) fn try_guard(&self) -> Option<impl DerefMut<Target = T> + '_> {
        self.0.try_lock(current(), 0)
    }
}

impl<T> Lock<T> for Gate<T> {
    fn guard(&self) -> impl DerefMut<Target = T> {
        // Queue state -> FIFO -> individual link. No barging or retry
        // race with the next producer when a preempted owner resumes.
        self.0.queue_guard(current())
    }
}
