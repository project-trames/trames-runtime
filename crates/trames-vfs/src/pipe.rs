// SPDX-License-Identifier: GPL-3.0-or-later
//! Separate owner inode projection from the actual shared pipe endpoint.
use super::*;
use core::sync::atomic::AtomicBool;
use trames_kernel_files::pipe::{quota::Privileges, PipeData};

pub(super) fn privileges(caller: &Credentials) -> Privileges {
    Privileges::from_caps(|cap| caller.has_cap(cap))
}

/// Stable pipe identity shared by inode aliases, including overlay copies.
/// It owns no endpoint and contains no inode/namespace control references.
#[derive(Clone)]
pub(super) struct Pipe {
    pub(super) inode: u64,
    pub(super) data: Arc<PipeResource>,
}
impl Pipe {
    pub(super) fn charged(
        inode: u64,
        ids: &descriptor_factory::OpenIds,
        uid: u32,
        caps: Privileges,
        flags: u32,
    ) -> Result<Self> {
        let user = ids.pipe_users.lock().unwrap().get(uid);
        let mut data = PipeData::charged(user, caps)?;
        if flags & trames_kernel_files::pipe::watch::FLAG != 0 {
            data.enable_notifications();
        }
        Ok(Self {
            inode,
            data: Arc::new(PipeResource::with_data(data)),
        })
    }
    pub(super) fn new(inode: u64) -> Self {
        Self {
            inode,
            data: Arc::new(PipeResource::new()),
        }
    }
}

/// A real endpoint reference, unlike a poll/byte capability. Cloning this Arc
/// does not open another reader/writer. Its final drop closes the original end
/// on the dropping thread and notifies peers after releasing the pipe lock.
/// Inode/namespace and full OFD lifetime are separate; no owner Rc lives here.
pub struct PipeEndpoint {
    pub(super) data: Arc<PipeResource>,
    pub(super) read: bool,
    pub(super) write: bool,
    pub(super) initial_write_epoch: u64,
    wait_epoch: u64,
    waiting: AtomicBool,
}
impl PipeEndpoint {
    fn open(data: Arc<PipeResource>, flags: u32, fifo: bool) -> Result<Arc<Self>> {
        let admission = data.lock().unwrap().open(flags, fifo)?;
        Ok(Self::admitted(data, admission))
    }
    fn admitted(
        data: Arc<PipeResource>,
        admission: trames_kernel_files::pipe::Admission,
    ) -> Arc<Self> {
        let trames_kernel_files::pipe::Admission {
            read,
            write,
            initial_write_epoch,
            waiting,
        } = admission;
        Arc::new(Self {
            data,
            read,
            write,
            initial_write_epoch,
            wait_epoch: waiting.unwrap_or(0),
            waiting: AtomicBool::new(waiting.is_some()),
        })
    }
    pub(super) fn anonymous(data: Arc<PipeResource>, read: bool, write: bool) -> Arc<Self> {
        let access = if read && write {
            2
        } else if write {
            1
        } else {
            0
        };
        Self::open(data, access, false).expect("anonymous pipe end has no FIFO admission")
    }
    pub(super) fn has_waiter(&self) -> bool {
        self.waiting.load(Ordering::Relaxed)
    }
    pub(super) fn peer_ready(&self) -> bool {
        self.data
            .lock()
            .unwrap()
            .open_ready(self.read, self.wait_epoch)
    }
    pub(super) fn open_ready(&self) -> bool {
        if !self.has_waiter() {
            return true;
        }
        let ready = self.peer_ready();
        if ready {
            // Only a monotonic "FIFO handshake already completed" bit.
            // Epoch is immutable; actual resource publication uses pipe lock.
            self.waiting.store(false, Ordering::Relaxed);
        }
        ready
    }
}
impl Drop for PipeEndpoint {
    fn drop(&mut self) {
        self.data.lock().unwrap().close(self.read, self.write);
    }
}

