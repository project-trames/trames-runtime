// SPDX-License-Identifier: GPL-3.0-or-later
use core::{cell::RefCell, ops::DerefMut};

/// Static interface for an existing critical section. This does not promise
/// that its body is safe to run with local preemption disabled.
pub trait Lock<T>: From<T> {
    fn guard(&self) -> impl DerefMut<Target = T>;
}

// Only for a local owner without concurrent access or reentrant borrowing.
impl<T> Lock<T> for RefCell<T> {
    fn guard(&self) -> impl DerefMut<Target = T> {
        self.borrow_mut()
    }
}

#[cfg(any(test, feature = "std-locks"))]
mod hosted {
    extern crate std;
    use super::*;
    impl<T> Lock<T> for std::sync::Mutex<T> {
        fn guard(&self) -> impl DerefMut<Target = T> {
            self.lock().unwrap()
        }
    }
    // On Apple, the standard mutex allocates on its first acquisition
    // (once per freshly created ticket). The inline lock is used only
    // exclusively, with the same poison handling and bucket order.
    #[cfg(target_vendor = "apple")]
    impl<T> Lock<T> for std::sync::RwLock<T> {
        fn guard(&self) -> impl DerefMut<Target = T> {
            self.write().unwrap()
        }
    }
}
