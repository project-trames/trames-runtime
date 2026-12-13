// SPDX-License-Identifier: GPL-3.0-or-later
//! A task can move to another executor from inside a wake callback. Select
//! the current destination under its own gate, then release it before calling
//! the executor. The pending condition belongs to the task, not this binding.
use crate::sync::{Lock, ShortLocks};
use alloc::sync::{Arc, Weak};
use core::mem;
pub struct Binding<P: ShortLocks, T>(P::Gate<Weak<T>>);
impl<P: ShortLocks, T> Default for Binding<P, T> {
    fn default() -> Self {
        Self(P::Gate::from(Weak::new()))
    }
}
impl<P: ShortLocks, T> Binding<P, T> {
    pub fn bind(&self, target: &Arc<T>) {
        let next = Arc::downgrade(target);
        let retired = mem::replace(&mut *self.0.guard(), next);
        drop(retired);
    }
    pub fn notify(&self, notify: impl FnOnce(&Arc<T>)) {
        let target = self.0.guard().upgrade();
        if let Some(target) = target {
            notify(&target);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Hosted;
    #[test]
    fn callback_can_replace_itself_and_view_retains_no_expired_target() {
        let binding = Binding::<Hosted, u32>::default();
        let first = Arc::new(10);
        let second = Arc::new(20);
        let mut calls = 0;
        binding.notify(|_| unreachable!());
        binding.bind(&first);
        binding.notify(|old| {
            calls += 1;
            assert!(Arc::ptr_eq(old, &first));
            binding.bind(&second);
            binding.notify(|new| {
                calls += 1;
                assert!(Arc::ptr_eq(new, &second));
            });
        });
        drop(second);
        binding.notify(|_| unreachable!());
        assert_eq!(calls, 2);
    }
}
