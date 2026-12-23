// SPDX-License-Identifier: GPL-3.0-or-later
//! Resource notifications, independent of the scheduler and descriptor tables.
use crate::prelude::*;
use crate::time::Instant;
use crate::wake::{Queue, Registry};
use crate::IoSignal;
#[cfg(test)]
use crate::IoWake;
use alloc::sync::Arc;
use alloc::sync::Weak;
#[cfg(feature = "hosted")]
use std::sync::Mutex;

/// One original resource continuation. Subscription precedes the ready check;
/// no host thread is retained while waiting for IO credits or writeback.
pub trait ResourceWait: Send + Sync {
    fn ready(&self) -> bool;
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription>;
    /// True only when every transition that can unblock this wait is
    /// published to its subscribers. This contract must remain true for
    /// the entire registration. A dynamic clock can have no deadline yet.
    /// Existing providers keep dynamic sampling unless they opt out.
    fn event_only(&self) -> bool {
        false
    }
    fn deadline(&self) -> Option<Instant> {
        None
    }
}
impl core::fmt::Debug for dyn ResourceWait + '_ {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        out.write_str("ResourceWait")
    }
}

/// A backend can preserve an internal resource wait through the resource I/O boundary without
/// encoding a guest errno. The accepted operation owns retry and byte progress.
#[derive(Clone)]
pub struct ResourcePending {
    pub wait: Arc<dyn ResourceWait>,
    pub progress: usize,
}
impl ResourcePending {
    pub fn io_error(wait: Arc<dyn ResourceWait>) -> crate::io::Error {
        crate::io::Error::other(Self { wait, progress: 0 })
    }
    pub fn from_io(error: &crate::io::Error) -> Option<Arc<dyn ResourceWait>> {
        Self::detail(error).map(|pending| pending.wait.clone())
    }
    pub fn detail(error: &crate::io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref::<Self>()
    }
    pub fn add_progress(error: crate::io::Error, bytes: usize) -> crate::io::Error {
        let Some(pending) = Self::detail(&error) else {
            return error;
        };
        let mut pending = pending.clone();
        pending.progress = pending.progress.saturating_add(bytes);
        crate::io::Error::other(pending)
    }
}
impl core::fmt::Debug for ResourcePending {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        out.debug_struct("ResourcePending")
            .field("ready", &self.wait.ready())
            .field("progress", &self.progress)
            .finish()
    }
}
impl core::fmt::Display for ResourcePending {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        out.write_str("original resource is pending")
    }
}
impl core::error::Error for ResourcePending {}

#[cfg(feature = "hosted")]
type Interests = crate::wake::Map<Mutex<crate::Listeners>>;
#[cfg(not(feature = "hosted"))]
type Interests = crate::wake::resident::Interests;

/// One original resource and one queue in either deployment. Retain the
/// exact owner until cancellation so a key cannot reach a different FIFO.
#[derive(Default)]
pub struct Readiness {
    queue: Queue<Interests>,
    driver: crate::Published<Weak<dyn ReadinessDriver>>,
}