/// Shared endpoint and inode ownership. Metadata and endpoint last release can
/// both occur on a worker; snapshots still do not open another pipe end.
pub(super) struct PipeEnd {
    pub(super) endpoint: Arc<PipeEndpoint>,
    pub(super) pipe: Pipe,
    // Anonymous pipe inode; named FIFO descriptions already hold their Node.
    // Metadata does not define the shared resource or its last-close point.
    pub(super) metadata: Option<NodeRef>,
}
impl PipeEnd {
    pub(super) fn open(pipe: &Pipe, flags: u32, vfs: &Vfs) -> Result<Option<Arc<Self>>> {
        if flags & O_PATH != 0 {
            return Ok(None);
        }
        let data = pipe.data.clone();
        let user = vfs
            .next_open
            .pipe_users
            .lock()
            .unwrap()
            .get(vfs.credentials.uid);
        let admission =
            data.lock()
                .unwrap()
                .open_fifo(flags, user, privileges(&vfs.credentials))?;
        let endpoint = PipeEndpoint::admitted(data, admission);
        // open checks direct I/O support after FIFO peer admission. A
        // blocking handshake completes this check in FifoOpen::finish.
        if flags & O_DIRECT != 0 && !endpoint.has_waiter() {
            return Err(Errno(22));
        }
        Ok(Some(Arc::new(Self {
            pipe: pipe.clone(),
            endpoint,
            metadata: None,
        })))
    }
    pub(super) fn new(pipe: Pipe, read: bool, write: bool, metadata: Option<NodeRef>) -> Arc<Self> {
        let data = pipe.data.clone();
        let endpoint = PipeEndpoint::anonymous(data, read, write);
        Arc::new(Self {
            pipe,
            endpoint,
            metadata,
        })
    }
}
impl core::ops::Deref for PipeEnd {
    type Target = PipeEndpoint;
    fn deref(&self) -> &PipeEndpoint {
        &self.endpoint
    }
}

