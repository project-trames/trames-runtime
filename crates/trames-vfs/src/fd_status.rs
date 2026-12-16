// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared OFD status and per-descriptor bits resolved through live membership.
use super::*;
mod update;
pub(super) use trames_kernel_files::status::write_sync;
#[cfg(test)]
use trames_kernel_files::status::CHANGEABLE;
use trames_kernel_files::status::{Status, O_ASYNC};
pub(super) use trames_kernel_files::CloseOnExec;
use update::Request;

pub(super) fn mark_cloexec_range<'a>(
    first: u32,
    last: u32,
    entries: impl Iterator<Item = (u32, &'a CloseOnExec)>,
) -> Result<()> {
    if first > last {
        return Err(Errno(22));
    }
    for (fd, bit) in entries {
        if fd >= first && fd <= last {
            bit.set(true);
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct StatusFlags {
    mutable: Arc<MutableStatus>,
}
pub(super) struct MutableStatus {
    publication: update::Publication<async_io::Observer>,
    pub(super) asynchronous: trames_shared::Published<Arc<async_io::AsyncState>>,
}
impl MutableStatus {
    pub(super) fn current(&self) -> Option<Arc<async_io::Observer>> {
        self.publication.current()
    }
}
/// One accepted original descriptor for controls needing inode/credential data.
/// This has no Files root and never resolves a numeric FD after acceptance.
pub struct DescriptorControl(pub(crate) Descriptor);
impl DescriptorControl {
    pub fn shared_file(&self) -> SharedFd {
        SharedFd::new(self.0.open.borrow().shared.clone())
    }
    pub fn perf_event(&self) -> Result<Option<Arc<perf::Event>>> {
        let open = self.0.open.borrow();
        if open.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        Ok(match &open.control {
            Some(events::SharedControl::Perf(event)) => Some(event.clone()),
            _ => None,
        })
    }
    pub(super) fn pidfd(&self) -> Result<(Arc<PidFd>, u32)> {
        let open = self.0.open.borrow();
        match &open.control {
            Some(events::SharedControl::Pid(pid)) if open.flags.get() & O_PATH == 0 => {
                Ok((pid.clone(), open.flags.get()))
            }
            _ => Err(Errno(9)),
        }
    }
    pub(super) fn retained_pidfd(&self) -> Result<(SharedFd, Arc<PidFd>, u32)> {
        let open = self.0.open.borrow();
        match &open.control {
            Some(events::SharedControl::Pid(pid)) if open.flags.get() & O_PATH == 0 => Ok((
                SharedFd::new(open.shared.clone()),
                pid.clone(),
                open.flags.get(),
            )),
            _ => Err(Errno(9)),
        }
    }

    pub fn status_ioctl_request(request: u32) -> bool {
        trames_kernel_files::status::control::status_ioctl(request)
    }

    pub fn status_control(&self) -> StatusControl {
        let open = self.0.open.borrow();
        StatusControl {
            file: Some(SharedFd::new(open.shared.clone())),
            flags: open.flags.clone(),
            cloexec: self.0.cloexec.clone(),
        }
    }
    /// Controls keep the accepted OFD and original slot bit across user copies.
    pub fn status_ioctl(
        &self,
        fd: u32,
        request: u32,
        argument: u64,
        memory: &mut impl trames_memory::CpuMemory,
        owners: &impl AsyncOwners,
    ) -> Result<u64> {
        self.status_control()
            .ioctl(fd, request, argument, memory, owners)
    }

    fn async_target(open: &Arc<SharedOpenDescription>) -> Result<Option<DirectFd>> {
        // Linux F_SETFL ignores FASYNC for files lacking an fasync operation.
        // Resolve readiness only when a supported endpoint changes registration.
        if let Some(events::SharedControl::Fuse(file)) = &open.control {
            file.connection()?;
        } else if open.pty.is_none() && open.pipe.is_none() && open.local.is_none() {
            // Known files without a Linux fasync callback. Other device types
            // retain their unsupported result until a notification source exists.
            if open.node.as_ref().is_some_and(|node| node.regular_file)
                || open.native_image.is_some()
                || matches!(
                    &open.control,
                    Some(
                        events::SharedControl::Userfault(_)
                            | events::SharedControl::Pid(_)
                            | events::SharedControl::Perf(_)
                            | events::SharedControl::Signal(_)
                            | events::SharedControl::Timer(_)
                            | events::SharedControl::Event(_)
                            | events::SharedControl::Epoll(_)
                    )
                )
            {
                return Ok(None);
            }
            return Err(Errno(95));
        }
        SharedFd::new(open.clone())
            .direct_poll()
            .map(Some)
            .ok_or(Errno(95))
    }

    pub fn flags(&self) -> u32 {
        self.0.open.borrow().flags.get() | if self.0.cloexec.get() { O_CLOEXEC } else { 0 }
    }
    pub fn filesystem_target(&self) -> FileTarget {
        SharedFd::new(self.0.open.borrow().shared.clone()).filesystem_target()
    }
    pub fn short(
        &self,
        fd: u32,
        command: u64,
        argument: u64,
        credentials: &Credentials,
    ) -> Result<u64> {
        let open = self.0.open.borrow();
        let flags = open.flags.clone();
        if flags.get() & O_PATH != 0 && !matches!(command, 0..=3 | 1030) {
            return Err(Errno(9));
        }
        match command {
            1031 | 1032 => {
                let pipe = open.shared.pipe.as_ref().ok_or(Errno(9))?;
                let mut data = pipe.pipe.data.lock().unwrap();
                if command == 1031 {
                    data.resize(argument, pipe::privileges(credentials))?;
                }
                Ok(data.capacity() as u64)
            }
            1 | 3 => query_fd_flags(
                flags.get() | if self.0.cloexec.get() { O_CLOEXEC } else { 0 },
                command,
            ),
            2 => {
                self.0.cloexec.set(argument & 1 != 0);
                Ok(0)
            }
            4 => {
                flags.update(
                    fd,
                    Request::Flags(argument as u32),
                    || authorize_noatime(&open, credentials),
                    || Self::async_target(&open.shared),
                )?;
                Ok(0)
            }
            _ => Err(Errno(22)),
        }
    }
}
/// Thread-safe ownership of one accepted OFD and its original descriptor bit.
/// Flag-only embeddings retain their existing status object without a Files root.
pub struct StatusControl {
    file: Option<SharedFd>,
    flags: StatusFlags,
    cloexec: CloseOnExec,
}
impl StatusControl {
    pub fn fcntl(
        &self,
        command: u32,
        argument: u64,
        memory: &mut impl trames_memory::CpuMemory,
        owners: &impl AsyncOwners,
    ) -> Result<u64> {
        self.flags.owner_control(command, argument, memory, owners)
    }
    pub fn ioctl(
        &self,
        fd: u32,
        request: u32,
        argument: u64,
        memory: &mut impl trames_memory::CpuMemory,
        owners: &impl AsyncOwners,
    ) -> Result<u64> {
        self.check_ioctl(request)?;
        self.ioctl_accepted(fd, request, argument, memory, owners)
    }
    pub fn check_ioctl(&self, request: u32) -> Result<()> {
        self.file.as_ref().ok_or(Errno(9))?.check_ioctl(request)
    }
    /// The original entry check completed before this invocation's user copy.
    pub fn ioctl_accepted(
        &self,
        fd: u32,
        request: u32,
        argument: u64,
        memory: &mut impl trames_memory::CpuMemory,
        owners: &impl AsyncOwners,
    ) -> Result<u64> {
        immediate(
            self.accepted_ioctl(request, argument)?,
            &self.status_resource(fd, owners),
            memory,
        )
    }
}
use trames_kernel_files::status::control::{Change, Control, Resource, Transfer};

struct Bound<'a, O> {
    flags: &'a StatusFlags,
    description: Option<(&'a StatusControl, u32)>,
    owners: &'a O,
}
impl<O: AsyncOwners> Resource for Bound<'_, O> {
    fn owner(&self) -> Result<(u32, u32)> {
        self.flags.owner_value(self.owners)
    }
    fn signal(&self) -> u32 {
        self.flags.owner_signal()
    }
    fn change(&self, change: Change) -> Result<()> {
        match change {
            Change::Owner(kind, pid) => self.flags.set_owner(kind, pid, self.owners),
            Change::Signal(number) => {
                self.flags.set_owner_signal(number);
                Ok(())
            }
            change => {
                let (status, fd) = self.description.ok_or(Errno(9))?;
                let open = &status.file.as_ref().ok_or(Errno(9))?.open;
                match change {
                    Change::Cloexec(on) => status.cloexec.set(on),
                    Change::Nonblocking(on) => open.flags.nonblocking(on)?,
                    Change::Async(enabled) => open.flags.update(
                        fd,
                        Request::Async(enabled),
                        || unreachable!(),
                        || DescriptorControl::async_target(open),
                    )?,
                    _ => unreachable!(),
                }
                Ok(())
            }
        }
    }
}
fn immediate(
    mut request: Control,
    resource: &impl Resource,
    memory: &mut impl trames_memory::CpuMemory,
) -> Result<u64> {
    request.progress(resource, |at, transfer| {
        match transfer {
            Transfer::Input(bytes) => memory.read(at, bytes),
            Transfer::Output(bytes) => memory.write(at, bytes),
            Transfer::Scalar(bytes) => memory.write_array(at, bytes),
        }
        .map_err(|_| Errno(14))
    })?
}
impl StatusFlags {
    pub(super) fn owner_control(
        &self,
        command: u32,
        argument: u64,
        memory: &mut impl trames_memory::CpuMemory,
        owners: &impl AsyncOwners,
    ) -> Result<u64> {
        let request = Control::fcntl(command, argument, self.get() & O_PATH != 0)?;
        immediate(
            request,
            &Bound {
                flags: self,
                description: None,
                owners,
            },
            memory,
        )
    }
}
impl StatusControl {
    fn accepted_ioctl(&self, request: u32, argument: u64) -> Result<Control> {
        let file = self.file.as_ref().ok_or(Errno(9))?;
        Control::ioctl(request, argument, file.open.kind == FdKind::Socket)
    }
    pub fn prepare_status(&self, number: u32, request: u32, argument: u64) -> Result<Control> {
        match number {
            25 => Control::fcntl(request, argument, self.flags.get() & O_PATH != 0),
            29 => {
                self.check_ioctl(request)?;
                self.accepted_ioctl(request, argument)
            }
            _ => Err(Errno(22)),
        }
    }
    pub fn status_resource<'a, O: AsyncOwners>(
        &'a self,
        fd: u32,
        owners: &'a O,
    ) -> impl Resource + 'a {
        Bound {
            flags: &self.flags,
            description: Some((self, fd)),
            owners,
        }
    }
}

