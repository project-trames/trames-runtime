// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed internal waits cross legacy errno helpers only within one request.
use crate::Errno;
use alloc::{rc::Rc, sync::Arc};
use core::{cell::RefCell, marker::PhantomData};
use trames_memory::{MemoryError, PageWait};
use trames_shared::io;
use trames_shared::prelude::*;

/// The accepted caller's wait owns cold resource progress. The resource keeps
/// only a Weak lookup; cancellation drops unpublished bytes with the last wait.
pub(super) fn holding<T: Send + Sync + 'static>(
    wait: Arc<PageWait>,
    owner: Arc<T>,
) -> Arc<PageWait> {
    struct Held<T> {
        wait: Arc<PageWait>,
        _owner: Arc<T>,
    }
    impl<T: Send + Sync> trames_shared::ResourceWait for Held<T> {
        fn event_only(&self) -> bool {
            self.wait.event_only()
        }
        fn ready(&self) -> bool {
            self.wait.ready()
        }
        fn subscribe(
            &self,
            signal: &Arc<trames_shared::IoSignal>,
        ) -> Vec<trames_shared::IoSubscription> {
            self.wait.subscribe(signal)
        }
        fn deadline(&self) -> Option<trames_shared::time::Instant> {
            self.wait.deadline()
        }
    }
    PageWait::resource(Arc::new(Held {
        wait,
        _owner: owner,
    }))
}

impl crate::operation::Gate {
    /// Synchronous VFS adapters use this only before their first effect.
    /// Executor callers keep their captured operation and subscribe directly.
    pub(crate) fn for_caller(self: &Arc<Self>) -> crate::Result<crate::operation::Permit> {
        #[cfg(not(target_os = "none"))]
        {
            Ok(self.enter_blocking())
        }
        #[cfg(target_os = "none")]
        {
            self.try_enter().ok_or_else(|| self.pending())
        }
    }
    pub(crate) fn pending(self: &Arc<Self>) -> Errno {
        memory_error(trames_memory::PageWait::resource(self.clone()).fault(0))
    }
}
impl crate::operation::Exclusive {
    /// IO can suspend before its first effect. Direct Hosted embedders
    /// without a request frame still need synchronous ownership.
    pub(crate) fn for_request(
        &self,
    ) -> core::result::Result<crate::operation::Claim<'_>, Arc<crate::operation::Gate>> {
        if let Some(owner) = self.try_enter() {
            return Ok(owner);
        }
        #[cfg(not(target_os = "none"))]
        if CURRENT.with(|current| current.borrow().is_none()) {
            return Ok(self.enter_blocking());
        }
        self.enter()
    }

    pub(crate) fn for_caller(&self) -> crate::Result<crate::operation::Claim<'_>> {
        #[cfg(not(target_os = "none"))]
        {
            Ok(self.enter_blocking())
        }
        #[cfg(target_os = "none")]
        {
            self.enter().map_err(|gate| gate.pending())
        }
    }
}
/// Byte guards are preemptible. Only a failed admission can be retained by
/// the executor, and callers must unwind all earlier loans before yielding.
pub(crate) struct Data<T>(trames_shared::sync::RwLock<T>);
use trames_shared::sync::{RwLockReadGuard, RwLockWriteGuard};
impl<T> Data<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(trames_shared::sync::RwLock::new(value))
    }
    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.0.get_mut().unwrap()
    }
    pub(crate) fn admit_write(
        &self,
    ) -> Result<RwLockWriteGuard<'_, T>, Arc<dyn trames_shared::ResourceWait>> {
        #[cfg(target_os = "none")]
        {
            self.0.write_or_wait()
        }
        #[cfg(not(target_os = "none"))]
        {
            Ok(self.0.write().unwrap())
        }
    }
    pub(crate) fn write(&self) -> crate::Result<RwLockWriteGuard<'_, T>> {
        self.admit_write().map_err(blocked)
    }
    pub(crate) fn read(&self) -> crate::Result<RwLockReadGuard<'_, T>> {
        #[cfg(target_os = "none")]
        {
            self.0.read_or_wait().map_err(blocked)
        }
        #[cfg(not(target_os = "none"))]
        {
            Ok(self.0.read().unwrap())
        }
    }
    pub(crate) fn try_read(&self) -> Option<RwLockReadGuard<'_, T>> {
        match self.0.try_read() {
            Ok(guard) => Some(guard),
            #[cfg(not(target_os = "none"))]
            Err(std::sync::TryLockError::Poisoned(error)) => panic!("{error}"),
            Err(_) => None,
        }
    }
    pub(crate) fn try_write(&self) -> Option<RwLockWriteGuard<'_, T>> {
        match self.0.try_write() {
            Ok(guard) => Some(guard),
            #[cfg(not(target_os = "none"))]
            Err(std::sync::TryLockError::Poisoned(error)) => panic!("{error}"),
            Err(_) => None,
        }
    }
}
/// A task can leave before the first effect. Synchronous metadata and
/// destruction (including committing an existing prefix) keep the original
/// ownership until they finish. The successful fast path never consults TLS.
pub(super) fn data<T: Send + 'static>(
    owner: &trames_shared::Custody<T>,
) -> crate::Result<trames_shared::CustodyWrite<'_, T>> {
    if let Some(data) = owner.try_borrow_mut() {
        return Ok(data);
    }
    if can_suspend() {
        return Err(blocked(owner.availability()));
    }
    Ok(owner.borrow_mut_control())
}