pub struct KeySink(alloc::sync::Weak<PipeResource>);
impl trames_kernel_files::pipe::watch::Sink for KeySink {
    fn access<T>(&self, call: impl FnOnce(&mut PipeData) -> T) -> Option<T> {
        self.0.upgrade()?.key_event(call)
    }
}
impl Vfs {
    pub fn watch_key(&self, keys: &SessionKeys, args: [u64; 6]) -> Result<u64> {
        keys.watch(
            &self.key_registry(),
            &self.credentials,
            args,
            self.descriptor_limit(),
            |fd| {
                let file = self.descriptor_control(fd).ok()?.shared_file();
                let pipe = file.open.pipe.as_ref()?;
                Some(KeySink(Arc::downgrade(&pipe.data)))
            },
        )
    }
}
impl SharedFd {
    pub fn watch_ioctl(
        &self,
        request: u32,
        arg: u64,
        caller: &Credentials,
        memory: &impl trames_memory::CpuMemory,
    ) -> Result<u64> {
        use trames_kernel_files::pipe::watch;
        let pipe = self.open.pipe.as_ref().ok_or(Errno(25))?;
        match request {
            watch::SET_SIZE => pipe
                .data
                .lock()
                .unwrap()
                .set_watch_size(arg as u32, privileges(caller))?,
            watch::SET_FILTER => {
                if !pipe.data.lock().unwrap().notification() {
                    return Err(Errno(19));
                }
                let filters = watch::Filters::import(arg, |at, bytes| {
                    memory.read(at, bytes).map_err(|_| Errno(14))
                })?;
                pipe.data.lock().unwrap().set_watch_filter(filters)?;
            }
            _ => return Err(Errno(25)),
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicUsize;

    #[test]
    fn pipe_budget_survives_fork_alias_and_fixed_file_transfer() {
        let mut root = Vfs::default();
        root.set_runtime_info(1, RuntimeInfo::default());
        let hard = root
            .open_at(AT_FDCWD, b"/proc/sys/fs/pipe-user-pages-hard", 2, 0)
            .unwrap();
        let soft = root
            .open_at(AT_FDCWD, b"/proc/sys/fs/pipe-user-pages-soft", 2, 0)
            .unwrap();
        let max = root
            .open_at(AT_FDCWD, b"/proc/sys/fs/pipe-max-size", 2, 0)
            .unwrap();
        assert_eq!(root.pread(hard, 40, 0).unwrap(), b"0\n");
        assert_eq!(root.pread(soft, 40, 0).unwrap(), b"16384\n");
        assert_eq!(root.pwrite(max, b"32769", 0), Ok(5));
        assert_eq!(root.pread(max, 40, 0).unwrap(), b"65536\n");
        assert_eq!(root.pwrite(hard, b"16", 0), Ok(2));
        let mut v = root.clone();
        v.credentials = Credentials::user(1000, 1000);
        assert_eq!(v.pwrite(soft, b"1", 0), Err(Errno(13)));
        let [r, w] = v.pipe(0).unwrap();
        let alias = v.dup(w, 0, false).unwrap();
        let mut child = v.clone();
        for fd in [r, w, alias] {
            v.close(fd).unwrap();
        }
        assert_eq!(v.pipe(0), Err(Errno(23)));
        child.credentials = Credentials::user(2000, 2000);
        let [a, b] = child.pipe(0).unwrap();
        let control = child.descriptor_control(alias).unwrap();
        // The new caller already uses all of its own allowance.
        assert_eq!(
            control.short(alias, 1031, 4096, &child.credentials),
            Ok(4096)
        );
        assert_eq!(
            control.short(alias, 1031, 65536, &child.credentials),
            Ok(65536)
        );
        drop(control);
        for fd in [r, w, alias, a, b] {
            child.close(fd).unwrap();
        }
        let factory = v.descriptor_factory();
        let staged = factory.uring_output();
        let [r, w] = staged.pipe(O_DIRECT).unwrap();
        let fixed = staged.files().uring_file(w).unwrap();
        drop(staged);
        assert_ne!(r, w);
        assert_eq!(v.pipe(0), Err(Errno(23)));
        let installed = factory.files().install_uring_file(&fixed, false).unwrap();
        drop(fixed);
        assert_eq!(v.pipe(0), Err(Errno(23)));
        v.close(installed).unwrap();
        let pair = v.pipe(0).unwrap();
        assert_eq!(v.pipe(0), Err(Errno(23)));
        for fd in pair {
            v.close(fd).unwrap();
        }
        // A separate instance with the same numeric UID has its own policy.
        let mut other = Vfs::default();
        other.credentials = v.credentials.clone();
        other.pipe(0).unwrap();
        other.pipe(0).unwrap();
    }

    #[test]
    fn pipe_quota_rolls_back_failed_publication_and_concurrent_growth() {
        use trames_kernel_files::pipe::quota::Setting;
        let mut v = Vfs::default();
        v.credentials = Credentials::user(1001, 1001);
        let policy = v.next_open.pipe_users.lock().unwrap().limits.clone();
        policy.write(Setting::Hard, b"16", 0).unwrap();
        v.set_descriptor_limit(4);
        assert_eq!(v.pipe(0), Err(Errno(24)));
        v.set_descriptor_limit(1024);
        let factory = v.descriptor_factory();
        assert_eq!(
            factory.pipe_with_output(0, |_| Err(Errno(14))),
            Err(Errno(14))
        );
        let pending = factory.prepare_pipe(0).unwrap();
        assert_eq!(v.pipe(0), Err(Errno(23)));
        drop(pending);
        policy.write(Setting::Hard, b"128", 0).unwrap();
        let mut pairs = std::thread::scope(|s| {
            (0..24)
                .map(|_| s.spawn(|| factory.pipe(0)))
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|j| match j.join().unwrap() {
                    Ok(pair) => Some(pair),
                    Err(e) => {
                        assert_eq!(e, Errno(23));
                        None
                    }
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(pairs.len(), 8);
        policy.write(Setting::Hard, b"160", 0).unwrap();
        let successes = std::thread::scope(|s| {
            pairs
                .iter()
                .map(|&[r, _]| {
                    let factory = &factory;
                    s.spawn(move || {
                        factory.descriptor_control(r).unwrap().short(
                            r,
                            1031,
                            131072,
                            &factory.credentials,
                        )
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|j| match j.join().unwrap() {
                    Ok(131072) => 1,
                    Err(Errno(1)) => 0,
                    value => panic!("{value:?}"),
                })
                .sum::<usize>()
        });
        assert_eq!(successes, 2);
        assert_eq!(v.pipe(0), Err(Errno(23)));
        for pair in pairs.drain(..) {
            for fd in pair {
                v.close(fd).unwrap();
            }
        }
        policy.write(Setting::Hard, b"16", 0).unwrap();
        assert!(v.pipe(0).is_ok());
    }

    #[test]
    fn shared_named_fifo_poll_uses_pipe_data_and_hangup_instead_of_regular_file_readiness() {
        let mut v = Vfs::default();
        v.mknod_at(AT_FDCWD, b"/fifo", 0o10666, 0).unwrap();
        let reader = v.open_at(AT_FDCWD, b"/fifo", O_NONBLOCK, 0).unwrap();
        let poll = v
            .shared_files()
            .lookup(reader)
            .unwrap()
            .unwrap()
            .direct_poll()
            .unwrap();
        assert_eq!(v.poll(reader, 1), 0);
        assert_eq!(poll.poll_ready(1), Some(0));
        let writer = v.open_at(AT_FDCWD, b"/fifo", 1 | O_NONBLOCK, 0).unwrap();
        v.write(writer, b"x").unwrap();
        assert_eq!(poll.poll_ready(1), Some(1));
        v.close(writer).unwrap();
        assert_eq!(poll.poll_ready(1), Some(17));
        assert_eq!(v.read(reader, 1).unwrap(), b"x");
        assert_eq!(poll.poll_ready(1), Some(16));
    }
    #[test]
    fn complete_pipe_end_releases_inode_and_eof_on_the_last_worker() {
        fn shared<T: Send + Sync>() {}
        shared::<PipeEnd>();
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(0).unwrap();
        let end = v
            .descriptor(writer)
            .unwrap()
            .open
            .borrow()
            .pipe
            .clone()
            .unwrap();
        let inode = Arc::downgrade(end.metadata.as_ref().unwrap());
        let data = end.data.clone();
        v.close(reader).unwrap();
        v.close(writer).unwrap();
        drop(v);
        assert!(inode.upgrade().is_some());
        assert_eq!(data.lock().unwrap().writers, 1);
        let copy = end.clone();
        std::thread::spawn(move || drop(end)).join().unwrap();
        assert_eq!(data.lock().unwrap().writers, 1);
        std::thread::spawn(move || drop(copy)).join().unwrap();
        assert_eq!(data.lock().unwrap().writers, 0);
        assert_eq!(data.lock().unwrap().read(1).unwrap(), b"");
        assert!(inode.upgrade().is_none());
    }

    fn identity(v: &Vfs, path: &[u8]) -> Pipe {
        let path = v.resolve_final(AT_FDCWD, path, true).unwrap();
        let node = v.node(&path).unwrap();
        let Content::Fifo(pipe) = &node.borrow().content else {
            panic!("FIFO inode")
        };
        pipe.clone()
    }

    #[test]
    fn fifo_inode_identity_is_shared_without_owning_an_open_endpoint() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Pipe>();
        let mut v = Vfs::default();
        v.mknod_at(AT_FDCWD, b"/fifo", 0o10666, 0).unwrap();
        let pipe = identity(&v, b"/fifo");
        let path_fd = v.open_at(AT_FDCWD, b"/fifo", O_PATH, 0).unwrap();
        let copy = pipe.clone();
        std::thread::spawn(move || {
            assert_eq!(
                (copy.data.lock().unwrap().readers, copy.inode),
                (0, pipe.inode)
            );
            assert!(Arc::ptr_eq(&copy.data, &pipe.data));
            let reader = PipeEndpoint::open(copy.data.clone(), O_NONBLOCK, true).unwrap();
            let writer = PipeEndpoint::open(copy.data.clone(), 1 | O_NONBLOCK, true).unwrap();
            assert_eq!(copy.data.lock().unwrap().write(b"shared"), Ok(6));
            assert_eq!(copy.data.lock().unwrap().read(6).unwrap(), b"shared");
            drop((reader, writer));
            let data = copy.data.lock().unwrap();
            assert_eq!((data.readers, data.writers), (0, 0));
        })
        .join()
        .unwrap();
        assert!(v.descriptor(path_fd).unwrap().open.borrow().pipe.is_none());
    }

    #[test]
    fn fifo_hardlinks_and_replacement_preserve_resources_without_pinning_deleted_inode() {
        let mut v = Vfs::default();
        v.mknod_at(AT_FDCWD, b"/fifo", 0o10666, 0).unwrap();
        v.link_at(AT_FDCWD, b"/fifo", AT_FDCWD, b"/alias").unwrap();
        let old = identity(&v, b"/fifo");
        let old_node = Arc::downgrade(&v.node(b"/fifo").unwrap());
        assert!(Arc::ptr_eq(&old.data, &identity(&v, b"/alias").data));
        let reader = v.open_at(AT_FDCWD, b"/alias", O_NONBLOCK, 0).unwrap();
        let writer = v.open_at(AT_FDCWD, b"/fifo", 1 | O_NONBLOCK, 0).unwrap();
        v.unlink_at(AT_FDCWD, b"/fifo", false).unwrap();
        v.mknod_at(AT_FDCWD, b"/fifo", 0o10666, 0).unwrap();
        assert!(!Arc::ptr_eq(&old.data, &identity(&v, b"/fifo").data));
        assert_eq!(
            v.open_at(AT_FDCWD, b"/fifo", 1 | O_NONBLOCK, 0),
            Err(Errno(6))
        );
        v.write(writer, b"old pipe").unwrap();
        assert_eq!(v.read(reader, 32).unwrap(), b"old pipe");
        v.unlink_at(AT_FDCWD, b"/alias", false).unwrap();
        v.close(reader).unwrap();
        v.close(writer).unwrap();
        assert!(old_node.upgrade().is_none());
        let data = old.data.lock().unwrap();
        assert_eq!((data.readers, data.writers), (0, 0));
        assert!(data.buffered() == 0);
    }

    #[test]
    fn overlay_fifo_aliases_share_bytes_and_self_splice_detection() {
        let mut v = Vfs::default();
        for dir in [b"/lower".as_slice(), b"/upper", b"/work", b"/merged"] {
            v.mkdir_at(AT_FDCWD, dir, 0o755).unwrap();
        }
        v.mknod_at(AT_FDCWD, b"/lower/fifo", 0o10666, 0).unwrap();
        v.mount(
            None,
            b"/merged",
            Some(b"overlay"),
            0,
            Some(b"lowerdir=/lower,upperdir=/upper,workdir=/work"),
        )
        .unwrap();
        let reader = v.open_at(AT_FDCWD, b"/lower/fifo", O_NONBLOCK, 0).unwrap();
        let writer = v
            .open_at(AT_FDCWD, b"/merged/fifo", 1 | O_NONBLOCK, 0)
            .unwrap();
        assert!(Arc::ptr_eq(
            &identity(&v, b"/lower/fifo").data,
            &identity(&v, b"/merged/fifo").data
        ));
        v.write(writer, b"overlay pipe").unwrap();
        assert_eq!(v.splice(reader, writer, 12, None, None), Err(Errno(22)));
        assert_eq!(v.read(reader, 32).unwrap(), b"overlay pipe");
        v.close(writer).unwrap();
        assert!(v.read(reader, 1).unwrap().is_empty());
    }

    fn watch_pipe(v: &mut Vfs) -> [u32; 2] {
        let fds = v.pipe(0x80 | O_NONBLOCK).unwrap();
        let file = v.descriptor_control(fds[0]).unwrap().shared_file();
        file.open
            .pipe
            .as_ref()
            .unwrap()
            .data
            .lock()
            .unwrap()
            .set_watch_size(1, Privileges::default())
            .unwrap();
        fds
    }

    #[test]
    fn key_watch_limit_follows_last_open_end_and_original_real_uid() {
        let mut v = Vfs::default();
        let [r, w] = watch_pipe(&mut v);
        let [a, b] = watch_pipe(&mut v);
        let alias = v.dup(r, 0, false).unwrap();
        let keys = SessionKeys::default();
        let id = keys.join(&v.key_registry(), &v.credentials, None).unwrap();
        let add = |v: &Vfs, fd: u32| v.watch_key(&keys, [32, id, fd.into(), 9, 0, 0]);
        v.set_descriptor_limit(1);
        assert_eq!(add(&v, r), Ok(0));
        assert_eq!(add(&v, w), Err(Errno(16)));
        assert_eq!(add(&v, b), Err(Errno(11)));
        v.close(r).unwrap();
        v.close(w).unwrap();
        assert_eq!(add(&v, b), Err(Errno(11)));
        v.close(alias).unwrap();
        assert_eq!(add(&v, b), Ok(0));
        keys.retire();
        assert_eq!(v.read(a, 16).unwrap(), [0, 0, 0, 0, 8, 9, 0, 0]);
        let next = keys.join(&v.key_registry(), &v.credentials, None).unwrap();
        assert_eq!(v.watch_key(&keys, [32, next, a.into(), 1, 0, 0]), Ok(0));
    }

    #[test]
    fn key_watch_does_not_splice_or_consume_partial_records() {
        let mut v = Vfs::default();
        let [r, w] = watch_pipe(&mut v);
        let [a, b] = v.pipe(O_NONBLOCK).unwrap();
        let keys = SessionKeys::default();
        let id = keys.join(&v.key_registry(), &v.credentials, None).unwrap();
        v.watch_key(&keys, [32, id, w.into(), 3, 0, 0]).unwrap();
        keys.clear(&v.key_registry(), &v.credentials, id as i32)
            .unwrap();
        assert_eq!(v.splice(r, b, 16, None, None), Err(Errno(22)));
        v.write(b, b"normal").unwrap();
        assert_eq!(v.splice(a, w, 16, None, None), Err(Errno(22)));
        assert_eq!(v.read(a, 6).unwrap(), b"normal");
        let reader = v.direct_descriptors().get(r).unwrap().clone();
        let reply = reader.read_reply(16).unwrap().unwrap();
        let (_, mut pos) = reply.into_parts();
        pos.record(7);
        drop(pos);
        assert_eq!(v.read(r, 15), Err(Errno(105)));
        assert_eq!(v.read(r, 16).unwrap().len(), 16);
    }

    #[test]
    fn key_watch_callback_can_reenter_key_graph_and_read_pipe() {
        struct Reenter {
            reader: DirectFd,
            registry: Arc<KeyRegistry>,
            keys: SessionKeys,
            creds: Credentials,
            count: AtomicUsize,
        }
        impl IoWake for Reenter {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                self.keys
                    .access(&self.registry, &self.creds, -3, KeyOperation::Read)
                    .unwrap();
                assert_eq!(self.reader.read(16).unwrap().len(), 16);
                self.count.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut v = Vfs::default();
        let [r, w] = watch_pipe(&mut v);
        let keys = SessionKeys::default();
        let id = keys.join(&v.key_registry(), &v.credentials, None).unwrap();
        v.watch_key(&keys, [32, id, w.into(), 3, 0, 0]).unwrap();
        let target = Arc::new(Reenter {
            reader: v.direct_descriptors().get(r).unwrap().clone(),
            registry: v.key_registry(),
            keys: keys.clone(),
            creds: v.credentials.clone(),
            count: AtomicUsize::new(0),
        });
        let erased: Arc<dyn IoWake> = target.clone();
        let signal = IoSignal::new(1, Arc::downgrade(&erased));
        let subscriptions = target.reader.subscribe(&signal);
        keys.clear(&v.key_registry(), &v.credentials, id as i32)
            .unwrap();
        assert_eq!(target.count.load(Ordering::Relaxed), 1);
        drop(subscriptions);
    }

    struct Wake {
        reader: DirectFd,
        calls: AtomicUsize,
    }
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            // A final-close notification may reenter the same pipe on this
            // thread. This must not run while PipeData is still locked.
            assert!(self.reader.read(1).unwrap().is_empty());
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[test]
    fn final_shared_endpoint_drop_on_worker_wakes_peer_without_owner_projection() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<PipeEndpoint>();
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(O_NONBLOCK).unwrap();
        let bytes = v.direct_descriptors();
        let lease = v.retain_uring_fd(writer).unwrap().pipe_endpoint().unwrap();
        let end = v
            .descriptor(writer)
            .unwrap()
            .open
            .borrow()
            .pipe
            .as_ref()
            .unwrap()
            .clone();
        let data = end.data.clone();
        let metadata = end.metadata.clone().unwrap();
        drop(end);
        v.close(writer).unwrap();
        assert_eq!(v.read(reader, 1), Err(Errno(11)));
        assert_eq!(data.lock().unwrap().writers, 1);
        let wake = Arc::new(Wake {
            reader: bytes.get(reader).unwrap().clone(),
            calls: AtomicUsize::new(0),
        });
        let erased: Arc<dyn IoWake> = wake.clone();
        let signal = IoSignal::new(7, Arc::downgrade(&erased));
        let subscription = bytes.get(reader).unwrap().subscribe(&signal);
        std::thread::spawn(move || drop(lease)).join().unwrap();
        assert!(signal.ready());
        assert_eq!(wake.calls.load(Ordering::Relaxed), 1);
        assert_eq!(data.lock().unwrap().writers, 0);
        assert_eq!(bytes.get(reader).unwrap().poll_ready(1), Some(16));
        assert!(v.read(reader, 1).unwrap().is_empty());
        drop(subscription);
        // Metadata and byte/poll capabilities are still alive here; none of
        // them counts as a writer or requires an owner acknowledgement.
        assert_eq!(metadata.borrow().mode, 0o10600);
    }
    #[test]
    fn aliases_and_shared_leases_count_one_end_but_independent_opens_count_twice() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(0).unwrap();
        let alias = v.dup(writer, 0, false).unwrap();
        let lease = v.retain_uring_fd(writer).unwrap().pipe_endpoint().unwrap();
        let data = lease.data.clone();
        let clones: Vec<_> = (0..8).map(|_| lease.clone()).collect();
        assert_eq!(data.lock().unwrap().writers, 1);
        v.close(writer).unwrap();
        v.close(alias).unwrap();
        let other = PipeEndpoint::anonymous(data.clone(), false, true);
        assert_eq!(data.lock().unwrap().writers, 2);
        drop(other);
        drop(lease);
        assert_eq!(data.lock().unwrap().writers, 1);
        let gate = Arc::new(std::sync::Barrier::new(clones.len()));
        let mut threads = Vec::new();
        for lease in clones {
            let gate = gate.clone();
            threads.push(std::thread::spawn(move || {
                gate.wait();
                drop(lease);
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(data.lock().unwrap().writers, 0);
        assert!(v.read(reader, 1).unwrap().is_empty());
    }
    #[test]
    fn byte_poll_flags_and_subscriptions_do_not_hold_pipe_endpoints_open() {
        struct Target;
        impl IoWake for Target {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(O_NONBLOCK).unwrap();
        let fd = v.direct_descriptors();
        let flags = v.fd_flags_snapshot();
        let epoll = v.epoll_create(0).unwrap();
        v.epoll_ctl(epoll, 1, reader, 1, 42).unwrap();
        let polls = v.direct_descriptors();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let signal = IoSignal::new(7, Arc::downgrade(&target));
        let subscription = fd.get(reader).unwrap().subscribe(&signal);
        v.close(writer).unwrap();
        assert!(signal.ready());
        assert_eq!(flags.fcntl(writer, 3, 0), Err(Errno(9)));
        assert!(fd.get(reader).unwrap().read(1).unwrap().is_empty());
        assert_eq!(
            polls.get(epoll).unwrap().epoll_wait(1).unwrap(),
            vec![(16, 42)]
        );
        drop(subscription);
    }
    #[test]
    fn fifo_open_handshake_survives_peer_open_and_close_before_retry() {
        let data = Arc::new(PipeResource::new());
        assert!(matches!(
            PipeEndpoint::open(data.clone(), 1 | O_NONBLOCK, true),
            Err(Errno(6))
        ));
        assert_eq!(data.lock().unwrap().writers, 0);
        let reader = PipeEndpoint::open(data.clone(), 0, true).unwrap();
        assert!(reader.has_waiter() && !reader.open_ready());
        let writer_data = data.clone();
        std::thread::spawn(move || {
            drop(PipeEndpoint::open(writer_data, 1 | O_NONBLOCK, true).unwrap());
        })
        .join()
        .unwrap();
        assert!(reader.open_ready());
        assert!(!reader.has_waiter());
        assert_eq!(data.lock().unwrap().writers, 0);
        assert!(data.lock().unwrap().read(1).unwrap().is_empty());
        drop(reader);
        let writer = PipeEndpoint::open(data.clone(), 1, true).unwrap();
        assert!(writer.has_waiter() && !writer.open_ready());
        drop(PipeEndpoint::open(data.clone(), O_NONBLOCK, true).unwrap());
        assert!(writer.open_ready());
        assert_eq!(data.lock().unwrap().write(b"x"), Err(Errno(32)));
    }
    #[test]
    fn racing_fifo_nonblocking_open_and_last_reader_close_preserves_counts() {
        for _ in 0..128 {
            let data = Arc::new(PipeResource::new());
            let reader = PipeEndpoint::open(data.clone(), O_NONBLOCK, true).unwrap();
            let gate = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let data = &data;
                let gate = &gate;
                scope.spawn(move || {
                    gate.wait();
                    drop(reader);
                });
                gate.wait();
                let writer = PipeEndpoint::open(data.clone(), 1 | O_NONBLOCK, true);
                assert!(writer.is_ok() || matches!(writer, Err(Errno(6))));
                drop(writer);
            });
            let p = data.lock().unwrap();
            assert_eq!((p.readers, p.writers), (0, 0));
        }
    }
    #[test]
    fn empty_pipe_write_after_reader_close_has_no_effect() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(O_NONBLOCK).unwrap();
        let fds = v.direct_descriptors();
        v.close(reader).unwrap();
        assert_eq!(v.write(writer, b""), Ok(0));
        assert_eq!(fds.get(writer).unwrap().write(b""), Ok(0));
        assert_eq!(v.write(writer, b"x"), Err(Errno(32)));
    }

    #[test]
    fn final_reader_drop_on_worker_produces_epipe_and_releases_last_buffer() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(O_NONBLOCK).unwrap();
        let bytes = v.direct_descriptors();
        let lease = v.retain_uring_fd(reader).unwrap().pipe_endpoint().unwrap();
        let data = lease.data.clone();
        v.write(writer, b"buffered").unwrap();
        v.close(reader).unwrap();
        assert_eq!(v.write(writer, b"still open"), Ok(10));
        std::thread::spawn(move || drop(lease)).join().unwrap();
        assert_eq!(v.write(writer, b"closed"), Err(Errno(32)));
        // The last reader is gone, but the pipe still has room. Linux reports
        // the error unconditionally and writability when requested.
        assert_eq!(bytes.get(writer).unwrap().poll_ready(0), Some(8));
        assert_eq!(bytes.get(writer).unwrap().poll_ready(4), Some(8 | 4));
        v.close(writer).unwrap();
        let p = data.lock().unwrap();
        assert_eq!((p.readers, p.writers), (0, 0));
        assert!(p.buffered() == 0);
    }
}