pub(super) fn check_status(
    open: &OpenDescription,
    credentials: &Credentials,
    flags: u32,
) -> Result<()> {
    if flags & O_NOATIME != 0 && open.flags.get() & O_NOATIME == 0 {
        authorize_noatime(open, credentials)?;
    }
    Ok(())
}
fn authorize_noatime(open: &OpenDescription, credentials: &Credentials) -> Result<()> {
    let (uid, gid) = open.metadata_node().map_or(open.owner, |node| {
        let n = node.borrow();
        open.mount.as_ref().map_or((n.uid, n.gid), |m| {
            mounts::idmap::Ids::from_mount(&m.identity).owner(n.uid, n.gid)
        })
    });
    if credentials.fsuid != uid && !credentials.inode_cap(capabilities::FOWNER, uid, gid) {
        return Err(Errno(1));
    }
    Ok(())
}
impl DescriptorFactory {
    pub fn descriptor_control(&self, fd: u32) -> Result<DescriptorControl> {
        self.files.observation_descriptor(fd).map(DescriptorControl)
    }
}
impl Vfs {
    pub fn descriptor_control(&self, fd: u32) -> Result<DescriptorControl> {
        self.descriptor(fd).map(DescriptorControl)
    }
}
impl From<u32> for StatusFlags {
    fn from(flags: u32) -> Self {
        Self {
            mutable: Arc::new(MutableStatus {
                publication: update::Publication::new(flags),
                asynchronous: Default::default(),
            }),
        }
    }
}
impl StatusFlags {
    pub(super) fn get(&self) -> u32 {
        self.mutable.publication.bits.get()
    }
    pub(super) fn async_state(&self) -> Arc<async_io::AsyncState> {
        self.mutable
            .asynchronous
            .get_or_publish(Arc::default)
            .clone()
    }
    fn update(
        &self,
        fd: u32,
        request: Request,
        authorize: impl FnOnce() -> Result<()>,
        target: impl FnOnce() -> Result<Option<DirectFd>>,
    ) -> Result<()> {
        let installed = self.mutable.publication.apply(request, authorize, || {
            target()?
                .map(|target| async_io::Observer::new(Arc::downgrade(&self.mutable), fd, &target))
                .transpose()
        })?;
        if let Some(observer) = installed {
            observer.activate();
        }
        Ok(())
    }
    #[cfg(test)]
    pub(super) fn observer(&self) -> Option<Arc<async_io::Observer>> {
        self.mutable.current()
    }
    #[cfg(test)]
    fn set(&self, flags: u32) -> Result<()> {
        self.update(0, Request::Flags(flags), || Err(Errno(1)), || Ok(None))
    }
    pub(super) fn nonblocking(&self, enabled: bool) -> Result<()> {
        self.swap_nonblocking(enabled).map(drop)
    }
    pub(super) fn swap_nonblocking(&self, enabled: bool) -> Result<u32> {
        self.mutable
            .publication
            .bits
            .swap_nonblocking(enabled)
            .ok_or(Errno(9))
    }
}