/// External producers publish changes through the original queue. Hosted
/// adapters can also attach a native event source to the idle executor.
/// A weak reference avoids a cycle through the adapter's owned endpoint.
pub trait ReadinessDriver: Send + Sync {
    /// Refresh an actual external source during its consumer's read/poll.
    /// This is never a background timer or a periodic executor scan.
    fn refresh(&self) -> crate::io::Result<()> {
        Ok(())
    }
    fn external(&self) -> bool {
        true
    }
    fn notification_only(&self) -> bool {
        false
    }
    #[cfg(feature = "hosted")]
    fn attach(&self, events: Arc<crate::HostEvents>) -> crate::io::Result<()>;
}
#[cfg(feature = "hosted")]
/// A resource can acquire a native event source after a task already parked.
/// Publish changes through its Readiness; the existing executor rearms it.
pub trait HostSource: Send + Sync {
    fn revision(&self) -> u64;
    fn fd(&self) -> crate::io::Result<Option<crate::HostFd>>;
}
#[cfg(feature = "hosted")]
enum HostBinding {
    Registered(crate::HostSubscription),
    Direct(crate::HostFd, bool),
}
#[cfg(feature = "hosted")]
impl HostBinding {
    fn rearm(&self) -> crate::io::Result<()> {
        match self {
            Self::Registered(subscription) => subscription.rearm(),
            Self::Direct(..) => Ok(()),
        }
    }
    fn direct_interest(&self) -> crate::io::Result<Option<(crate::HostFd, bool)>> {
        match self {
            Self::Registered(_) => Ok(None),
            Self::Direct(fd, write) => fd.try_clone().map(|fd| Some((fd, *write))),
        }
    }
}
#[cfg(feature = "hosted")]
struct DynamicHost {
    source: Weak<dyn HostSource>,
    signal: Weak<IoSignal>,
    state: Mutex<DynamicState>,
}
enum DynamicSource {
    #[cfg(feature = "hosted")]
    Host(DynamicHost),
    Resource(Arc<dyn ResourceWait>),
}
#[cfg(feature = "hosted")]
#[derive(Default)]
struct DynamicState {
    revision: Option<u64>,
    host: Option<HostBinding>,
    external: bool,
}
#[cfg(feature = "hosted")]
impl DynamicHost {
    fn rearm(&self) -> crate::io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let Some(source) = self.source.upgrade() else {
            let previous = state.host.take();
            state.external = false;
            state.revision = None;
            drop(state);
            drop(previous);
            return Ok(());
        };
        let revision = source.revision();
        if state.revision != Some(revision) {
            let fd = source.fd()?;
            let external = fd.is_some();
            let signal = self.signal.upgrade();
            let events = signal
                .as_ref()
                .map_or(Ok(None), |signal| signal.host_events())?;
            let host = match (fd, events, signal.as_ref()) {
                (Some(fd), Some(events), Some(signal)) => Some(HostBinding::Registered(
                    events.subscribe(fd, false, signal)?,
                )),
                (Some(fd), _, _) => Some(HostBinding::Direct(fd, false)),
                _ => None,
            };
            let previous = core::mem::replace(&mut state.host, host);
            state.external = external;
            state.revision = Some(revision);
            drop(state);
            drop(previous);
            return Ok(());
        }
        state.host.as_ref().map_or(Ok(()), |host| host.rearm())
    }
}
pub struct IoSubscription {
    source: Option<Arc<Readiness>>,
    id: <Interests as Registry>::Key,
    #[cfg(feature = "hosted")]
    host: Option<HostBinding>,
    #[cfg(feature = "hosted")]
    host_error: Option<Arc<crate::io::Error>>,
    #[cfg(feature = "hosted")]
    external: bool,
    completion: bool,
    dynamic: Option<Box<DynamicSource>>,
    retained_signal: Option<Arc<IoSignal>>,
}
impl Readiness {
    pub fn set_driver(&self, driver: Weak<dyn ReadinessDriver>) {
        if let Some(current) = self.driver.get() {
            assert!(current.ptr_eq(&driver), "one native driver per resource");
            return;
        }
        if let Err(driver) = self.driver.set(driver) {
            assert!(
                self.driver.get().unwrap().ptr_eq(&driver),
                "one native driver per resource"
            );
        }
    }
}
impl Readiness {
    /// A snapshot of active registrations. Use under the resource lock to
    /// choose who drives progress. Never use it to skip an atomic wake.
    pub fn observed(&self) -> bool {
        self.queue.observed()
    }
    pub fn subscribe(self: &Arc<Self>, signal: &Arc<IoSignal>) -> IoSubscription {
        let id = self.queue.subscribe(signal);
        #[cfg(feature = "hosted")]
        let driver = self.driver.get().and_then(Weak::upgrade);
        #[cfg(feature = "hosted")]
        let host_error = driver
            .as_ref()
            .filter(|d| d.external())
            .and_then(|driver| match signal.host_events() {
                Ok(Some(events)) => driver.attach(events).err(),
                Ok(None) => None,
                Err(error) => Some(error),
            })
            .map(Arc::new);
        IoSubscription {
            source: Some(self.clone()),
            id,
            #[cfg(feature = "hosted")]
            host: None,
            #[cfg(feature = "hosted")]
            host_error,
            #[cfg(feature = "hosted")]
            external: false,
            completion: false,
            dynamic: None,
            retained_signal: None,
        }
    }
    /// A completion is terminal. Keep the forwarding target and its weak
    /// registration together until the original operation is retired.
    pub fn on_completion(
        self: &Arc<Self>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Box<dyn Send + Sync> {
        struct Forward(Arc<dyn Fn() + Send + Sync>);
        impl crate::IoWake for Forward {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                (self.0)();
            }
        }
        let target: Arc<dyn crate::IoWake> = Arc::new(Forward(wake));
        let signal = IoSignal::new(0, Arc::downgrade(&target));
        Box::new((self.subscribe(&signal).retain_signal(signal), target))
    }

