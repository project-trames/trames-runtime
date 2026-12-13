// SPDX-License-Identifier: GPL-3.0-or-later
/// A single registration lives inline. Additional registrations share a
/// flat buffer, so neither delivery nor cancellation recurses on the stack.
#[derive(Default)]
pub enum Batch<T> {
    #[default]
    Empty,
    One(T),
    Many(alloc::vec::Vec<T>),
}
impl<T> Batch<T> {
    pub fn append(&mut self, item: T) {
        match self {
            Self::Empty => *self = Self::One(item),
            Self::One(_) => {
                let Self::One(first) = core::mem::take(self) else {
                    unreachable!()
                };
                *self = Self::Many(alloc::vec![first, item]);
            }
            Self::Many(all) => all.push(item),
        }
    }
    pub fn take(&mut self) -> Option<Self> {
        match core::mem::take(self) {
            Self::Empty => None,
            batch => Some(batch),
        }
    }
    pub fn drain(self, mut apply: impl FnMut(T)) {
        match self {
            Self::Empty => (),
            Self::One(first) => apply(first),
            Self::Many(all) => all.into_iter().for_each(apply),
        }
    }
}

impl<T> core::ops::Deref for Batch<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        match self {
            Self::Empty => &[],
            Self::One(item) => core::slice::from_ref(item),
            Self::Many(items) => items,
        }
    }
}
