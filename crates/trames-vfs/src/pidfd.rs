// SPDX-License-Identifier: GPL-3.0-or-later
//! A pidfd retains only the identity and two terminal transitions of its target.
use super::*;
use trames_kernel_files::pid::descriptor::{Descriptor as Target, WaitKey};

pub(super) const PIDFS_DEVICE: u64 = 10;
pub const PIDFD_THREAD: u32 = 0x80; // O_EXCL

pub struct PidFd {
    target: Target,
    changed: Arc<Readiness>,
    namespace: trames_shared::Published<(PidNamespace, Option<PidReference>)>,
}

impl PidFd {
    pub fn new(pid: u32, exited: bool, reaped: bool) -> Self {
        Self::with_key(pid, WaitKey::fresh(), exited, reaped)
    }
    pub fn with_key(pid: u32, key: WaitKey, exited: bool, reaped: bool) -> Self {
        Self {
            target: Target::new(pid, key, exited, reaped),
            changed: Arc::default(),
            namespace: Default::default(),
        }
    }

    pub fn pid(&self) -> u32 {
        self.target.pid
    }

    pub fn wait_key(&self) -> WaitKey {
        self.target.key
    }

    pub fn exited(&self) -> bool {
        self.target.exited()
    }

    /// Retain only original PID translations, never the target's task or Files.
    /// CLONE_PIDFD binds after successful birth; pidfd_open binds the live target.
    pub fn bind_namespace(&self, namespace: &PidNamespace) {
        self.namespace
            .get_or_publish(|| (namespace.clone(), namespace.retain(self.target.pid)));
    }

    pub(super) fn proc_ids(&self, observer: &PidNamespace) -> Vec<i64> {
        if self.target.reaped() {
            return vec![-1];
        }
        self.namespace.get().map_or_else(
            || vec![i64::from(observer.local(self.target.pid))],
            |(namespace, _)| {
                namespace
                    .relative_hierarchy(observer, self.target.pid)
                    .into_iter()
                    .map(i64::from)
                    .collect()
            },
        )
    }

    pub fn publish(&self, reaped: bool) {
        if self.target.publish(reaped) {
            self.changed.notify_atomic();
        }
    }
}

impl DirectPoll for PidFd {
    fn identity(&self) -> usize {
        self as *const Self as usize
    }
    fn poll(&self, events: u16) -> (u16, [u64; 2]) {
        self.target.poll(events)
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.changed.subscribe(signal)
    }
}