    pub fn subscribe_mutex(self: &Arc<Self>, signal: &Arc<IoSignal>) -> IoSubscription {
        let subscription = self.subscribe(signal);
        self.queue.before_mutex_retry();
        subscription
    }
    pub fn notify_mutex_unlock(&self) {
        self.queue.notify_mutex_unlock()
    }
    pub fn notify_atomic(&self) {
        self.queue.notify_atomic()
    }
    pub fn notify_atomic_except(&self, excluded: &Arc<IoSignal>) {
        self.queue.notify_atomic_except(excluded)
    }
    pub fn notify_locked(&self) {
        self.queue.notify_locked()
    }
}
impl IoSubscription {
    /// Cold resource waits keep their current deadline on the existing interest.
    /// Ordinary readiness subscriptions keep the same inline representation.
    pub fn with_resource_wait(mut self, wait: Arc<dyn ResourceWait>) -> Self {
        #[cfg(feature = "hosted")]
        assert!(self.host.is_none());
        assert!(self.dynamic.is_none());
        self.dynamic = Some(Box::new(DynamicSource::Resource(wait)));
        self
    }
    pub fn resource_wait(&self) -> Option<&Arc<dyn ResourceWait>> {
        match self.dynamic.as_deref() {
            Some(DynamicSource::Resource(wait)) => Some(wait),
            _ => None,
        }
    }
    /// The subscription always retains its original resource, including
    /// event-only owners. Only genuine clocks are indexed by the executor.
    pub fn timer_source(&self) -> Option<&Arc<dyn ResourceWait>> {
        self.resource_wait().filter(|wait| !wait.event_only())
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.timer_source().and_then(|wait| wait.deadline())
    }
    pub fn retain_signal(mut self, signal: Arc<IoSignal>) -> Self {
        self.retained_signal = Some(signal);
        self
    }
}
#[cfg(feature = "hosted")]
impl IoSubscription {
    /// Register a native event queue directly, without inventing a guest
    /// readiness resource or a shared listener lock. The queue owns no watched
    /// socket; closing the guest socket is independent of this subscription.
    /// Registration failures retain their original host cause for the executor.
    pub fn native(fd: crate::io::Result<crate::HostFd>, signal: &Arc<IoSignal>) -> Self {
        Self::native_direction(fd, false, signal)
    }
    pub fn native_direction(
        fd: crate::io::Result<crate::HostFd>,
        write: bool,
        signal: &Arc<IoSignal>,
    ) -> Self {
        let mut subscription = Self {
            source: None,
            id: 0,
            host: None,
            host_error: None,
            external: true,
            completion: false,
            dynamic: None,
            retained_signal: None,
        };
        match fd {
            Ok(fd) => subscription.attach_host(fd, write, signal),
            Err(error) => {
                subscription.host_error = Some(Arc::new(error));
                subscription
            }
        }
    }
    /// Attach to the caller's existing poller, or retain the original native
    /// descriptor for a caller-driven wait. Absence of a hub is not absence of
    /// the native event source; backend failure retains its original cause.
    pub fn with_host(self, fd: impl Into<crate::HostFd>, signal: &Arc<IoSignal>) -> Self {
        self.attach_host(fd.into(), false, signal)
    }
    fn attach_host(mut self, fd: crate::HostFd, write: bool, signal: &Arc<IoSignal>) -> Self {
        self.external = true;
        let result = signal.host_events().and_then(|events| match events {
            Some(events) => events
                .subscribe(fd, write, signal)
                .map(HostBinding::Registered),
            None => Ok(HostBinding::Direct(fd, write)),
        });
        match result {
            Ok(host) => self.host = Some(host),
            Err(error) => {
                self.host_error.get_or_insert_with(|| Arc::new(error));
            }
        }
        self
    }
    /// Original descriptors for an embedding's existing direct wait loop.
    /// Hub-backed registrations need no duplicate or second native poller.
    pub fn direct_wait_interest(&self) -> crate::io::Result<Option<(crate::HostFd, bool)>> {
        if let Some(DynamicSource::Host(dynamic)) = self.dynamic.as_deref() {
            return dynamic
                .state
                .lock()
                .unwrap()
                .host
                .as_ref()
                .map_or(Ok(None), HostBinding::direct_interest);
        }
        self.host
            .as_ref()
            .map_or(Ok(None), HostBinding::direct_interest)
    }
    pub fn with_host_source(
        mut self,
        source: Weak<dyn HostSource>,
        signal: &Arc<IoSignal>,
    ) -> Self {
        let dynamic = DynamicHost {
            source,
            signal: Arc::downgrade(signal),
            state: Mutex::default(),
        };
        if let Err(error) = dynamic.rearm() {
            self.host_error.get_or_insert_with(|| Arc::new(error));
        }
        self.dynamic = Some(Box::new(DynamicSource::Host(dynamic)));
        self
    }
}
impl IoSubscription {
    /// An accepted device request can complete with all tasks asleep.
    /// The original queue delivers its notification without a pollable fd.
    pub fn with_external_completion(mut self) -> Self {
        self.completion = true;
        self
    }
    pub fn notification_external(&self) -> bool {
        if self.completion {
            return true;
        }
        self.source
            .as_ref()
            .and_then(|s| s.driver.get())
            .and_then(Weak::upgrade)
            .is_some_and(|d| d.notification_only() && d.external())
    }
    pub fn external(&self) -> bool {
        if self.completion {
            return true;
        }
        if self
            .source
            .as_ref()
            .and_then(|s| s.driver.get())
            .and_then(Weak::upgrade)
            .is_some_and(|d| d.external())
        {
            return true;
        }
        #[cfg(not(feature = "hosted"))]
        {
            false
        }
        #[cfg(feature = "hosted")]
        match self.dynamic.as_deref() {
            Some(DynamicSource::Host(dynamic)) => dynamic.state.lock().unwrap().external,
            _ => self.external,
        }
    }
    #[cfg(feature = "hosted")]
    pub fn rearm_host(&self) -> crate::io::Result<()> {
        if let Some(error) = &self.host_error {
            return Err(error.raw_os_error().map_or_else(
                || crate::io::Error::new(error.kind(), error.clone()),
                crate::io::Error::from_raw_os_error,
            ));
        }
        if let Some(DynamicSource::Host(dynamic)) = self.dynamic.as_deref() {
            return dynamic.rearm();
        }
        self.host.as_ref().map_or(Ok(()), |host| host.rearm())
    }
}
impl Drop for IoSubscription {
    fn drop(&mut self) {
        let Some(source) = &self.source else { return };
        source.queue.unsubscribe_ref(&self.id);
    }
}

