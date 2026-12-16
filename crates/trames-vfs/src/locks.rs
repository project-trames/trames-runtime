// SPDX-License-Identifier: GPL-3.0-or-later
//! POSIX byte-range advisory locks. Inode-owned state, process-owned ranges.
use super::*;
use alloc::sync::Weak;
use trames_shared::{
    registry::{Registration, Registry as WeakIndex},
    state::Catalog,
};

use trames_kernel_files::locks::{Error, Ranges, Wait, WaitGraph};
pub use trames_kernel_files::locks::{RecordLock, OFD_LOCK_OWNER};

pub(super) fn errno(error: Error) -> Errno {
    Errno(error.errno())
}

/// Only registration and process exit visit the registry. Ordinary lock
/// queries, changes and close serialize on the individual inode.
#[derive(Default)]
pub(super) struct Registry(
    WeakIndex<usize, Weak<Records>>,
    Catalog<WaitGraph<Arc<Records>>>,
);

/// A POSIX request pins its OFD, but must not pin the caller's entire
/// files_struct. Recheck the slot at grant time. Never retarget the operation.
#[derive(Clone)]
pub(super) struct Binding {
    files: Weak<fd_table::Membership>,
    fd: u32,
}
impl Binding {
    // Pin outside the inode transaction. A concurrent last table owner
    // may retire the same OFD when this temporary reference goes away.
    fn pin<'a>(&self, file: &'a SharedFd) -> impl Fn() -> bool + 'a {
        let files = self.files.upgrade();
        let fd = self.fd;
        let open = &file.open;
        move || files.as_ref().is_some_and(|m| m.refers_to(fd, open))
    }
}
struct WaitRegistration {
    registry: Arc<Registry>,
    edge: Arc<Wait<Arc<Records>>>,
    file: SharedFd,
    binding: Binding,
}
impl Drop for WaitRegistration {
    fn drop(&mut self) {
        if self.edge.posix() {
            self.registry.1.edit(|graph| graph.remove(&self.edge));
        }
    }
}
impl Registry {
    fn create(&self) -> Arc<Records> {
        Arc::new_cyclic(|owner: &Weak<Records>| {
            let key = owner.as_ptr() as usize;
            Records(
                Default::default(),
                Default::default(),
                Some(
                    self.0
                        .claim(key, owner.clone())
                        .expect("unique inode lock allocation"),
                ),
            )
        })
    }
    fn release(&self, owner: u32) {
        for records in self.0.snapshot() {
            records.release(owner as u64);
        }
    }
}
#[derive(Default)]
pub(super) struct Records(
    Catalog<Ranges>,
    trames_shared::Published<Arc<readiness::Readiness>>,
    #[allow(dead_code)] // Retires exactly this registration on last close.
    Option<Registration<usize, Weak<Records>>>,
);
impl Records {
    fn notify(&self) {
        if let Some(readiness) = self.1.get() {
            readiness.notify_locked();
        }
    }
    fn release(&self, owner: u64) {
        let changed = self.0.edit(|ranges| ranges.release(owner));
        if changed {
            self.notify();
        }
    }
    pub(super) fn conflict(&self, requested: RecordLock) -> Option<RecordLock> {
        self.0.inspect(|ranges| ranges.conflict(requested))
    }
    fn complete(&self, result: core::result::Result<bool, Error>) -> Result<()> {
        if result.map_err(errno)? {
            self.notify();
        }
        Ok(())
    }
    pub(super) fn set(&self, requested: RecordLock) -> Result<()> {
        self.complete(self.0.edit(|ranges| ranges.set(requested)))
    }
    pub(super) fn set_bound(
        &self,
        requested: RecordLock,
        binding: &Binding,
        file: &SharedFd,
    ) -> Result<()> {
        if requested.owner & OFD_LOCK_OWNER != 0 || requested.kind == 2 {
            return self.set(requested);
        }
        let current = binding.pin(file);
        self.complete(self.0.edit(|ranges| ranges.set_bound(requested, &current)))
    }
}

