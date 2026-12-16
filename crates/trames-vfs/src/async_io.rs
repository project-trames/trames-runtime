// SPDX-License-Identifier: GPL-3.0-or-later
//! FASYNC state belongs to an OFD, not its numeric descriptor or a coordinator.
use super::*;
use alloc::sync::Weak;
use trames_shared::state::Slot;

pub trait AsyncOwner: Send + Sync {
    fn identity(&self) -> (u32, u32);
    fn signal(&self, signal: u32, fd: u32, band: u32);
}
pub trait AsyncOwners {
    fn resolve(&self, kind: u32, pid: u32) -> Result<Arc<dyn AsyncOwner>>;
    fn visible(&self, pid: u32) -> u32;
}
/// One accepted temporary task mask. Logical completion releases it once;
/// retained snapshots cannot later restore a mask belonging to a newer call.
pub trait TemporaryMask: Send + Sync {
    /// Pending state belongs to the same task whose mask this lease changed.
    fn signal_pending(&self) -> bool;
    fn finish(&self);
    /// Signal entry saves the original mask in its frame; a return without a
    /// handler restores it at the task's next actual user boundary instead.
    fn interrupted(&self) {
        self.finish();
    }
}
pub trait TaskSignal: Send + Sync {
    fn temporary_mask(self: Arc<Self>, _mask: u64) -> Option<Arc<dyn TemporaryMask>> {
        None
    }
    fn raise(&self, signal: u32);
    fn cpu_elapsed(&self) -> core::time::Duration {
        core::time::Duration::ZERO
    }
    /// An accepted process-wide kill retains the original process incarnation,
    /// even if the particular member captured by the resource has retired.
    fn terminate_process(&self) {
        self.raise(9);
    }