#[cfg(all(test, feature = "hosted"))]
mod tests {
    use super::*;
    #[test]
    fn hubless_native_interests_preserve_direction_and_drive_the_original_signal() {
        use trames_platform::fd::AsFd;
        struct Caller;
        impl IoWake for Caller {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let target: Arc<dyn IoWake> = Arc::new(Caller);
        for write in [false, true] {
            let signal = IoSignal::new(7, Arc::downgrade(&target));
            let (socket, mut peer) = trames_platform::unix_net::UnixStream::pair().unwrap();
            let subscription = IoSubscription::native_direction(
                socket.as_fd().try_clone_to_owned().map(Into::into),
                write,
                &signal,
            );
            subscription.rearm_host().unwrap();
            let (fd, direction) = subscription.direct_wait_interest().unwrap().unwrap();
            assert_eq!(direction, write);
            let events = crate::HostEvents::new().unwrap();
            let registration = events.subscribe(fd, direction, &signal).unwrap();
            if !write {
                use crate::io::Write;
                peer.write_all(b"r").unwrap();
            }
            events
                .wait(Some(
                    crate::time::Instant::now() + core::time::Duration::from_secs(2),
                ))
                .unwrap();
            assert!(signal.ready());
            drop(registration);
        }
    }
    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            panic!("removed listener");
        }
    }
    #[test]
    fn dropped_subscriptions_release_registry_entries_and_disable_notification() {
        let source = Arc::new(Readiness::default());
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let signal = IoSignal::new(7, Arc::downgrade(&target));
        for _ in 0..1024 {
            drop(source.subscribe(&signal));
        }
        assert!(source.queue.is_empty());
        source.notify_atomic();
        assert!(!signal.ready());
    }
    struct Failed;
    impl IoWake for Failed {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
        fn host_events(&self) -> crate::io::Result<Option<Arc<crate::HostEvents>>> {
            Err(crate::io::Error::new(
                crate::io::ErrorKind::PermissionDenied,
                "original backend creation failure",
            ))
        }
    }
    struct Events(Arc<crate::HostEvents>);
    impl IoWake for Events {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
        fn host_events(&self) -> crate::io::Result<Option<Arc<crate::HostEvents>>> {
            Ok(Some(self.0.clone()))
        }
    }
    #[test]
    fn native_subscriptions_distinguish_missing_backend_from_original_host_errors() {
        let missing: Arc<dyn IoWake> = Arc::new(Target);
        let failed: Arc<dyn IoWake> = Arc::new(Failed);
        for (target, failure) in [(missing, false), (failed, true)] {
            let signal = IoSignal::new(1, Arc::downgrade(&target));
            let result = signal.subscribe_host(
                || panic!("capability selection precedes fd acquisition"),
                false,
            );
            if failure {
                let error = result.err().unwrap();
                assert_eq!(error.kind(), crate::io::ErrorKind::PermissionDenied);
                assert!(error
                    .to_string()
                    .contains("original backend creation failure"));
                let (socket, _) = trames_platform::unix_net::UnixStream::pair().unwrap();
                use trames_platform::fd::AsFd;
                let subscription = IoSubscription::native(
                    socket.as_fd().try_clone_to_owned().map(Into::into),
                    &signal,
                );
                let error = subscription.rearm_host().unwrap_err();
                assert_eq!(error.kind(), crate::io::ErrorKind::PermissionDenied);
                assert!(error
                    .to_string()
                    .contains("original backend creation failure"));
            } else {
                assert!(result.unwrap().is_none());
            }
        }
        let target: Arc<dyn IoWake> = Arc::new(Events(crate::HostEvents::new().unwrap()));
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let error = signal
            .subscribe_host(
                || {
                    Err(crate::io::Error::new(
                        crate::io::ErrorKind::OutOfMemory,
                        "original duplicate failure",
                    ))
                },
                false,
            )
            .err()
            .unwrap();
        assert_eq!(error.kind(), crate::io::ErrorKind::OutOfMemory);
        assert!(error.to_string().contains("original duplicate failure"));
        let subscription =
            IoSubscription::native(Err(crate::io::Error::from_raw_os_error(24)), &signal);
        for _ in 0..2 {
            assert_eq!(
                subscription.rearm_host().unwrap_err().raw_os_error(),
                Some(24)
            );
        }
    }
    #[test]
    fn driver_attach_and_dynamic_source_failures_keep_their_original_error() {
        struct Driver;
        impl ReadinessDriver for Driver {
            fn attach(&self, _: Arc<crate::HostEvents>) -> crate::io::Result<()> {
                Err(crate::io::Error::new(
                    crate::io::ErrorKind::BrokenPipe,
                    "original attach failure",
                ))
            }
        }
        struct Dynamic;
        impl HostSource for Dynamic {
            fn revision(&self) -> u64 {
                1
            }
            fn fd(&self) -> crate::io::Result<Option<crate::HostFd>> {
                Err(crate::io::Error::new(
                    crate::io::ErrorKind::ConnectionAborted,
                    "original dynamic source failure",
                ))
            }
        }
        let target: Arc<dyn IoWake> = Arc::new(Events(crate::HostEvents::new().unwrap()));
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let driver: Arc<dyn ReadinessDriver> = Arc::new(Driver);
        let source = Arc::new(Readiness::default());
        source.set_driver(Arc::downgrade(&driver));
        let subscription = source.subscribe(&signal);
        let error = subscription.rearm_host().unwrap_err();
        assert_eq!(error.kind(), crate::io::ErrorKind::BrokenPipe);
        assert!(error.to_string().contains("original attach failure"));
        drop(subscription);
        assert!(source.queue.is_empty());
        let dynamic: Arc<dyn HostSource> = Arc::new(Dynamic);
        let source = Arc::new(Readiness::default());
        let subscription = source
            .subscribe(&signal)
            .with_host_source(Arc::downgrade(&dynamic), &signal);
        let error = subscription.rearm_host().unwrap_err();
        assert_eq!(error.kind(), crate::io::ErrorKind::ConnectionAborted);
        assert!(error
            .to_string()
            .contains("original dynamic source failure"));
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;
    extern crate std;
    use core::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    type Queue = Readiness;
    struct Resource {
        queue: Arc<Queue>,
        deadline: Instant,
    }
    impl ResourceWait for Resource {
        fn ready(&self) -> bool {
            false
        }
        fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
            vec![self.queue.subscribe(signal)]
        }
        fn deadline(&self) -> Option<Instant> {
            Some(self.deadline)
        }
    }
    #[cfg(not(feature = "hosted"))]
    #[unsafe(no_mangle)]
    fn trames_guest_clock(_wall: bool) -> Duration {
        Duration::from_secs(17)
    }

    struct Task(AtomicUsize);
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn terminal_callbacks_are_one_shot_reentrant_and_cancelled_with_their_owner() {
        let queue = Arc::<Queue>::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let source = Arc::downgrade(&queue);
        let registration = queue.on_completion(Arc::new(move || {
            seen.fetch_add(1, Ordering::Relaxed);
            source.upgrade().unwrap().notify_atomic();
        }));
        let cancelled = queue.on_completion(Arc::new(|| panic!("retired completion")));
        drop(cancelled);
        queue.notify_atomic();
        queue.notify_atomic();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        drop(registration);
        assert_eq!(Arc::strong_count(&calls), 1);
        assert_eq!(Arc::strong_count(&queue), 1);
    }

    #[test]
    fn progress_deadline_and_cancellation_follow_the_original_resource() {
        let queue = Arc::<Queue>::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let original: Arc<dyn ResourceWait> = Arc::new(Resource {
            queue: queue.clone(),
            deadline,
        });
        let error = ResourcePending::io_error(original.clone());
        let error = ResourcePending::add_progress(error, 32);
        let error = ResourcePending::add_progress(error, 64);
        let detail = ResourcePending::detail(&error).unwrap();
        assert_eq!(detail.progress, 96);
        let wait = ResourcePending::from_io(&error).unwrap();
        assert!(Arc::ptr_eq(&wait, &original));
        let task = Arc::new(Task(AtomicUsize::new(0)));
        let target: Arc<dyn IoWake> = task.clone();
        let signal = IoSignal::new(2, Arc::downgrade(&target));
        let interest = wait
            .subscribe(&signal)
            .pop()
            .unwrap()
            .with_resource_wait(wait)
            .retain_signal(signal.clone());
        drop(original);
        drop(error);
        assert_eq!(interest.deadline(), Some(deadline));
        queue.notify_atomic();
        assert_eq!(task.0.load(Ordering::Relaxed), 1);
        signal.reset();
        drop(interest);
        assert!(queue.queue.is_empty());
        queue.notify_atomic();
        assert!(!signal.ready());
        let raw = crate::io::Error::from_raw_os_error(11);
        let raw = ResourcePending::add_progress(raw, 17);
        assert_eq!(raw.raw_os_error(), Some(11));
        assert!(ResourcePending::detail(&raw).is_none());
    }

    #[test]
    fn original_queue_preserves_exclusive_order_across_cancellation_and_reentry() {
        let queue = Arc::new(Readiness::default());
        let target: Arc<dyn IoWake> = Arc::new(Task(AtomicUsize::new(0)));
        let [a, b, ordinary] = [1, 2, 3].map(|pid| IoSignal::new(pid, Arc::downgrade(&target)));
        let owner = queue.clone();
        let child = ordinary.clone();
        let first = IoSignal::exclusive(&a, 101, move || {
            drop(owner.subscribe(&child));
            true
        });
        let second = IoSignal::exclusive(&b, 101, || true);
        let old = queue.subscribe_mutex(&first);
        let next = queue.subscribe(&second);
        let both = queue.subscribe(&ordinary);
        queue.notify_mutex_unlock();
        assert!(a.ready() && !b.ready() && ordinary.ready());
        ordinary.reset();
        queue.notify_atomic_except(&ordinary);
        assert!(b.ready() && !ordinary.ready());
        drop(old);
        a.reset();
        b.reset();
        queue.notify_locked();
        assert!(!a.ready() && b.ready() && ordinary.ready());
        drop((next, both));
        assert!(queue.queue.is_empty());
    }

    #[test]
    fn concurrent_subscription_churn_never_loses_a_stable_listener() {
        let queue = Arc::new(Readiness::default());
        let target: Arc<dyn IoWake> = Arc::new(Task(AtomicUsize::new(0)));
        let transient = IoSignal::new(1, Arc::downgrade(&target));
        let stable = IoSignal::new(2, Arc::downgrade(&target));
        let start = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut current = queue.subscribe(&transient);
                    start.wait();
                    for _ in 0..2048 {
                        let next = queue.subscribe(&transient);
                        drop(current);
                        current = next;
                    }
                });
            }
            start.wait();
            let _keep = queue.subscribe(&stable);
            for _ in 0..2048 {
                stable.reset();
                queue.notify_atomic();
                assert!(stable.ready());
            }
        });
        assert!(queue.queue.is_empty());
        stable.reset();
        queue.notify_atomic();
        assert!(!stable.ready());
    }

    #[test]
    fn large_registration_set_unlinks_out_of_order_and_releases_dead_signals() {
        let queue = Arc::new(Readiness::default());
        let target: Arc<dyn IoWake> = Arc::new(Task(AtomicUsize::new(0)));
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let registrations = (0..8193)
            .map(|_| queue.subscribe(&signal))
            .collect::<Vec<_>>();
        assert_eq!(Arc::weak_count(&signal), registrations.len());
        let (odd, even): (Vec<_>, Vec<_>) = registrations
            .into_iter()
            .enumerate()
            .partition(|(i, _)| i % 2 != 0);
        drop(odd);
        assert_eq!(Arc::weak_count(&signal), even.len());
        queue.notify_atomic();
        assert!(signal.ready());
        drop(signal);
        queue.notify_atomic();
        drop(even);
        assert!(queue.queue.is_empty());
    }
}
