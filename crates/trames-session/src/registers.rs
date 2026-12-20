// SPDX-License-Identifier: GPL-3.0-or-later
//! A single register bank follows a task. A running job can lend it back to
//! the original task for structural operations and relinquishes it on return.
//! An independent program has no parent execution state to clone.
use alloc::boxed::Box;
use core::ops::{Deref, DerefMut};
use trames_engine::ExecutionOptions;

pub(crate) enum Registers<C> {
    Local(Box<C>),
    Away,
    AwaitingImage(ExecutionOptions),
}

impl<C> From<C> for Registers<C> {
    fn from(cpu: C) -> Self {
        Self::Local(Box::new(cpu))
    }
}

impl<C> Registers<C> {
    pub(crate) fn take(&mut self) -> Self {
        assert!(matches!(self, Self::Local(_)), "registers already in use");
        core::mem::replace(self, Self::Away)
    }

    pub(crate) fn transfer_to(&mut self, destination: &mut Self) {
        assert!(
            matches!(destination, Self::Away),
            "register owner already present"
        );
        *destination = self.take();
    }

    pub(crate) fn into_cpu(self) -> C {
        let Self::Local(cpu) = self else {
            panic!("missing register owner")
        };
        *cpu
    }

    pub(crate) fn local(&self) -> Option<&C> {
        match self {
            Self::Local(cpu) => Some(cpu),
            _ => None,
        }
    }
}

impl<C: crate::profile::Cpu> Registers<C> {
    /// Exec observes architecture-specific inheritance only when replacing
    /// this task's own image. A fresh program uses the session's options.
    pub(crate) fn install_image(&mut self, mut image: C) {
        match self {
            Self::Local(current) => {
                image.inherit_exec(current);
                **current = image;
            }
            Self::AwaitingImage(options) => {
                image.set_execution_options(*options);
                *self = Self::from(image);
            }
            Self::Away => panic!("image replacement outside register ownership"),
        }
    }

    /// Called under task custody after the mm is quiescent. Dispatched
    /// owners clear their own reservation before releasing their view.
    pub(crate) fn clear_parked_reservation(&mut self) {
        if let Self::Local(cpu) = self {
            cpu.clear_exclusive();
        }
    }
}

impl<C> Deref for Registers<C> {
    type Target = C;

    #[inline]
    fn deref(&self) -> &C {
        self.local().expect("read outside register ownership")
    }
}

impl<C> DerefMut for Registers<C> {
    #[inline]
    fn deref_mut(&mut self) -> &mut C {
        let Self::Local(cpu) = self else {
            panic!("write outside register ownership")
        };
        cpu
    }
}