pub(super) fn normalize(
    kind: u16,
    start: i64,
    length: i64,
    base: u64,
    owner: u32,
) -> Result<RecordLock> {
    RecordLock::normalize(kind, start, length, base, owner).map_err(errno)
}

// Releasing ranges is a last-close operation. A competing initializer
// can discard the same records and OFD id without closing the description.
#[derive(Default)]
pub(super) struct OfdRecords(trames_shared::Published<OfdOwner>);
struct OfdOwner {
    records: Arc<Records>,
    owner: u64,
}
impl Drop for OfdRecords {
    fn drop(&mut self) {
        if let Some(active) = self.0.get() {
            active.records.release(active.owner);
        }
    }
}
impl SharedOpenDescription {
    fn existing_record_locks(&self) -> Option<Arc<Records>> {
        self.metadata_node()
            .and_then(|node| node.borrow().record_locks.get().cloned())
            .or_else(|| self.ofd_records.0.get().map(|owner| owner.records.clone()))
    }
    fn record_locks(&self, registry: &Registry) -> Result<Arc<Records>> {
        if self.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        if let Some(node) = self.metadata_node() {
            return Ok(node
                .borrow()
                .record_locks
                .get_or_publish(|| registry.create())
                .clone());
        }
        if self.kind != FdKind::Socket {
            return Err(Errno(9));
        }
        // A socket has one original open description; dup, fork and SCM_RIGHTS
        // retain it. POSIX and OFD ranges still use distinct owner identities.
        Ok(self
            .ofd_records
            .0
            .get_or_publish(|| OfdOwner {
                records: registry.create(),
                owner: OFD_LOCK_OWNER | self.id,
            })
            .records
            .clone())
    }
    pub(super) fn ofd_record_owner(&self, records: &Arc<Records>) -> u64 {
        self.ofd_records
            .0
            .get_or_publish(|| OfdOwner {
                records: records.clone(),
                owner: OFD_LOCK_OWNER | self.id,
            })
            .owner
    }
}
/// An accepted blocking fcntl owns the original OFD and normalized range, even
/// when a sibling closes/reuses its descriptor or mutates the input structure.
#[derive(Clone)]
pub struct RecordLockRequest {
    records: Arc<Records>,
    requested: RecordLock,
    file: SharedFd,
    binding: Binding,
    registry: Arc<Registry>,
}
impl RecordLockRequest {
    pub fn try_lock(&self) -> Result<()> {
        self.records
            .set_bound(self.requested, &self.binding, &self.file)
    }
    pub fn holder(&self) -> Option<u32> {
        self.records
            .conflict(self.requested)
            .and_then(|r| u32::try_from(r.owner).ok())
    }
    pub fn wait(self) -> Result<RecordWait> {
        let edge = Arc::new(Wait::new(self.records, self.requested));
        if edge.posix() {
            self.registry
                .1
                .edit(|graph| {
                    graph.register(&edge, |wait, holders| {
                        // Inspection may retry. Only contribute holders of the
                        // validated inode version to this graph traversal.
                        let current = wait.resource.0.inspect(|ranges| {
                            let mut found = Vec::new();
                            wait.holders(ranges, &mut found);
                            found
                        });
                        holders.extend(current);
                    })
                })
                .map_err(errno)?;
        }
        Ok(RecordWait(Arc::new(WaitRegistration {
            registry: self.registry,
            edge,
            file: self.file,
            binding: self.binding,
        })))
    }
}
/// Clones retain the normalized request and completion state. POSIX grants
/// check the original slot, but no retry imports the user's flock buffer again.
#[derive(Clone)]
pub struct RecordWait(Arc<WaitRegistration>);
impl RecordWait {
    pub fn try_lock(&self) -> Result<()> {
        let edge = &self.0.edge;
        let current = self.0.binding.pin(&self.0.file);
        let result = edge.resource.0.edit_with_commit(
            |ranges| edge.prepare(ranges, &current),
            |_, result| edge.commit(*result),
        );
        edge.resource.complete(result)
    }
    pub fn holder(&self) -> Option<u32> {
        let edge = &self.0.edge;
        edge.resource.0.inspect(|ranges| edge.holder(ranges))
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.0
            .edge
            .resource
            .1
            .get_or_publish(Arc::default)
            .subscribe(signal)
    }
}