    /// The original resource's scheduling state changed; consumers read its
    /// level state after this wake. No stale state value is sent in a message.
    fn scheduling_changed(&self) {}
    /// Actual execution and accepted kernel work have relinquished this task.
    fn quiescent(&self) -> bool {
        true
    }
}
#[derive(Default)]
pub(super) struct AsyncState {
    settings: Slot<Settings>,
}
#[derive(Default)]
struct Settings {
    owner: Option<Arc<dyn AsyncOwner>>,
    kind: u32,
    signal: u32,
}
pub(super) struct Observer {
    status: Weak<fd_status::MutableStatus>,
    number: u32,
    target: direct_io::WatchResource,
    previous: Slot<(u16, [u64; 2])>,
    signal: Arc<IoSignal>,
    _subscriptions: Vec<IoSubscription>,
}
impl IoWake for Observer {
    fn wake_io(&self, signal: &Arc<IoSignal>) {
        signal.reset();
        self.sample();
    }
}
impl Observer {
    pub(super) fn new(
        status: Weak<fd_status::MutableStatus>,
        number: u32,
        fd: &DirectFd,
    ) -> Result<Arc<Self>> {
        if !fd.supports_async() {
            return Err(Errno(95));
        }
        let previous = Slot::new(fd.peek_poll(5));
        Ok(Arc::new_cyclic(|observer: &Weak<Self>| {
            let signal = IoSignal::new(0, observer.clone());
            let subscriptions = fd.subscribe(&signal);
            Self {
                status,
                number,
                target: direct_io::WatchResource::notification(fd),
                previous,
                signal,
                _subscriptions: subscriptions,
            }
        }))
    }
    pub(super) fn activate(&self) {
        // A wake before publication could not observe a live registration.
        self.wake_io(&self.signal);
    }
    fn sample(&self) {
        let Some(status) = self.status.upgrade() else {
            return;
        };
        let active = || {
            status
                .current()
                .is_some_and(|observer| core::ptr::eq(observer.as_ref(), self))
        };
        if !active() {
            return;
        }
        let Some(fd) = self.target.resolve() else {
            return;
        };
        let (ready, epoch) = fd.peek_poll(5);
        let changed = self.previous.with(|previous| {
            let mut changed = ready & !previous.0;
            if epoch[0] != previous.1[0] {
                changed |= ready & 3;
            }
            if epoch[1] != previous.1[1] {
                changed |= ready & 4;
            }
            *previous = (ready, epoch);
            changed
        });
        if changed == 0 || !active() {
            return;
        }
        let Some(state) = status.asynchronous.get() else {
            return;
        };
        let (owner, number) = state.settings.with(|s| (s.owner.clone(), s.signal));
        if let Some(owner) = owner {
            // A zero F_SETSIG uses ordinary SIGIO. Owner code may re-enter
            // this OFD, change its owner or remove the registration.
            owner.signal(number, self.number, changed as u32);
        }
    }
}
impl FdFlags {
    pub fn async_control(
        &self,
        fd: u32,
        command: u32,
        argument: u64,
        memory: &mut impl trames_memory::CpuMemory,
        owners: &impl AsyncOwners,
    ) -> Result<u64> {
        let status = self.with_flags(fd, |status, _| Ok(status.clone()))?;
        status.owner_control(command, argument, memory, owners)
    }
}
impl fd_status::StatusFlags {
    pub(super) fn set_owner(&self, kind: u32, pid: u32, owners: &impl AsyncOwners) -> Result<()> {
        if self.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        let owner = if pid == 0 {
            None
        } else {
            Some(owners.resolve(kind, pid)?)
        };
        let state = self.async_state();
        let old = state.settings.with(|settings| {
            settings.kind = kind;
            core::mem::replace(&mut settings.owner, owner)
        });
        drop(old);
        Ok(())
    }
    pub(super) fn owner_value(&self, owners: &impl AsyncOwners) -> Result<(u32, u32)> {
        if self.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        let state = self.async_state();
        let (kind, owner) = state.settings.with(|s| (s.kind, s.owner.clone()));
        let (kind, pid) = owner.map_or((kind, 0), |owner| owner.identity());
        Ok((kind, owners.visible(pid)))
    }
    pub(super) fn set_owner_signal(&self, number: u32) {
        self.async_state().settings.with(|s| s.signal = number);
    }
    pub(super) fn owner_signal(&self) -> u32 {
        self.async_state().settings.with(|s| s.signal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    struct Owner(Mutex<Vec<(u32, u32, u32)>>);
    impl AsyncOwner for Owner {
        fn identity(&self) -> (u32, u32) {
            (1, 42)
        }
        fn signal(&self, signal: u32, fd: u32, band: u32) {
            self.0.lock().unwrap().push((signal, fd, band));
        }
    }
    struct Routes(Arc<Owner>);
    impl AsyncOwners for Routes {
        fn resolve(&self, kind: u32, pid: u32) -> Result<Arc<dyn AsyncOwner>> {
            assert_eq!((kind, pid), (1, 42));
            Ok(self.0.clone())
        }
        fn visible(&self, pid: u32) -> u32 {
            pid
        }
    }
    #[test]
    fn accepted_status_control_keeps_the_original_async_endpoint_after_fd_reuse() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(0).unwrap();
        let alias = v.dup(reader, 0, false).unwrap();
        let flags = v.fd_flags_snapshot();
        let owner = Arc::new(Owner(Mutex::default()));
        flags
            .async_control(
                reader,
                8,
                42,
                &mut trames_memory::Memory::default(),
                &Routes(owner.clone()),
            )
            .unwrap();
        let original = v.descriptor_control(reader).unwrap();
        v.close(reader).unwrap();
        assert_eq!(v.eventfd(0, 0).unwrap(), reader);
        original.short(reader, 4, 0x2000, &v.credentials).unwrap();
        v.write(writer, b"x").unwrap();
        assert_eq!(*owner.0.lock().unwrap(), vec![(0, reader, 1)]);
        assert_eq!(v.flags(reader).unwrap() & 0x2000, 0);
        assert_eq!(v.flags(alias).unwrap() & 0x2000, 0x2000);
        assert_eq!(v.read(alias, 1).unwrap(), b"x");
        original.short(reader, 4, 0, &v.credentials).unwrap();
        v.write(writer, b"y").unwrap();
        assert_eq!(owner.0.lock().unwrap().len(), 1);
        v.close(alias).unwrap();
        drop(original);
        assert_eq!(v.write(writer, b"z"), Err(Errno(32)));
    }
    #[test]
    fn status_ioctl_keeps_the_accepted_slot_and_checks_type_before_user_pointers() {
        let mut vfs = Vfs::default();
        vfs.import_file(b"/plain", Vec::new()).unwrap();
        let fd = vfs.open_at(AT_FDCWD, b"/plain", 2, 0).unwrap();
        let alias = vfs.dup(fd, 0, false).unwrap();
        let accepted = vfs.descriptor_control(fd).unwrap();
        vfs.close(fd).unwrap();
        assert_eq!(vfs.eventfd(0, 0).unwrap(), fd);
        let routes = Routes(Arc::new(Owner(Mutex::default())));
        let mut memory = trames_memory::Memory::default();
        memory
            .map(0x1000, 4096, trames_memory::Permissions::RW)
            .unwrap();
        trames_memory::CpuMemory::write_array(&mut memory, 0x1000, 1u32.to_le_bytes()).unwrap();
        assert_eq!(
            accepted.status_ioctl(fd, 0x5451, u64::MAX, &mut memory, &routes),
            Ok(0)
        );
        assert_ne!(accepted.flags() & O_CLOEXEC, 0);
        assert_eq!(vfs.flags(fd).unwrap() & O_CLOEXEC, 0);
        assert_eq!(vfs.flags(alias).unwrap() & O_CLOEXEC, 0);
        assert_eq!(
            accepted.status_ioctl(fd, 0x5421, 0x1000, &mut memory, &routes),
            Ok(0)
        );
        assert_ne!(vfs.flags(alias).unwrap() & O_NONBLOCK, 0);
        assert_eq!(vfs.flags(fd).unwrap() & O_NONBLOCK, 0);
        assert_eq!(
            accepted.status_ioctl(fd, 0x8901, 0, &mut memory, &routes),
            Err(Errno(25))
        );
        assert_eq!(
            accepted.status_ioctl(fd, 0x5452, 0x1000, &mut memory, &routes),
            Err(Errno(25))
        );
        assert_eq!(accepted.short(fd, 4, 0x2000, &vfs.credentials), Ok(0));
        assert_eq!(vfs.flags(alias).unwrap() & 0x2000, 0);
    }
    #[test]
    fn racing_aliases_publish_one_observer_and_stale_wakes_cannot_signal_the_new_fd() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(0).unwrap();
        let alias = v.dup(reader, 0, false).unwrap();
        let owner = Arc::new(Owner(Mutex::default()));
        let flags = v.fd_flags_snapshot();
        let status = flags.with_flags(reader, |s, _| Ok(s.clone())).unwrap();
        status.set_owner(1, 42, &Routes(owner.clone())).unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for fd in [reader, alias] {
                let (flags, barrier) = (&flags, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    flags.fcntl(fd, 4, 0x2000).unwrap();
                });
            }
        });
        let old = status.observer().unwrap();
        let other = if old.number == reader { alias } else { reader };
        flags.fcntl(other, 4, 0x2000).unwrap();
        assert!(Arc::ptr_eq(&old, &status.observer().unwrap()));
        v.write(writer, b"a").unwrap();
        assert_eq!(*owner.0.lock().unwrap(), vec![(0, old.number, 1)]);
        assert_eq!(v.read(reader, 1).unwrap(), b"a");
        // Retain the old subscribed observer, as an in-flight wake would.
        flags.fcntl(reader, 4, 0).unwrap();
        assert!(status.observer().is_none());
        flags.fcntl(other, 4, 0x2000).unwrap();
        v.write(writer, b"b").unwrap();
        old.signal.notify();
        assert_eq!(
            *owner.0.lock().unwrap(),
            vec![(0, old.number, 1), (0, other, 1)]
        );
        flags.fcntl(other, 4, 0).unwrap();
        assert_eq!(status.get() & 0x2000, 0);
    }
    #[test]
    fn async_pipe_observes_repeated_events_shares_ofd_state_and_stops_on_disable() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(0).unwrap();
        let alias = v.dup(reader, 0, false).unwrap();
        let owner = Arc::new(Owner(Mutex::default()));
        let routes = Routes(owner.clone());
        let mut memory = trames_memory::Memory::default();
        let flags = v.fd_flags_snapshot();
        let fds = v.direct_descriptors();
        flags
            .async_control(reader, 8, 42, &mut memory, &routes)
            .unwrap();
        flags
            .async_control(alias, 10, 35, &mut memory, &routes)
            .unwrap();
        flags.set_status(&fds, reader, 0x2000).unwrap();
        assert_eq!(flags.get(alias).unwrap() & 0x2000, 0x2000);
        let mut child = v.clone();
        child.close(reader).unwrap();
        v.close(reader).unwrap();
        for _ in 0..2 {
            v.write(writer, b"x").unwrap();
            assert_eq!(child.read(alias, 1).unwrap(), b"x");
        }
        assert_eq!(
            *owner.0.lock().unwrap(),
            vec![(35, reader, 1), (35, reader, 1)]
        );
        flags.set_async(&fds, alias, false).unwrap();
        v.write(writer, b"z").unwrap();
        assert_eq!(owner.0.lock().unwrap().len(), 2);
        assert_eq!(child.flags(alias).unwrap() & 0x2000, 0);
    }
}