pub struct PendingPidFd {
    slot: fd_table::ReservedFd,
    description: Descriptor,
}
impl PendingPidFd {
    pub fn number(&self) -> u32 {
        self.slot.number()
    }
    pub fn publish(self) -> Result<u32> {
        self.slot.publish(self.description, None)
    }
}
impl DescriptorFactory {
    pub fn reserve_pidfd(&self, target: Arc<PidFd>, flags: u32) -> Result<PendingPidFd> {
        let slot = self.files.reserve()?;
        let description = events::anonymous_descriptor(
            self.open_id(),
            flags | O_CLOEXEC,
            events::Anonymous::Pid(target),
        );
        Ok(PendingPidFd { slot, description })
    }
}
impl FdFlags {
    pub fn retained_pidfd(&self, fd: u32) -> Result<(SharedFd, Arc<PidFd>, u32)> {
        self.descriptor_control(fd)?.retained_pidfd()
    }
    pub fn pidfd(&self, fd: u32) -> Result<(Arc<PidFd>, bool)> {
        let (target, flags) = self.pidfd_flags(fd)?;
        Ok((target, flags & O_NONBLOCK != 0))
    }
    pub fn pidfd_flags(&self, fd: u32) -> Result<(Arc<PidFd>, u32)> {
        self.descriptor_control(fd)?.pidfd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pidfs_identity_flags_and_edges_follow_the_original_target() {
        let mut vfs = Vfs::default();
        let target = Arc::new(PidFd::new(31, false, false));
        let factory = vfs.descriptor_factory();
        let install = |target, flags| {
            factory
                .reserve_pidfd(target, flags)
                .unwrap()
                .publish()
                .unwrap()
        };
        let fd = install(target.clone(), PIDFD_THREAD);
        let other = install(target.clone(), 0);
        let flags = vfs.fd_flags_snapshot();
        assert_eq!(flags.fcntl(fd, 3, 0), Ok(u64::from(2 | PIDFD_THREAD)));
        flags.fcntl(fd, 4, O_NONBLOCK.into()).unwrap();
        assert_eq!(
            flags.fcntl(fd, 3, 0),
            Ok(u64::from(2 | PIDFD_THREAD | O_NONBLOCK))
        );
        assert_eq!(flags.fcntl(other, 3, 0), Ok(2));
        let stat = vfs.stat_fd(fd).unwrap();
        assert_eq!(&stat[..16], &vfs.stat_fd(other).unwrap()[..16]);
        assert_eq!(&stat[16..20], &0o700u32.to_le_bytes());
        let fs = vfs.statfs_fd(fd).unwrap();
        assert_eq!(&fs[..8], &trames_kernel_files::statfs::PIDFS.to_le_bytes());
        assert_eq!(&fs[56..64], &stat[..8]);
        assert_eq!(vfs.pread(fd, 1, 0), Err(Errno(22)));
        assert_eq!(vfs.pwrite(fd, b"x", 0), Err(Errno(22)));
        assert_eq!(vfs.seek(fd, 0, 0), Err(Errno(29)));
        let epoll = vfs.epoll_create(0).unwrap();
        vfs.epoll_ctl(epoll, 1, fd, 0x8000_0001, 91).unwrap();
        let poll = || vfs.epoll_wait(epoll, 1, |_, _| Ok(None)).unwrap();
        assert!(poll().is_empty());
        target.publish(false);
        assert_eq!(poll(), vec![(1, 91)]);
        target.publish(false);
        assert!(poll().is_empty());
        target.publish(true);
        assert_eq!(poll(), vec![(17, 91)]);
        assert!(poll().is_empty());
        let reused = install(Arc::new(PidFd::new(31, false, false)), 0);
        assert_ne!(&stat[..16], &vfs.stat_fd(reused).unwrap()[..16]);
        let regular = vfs
            .open_at(AT_FDCWD, b"/new", 2 | O_CREAT | 0x80, 0o600)
            .unwrap();
        assert_eq!(
            query_fd_flags(vfs.flags(regular).unwrap(), 3),
            Ok(u64::from(2 | O_LARGEFILE))
        );
    }

    #[test]
    fn getfd_shares_the_open_description_and_uses_real_credentials() {
        let mut sender = Vfs::default();
        let fd = sender.open_at(AT_FDCWD, b"/file", 0x42, 0o600).unwrap();
        sender.write(fd, b"abcdef").unwrap();
        sender.seek(fd, 1, 0).unwrap();
        let mut receiver = Vfs::default();
        let target = CredentialState::default();
        let mut owner = Credentials::user(12, 34);
        owner.caps.permitted = 1;
        let dumpable = sender.dumpable_state();
        target.publish_pidfd_resources(
            &owner,
            &sender.shared_files(),
            dumpable.clone(),
            sender.pidfd_namespace_source(),
        );

        let mut caller = owner.clone();
        caller.fsuid = 99;
        caller.fsgid = 99;
        caller.caps.effective = 0;
        let copy = |caller: &Credentials| {
            target.receive_pidfd_file(caller, false, fd, &receiver.shared_files(), false)
        };
        caller.caps.permitted = 0;
        assert_eq!(copy(&caller), Err(Errno(1)));
        caller.caps.permitted = 1;
        dumpable.set(false);
        assert_eq!(copy(&caller), Err(Errno(1)));
        dumpable.set(true);
        caller.uid = 99;
        assert_eq!(copy(&caller), Err(Errno(1)));
        caller.uid = owner.uid;
        let dup = copy(&caller).unwrap();
        assert!(receiver.descriptor(dup).unwrap().cloexec.get());
        assert!(!sender.descriptor(fd).unwrap().cloexec.get());
        assert_eq!(receiver.read(dup, 2).unwrap(), b"bc");
        assert_eq!(sender.seek(fd, 0, 1), Ok(3));
        sender.close(fd).unwrap();
        assert_eq!(receiver.read(dup, 3).unwrap(), b"def");
        assert_eq!(
            target.receive_pidfd_file(&caller, false, fd, &receiver.shared_files(), false),
            Err(Errno(9))
        );
    }
}