#[derive(Clone)]
pub(super) struct DescriptorFlags {
    pub(super) status: StatusFlags,
    pub(super) cloexec: CloseOnExec,
}
impl FdFlags {
    // These entry points have no credentials. Only DescriptorControl::short
    // may add O_NOATIME. Accept the file before preparing any subscription.
    fn update_status(&self, fd: u32, request: Request, fds: Option<&DirectFds>) -> Result<()> {
        let accepted = self.status_control(fd)?;
        accepted.flags.update(
            fd,
            request,
            || Err(Errno(1)),
            || {
                if let Some(file) = &accepted.file {
                    return DescriptorControl::async_target(&file.open);
                }
                let Some(fds) = fds else { return Ok(None) };
                let target = fds.get(fd).ok_or(Errno(95))?;
                if !Arc::ptr_eq(&accepted.flags.mutable, &target.status().mutable) {
                    return Err(Errno(9));
                }
                Ok(Some(target))
            },
        )
    }
    pub fn set_async(&self, fds: &DirectFds, fd: u32, enabled: bool) -> Result<u64> {
        self.update_status(fd, Request::Async(enabled), Some(fds))
            .map(|()| 0)
    }
    pub fn set_status(&self, fds: &DirectFds, fd: u32, flags: u32) -> Result<u64> {
        self.update_status(fd, Request::Flags(flags), Some(fds))
            .map(|()| 0)
    }
    pub fn status_control(&self, fd: u32) -> Result<StatusControl> {
        if self.1.is_some() {
            return self
                .descriptor_control(fd)
                .map(|control| control.status_control());
        }
        self.with_flags(fd, |flags, cloexec| {
            Ok(StatusControl {
                file: None,
                flags: flags.clone(),
                cloexec: cloexec.clone(),
            })
        })
    }
    pub fn descriptor_control(&self, fd: u32) -> Result<DescriptorControl> {
        self.1
            .as_ref()
            .ok_or(Errno(9))?
            .observation_descriptor(fd)
            .map(DescriptorControl)
    }
    pub(super) fn with_flags<T>(
        &self,
        fd: u32,
        access: impl Fn(&StatusFlags, &CloseOnExec) -> Result<T>,
    ) -> Result<T> {
        if let Some(result) = self
            .1
            .as_ref()
            .and_then(|files| files.with_flags(fd, &access))
        {
            return result;
        }
        let descriptor = self
            .0
            .get(fd as usize)
            .and_then(Option::as_ref)
            .ok_or(Errno(9))?;
        access(&descriptor.status, &descriptor.cloexec)
    }
    pub fn get(&self, fd: u32) -> Result<u32> {
        self.with_flags(fd, |status, cloexec| {
            Ok(status.get() | if cloexec.get() { O_CLOEXEC } else { 0 })
        })
    }
    pub fn fcntl(&self, fd: u32, command: u64, argument: u64) -> Result<u64> {
        if command == 4 {
            self.update_status(fd, Request::Flags(argument as u32), None)?;
            return Ok(0);
        }
        self.with_flags(fd, |status, cloexec| {
            if command == 2 {
                cloexec.set(argument & 1 != 0);
                Ok(0)
            } else {
                query_fd_flags(
                    status.get() | if cloexec.get() { O_CLOEXEC } else { 0 },
                    command,
                )
            }
        })
    }
    pub fn set_nonblocking(&self, fd: u32, enabled: bool) -> Result<u64> {
        self.with_flags(fd, |status, _| status.nonblocking(enabled).map(|()| 0))
    }
    pub fn cloexec_range(&self, first: u32, last: u32) -> Result<u64> {
        if let Some(files) = &self.1 {
            return files.cloexec_range(first, last);
        }
        mark_cloexec_range(
            first,
            last,
            self.0
                .iter()
                .enumerate()
                .filter_map(|(fd, d)| d.as_ref().map(|d| (fd as u32, &d.cloexec))),
        )?;
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pipe_capacity_is_shared_and_resizing_preserves_queued_bytes() {
        let mut v = Vfs::default();
        let [read, write] = v.pipe(O_NONBLOCK).unwrap();
        let alias = v.dup(write, 0, false).unwrap();
        let control = v.descriptor_control(alias).unwrap();
        let user = Credentials::user(1000, 1000);
        assert_eq!(control.short(alias, 1031, 70000, &user), Ok(131072));
        assert_eq!(
            v.descriptor_control(read)
                .unwrap()
                .short(read, 1032, 0, &user),
            Ok(131072)
        );
        assert_eq!(v.write(write, &vec![3; 70000]), Ok(70000));
        assert_eq!(control.short(alias, 1031, 4096, &user), Err(Errno(16)));
        assert_eq!(v.read(read, 70000).unwrap(), vec![3; 70000]);
        assert_eq!(control.short(alias, 1031, 0, &user), Ok(4096));
        assert_eq!(
            control.short(alias, 1031, 2 * 1024 * 1024, &user),
            Err(Errno(1))
        );
        assert_eq!(
            control.short(alias, 1031, u32::MAX as u64, &user),
            Err(Errno(22))
        );
    }
    #[test]
    fn accepted_status_control_uses_live_inode_permission_and_survives_fd_reuse() {
        let mut v = Vfs::default();
        v.import_file(b"/owned", b"original".to_vec()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/owned", 2, 0).unwrap();
        let alias = v.dup(fd, 0, false).unwrap();
        let control = v.descriptor_control(fd).unwrap();
        let owner = Credentials::user(1000, 1000);
        assert_eq!(
            control.short(fd, 4, O_NOATIME as u64, &owner),
            Err(Errno(1))
        );
        assert_eq!(v.flags(fd).unwrap(), 2 | O_LARGEFILE);
        // The accepted OFD observes a subsequent owner change on its original
        // inode; it never substitutes a cached opener identity.
        v.chown_fd(fd, 1000, u32::MAX).unwrap();
        assert_eq!(control.short(fd, 4, O_NOATIME as u64, &owner), Ok(0));
        let stranger = Credentials::user(2000, 2000);
        assert_eq!(control.short(fd, 4, O_NOATIME as u64, &stranger), Ok(0));
        assert_eq!(control.short(fd, 4, 0, &stranger), Ok(0));
        assert_eq!(
            control.short(fd, 4, O_NOATIME as u64, &stranger),
            Err(Errno(1))
        );
        v.close(fd).unwrap();
        assert_eq!(v.eventfd(99, 0).unwrap(), fd);
        assert_eq!(
            control.short(fd, 4, (O_NOATIME | O_NONBLOCK) as u64, &owner),
            Ok(0)
        );
        assert_eq!(
            v.flags(alias).unwrap(),
            2 | O_NOATIME | O_NONBLOCK | O_LARGEFILE
        );
        assert_eq!(v.flags(fd).unwrap(), 2);
        assert_eq!(control.short(fd, 2, 1, &owner), Ok(0));
        assert_eq!(v.flags(fd).unwrap() & O_CLOEXEC, 0);
        assert_eq!(v.flags(alias).unwrap() & O_CLOEXEC, 0);
    }
    #[test]
    fn short_control_preserves_path_invalid_command_and_validation_precedence() {
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/", O_PATH, 0).unwrap();
        let path = v.descriptor_control(fd).unwrap();
        let user = Credentials::user(1000, 1000);
        for command in [4, 12, 1033, 1034, u64::MAX] {
            assert_eq!(path.short(fd, command, 0x80040000, &user), Err(Errno(9)));
        }
        assert_eq!(path.short(fd, 1, 0, &user), Ok(0));
        assert_eq!(path.short(fd, 2, 1, &user), Ok(0));
        assert_eq!(path.short(fd, 1, 0, &user), Ok(1));
        let file = v.open_at(AT_FDCWD, b"/regular", 0x42, 0o600).unwrap();
        let control = v.descriptor_control(file).unwrap();
        assert_eq!(control.short(file, 4, 0x80040000, &user), Err(Errno(1)));
        assert_eq!(control.short(file, 4, 0x80000000, &user), Ok(0));
        assert_eq!(
            control.short(file, u64::MAX, u64::MAX, &user),
            Err(Errno(22))
        );
        assert_eq!(
            control.short(file, 4, O_NOATIME as u64, &Credentials::default()),
            Ok(0)
        );
    }
    #[test]
    fn existing_flag_capture_resolves_new_socket_aliases_and_reuse() {
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        let flags = v.fd_flags_snapshot();
        let network = v.direct_network();
        let fd = v.socket(2, 1, 0).unwrap();
        assert!(network.is_socket(fd));
        let alias = v.dup(fd, 0, false).unwrap();
        let shared = flags.clone();
        std::thread::spawn(move || {
            shared.fcntl(fd, 4, (2 | O_NONBLOCK) as u64).unwrap();
            shared.fcntl(fd, 2, 1).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(v.flags(fd).unwrap(), 2 | O_NONBLOCK | O_CLOEXEC);
        assert_eq!(v.flags(alias).unwrap(), 2 | O_NONBLOCK);
        assert_eq!(flags.fcntl(fd, 1, 0), Ok(1));
        assert_eq!(flags.fcntl(alias, 3, 0), Ok((2 | O_NONBLOCK) as u64));
        v.close(fd).unwrap();
        let replacement = v.socket(2, 1 | O_CLOEXEC, 0).unwrap();
        assert_eq!(replacement, fd);
        assert_eq!(flags.get(fd).unwrap(), 2 | O_CLOEXEC);
        assert_eq!(flags.get(alias).unwrap(), 2 | O_NONBLOCK);
        v.close(replacement).unwrap();
        assert_eq!(flags.get(fd), Err(Errno(9)));
        v.close(alias).unwrap();
        assert_eq!(v.live_sockets(), 0);
    }
    #[test]
    fn aliases_and_fork_share_status_without_changing_membership_or_cloexec() {
        let mut parent = Vfs::default();
        let [fd, _writer] = parent.pipe(O_CLOEXEC).unwrap();
        let alias = parent.dup(fd, 0, false).unwrap();
        let mut child = parent.clone();
        let flags = parent.fd_flags_snapshot();
        let bytes = parent.direct_descriptors();
        assert!(!bytes.get(fd).unwrap().nonblocking());
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    flags
                        .fcntl(alias, 4, (O_NONBLOCK | 0x400 | 2) as u64)
                        .unwrap()
                })
                .join()
                .unwrap();
        });
        assert_eq!(parent.flags(fd).unwrap(), O_CLOEXEC | O_NONBLOCK | 0x400);
        assert_eq!(child.flags(alias).unwrap(), O_NONBLOCK | 0x400);
        assert!(bytes.get(fd).unwrap().nonblocking());
        child.set_cloexec(fd, false).unwrap();
        assert_eq!(child.flags(fd).unwrap() & O_CLOEXEC, 0);
        assert_ne!(parent.flags(fd).unwrap() & O_CLOEXEC, 0);
        flags.set_nonblocking(fd, false).unwrap();
        assert_eq!(child.flags(alias).unwrap(), 0x400);
        assert!(!bytes.get(fd).unwrap().nonblocking());
    }
    #[test]
    fn concurrent_status_updates_preserve_fixed_authority_and_fionbio_keeps_append() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<FdFlags>();
        let status = StatusFlags::from(2 | O_DIRECTORY | 0x1000);
        std::thread::scope(|scope| {
            for i in 0..4 {
                let flags = &status;
                scope.spawn(move || {
                    for _ in 0..2048 {
                        flags
                            .set(((i & 1) * O_NONBLOCK) | (((i >> 1) & 1) * 0x400))
                            .unwrap();
                        assert_eq!(flags.get() & !CHANGEABLE, 2 | O_DIRECTORY | 0x1000);
                    }
                });
            }
        });
        status.set(0x400).unwrap();
        std::thread::scope(|scope| {
            for enabled in [true, false, true, false] {
                let flags = &status;
                scope.spawn(move || {
                    for _ in 0..2048 {
                        flags.nonblocking(enabled).unwrap();
                        assert_ne!(flags.get() & 0x400, 0);
                    }
                });
            }
        });
    }
    #[test]
    fn live_flags_resolve_reused_fd_without_retaining_old_pipe_endpoints() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(0).unwrap();
        let retained = v.fd_flags_snapshot();
        let alias = v.dup(reader, 0, false).unwrap();
        v.close(reader).unwrap();
        let [replacement, _] = v.pipe(0).unwrap();
        assert_eq!(replacement, reader);
        retained.set_nonblocking(reader, true).unwrap();
        assert_eq!(v.flags(alias).unwrap(), 0);
        assert_eq!(v.flags(replacement).unwrap(), O_NONBLOCK);
        v.close(writer).unwrap();
        assert!(v.read(alias, 1).unwrap().is_empty());
    }
    #[test]
    fn captured_file_observes_append_changes_before_effects_without_recapture() {
        let mut v = Vfs::default();
        v.import_file(b"/file", b"abcd".to_vec()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
        let flags = v.fd_flags_snapshot();
        let mut epoch = FileEpoch::default();
        let files = epoch.capture(&v, true);
        let file = files.get(fd).unwrap();
        let mut cache = DiskReadCache::default();
        flags.fcntl(fd, 4, 0x400).unwrap();
        assert_eq!(file.write(b"X", None, &mut cache), Some(Ok(1)));
        assert_eq!(file.seek(0, 1), Some(Ok(5)));
        assert_eq!(
            file.read(4, Some(0), &mut cache),
            Some(Ok(b"abcd".to_vec()))
        );
        flags.fcntl(fd, 4, 0).unwrap();
        assert_eq!(file.seek(0, 0), Some(Ok(0)));
        assert_eq!(file.write(b"X", None, &mut cache), Some(Ok(1)));
        epoch.finish();
        v.seek(fd, 0, 0).unwrap();
        assert_eq!(v.read(fd, 4).unwrap(), b"Xbcd");
    }
    #[test]
    fn vfs_set_status_uses_accepted_control_rules() {
        let mut v = Vfs::default();
        let path = v.open_at(AT_FDCWD, b"/", O_PATH, 0).unwrap();
        assert_eq!(v.set_status_flags(path, O_NONBLOCK), Err(Errno(9)));
        v.import_file(b"/data", Vec::new()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/data", 2, 0).unwrap();
        v.set_status_flags(fd, O_ASYNC | O_NONBLOCK).unwrap();
        assert_eq!(v.flags(fd).unwrap() & (O_ASYNC | O_NONBLOCK), O_NONBLOCK);
    }
    #[test]
    fn ignored_status_bits_and_path_descriptors_preserve_original_errors() {
        let mut v = Vfs::default();
        let [reader, _] = v.pipe(0).unwrap();
        let path = v.open_at(AT_FDCWD, b"/", O_PATH, 0).unwrap();
        let flags = v.fd_flags_snapshot();
        assert_eq!(flags.fcntl(reader, 4, 0x80000000), Ok(0));
        assert_eq!(flags.fcntl(path, 4, O_NONBLOCK as u64), Err(Errno(9)));
        assert_eq!(flags.set_nonblocking(path, true), Err(Errno(9)));
        assert_eq!(flags.fcntl(u32::MAX, 4, 0), Err(Errno(9)));
        assert_eq!(v.flags(reader).unwrap(), 0);
    }
}