/// Keep an internal admission miss distinct from a Linux EAGAIN, including
/// for nonblocking descriptors. A successfully transferred prefix always
/// wins. The original byte operation (and its cursor) stays with the task.
pub fn byte_attempt(
    run: impl FnOnce() -> Option<crate::Result<u64>>,
) -> core::result::Result<Option<crate::Result<u64>>, Arc<PageWait>> {
    resource_attempt(|| run().transpose()).map(Result::transpose)
}

/// Keep the original wait when admission failed before an operation committed.
/// A real EAGAIN without a registered wait stays a Linux error.
pub fn resource_attempt<T>(
    run: impl FnOnce() -> crate::Result<T>,
) -> core::result::Result<crate::Result<T>, Arc<PageWait>> {
    let scope = Scope::enter();
    let result = run();
    if let Some(wait) = scope.finish() {
        if matches!(result, Err(Errno(11))) {
            return Err(wait.wait);
        }
    }
    Ok(result)
}

pub(super) fn blocked(wait: Arc<dyn trames_shared::ResourceWait>) -> Errno {
    memory_error(PageWait::resource(wait).fault(0))
}

pub(super) struct Pending {
    pub wait: Arc<PageWait>,
    pub progress: usize,
    pub disk_read: bool,
}

/// Only issued page reads have this property. Admission, quota and
/// resource ownership waits can still return a prefix on a caught signal.
#[cfg(any(target_os = "none", test))]
pub(super) fn disk_read(wait: Arc<dyn trames_shared::ResourceWait>) -> Errno {
    remember(Pending {
        wait: PageWait::resource(wait),
        progress: 0,
        disk_read: true,
    })
}
struct Frame {
    pending: Option<Pending>,
}
trames_shared::thread_local! { static CURRENT: RefCell<Option<Frame>> = const { RefCell::new(None) }; }
pub(super) struct Scope {
    previous: Option<Frame>,
    _thread: PhantomData<Rc<()>>,
}
impl Scope {
    pub fn enter() -> Self {
        Self {
            previous: CURRENT.with(|current| current.replace(Some(Frame { pending: None }))),
            _thread: PhantomData,
        }
    }
    pub fn finish(self) -> Option<Pending> {
        CURRENT
            .with(|current| current.borrow_mut().take())
            .and_then(|frame| frame.pending)
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        let retired = CURRENT.with(|current| current.replace(self.previous.take()));
        drop(retired);
    }
}
pub(super) fn can_suspend() -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|frame| frame.pending.is_none())
    })
}
pub(super) fn waiting() -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|frame| frame.pending.is_some())
    })
}
fn remember(pending: Pending) -> Errno {
    let mut pending = Some(pending);
    CURRENT.with(|current| {
        if let Some(frame) = &mut *current.borrow_mut() {
            if frame.pending.is_none() {
                frame.pending = pending.take();
            }
        }
    });
    drop(pending);
    Errno(11)
}
pub(super) fn host_errno(e: io::Error) -> Errno {
    if let Some(error) = e.get_ref().and_then(|cause| cause.downcast_ref::<Errno>()) {
        return *error;
    }
    if let Some(error) = host_error(&e) {
        return error;
    }
    // These Unix descriptor exhaustion codes are shared by Linux and Darwin.
    // ErrorKind does not classify them, so otherwise they become a misleading EIO.
    #[cfg(unix)]
    if let Some(code @ (23 | 24)) = e.raw_os_error() {
        return Errno(code as u32);
    }
    Errno(match e.kind() {
        io::ErrorKind::NotFound => 2,
        io::ErrorKind::Interrupted => 4,
        io::ErrorKind::PermissionDenied => 13,
        io::ErrorKind::AlreadyExists => 17,
        io::ErrorKind::InvalidInput => 22,
        io::ErrorKind::StorageFull => 28,
        io::ErrorKind::FileTooLarge => 27,
        io::ErrorKind::OutOfMemory => 12,
        _ => 5,
    })
}
pub(super) fn host_error(error: &trames_shared::io::Error) -> Option<Errno> {
    let pending = trames_shared::ResourcePending::detail(error)?;
    Some(remember(Pending {
        wait: PageWait::resource(pending.wait.clone()),
        progress: pending.progress,
        disk_read: false,
    }))
}
pub(super) fn memory_error(error: MemoryError) -> Errno {
    match error {
        MemoryError::Pending(fault) => remember(Pending {
            wait: fault.wait,
            disk_read: false,
            progress: 0,
        }),
        MemoryError::BackingIo(code) => Errno(code),
        _ => Errno(12),
    }
}
/// Publish a backend's committed prefix through the original metadata and
/// position code. The enclosing request still owns the typed continuation;
/// this count does not mean the accepted syscall has finished.
pub(super) fn write_result(result: trames_shared::io::Result<usize>) -> crate::Result<usize> {
    result.map_or_else(
        |error| {
            let progress = trames_shared::ResourcePending::detail(&error)
                .map_or(0, |pending| pending.progress);
            let error = host_errno(error);
            if progress != 0 {
                Ok(progress)
            } else {
                Err(error)
            }
        },
        Ok,
    )
}
pub(super) fn memory_result<T>(
    pending: Option<Pending>,
    result: crate::Result<T>,
) -> Result<T, MemoryError> {
    if let Some(pending) = pending {
        Err(pending.wait.fault(0))
    } else {
        result.map_err(|error| {
            if error.0 == 12 {
                MemoryError::Limit
            } else {
                MemoryError::BackingIo(error.0)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn byte_owner_unlock_latches_only_the_registered_task_and_never_invents_eagain() {
        use trames_shared::{Custody, IoSignal, IoWake};
        struct Wake;
        impl IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        let owner = Custody::new(17u64);
        let guard = owner.borrow_mut_control();
        let contender = owner.clone();
        let wait = std::thread::spawn(move || {
            byte_attempt(|| Some(data(&contender).map(|v| *v))).unwrap_err()
        })
        .join()
        .unwrap();
        assert!(!wait.ready());
        let stale = IoSignal::new(11, Arc::downgrade(&wake));
        drop(wait.subscribe(&stale));
        let active = IoSignal::new(12, Arc::downgrade(&wake));
        let _live = wait.subscribe(&active);
        assert!(!active.ready());
        drop(guard);
        assert!(wait.ready() && active.ready() && !stale.ready());
        // Release before the subscription is caught by the post-bind recheck.
        let late = IoSignal::new(13, Arc::downgrade(&wake));
        let _after = wait.subscribe(&late);
        if wait.ready() {
            late.notify();
        }
        assert!(late.ready());
        assert_eq!(
            byte_attempt(|| Some(data(&owner).map(|v| *v))).ok(),
            Some(Some(Ok(17)))
        );
        assert_eq!(
            byte_attempt(|| Some(Err(Errno(11)))).ok(),
            Some(Some(Err(Errno(11))))
        );
        let _guard = owner.borrow_mut_control();
        assert_eq!(
            byte_attempt(|| {
                let _ = data(&owner);
                Some(Ok(7))
            })
            .ok(),
            Some(Some(Ok(7)))
        );
        assert!(Scope::enter().finish().is_none());
    }
    #[test]
    fn nested_requests_keep_their_original_waits_and_cancel_without_a_stale_slot() {
        let first = Arc::new(PageWait::default());
        let second = Arc::new(PageWait::default());
        let outer = Scope::enter();
        assert_eq!(memory_error(first.fault(7)), Errno(11));
        let inner = Scope::enter();
        assert_eq!(memory_error(second.fault(9)), Errno(11));
        assert!(Arc::ptr_eq(&inner.finish().unwrap().wait, &second));
        let pending = outer.finish().unwrap();
        assert!(Arc::ptr_eq(&pending.wait, &first));
        assert!(matches!(
            memory_result::<()>(Some(pending), Err(Errno(11))),
            Err(MemoryError::Pending(_))
        ));
        {
            let _cancelled = Scope::enter();
            memory_error(second.fault(11));
        }
        assert!(Scope::enter().finish().is_none());
    }
    #[test]
    fn io_progress_survives_the_errno_boundary_only_as_an_owned_typed_wait() {
        let wait = Arc::new(PageWait::default());
        let original = trames_shared::ResourcePending::io_error(wait.clone());
        let original = trames_shared::ResourcePending::add_progress(original, 19);
        let scope = Scope::enter();
        assert_eq!(host_errno(original), Errno(11));
        let pending = scope.finish().unwrap();
        assert_eq!(pending.progress, 19);
        assert!(!pending.wait.ready());
        wait.finish();
        assert!(pending.wait.ready());
        let scope = Scope::enter();
        let error = trames_shared::ResourcePending::add_progress(
            trames_shared::ResourcePending::io_error(wait.clone()),
            7,
        );
        assert_eq!(write_result(Err(error)), Ok(7));
        assert_eq!(scope.finish().unwrap().progress, 7);
        let scope = Scope::enter();
        assert_eq!(
            host_errno(trames_shared::io::Error::from_raw_os_error(11)),
            Errno(5)
        );
        assert!(
            scope.finish().is_none(),
            "an equal numeric errno is not a resource continuation"
        );
    }
}