/// One original lock file. It owns no Files/namespace/task projection.
#[derive(Clone)]
pub struct RecordFile {
    file: SharedFd,
    fd: u32,
    context: RecordLockContext,
}
impl RecordFile {
    pub fn visible_pid(&self, owner: u32) -> u32 {
        self.context.visible_pid(owner)
    }
    pub fn flags(&self) -> u32 {
        self.file.open.flags.get()
    }
    fn records(&self) -> Result<Arc<Records>> {
        self.file.open.record_locks(
            self.context
                .registry
                .as_ref()
                .expect("original lock registry"),
        )
    }
    pub fn normalize(
        &self,
        kind: u16,
        whence: u16,
        start: i64,
        length: i64,
        ofd: bool,
    ) -> Result<RecordLock> {
        if kind > 2 {
            return Err(Errno(22));
        }
        let open = &self.file.open;
        if open.flags.get() & O_PATH != 0 {
            return Err(Errno(9));
        }
        let base = match whence {
            0 => 0,
            1 => open.file_position.snapshot(),
            2 => open
                .metadata_node()
                .map_or(0, |node| match &node.borrow().content {
                    Content::File(data) => data.len(),
                    _ => 0,
                }),
            _ => return Err(Errno(22)),
        };
        let mut requested = normalize(kind, start, length, base, self.context.owner)?;
        if ofd {
            requested.owner = open.ofd_record_owner(&self.records()?);
        }
        Ok(requested)
    }
    pub fn conflict(&self, requested: RecordLock) -> Result<Option<RecordLock>> {
        Ok(self.records()?.conflict(requested))
    }
    fn writable(&self, requested: RecordLock) -> Result<()> {
        if !requested.permitted(self.flags()) {
            Err(Errno(9))
        } else {
            Ok(())
        }
    }
    pub fn set(&self, requested: RecordLock) -> Result<()> {
        self.writable(requested)?;
        self.records()?
            .set_bound(requested, &self.context.binding(self.fd), &self.file)
    }
    pub fn request(&self, requested: RecordLock) -> Result<RecordLockRequest> {
        self.writable(requested)?;
        Ok(RecordLockRequest {
            records: self.records()?,
            requested,
            file: self.file.clone(),
            binding: self.context.binding(self.fd),
            registry: self
                .context
                .registry
                .as_ref()
                .expect("original lock registry")
                .clone(),
        })
    }
}
impl Vfs {
    /// Cold admission only, without allocating an inode lock object.
    pub fn shares_record_wait(&self, wait: &RecordWait) -> bool {
        self.fds.entries().values().any(|descriptor| {
            descriptor
                .open
                .borrow()
                .existing_record_locks()
                .is_some_and(|records| Arc::ptr_eq(&records, &wait.0.edge.resource))
        })
    }
    pub fn normalize_ofd_lock(
        &self,
        fd: u32,
        kind: u16,
        whence: u16,
        start: i64,
        length: i64,
    ) -> Result<RecordLock> {
        self.record_file(fd)?
            .normalize(kind, whence, start, length, true)
    }
    pub fn retain_record_lock(&self, fd: u32, requested: RecordLock) -> Result<RecordLockRequest> {
        self.record_file(fd)?.request(requested)
    }
}
/// Live original PID visibility across in-epoch task birth. This
/// owns original shared PID/lock resources, never a coordinator Rc namespace or
/// a process/VFS reference.
#[derive(Clone, Default)]
pub struct RecordLockContext {
    pub owner: u32,
    visible: Option<PidNamespace>,
    files: Weak<fd_table::Membership>,
    registry: Option<Arc<Registry>>,
}
/// Original process-owned lock domain; does not retain any file or task.
#[derive(Clone)]
pub struct ProcessRecordLocks {
    registry: Arc<Registry>,
    owner: u32,
}
impl ProcessRecordLocks {
    pub fn release(&self) {
        self.registry.release(self.owner);
    }
}
impl RecordLockContext {
    pub fn supports_waits(&self) -> bool {
        self.registry.is_some()
    }
    pub(super) fn binding(&self, fd: u32) -> Binding {
        Binding {
            files: self.files.clone(),
            fd,
        }
    }
    pub fn file(&self, fd: u32, file: SharedFd) -> Option<RecordFile> {
        self.registry.as_ref()?;
        Some(RecordFile {
            fd,
            file,
            context: self.clone(),
        })
    }
    pub fn release(&self) {
        if let Some(registry) = &self.registry {
            registry.release(self.owner);
        }
    }
    pub fn visible_pid(&self, owner: u32) -> u32 {
        self.visible
            .as_ref()
            .map_or(owner, |namespace| namespace.local(owner))
    }
}
impl Vfs {
    pub fn record_file(&self, fd: u32) -> Result<RecordFile> {
        let descriptor = self.descriptor(fd)?;
        let file = SharedFd::new(descriptor.open.borrow().shared.clone());
        Ok(self
            .record_lock_context(self.lock_owner)
            .file(fd, file)
            .expect("original VFS lock registry"))
    }
    pub fn process_record_locks(&self, owner: u32) -> ProcessRecordLocks {
        ProcessRecordLocks {
            registry: self.record_locks.clone(),
            owner,
        }
    }
    pub fn record_lock_context(&self, owner: u32) -> RecordLockContext {
        RecordLockContext {
            owner,
            files: Arc::downgrade(
                &self
                    .query
                    .as_ref()
                    .map_or_else(|| self.fds.membership(), |q| &q.files)
                    .0,
            ),
            visible: self.pid_ns.is_nested().then(|| self.pid_ns.clone()),
            registry: Some(self.record_locks.clone()),
        }
    }
    pub(super) fn inode_record_locks(&self, node: &Node) -> Arc<Records> {
        node.record_locks
            .get_or_publish(|| self.record_locks.create())
            .clone()
    }
    pub fn set_lock_owner(&mut self, owner: u32) {
        self.lock_owner = owner;
    }
    pub fn release_process_locks(&self) {
        self.process_record_locks(self.lock_owner).release();
    }
    pub(super) fn release_record_locks(&self, descriptor: &Descriptor) {
        let open = descriptor.open.borrow().shared.clone();
        open.release_record_locks(self.lock_owner);
    }
}
impl SharedOpenDescription {
    pub(super) fn release_record_locks(&self, owner: u32) {
        if let Some(records) = self.existing_record_locks() {
            // Do not allocate or lock a registry for an inode that has never
            // acquired a lock object. Close releases this process's locks even
            // when dup/another process retains the open description.
            records.release(owner as u64);
        }
    }
}
impl Vfs {
    pub fn normalize_lock(
        &self,
        fd: u32,
        kind: u16,
        whence: u16,
        start: i64,
        length: i64,
    ) -> Result<RecordLock> {
        if kind > 2 {
            return Err(Errno(22));
        }
        self.record_file(fd)?
            .normalize(kind, whence, start, length, false)
    }
    pub fn record_lock_conflict(
        &self,
        fd: u32,
        requested: RecordLock,
    ) -> Result<Option<RecordLock>> {
        self.record_file(fd)?.conflict(requested)
    }
    pub fn record_lock_set(&self, fd: u32, requested: RecordLock) -> Result<()> {
        self.record_file(fd)?.set(requested)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_pipe_and_socket_ranges_keep_real_conflicts_and_close_release() {
        for kind in 0..4 {
            let mut v = Vfs::default();
            v.configure_managed_uplink(NetworkMode::Outbound).unwrap();
            v.set_lock_owner(1);
            let (fd, write_fd) = match kind {
                0 => {
                    let fd = v.open_at(AT_FDCWD, b"/", O_DIRECTORY, 0).unwrap();
                    (fd, None)
                }
                1 => {
                    let [r, w] = v.pipe(0).unwrap();
                    (r, Some(w))
                }
                _ => {
                    let fd = v.socket(if kind == 2 { 1 } else { 2 }, 1, 0).unwrap();
                    (fd, Some(fd))
                }
            };
            let alias = v.dup(fd, 0, false).unwrap();
            let read = v.normalize_lock(fd, 0, 0, 3, 7).unwrap();
            v.record_lock_set(fd, read).unwrap();
            let mut peer = v.clone();
            peer.set_lock_owner(2);
            let candidate = peer.normalize_lock(fd, 1, 0, 5, 1).unwrap();
            assert_eq!(
                peer.record_lock_conflict(fd, candidate).unwrap(),
                Some(read)
            );
            if let Some(write_fd) = write_fd {
                let lock = peer.normalize_lock(write_fd, 1, 0, 5, 1).unwrap();
                let request = peer.retain_record_lock(write_fd, lock).unwrap();
                let wait = request.wait().unwrap();
                assert!(v.shares_record_wait(&wait));
                assert_eq!(wait.try_lock(), Err(Errno(11)));
                // Any close by the POSIX owner releases its inode ranges,
                // even though the original OFD remains open in the peer.
                v.close(alias).unwrap();
                std::thread::spawn(move || wait.try_lock())
                    .join()
                    .unwrap()
                    .unwrap();
            } else {
                v.close(alias).unwrap();
                assert_eq!(peer.record_lock_conflict(fd, candidate).unwrap(), None);
                assert_eq!(peer.record_lock_set(fd, candidate), Err(Errno(9)));
            }
            if kind == 1 {
                assert_eq!(v.record_lock_set(fd, candidate), Err(Errno(9)));
                let w = write_fd.unwrap();
                let read = v.normalize_lock(w, 0, 0, 0, 0).unwrap();
                assert_eq!(v.record_lock_set(w, read), Err(Errno(9)));
            }
        }
    }
    #[test]
    fn original_process_lock_domain_releases_on_a_source_executor_with_live_files() {
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/locks", 0x42, 0o600).unwrap();
        let requested = v.normalize_lock(fd, 1, 0, 0, 8).unwrap();
        v.record_lock_set(fd, requested).unwrap();
        let mut peer = v.clone_with_files(true);
        peer.set_lock_owner(2);
        let other = peer.normalize_lock(fd, 1, 0, 0, 8).unwrap();
        assert_eq!(
            peer.record_lock_conflict(fd, other).unwrap(),
            Some(requested)
        );
        let locks = v.process_record_locks(1);
        std::thread::spawn(move || locks.release()).join().unwrap();
        assert_eq!(peer.record_lock_conflict(fd, other).unwrap(), None);
        assert!(v.flags(fd).is_ok() && peer.flags(fd).is_ok());
        peer.record_lock_set(fd, other).unwrap();
        v.process_record_locks(1).release();
        assert_eq!(v.record_lock_conflict(fd, requested).unwrap(), Some(other));
    }
    #[test]
    fn rejected_owner_does_not_release_published_ofd_ranges() {
        let records = Arc::new(Records::default());
        let owner = OFD_LOCK_OWNER | 9;
        let candidate = || OfdOwner {
            records: records.clone(),
            owner,
        };
        let live = OfdRecords::default();
        assert!(live.0.set(candidate()).is_ok());
        let query = normalize(1, 0, 8, 0, 7).unwrap();
        let lock = RecordLock { owner, ..query };
        records.set(lock).unwrap();
        drop(live.0.set(candidate()).unwrap_err());
        assert_eq!(records.conflict(query), Some(lock));
        drop(live);
        assert_eq!(records.conflict(query), None);
    }

    #[test]
    fn ofd_ranges_share_dup_fork_and_retained_lifetime_but_conflict_with_posix() {
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/ofd", 0x42, 0o600).unwrap();
        let alias = v.dup(fd, 0, false).unwrap();
        let mut child = v.clone();
        child.set_lock_owner(2);
        let other = v.open_at(AT_FDCWD, b"/ofd", 2, 0).unwrap();
        let lock = v.normalize_ofd_lock(fd, 1, 0, 0, 8).unwrap();
        v.record_lock_set(fd, lock).unwrap();
        assert_eq!(child.normalize_ofd_lock(alias, 1, 0, 0, 8).unwrap(), lock);
        let distinct = v.normalize_ofd_lock(other, 1, 0, 0, 8).unwrap();
        assert_ne!(distinct.owner, lock.owner);
        assert_eq!(v.record_lock_set(other, distinct), Err(Errno(11)));
        let posix = v.normalize_lock(fd, 1, 0, 0, 8).unwrap();
        assert_eq!(v.record_lock_set(fd, posix), Err(Errno(11)));
        v.close(alias).unwrap();
        v.release_process_locks();
        assert_eq!(v.record_lock_conflict(other, distinct).unwrap(), Some(lock));
        let mut epoch = FileEpoch::default();
        let files = epoch.capture(&child, true);
        let accepted = files.get(fd).unwrap();
        v.close(fd).unwrap();
        child.close(fd).unwrap();
        child.close(alias).unwrap();
        assert_eq!(v.record_lock_conflict(other, distinct).unwrap(), Some(lock));
        drop(accepted);
        assert_eq!(v.record_lock_conflict(other, distinct).unwrap(), None);
        v.record_lock_set(other, distinct).unwrap();
        // A prepared weak cache cannot keep a closed OFD's ranges alive.
        v.close(other).unwrap();
        child.close(other).ok();
    }
    #[test]
    fn record_range_rejects_negative_start_before_computing_end() {
        assert_eq!(normalize(1, -4, 1, 0, 1), Err(Errno(22)));
    }
    #[test]
    fn record_range_validates_seek_base_before_backwards_length() {
        assert_eq!(normalize(1, i64::MAX - 9, -1, 10, 1), Err(Errno(75)));
    }
    #[test]
    fn record_range_at_the_last_byte_extends_through_eof() {
        assert_eq!(normalize(1, i64::MAX, 1, 0, 1).unwrap().end, u64::MAX);
    }
    #[test]
    fn backward_ranges_readers_and_overflow_are_checked() {
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/locks", 0x42, 0o600).unwrap();
        v.write(fd, &[0; 24]).unwrap();
        let lock = v.normalize_lock(fd, 0, 2, -4, -8).unwrap();
        assert_eq!((lock.start, lock.end), (12, 20));
        v.record_lock_set(fd, lock).unwrap();
        let mut child = v.clone();
        child.set_lock_owner(2);
        let reader = child.normalize_lock(fd, 0, 0, 12, 8).unwrap();
        assert_eq!(child.record_lock_conflict(fd, reader).unwrap(), None);
        child.record_lock_set(fd, reader).unwrap();
        let writer = child.normalize_lock(fd, 1, 0, 12, 8).unwrap();
        assert_eq!(
            child
                .record_lock_conflict(fd, writer)
                .unwrap()
                .unwrap()
                .owner,
            1
        );
        assert_eq!(child.record_lock_set(fd, writer), Err(Errno(11)));
        assert_eq!(v.normalize_lock(fd, 1, 0, -1, 0), Err(Errno(22)));
        assert_eq!(v.normalize_lock(fd, 1, 0, i64::MAX, 2), Err(Errno(75)));
        child.close(fd).unwrap();
        assert_eq!(
            v.node(b"/locks")
                .unwrap()
                .borrow()
                .record_locks
                .get()
                .unwrap()
                .0
                .inspect(|ranges| ranges.as_slice().len()),
            1
        );
        v.close(fd).unwrap();
        assert_eq!(
            v.node(b"/locks")
                .unwrap()
                .borrow()
                .record_locks
                .get()
                .unwrap()
                .0
                .inspect(|ranges| ranges.as_slice().len()),
            0
        );
    }
    #[test]
    fn competing_writers_commit_once_and_readers_can_share() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Records>();
        send_sync::<Registry>();
        send_sync::<RecordLockContext>();
        let records = Records::default();
        let gate = std::sync::Barrier::new(2);
        let outcomes = [
            core::sync::atomic::AtomicU32::new(0),
            core::sync::atomic::AtomicU32::new(0),
        ];
        std::thread::scope(|scope| {
            for owner in 1..=2 {
                let (records, gate, outcomes) = (&records, &gate, &outcomes);
                scope.spawn(move || {
                    for _ in 0..512 {
                        gate.wait();
                        let lock = RecordLock {
                            kind: 1,
                            start: 4,
                            end: 12,
                            owner,
                        };
                        let result = records.set(lock);
                        assert!(result == Ok(()) || result == Err(Errno(11)));
                        outcomes[owner as usize - 1]
                            .store(u32::from(result.is_ok()), Ordering::Relaxed);
                        gate.wait();
                        if owner == 1 {
                            assert_eq!(
                                outcomes[0].load(Ordering::Relaxed)
                                    + outcomes[1].load(Ordering::Relaxed),
                                1
                            );
                        }
                        gate.wait();
                        records.release(owner);
                    }
                });
            }
        });
        for owner in 1..=2 {
            records
                .set(RecordLock {
                    kind: 0,
                    start: 4,
                    end: 12,
                    owner,
                })
                .unwrap();
        }
        assert_eq!(records.0.inspect(|ranges| ranges.as_slice().len()), 2);
    }
    #[test]
    fn ranges_split_merge_and_overflow_leave_existing_locks_intact() {
        let records = Records::default();
        let lock = |kind, start, end| RecordLock {
            kind,
            start,
            end,
            owner: 1,
        };
        records.set(lock(1, 0, 20)).unwrap();
        records.set(lock(2, 5, 10)).unwrap();
        assert_eq!(
            records.0.inspect(|ranges| ranges.as_slice().to_vec()),
            vec![lock(1, 0, 5), lock(1, 10, 20)]
        );
        records.set(lock(1, 5, 10)).unwrap();
        assert_eq!(
            records.0.inspect(|ranges| ranges.as_slice().to_vec()),
            vec![lock(1, 0, 20)]
        );
        assert_eq!(normalize(1, i64::MIN, 0, 0, 1), Err(Errno(22)));
        assert_eq!(normalize(1, 0, 2, i64::MAX as u64, 1), Err(Errno(75)));
        assert_eq!(normalize(1, 4, -4, 0, 1).unwrap(), lock(1, 0, 4));
        assert_eq!(
            normalize(1, i64::MAX, 0, 0, 1).unwrap(),
            lock(1, i64::MAX as u64, u64::MAX)
        );
        assert_eq!(
            records.0.inspect(|ranges| ranges.as_slice().to_vec()),
            vec![lock(1, 0, 20)]
        );
    }
    #[test]
    fn shared_file_locks_release_on_any_process_alias_close_and_exit() {
        let mut parent = Vfs::default();
        let fd = parent.open_at(AT_FDCWD, b"/locks", 0x42, 0o600).unwrap();
        let alias = parent.dup(fd, 0, false).unwrap();
        let mut child = parent.clone();
        child.set_lock_owner(2);
        let mut epoch = FileEpoch::default();
        let files = epoch.capture(&parent, true);
        let file = files.get(fd).unwrap();
        let request = file.normalize_lock(1, 0, 4, 8, 1).unwrap().unwrap();
        let other = RecordLock {
            owner: 2,
            ..request
        };
        let context = parent.record_lock_context(1);
        std::thread::scope(|scope| {
            scope
                .spawn(|| file.record_lock_set_at(&context, fd, request))
                .join()
                .unwrap()
        })
        .unwrap();
        assert_eq!(
            child.record_lock_conflict(fd, other).unwrap(),
            Some(request)
        );
        // Closing an inherited FD in another process cannot release parent's lock.
        child.close(alias).unwrap();
        assert_eq!(file.record_lock_conflict(other), Some(request));
        // Any alias in this process releases locks, even though fd/OFD/cap survive.
        parent.close(alias).unwrap();
        assert_eq!(file.record_lock_conflict(other), None);
        child.record_lock_set(fd, other).unwrap();
        parent.release_process_locks();
        assert_eq!(file.record_lock_conflict(request), Some(other));
        child.release_process_locks();
        assert_eq!(file.record_lock_conflict(request), None);
        epoch.finish();
    }
    #[test]
    fn inode_objects_isolate_mounts_but_follow_hardlinks_and_unlink() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/a", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/b", 0o755).unwrap();
        for path in [b"/a".as_slice(), b"/b".as_slice()] {
            v.mount(None, path, Some(b"tmpfs"), 0, None).unwrap();
        }
        let a = v.open_at(AT_FDCWD, b"/a/file", 0x42, 0o600).unwrap();
        let b = v.open_at(AT_FDCWD, b"/b/file", 0x42, 0o600).unwrap();
        let inode = |fd| {
            v.descriptor(fd)
                .unwrap()
                .open
                .borrow()
                .node
                .as_ref()
                .unwrap()
                .borrow()
                .inode
        };
        // The present mount allocator prefixes inode numbers. Force a numeric
        // collision to prove that the new key is actual inode object identity.
        let same_number = inode(a);
        v.descriptor(b)
            .unwrap()
            .open
            .borrow()
            .node
            .as_ref()
            .unwrap()
            .borrow_mut()
            .inode = same_number;
        assert_eq!(inode(a), inode(b));
        let request = v.normalize_lock(a, 1, 0, 0, 0).unwrap();
        v.record_lock_set(a, request).unwrap();
        let other = RecordLock {
            owner: 2,
            ..request
        };
        assert_eq!(v.record_lock_conflict(b, other).unwrap(), None);
        v.link_at(AT_FDCWD, b"/a/file", AT_FDCWD, b"/a/link")
            .unwrap();
        let alias = v.open_at(AT_FDCWD, b"/a/link", 2, 0).unwrap();
        assert_eq!(v.record_lock_conflict(alias, other).unwrap(), Some(request));
        v.unlink_at(AT_FDCWD, b"/a/file", false).unwrap();
        v.unlink_at(AT_FDCWD, b"/a/link", false).unwrap();
        assert_eq!(v.record_lock_conflict(alias, other).unwrap(), Some(request));
        v.close(b).unwrap();
        assert_eq!(v.record_lock_conflict(alias, other).unwrap(), Some(request));
        v.release_process_locks();
        assert_eq!(v.record_lock_conflict(alias, other).unwrap(), None);
    }
    #[test]
    fn unrelated_inode_operations_do_not_take_a_global_lock() {
        let registry = Registry::default();
        let a = registry.create();
        let b = registry.create();
        assert_eq!(registry.0.snapshot().len(), 2);
        a.0.inspect(|_| {
            registry.1.inspect(|_| {
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        tx.send(b.set(RecordLock {
                            kind: 1,
                            start: 0,
                            end: 1,
                            owner: 1,
                        }))
                        .unwrap()
                    });
                    let result = rx.recv_timeout(core::time::Duration::from_secs(2));
                    assert_eq!(result.unwrap(), Ok(()));
                });
            })
        });
        drop(a);
        let live = registry.0.snapshot();
        assert_eq!(live.len(), 1);
        assert!(Arc::ptr_eq(&live[0], &b));
    }
    #[test]
    fn lock_context_uses_tgid_and_frozen_namespace_visibility() {
        let mut root = Vfs::default();
        assert_eq!(root.record_lock_context(41).owner, 41);
        assert_eq!(root.record_lock_context(41).visible_pid(81), 81);
        root.unshare_pid().unwrap();
        root.activate_child_pid(41).unwrap();
        root.activate_child_pid(81).unwrap();
        let context = root.record_lock_context(41);
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    assert_eq!(context.owner, 41);
                    assert_eq!(context.visible_pid(41), 1);
                    assert_eq!(context.visible_pid(81), 2);
                    assert_eq!(context.visible_pid(1), 0);
                })
                .join()
                .unwrap()
        });
    }
    #[test]
    fn record_lock_pid_context_observes_birth_and_reaping_without_recapture() {
        let mut vfs = Vfs::default();
        vfs.unshare_pid().unwrap();
        vfs.activate_child_pid(10).unwrap();
        let context = vfs.record_lock_context(10);
        assert_eq!(context.visible_pid(11), 0);
        let mut child = vfs.clone();
        child.activate_child_pid(11).unwrap();
        assert_eq!(context.visible_pid(11), 2);
        drop(child);
        assert_eq!(context.visible_pid(11), 0);
    }
}

#[cfg(test)]
#[path = "lock_wait_tests.rs"]
mod wait_tests;
