// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest inode watches: owner path registration, shared queues and event admission.
use super::*;
mod index;
mod queue;
use alloc::sync::Weak;
use trames_kernel_files::inotify as fs;
use trames_shared::state::{Catalog, Slot};
use user_namespace::{NamespaceCharge, NamespaceKind};

pub(super) fn root_kind(path: &[u8]) -> Option<NamespaceKind> {
    match path {
        b"/proc/sys/fs/inotify/max_user_instances" => Some(NamespaceKind::InotifyInstances),
        b"/proc/sys/fs/inotify/max_user_watches" => Some(NamespaceKind::InotifyWatches),
        _ => None,
    }
}

pub(crate) use queue::Queue;

pub(super) use trames_kernel_files::inotify::{
    ACCESS, ATTRIB, CLOSE_NOWRITE, CLOSE_WRITE, CREATE, DELETE, DELETE_SELF, ISDIR, MODIFY,
    MOVED_FROM, MOVED_TO, MOVE_SELF, OPEN,
};
#[cfg(any(test, all(feature = "hostfs", unix)))]
use trames_kernel_files::inotify::{ALL, IGNORED, MAX_EVENTS};

#[derive(Default)]
pub(super) struct Marks {
    // Allocate shared event identity only when watched, opened or used as a
    // link's parent; untouched inode metadata keeps its allocation-free default.
    source: trames_shared::Published<Arc<Source>>,
    links: Vec<Arc<Link>>,
}
#[derive(Default)]
pub(super) struct Source {
    watchers: Catalog<Vec<(Weak<Registration>, i32)>>,
    deleted: core::sync::atomic::AtomicBool,
    interest: trames_shared::Published<Arc<core::sync::atomic::AtomicBool>>,
}
impl Source {
    fn interest(&self) -> &Arc<core::sync::atomic::AtomicBool> {
        self.interest.get_or_publish(Default::default)
    }
    fn interested(&self) -> bool {
        self.interest
            .get()
            .is_some_and(|i| i.load(Ordering::Relaxed))
    }
    fn snapshot(&self) -> Vec<(Weak<Registration>, i32)> {
        self.watchers.inspect(Clone::clone)
    }
    fn send(&self, mask: u32, cookie: u32, name: &[u8], unlinked: bool) {
        if self.interested() {
            self.watchers.with_snapshot(|marks| {
                for (weak, wd) in marks {
                    if let Some(mark) = weak.upgrade() {
                        mark.send(*wd, mask, cookie, name, unlinked);
                    }
                }
            });
        }
    }
    fn destroy(&self, deleted: bool) {
        let watchers = self.watchers.edit_and_publish(core::mem::take, |_| {
            if let Some(i) = self.interest.get() {
                i.store(false, Ordering::Relaxed);
            }
        });
        for (weak, wd) in watchers {
            if let Some(mark) = weak.upgrade() {
                if deleted {
                    mark.send(wd, DELETE_SELF, 0, b"", false);
                }
                if let Some(queue) = mark.queue.upgrade() {
                    queue.remove_mark(wd, Some(&mark));
                }
            }
        }
    }
    fn add(&self, mark: &Arc<Registration>, wd: i32) {
        let weak = Arc::downgrade(mark);
        let interest = self.interest();
        self.watchers.edit_and_publish(
            |marks| {
                if !marks.iter().any(|(w, _)| w.ptr_eq(&weak)) {
                    marks.push((weak.clone(), wd));
                }
            },
            |_| interest.store(true, Ordering::Relaxed),
        );
        // Removal can win between queue publication and this route. Its
        // identity, not the reusable numeric wd, selects the route to undo.
        if !mark
            .queue
            .upgrade()
            .is_some_and(|queue| queue.matches(wd, mark))
        {
            self.remove(mark);
        }
    }
    fn remove(&self, mark: &Arc<Registration>) {
        let interest = self.interest();
        self.watchers.edit_and_publish(
            |marks| marks.retain(|(weak, _)| weak.as_ptr() != Arc::as_ptr(mark)),
            |marks| interest.store(!marks.is_empty(), Ordering::Relaxed),
        );
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        self.destroy(self.deleted.load(Ordering::Relaxed));
    }
}
pub(super) struct Link {
    state: Slot<LinkState>,
    // The initial parent's interest bit can outlive its inode. Once reparented,
    // resolve the current parent under the link lock.
    initial_interest: Arc<core::sync::atomic::AtomicBool>,
    reparented: core::sync::atomic::AtomicBool,
}
#[derive(Clone)]
struct LinkState {
    parent: alloc::sync::Weak<Source>,
    name: Arc<[u8]>,
    linked: bool,
}
impl Link {
    fn matches(&self, parent: &Arc<Source>, name: &[u8]) -> bool {
        let state = self.snapshot();
        state.name.as_ref() == name
            && alloc::sync::Weak::ptr_eq(&state.parent, &Arc::downgrade(parent))
    }
    fn snapshot(&self) -> LinkState {
        self.state.with(|state| state.clone())
    }
    fn interested(&self) -> bool {
        self.reparented.load(Ordering::Relaxed) || self.initial_interest.load(Ordering::Relaxed)
    }
    fn send(&self, mask: u32) {
        if !self.interested() {
            return;
        }
        let state = self.snapshot();
        if let Some(parent) = state.parent.upgrade() {
            parent.send(mask, 0, &state.name, false);
        }
    }
}
/// Snapshot one cgroup change before releasing its inode borrow. Queue
/// delivery runs afterwards and cannot keep the inode or its watches alive.
#[derive(Clone, Default)]
pub(crate) struct Notifications(Vec<Notification>);
/// Live watch identity captured before resource admission. Sending never needs
/// the inode borrow and includes watches registered after this capture.
pub(super) struct LiveNotifications {
    source: alloc::sync::Weak<Source>,
    links: Vec<alloc::sync::Weak<Link>>,
}
impl LiveNotifications {
    pub(super) fn capture(node: &Node) -> Self {
        Self {
            source: Arc::downgrade(node.notifications.source.get_or_publish(Default::default)),
            links: node
                .notifications
                .links
                .iter()
                .map(Arc::downgrade)
                .collect(),
        }
    }
    pub(super) fn send(&self, mask: u32) {
        if let Some(source) = self.source.upgrade() {
            if source.deleted.load(Ordering::Relaxed) {
                return;
            }
            source.send(mask, 0, b"", false);
            for link in self.links.iter().filter_map(alloc::sync::Weak::upgrade) {
                link.send(mask);
            }
        }
    }
}
#[derive(Clone)]
struct Notification {
    mark: Weak<Registration>,
    wd: i32,
    name: Vec<u8>,
    unlinked: bool,
}
impl Notifications {
    pub(crate) fn send(&self, mask: u32) {
        for n in &self.0 {
            if let Some(mark) = n.mark.upgrade() {
                mark.send(n.wd, mask, 0, &n.name, n.unlinked);
            }
        }
    }
}
pub(super) fn capture_node(n: &Node) -> Notifications {
    let mut out = Notifications::default();
    let mut add = |source: &Source, name: &[u8], unlinked| {
        for (weak, wd) in source.snapshot() {
            if weak.strong_count() != 0 {
                out.0.push(Notification {
                    mark: weak,
                    wd,
                    name: name.to_vec(),
                    unlinked,
                });
            }
        }
    };
    for link in &n.notifications.links {
        let state = link.snapshot();
        if let Some(parent) = state.parent.upgrade() {
            add(&parent, &state.name, !state.linked);
        }
    }
    if let Some(source) = n.notifications.source.get() {
        add(source, b"", false);
    }
    out
}
/// Real OFD close-notification lease. Weak byte/poll capabilities never retain
/// it. The final Arc may be released on a worker without any inode/path Rc.
pub struct FileClose {
    source: Arc<Source>,
    pub(super) link: Option<Arc<Link>>,
    mask: u32,
}
impl FileClose {
    fn new(node: &Node, flags: u32, link: Option<Arc<Link>>) -> Arc<Self> {
        Arc::new(Self {
            source: node.notifications.source().clone(),
            link,
            mask: (if fd_can_write(flags) {
                CLOSE_WRITE
            } else {
                CLOSE_NOWRITE
            }) | if matches!(node.content, Content::Directory) {
                ISDIR
            } else {
                0
            },
        })
    }
    pub(super) fn path_event(&self, mask: u32) {
        let mask = mask | (self.mask & ISDIR);
        let interested = self.source.interested();
        let mut unlinked = false;
        if let Some(link) = &self.link {
            if !interested && !link.interested() {
                return;
            }
            let state = link.snapshot();
            unlinked = !state.linked;
            if let Some(parent) = state.parent.upgrade() {
                parent.send(mask, 0, &state.name, unlinked);
            }
        }
        if interested {
            self.source.send(mask, 0, b"", unlinked);
        }
    }
    pub(super) fn open<const PATH_TRUNCATE: bool>(
        node: &NodeRef,
        flags: u32,
        link: Option<Arc<Link>>,
    ) -> Arc<Self> {
        if PATH_TRUNCATE {
            return Arc::new(Self {
                source: node.borrow().notifications.source().clone(),
                link,
                mask: 0,
            });
        }
        let lease = Self::new(&node.borrow(), flags, link);
        lease.path_event(OPEN);
        lease
    }
}
impl Drop for FileClose {
    fn drop(&mut self) {
        if self.mask != 0 {
            self.path_event(self.mask);
        }
        // Dropping source after IN_CLOSE can produce deferred DELETE_SELF and
        // IGNORED. An inode metadata anchor need not live on this worker.
    }
}
impl Drop for Node {
    fn drop(&mut self) {
        if let Some(source) = self.notifications.source.get() {
            // Only the terminal deletion bit: no guest memory publication.
            source.deleted.store(self.links == 0, Ordering::Relaxed);
        }
    }
}
impl Marks {
    fn source(&self) -> &Arc<Source> {
        self.source.get_or_publish(Arc::default)
    }
    pub(super) fn send(&self, mask: u32, cookie: u32, name: &[u8], unlinked: bool) {
        if let Some(source) = self.source.get() {
            source.send(mask, cookie, name, unlinked);
        }
    }
    pub(super) fn destroy(&self, deleted: bool) {
        if let Some(source) = self.source.get() {
            source.destroy(deleted);
        }
    }
}
struct Registration {
    queue: Weak<Queue>,
    source: Weak<Source>,
    // Retained snapshots cannot postpone quota release after retirement.
    charge: Slot<Option<NamespaceCharge>>,
}
impl Registration {
    fn send(self: &Arc<Self>, wd: i32, mask: u32, cookie: u32, name: &[u8], unlinked: bool) {
        if let Some(queue) = self.queue.upgrade() {
            queue.deliver(wd, Some(self), mask, cookie, name, unlinked);
        }
    }
    fn retire(self: &Arc<Self>) {
        drop(self.charge.replace(None));
        if let Some(source) = self.source.upgrade() {
            source.remove(self);
        }
    }
}
/// Only the live OFD retains the creator account. Byte/poll caches keep a
/// queue but must not keep registrations or quota after the final close.
pub struct InotifyInstance {
    creator: NamespaceCharge,
    pub(crate) queue: Arc<Queue>,
}
impl Default for InotifyInstance {
    fn default() -> Self {
        let limits = Arc::new(user_namespace::UserNamespaceLimits::initial(
            (MAX_TASKS / 2) as u32,
        ));
        let creator = limits
            .charge_for(NamespaceKind::InotifyInstances, 0, None)
            .unwrap();
        Self::new(creator, fs::MAX_EVENTS)
    }
}
impl InotifyInstance {
    pub(super) fn new(creator: NamespaceCharge, events: usize) -> Self {
        Self {
            creator,
            queue: Arc::new(Queue::new(events)),
        }
    }
    fn add(&self, source: &Arc<Source>, mask: u32) -> Result<i32> {
        let (wd, mark) = self.queue.register(source, mask, &self.creator)?;
        source.add(&mark, wd);
        Ok(wd)
    }
    fn remove(&self, wd: i32) -> Result<()> {
        self.queue.remove(wd).then_some(()).ok_or(Errno(22))
    }
}
/// Frozen byte authority plus a weak route to the actual registration owner.
/// Keeping this capability alive never keeps watches registered after close.
#[derive(Clone)]
pub(crate) struct Capability {
    pub(crate) queue: Arc<Queue>,
    instance: alloc::sync::Weak<InotifyInstance>,
}
impl core::ops::Deref for Capability {
    type Target = Queue;
    fn deref(&self) -> &Queue {
        &self.queue
    }
}
impl Capability {
    pub(crate) fn remove_watch(&self, wd: i32) -> Result<()> {
        self.instance.upgrade().ok_or(Errno(9))?.remove(wd)
    }
}
impl InotifyInstance {
    pub(crate) fn capability(self: &Arc<Self>) -> Capability {
        Capability {
            queue: self.queue.clone(),
            instance: Arc::downgrade(self),
        }
    }
}
impl Drop for InotifyInstance {
    fn drop(&mut self) {
        self.queue.close();
    }
}

// Restore the parent route before exposing the namespace, but defer the
// mutable notification link until the inode is first used. A later watch
// still observes the original parent, even for a different hard-link alias.
pub(super) struct PendingLink(Weak<Source>, Box<[u8]>);
impl PendingLink {
    pub(super) fn new(parent: &Arc<Source>, name: &[u8]) -> Self {
        Self(Arc::downgrade(parent), name.into())
    }
}
impl Marks {
    pub(super) fn from_pending(pending: Vec<PendingLink>) -> Self {
        let links = pending
            .into_iter()
            .filter_map(|PendingLink(parent, name)| Some(Link::new(&parent.upgrade()?, &name)))
            .collect();
        Self {
            links,
            ..Default::default()
        }
    }
}
impl Link {
    fn new(parent: &Arc<Source>, name: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            initial_interest: parent.interest().clone(),
            reparented: Default::default(),
            state: Slot::new(LinkState {
                parent: Arc::downgrade(parent),
                name: name.into(),
                linked: true,
            }),
        })
    }
}
pub(super) fn restore_link(node: &NodeRef, parent: &NodeRef, name: &[u8]) {
    if node.live.get().is_none() {
        let source = parent.borrow().notifications.source().clone();
        if node.defer_link(&source, name) {
            return;
        }
    }
    link(node, parent, name);
}

pub(super) fn link(node: &NodeRef, parent: &NodeRef, name: &[u8]) {
    let parent = parent.borrow().notifications.source().clone();
    let mut n = node.borrow_mut();
    n.notifications
        .links
        .retain(|l| l.state.with(|s| s.parent.strong_count()) != 0);
    if n.notifications
        .links
        .iter()
        .any(|l| l.matches(&parent, name))
    {
        return;
    }
    n.notifications.links.push(Link::new(&parent, name));
}
pub(super) fn unlink(node: &NodeRef, parent: &NodeRef, name: &[u8]) {
    let parent = parent.borrow().notifications.source().clone();
    node.borrow_mut().notifications.links.retain(|l| {
        if !l.matches(&parent, name) {
            return true;
        }
        l.state.with(|s| s.linked = false);
        false
    });
}
pub(super) fn move_link(
    node: &NodeRef,
    old: &NodeRef,
    old_name: &[u8],
    new: &NodeRef,
    name: &[u8],
) {
    let old = old.borrow().notifications.source().clone();
    let new = new.borrow().notifications.source().clone();
    // The inode writer serializes link edits. Readers retain a complete
    // parent/name pair. Allocation and release occur outside the short slot.
    let inode = node.borrow_mut();
    for l in &inode.notifications.links {
        if l.matches(&old, old_name) {
            if !Arc::ptr_eq(&old, &new) {
                l.reparented.store(true, Ordering::Relaxed);
            }
            drop(l.state.replace(LinkState {
                parent: Arc::downgrade(&new),
                name: name.into(),
                linked: true,
            }));
            return;
        }
    }
}
pub(super) fn notify_removed(node: &NodeRef) {
    let source = node.borrow().notifications.source.get().cloned();
    if let Some(source) = source {
        source.destroy(true);
    }
}
pub(super) fn notify(node: &NodeRef, mask: u32, at: Option<&Arc<Link>>) {
    let n = node.borrow();
    let mask = mask
        | if matches!(n.content, Content::Directory) {
            ISDIR
        } else {
            0
        };
    if let Some(at) = at {
        at.send(mask);
    } else {
        n.notifications
            .links
            .iter()
            .for_each(|link| link.send(mask));
    }
    n.notifications.send(mask, 0, b"", false);
}

impl Vfs {
    pub fn inotify_init(&mut self, flags: u32) -> Result<u32> {
        self.descriptor_factory().inotify_init(flags)
    }
    fn inotify_instance(&self, fd: u32) -> Result<Arc<InotifyInstance>> {
        let open_descriptor = self.descriptor(fd)?;
        let open = open_descriptor.open.borrow();
        match &open.anonymous {
            Some(events::Anonymous::Inotify(i)) if open.flags.get() & O_PATH == 0 => Ok(i.clone()),
            _ => Err(Errno(22)),
        }
    }
    pub fn inotify_add(&self, fd: u32, path: &[u8], mask: u32) -> Result<i32> {
        let instance = self.inotify_instance(fd)?;
        let mask = trames_kernel_files::inotify::validate(mask)?;
        let MetadataTarget {
            node,
            path: target_path,
            _magic,
        } = self.metadata_target(AT_FDCWD, path, mask & 0x02000000 == 0)?;
        let n = node.borrow();
        if mask & 0x01000000 != 0 && !matches!(n.content, Content::Directory) {
            return Err(Errno(20));
        }
        if !self.allowed_on(&n, 4, &target_path) {
            return Err(Errno(13));
        }
        let source = n.notifications.source().clone();
        #[cfg(all(feature = "hostfs", unix))]
        let native = self
            .host_for_node(&node)
            .map(|host| (host, matches!(n.content, Content::Directory)));
        drop(n);
        let wd = instance.add(&source, mask)?;
        #[cfg(all(feature = "hostfs", unix))]
        if let Some((host, directory)) = native {
            if let Err(error) = instance.queue.attach_native(wd, &host, source, directory) {
                let _ = instance.remove(wd);
                return Err(error);
            }
        }
        Ok(wd)
    }
    pub fn inotify_remove(&self, fd: u32, wd: i32) -> Result<()> {
        self.inotify_instance(fd)?.remove(wd)
    }
    pub fn inotify_available(&self, fd: u32) -> Result<Option<usize>> {
        let open_descriptor = self.descriptor(fd)?;
        let open = open_descriptor.open.borrow();
        Ok(match &open.anonymous {
            Some(events::Anonymous::Inotify(i)) => Some(i.queue.available()),
            _ => None,
        })
    }
    pub(super) fn notification_parent(&self, path: &ResolvedPath) -> Option<(NodeRef, Vec<u8>)> {
        let i = path.iter().rposition(|b| *b == b'/')?;
        if path.key == b"/" {
            return None;
        }
        Some((
            self.node(&ResolvedPath {
                directory_inode: None,
                fuse_entry: None,
                indexed_position: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_position: None,
                retained_directory: None,
                proc_binding: None,
                key: path[..i.max(1)].to_vec(),
                mount: path.mount.clone(),
            })
            .ok()?,
            path[i + 1..].to_vec(),
        ))
    }
    pub(super) fn notification_entry(
        &self,
        path: &ResolvedPath,
        mask: u32,
        cookie: u32,
        directory: bool,
    ) {
        if let Some((parent, name)) = self.notification_parent(path) {
            parent.borrow().notifications.send(
                mask | if directory { ISDIR } else { 0 },
                cookie,
                &name,
                false,
            );
        }
    }
    pub(super) fn notification_link(&self, path: &ResolvedPath, node: &NodeRef, add: bool) {
        if let Some((parent, name)) = self.notification_parent(path) {
            if add {
                link(node, &parent, &name);
            } else {
                unlink(node, &parent, &name);
            }
        }
    }
    pub(super) fn event_link(&self, path: &ResolvedPath, node: &NodeRef) -> Option<Arc<Link>> {
        let (parent, name) = self.notification_parent(path)?;
        let parent = parent.borrow().notifications.source().clone();
        node.borrow()
            .notifications
            .links
            .iter()
            .find(|l| l.matches(&parent, &name))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Anonymous;
    fn masks(bytes: &[u8]) -> Vec<u32> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            out.push(u32::from_le_bytes(
                bytes[at + 4..at + 8].try_into().unwrap(),
            ));
            at += 16 + u32::from_le_bytes(bytes[at + 12..at + 16].try_into().unwrap()) as usize;
        }
        out
    }
    #[test]
    fn creator_limits_follow_the_original_uid_through_aliases_oneshot_and_last_close() {
        let mut v = Vfs::default();
        let limits = v.user_namespace_limits();
        limits.set_for(NamespaceKind::InotifyInstances, 2);
        limits.set_for(NamespaceKind::InotifyWatches, 1);
        let a = v.inotify_init(0).unwrap();
        let alias = v.dup(a, 0, false).unwrap();
        let b = v.inotify_init(0).unwrap();
        assert_eq!(v.inotify_init(0), Err(Errno(24)));
        assert_eq!(v.inotify_init(1), Err(Errno(22)));
        let c = {
            let mut other = v.clone();
            other.credentials.euid = 42;
            let c = other.inotify_init(0).unwrap();
            let lease = other.inotify_instance(c).unwrap();
            assert_eq!(other.inotify_add(a, b"/", CREATE | fs::ONESHOT), Ok(1));
            assert_eq!(other.inotify_add(b, b"/", CREATE), Err(Errno(28)));
            assert_eq!(other.inotify_add(c, b"/", CREATE), Ok(1));
            lease
        };
        assert_eq!(
            v.inotify_add(alias, b"/", CREATE | fs::MASK_CREATE),
            Err(Errno(17))
        );
        assert_eq!(v.inotify_add(alias, b"/", MODIFY | fs::MASK_ADD), Ok(1));
        v.mkdir_at(AT_FDCWD, b"/test", 0o755).unwrap();
        assert_eq!(
            masks(&v.read(a, 128).unwrap()),
            vec![CREATE | ISDIR, IGNORED]
        );
        assert_eq!(masks(&c.queue.read(128).unwrap()), vec![CREATE | ISDIR]);
        assert_eq!(v.inotify_add(b, b"/", MODIFY), Ok(1));
        assert_eq!(v.inotify_add(a, b"/", MODIFY), Err(Errno(28)));
        v.close(b).unwrap();
        assert_eq!(v.inotify_add(a, b"/", MODIFY), Ok(2));
        limits.set_for(NamespaceKind::InotifyInstances, 1);
        v.close(a).unwrap();
        assert_eq!(v.inotify_init(0), Err(Errno(24)));
        v.close(alias).unwrap();
        let d = v.inotify_init(0).unwrap();
        assert!(v.inotify_add(d, b"/", MODIFY).is_ok());
    }

    #[test]
    fn root_sysctl_aliases_share_counts_and_queue_limit_is_sampled_at_init() {
        let mut v = Vfs::default();
        v.set_runtime_info(
            1,
            RuntimeInfo {
                memory_limit: 4usize << 30,
                ..Default::default()
            },
        );
        let fd = v
            .open_at(AT_FDCWD, b"/proc/sys/fs/inotify/max_user_watches", 2, 0)
            .unwrap();
        assert_eq!(
            v.read(fd, 64).unwrap(),
            format!("{}\n", fs::default_watches(4usize << 30, 4096)).as_bytes()
        );
        v.seek(fd, 0, 0).unwrap();
        v.write(fd, b"1\n").unwrap();
        let user = v
            .open_at(AT_FDCWD, b"/proc/sys/user/max_inotify_watches", 2, 0)
            .unwrap();
        assert_eq!(v.read(user, 32).unwrap(), b"1\n");
        v.seek(user, 0, 0).unwrap();
        v.write(user, b"2\n").unwrap();
        v.set_runtime_info(
            1,
            RuntimeInfo {
                memory_limit: 2usize << 30,
                ..Default::default()
            },
        );
        v.seek(fd, 0, 0).unwrap();
        assert_eq!(v.read(fd, 32).unwrap(), b"2\n");
        let ctl = v
            .open_at(AT_FDCWD, b"/proc/sys/fs/inotify/max_queued_events", 2, 0)
            .unwrap();
        let a = v.inotify_init(0).unwrap();
        assert_eq!(v.write(ctl, b"-1"), Err(Errno(22)));
        v.write(ctl, b"0\n").unwrap();
        let b = v.inotify_init(0).unwrap();
        v.inotify_add(a, b"/", CREATE).unwrap();
        v.inotify_add(b, b"/", CREATE).unwrap();
        v.mkdir_at(AT_FDCWD, b"/first", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/second", 0o755).unwrap();
        assert_eq!(
            masks(&v.read(a, 256).unwrap()),
            vec![CREATE | ISDIR, CREATE | ISDIR]
        );
        assert_eq!(masks(&v.read(b, 256).unwrap()), vec![fs::OVERFLOW]);
    }

    #[test]
    fn active_marks_grow_past_8192_and_source_deletion_returns_capacity() {
        let mut v = Vfs::default();
        let limits = v.user_namespace_limits();
        limits.set_for(NamespaceKind::InotifyWatches, 8200);
        let fd = v.inotify_init(0).unwrap();
        let instance = v.inotify_instance(fd).unwrap();
        let mut sources = Vec::new();
        for wd in 1..=8200 {
            let source = Arc::new(Source::default());
            assert_eq!(instance.add(&source, MODIFY), Ok(wd));
            sources.push(source);
        }
        assert_eq!(instance.queue.registered(), 8200);
        let new = Arc::new(Source::default());
        assert_eq!(instance.add(&new, MODIFY), Err(Errno(28)));
        sources.pop();
        assert_eq!(instance.add(&new, MODIFY), Ok(8201));
        assert_eq!(masks(&instance.queue.read(16).unwrap()), vec![IGNORED]);
        drop(instance);
        v.close(fd).unwrap();
        assert!(sources.iter().all(|s| !s.interested()));
    }
    #[test]
    fn shared_instance_last_worker_lease_clears_watches_without_retaining_inodes() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<InotifyInstance>();
        let mut v = Vfs::default();
        let fd = v.inotify_init(O_NONBLOCK).unwrap();
        v.inotify_add(fd, b"/", CREATE).unwrap();
        let lease = v.retain_uring_fd(fd).unwrap().inotify_instance().unwrap();
        let caps = v.direct_descriptors();
        let cap = lease.capability();
        let alias = v.dup(fd, 0, false).unwrap();
        let mut child = v.clone();
        v.close(fd).unwrap();
        v.close(alias).unwrap();
        child.close_all();
        v.mkdir_at(AT_FDCWD, b"/before-last", 0o755).unwrap();
        assert_eq!(masks(&cap.read(4096).unwrap()), vec![CREATE | ISDIR]);
        std::thread::spawn(move || drop(lease)).join().unwrap();
        v.mkdir_at(AT_FDCWD, b"/after-last", 0o755).unwrap();
        assert_eq!(cap.read(4096), Err(Errno(11)));
        assert_eq!(cap.remove_watch(1), Err(Errno(9)));
        assert!(caps.get(fd).is_none());
    }

    #[test]
    fn shared_registration_serializes_same_inode_adds_and_never_revives_ignored_wd() {
        let source = Arc::new(Source::default());
        let instance = Arc::new(InotifyInstance::default());
        let gate = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let source = &source;
                let instance = &instance;
                let gate = &gate;
                scope.spawn(move || {
                    gate.wait();
                    assert_eq!(
                        instance.add(
                            source,
                            if i % 2 == 0 {
                                ACCESS | 0x20000000
                            } else {
                                MODIFY | 0x20000000
                            }
                        ),
                        Ok(1)
                    );
                });
            }
        });
        assert_eq!(instance.queue.registered(), 1);
        source.send(ACCESS, 0, b"", false);
        source.send(MODIFY, 0, b"", false);
        assert_eq!(
            masks(&instance.queue.read(4096).unwrap()),
            vec![ACCESS, MODIFY]
        );
        assert_eq!(instance.add(&source, MODIFY | 0x80000000), Ok(1));
        source.send(MODIFY, 0, b"", false);
        assert_eq!(
            masks(&instance.queue.read(4096).unwrap()),
            vec![MODIFY, IGNORED]
        );
        assert_eq!(instance.queue.update_watch(1, MODIFY), Ok(false));
        assert!(!instance.queue.contains(1));
        assert_eq!(instance.add(&source, MODIFY), Ok(2));
        assert_eq!(instance.add(&source, MODIFY | 0x10000000), Err(Errno(17)));
    }

    #[test]
    fn worker_remove_releases_index_before_return_and_notify_can_register_replacement() {
        use core::sync::atomic::AtomicI32;
        struct Wake {
            instance: Arc<InotifyInstance>,
            source: Arc<Source>,
            replacement: AtomicI32,
        }
        impl IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                assert_eq!(
                    masks(&self.instance.queue.read(4096).unwrap()),
                    vec![IGNORED]
                );
                let wd = self.instance.add(&self.source, MODIFY).unwrap();
                self.replacement.store(wd, Ordering::Relaxed);
            }
        }
        let instance = Arc::new(InotifyInstance::default());
        let source = Arc::new(Source::default());
        assert_eq!(instance.add(&source, MODIFY), Ok(1));
        let wake = Arc::new(Wake {
            instance: instance.clone(),
            source: source.clone(),
            replacement: AtomicI32::new(0),
        });
        let target: Arc<dyn IoWake> = wake.clone();
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let _subscription = instance.queue.readiness.subscribe(&signal);
        let cap = instance.capability();
        std::thread::spawn(move || assert_eq!(cap.remove_watch(1), Ok(())))
            .join()
            .unwrap();
        assert_eq!(wake.replacement.load(Ordering::Relaxed), 2);
        assert_eq!(instance.queue.registered(), 1);
        assert!(instance.queue.contains(2));
        source.send(MODIFY, 0, b"", false);
        assert_eq!(masks(&instance.queue.read(4096).unwrap()), vec![MODIFY]);
    }

    #[test]
    fn shared_close_uses_live_watch_registration_and_renamed_link() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<FileClose>();
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/a", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/b", 0o755).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/a/old", 0x42, 0o600).unwrap();
        let lease = v.retain_uring_fd(fd).unwrap().close_notification().unwrap();
        // Registered after the file opened: a frozen open-time watcher list
        // would lose these events. Rename changes the actual shared link.
        let notify = v.inotify_init(O_NONBLOCK).unwrap();
        let inode = v.inotify_add(notify, b"/a/old", CLOSE_WRITE).unwrap();
        v.rename_at(AT_FDCWD, b"/a/old", AT_FDCWD, b"/b/new", 0)
            .unwrap();
        let parent = v.inotify_add(notify, b"/b", CLOSE_WRITE).unwrap();
        v.close(fd).unwrap();
        assert_eq!(v.read(notify, 4096), Err(Errno(11)));
        let alias = lease.clone();
        drop(lease);
        std::thread::spawn(move || drop(alias)).join().unwrap();
        let events = v.read(notify, 4096).unwrap();
        assert_eq!(masks(&events), vec![CLOSE_WRITE, CLOSE_WRITE]);
        assert_eq!(i32::from_le_bytes(events[..4].try_into().unwrap()), parent);
        assert_eq!(&events[16..20], b"new\0");
        assert_eq!(
            i32::from_le_bytes(events[32..36].try_into().unwrap()),
            inode
        );
    }

    #[test]
    fn retained_close_defers_final_deletion_for_files_and_directories() {
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/gone", 0x42, 0o600).unwrap();
        let notify = v.inotify_init(O_NONBLOCK).unwrap();
        v.inotify_add(notify, b"/gone", CLOSE_WRITE | DELETE_SELF)
            .unwrap();
        let close = v.retain_uring_fd(fd).unwrap().close_notification().unwrap();
        let mut epoch = FileEpoch::default();
        let _caps = epoch.capture(&v, true);
        v.unlink_at(AT_FDCWD, b"/gone", false).unwrap();
        v.close(fd).unwrap();
        assert_eq!(v.read(notify, 4096), Err(Errno(11)));
        std::thread::spawn(move || drop(close)).join().unwrap();
        assert_eq!(
            masks(&v.read(notify, 4096).unwrap()),
            vec![CLOSE_WRITE, DELETE_SELF, IGNORED]
        );
        epoch.finish();
        v.mkdir_at(AT_FDCWD, b"/dir", 0o755).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/dir", O_DIRECTORY, 0).unwrap();
        v.inotify_add(notify, b"/dir", CLOSE_NOWRITE | DELETE_SELF)
            .unwrap();
        let close = v.retain_uring_fd(fd).unwrap().close_notification().unwrap();
        v.unlink_at(AT_FDCWD, b"/dir", true).unwrap();
        assert_eq!(v.read(notify, 4096), Err(Errno(11)));
        v.close(fd).unwrap();
        assert_eq!(v.read(notify, 4096), Err(Errno(11)));
        std::thread::spawn(move || drop(close)).join().unwrap();
        assert_eq!(
            masks(&v.read(notify, 4096).unwrap()),
            vec![CLOSE_NOWRITE | ISDIR, DELETE_SELF, IGNORED]
        );
    }

    #[test]
    fn shared_close_respects_unlink_and_an_accepted_watch_keeps_its_ofd() {
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/gone", 0x42, 0o600).unwrap();
        let notify = v.inotify_init(O_NONBLOCK).unwrap();
        let excluded = v.inotify_init(O_NONBLOCK).unwrap();
        v.inotify_add(notify, b"/", CLOSE_WRITE).unwrap();
        v.inotify_add(excluded, b"/", CLOSE_WRITE | 0x04000000)
            .unwrap();
        let caps = v.direct_descriptors();
        let closed_queue = caps.get(notify).unwrap();
        let instance = match &v.descriptor(notify).unwrap().open.borrow().anonymous {
            Some(Anonymous::Inotify(instance)) => Arc::downgrade(instance),
            _ => unreachable!(),
        };
        let close = v.retain_uring_fd(fd).unwrap().close_notification().unwrap();
        v.unlink_at(AT_FDCWD, b"/gone", false).unwrap();
        v.close(fd).unwrap();
        std::thread::spawn(move || drop(close)).join().unwrap();
        assert_eq!(masks(&v.read(notify, 4096).unwrap()), vec![CLOSE_WRITE]);
        assert_eq!(v.read(excluded, 4096), Err(Errno(11)));
        let fd = v.open_at(AT_FDCWD, b"/other", 0x42, 0o600).unwrap();
        let close = v.retain_uring_fd(fd).unwrap().close_notification().unwrap();
        v.close(notify).unwrap();
        v.close(excluded).unwrap();
        v.close(fd).unwrap();
        std::thread::spawn(move || drop(close)).join().unwrap();
        assert!(caps.get(notify).is_none());
        assert_eq!(masks(&closed_queue.read(4096).unwrap()), vec![CLOSE_WRITE]);
        assert!(instance.upgrade().is_some());
        drop(closed_queue);
        assert!(instance.upgrade().is_none()); // the prepared cache owns no OFD
    }

    #[test]
    fn shared_close_callbacks_reenter_registration_and_link_state_without_locks() {
        use core::sync::atomic::AtomicUsize;
        struct Wake {
            source: alloc::sync::Weak<Source>,
            link: alloc::sync::Weak<Link>,
            queue: Arc<Queue>,
            calls: AtomicUsize,
        }
        impl IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                assert_eq!(masks(&self.queue.read(4096).unwrap()), vec![CLOSE_WRITE]);
                let source = self.source.upgrade().unwrap();
                assert_eq!(source.snapshot().len(), 1);
                self.link.upgrade().unwrap().snapshot();
                self.calls.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/close", 0x42, 0o600).unwrap();
        let notify = v.inotify_init(O_NONBLOCK).unwrap();
        v.inotify_add(notify, b"/close", CLOSE_WRITE).unwrap();
        let close = v.retain_uring_fd(fd).unwrap().close_notification().unwrap();
        let queue = v.inotify_instance(notify).unwrap().queue.clone();
        let wake = Arc::new(Wake {
            source: Arc::downgrade(&close.source),
            link: Arc::downgrade(close.link.as_ref().unwrap()),
            queue: queue.clone(),
            calls: AtomicUsize::new(0),
        });
        let target: Arc<dyn IoWake> = wake.clone();
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let _subscription = queue.readiness.subscribe(&signal);
        v.close(fd).unwrap();
        std::thread::spawn(move || drop(close)).join().unwrap();
        assert_eq!(wake.calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn concurrent_rename_and_shared_close_never_mix_parent_and_filename() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/a", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/b", 0o755).unwrap();
        let notify = v.inotify_init(O_NONBLOCK).unwrap();
        let a = v.inotify_add(notify, b"/a", CLOSE_WRITE).unwrap();
        let b = v.inotify_add(notify, b"/b", CLOSE_WRITE).unwrap();
        for _ in 0..32 {
            let fd = v.open_at(AT_FDCWD, b"/a/old", 0x42, 0o600).unwrap();
            let close = v.retain_uring_fd(fd).unwrap().close_notification().unwrap();
            v.close(fd).unwrap();
            let start = Arc::new(std::sync::Barrier::new(2));
            let worker = start.clone();
            let thread = std::thread::spawn(move || {
                worker.wait();
                drop(close);
            });
            start.wait();
            v.rename_at(AT_FDCWD, b"/a/old", AT_FDCWD, b"/b/new", 0)
                .unwrap();
            thread.join().unwrap();
            let event = v.read(notify, 4096).unwrap();
            assert_eq!(event.len(), 32);
            let wd = i32::from_le_bytes(event[..4].try_into().unwrap());
            assert!(
                (wd == a && &event[16..20] == b"old\0") || (wd == b && &event[16..20] == b"new\0")
            );
            v.unlink_at(AT_FDCWD, b"/b/new", false).unwrap();
        }
    }

    #[test]
    fn worker_oneshot_is_atomic_and_notifies_after_unlock() {
        use core::sync::atomic::AtomicUsize;
        struct Wake {
            queue: Arc<Queue>,
            calls: AtomicUsize,
        }
        impl IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                // Reentrant reads must see the complete event + IGNORED pair
                // and must not deadlock on a producer's queue mutex.
                assert_eq!(
                    masks(&self.queue.read(4096).unwrap()),
                    vec![MODIFY, IGNORED]
                );
                self.calls.fetch_add(1, Ordering::Relaxed);
            }
        }
        let queue = Arc::new(Queue::default());
        queue.set_watch(1, MODIFY | 0x80000000).unwrap();
        let target = Arc::new(Wake {
            queue: queue.clone(),
            calls: AtomicUsize::new(0),
        });
        let erased: Arc<dyn IoWake> = target.clone();
        let signal = IoSignal::new(7, Arc::downgrade(&erased));
        let _subscription = queue.readiness.subscribe(&signal);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let queue = &queue;
                scope.spawn(move || {
                    queue.send(1, MODIFY, 0, b"", false);
                });
            }
        });
        assert_eq!(target.calls.load(Ordering::Relaxed), 1);
        assert!(!queue.contains(1));
        assert!(!queue.remove(1));
        assert_eq!(queue.read(4096), Err(Errno(11)));
    }
    #[test]
    fn concurrent_queue_producers_preserve_complete_events_and_byte_count() {
        let queue = Arc::new(Queue::default());
        queue.set_watch(1, MODIFY).unwrap();
        std::thread::scope(|scope| {
            for id in 0..8 {
                let queue = &queue;
                scope.spawn(move || {
                    for n in 0..64 {
                        queue.send(1, MODIFY, id * 64 + n + 1, b"a", false);
                    }
                });
            }
        });
        assert_eq!(queue.available(), 8 * 64 * 32);
        assert_eq!(queue.read(31), Err(Errno(22)));
        let bytes = queue.read(1 << 20).unwrap();
        let mut cookies: Vec<_> = bytes
            .chunks_exact(32)
            .map(|event| {
                assert_eq!(&event[..4], &1i32.to_le_bytes());
                assert_eq!(&event[4..8], &MODIFY.to_le_bytes());
                assert_eq!(&event[12..16], &16u32.to_le_bytes());
                assert_eq!(&event[16..18], b"a\0");
                u32::from_le_bytes(event[8..12].try_into().unwrap())
            })
            .collect();
        cookies.sort_unstable();
        assert_eq!(cookies, (1..=512).collect::<Vec<_>>());
        assert_eq!(queue.available(), 0);
        assert_eq!(queue.poll(1).0, 0);
    }
    #[test]
    fn worker_queue_read_and_owner_epoll_share_edges_and_oneshot_state() {
        let mut v = Vfs::default();
        let fd = v.inotify_init(O_NONBLOCK).unwrap();
        v.inotify_add(fd, b"/", CREATE).unwrap();
        let epoll = v.epoll_create(0).unwrap();
        v.epoll_ctl(epoll, 1, fd, 0xc0000001, 42).unwrap();
        let direct = v.direct_descriptors();
        v.mkdir_at(AT_FDCWD, b"/a", 0o700).unwrap();
        assert_eq!(direct.get(fd).unwrap().readable_bytes(), 32);
        assert_eq!(
            direct.get(epoll).unwrap().epoll_wait(1).unwrap(),
            vec![(1, 42)]
        );
        assert!(v.epoll_wait(epoll, 1, |_, _| Ok(None)).unwrap().is_empty());
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let fd = direct.get(fd).unwrap();
                    assert_eq!(fd.read(31), Err(Errno(22)));
                    assert_eq!(masks(&fd.read(32).unwrap()), vec![CREATE | ISDIR]);
                    assert_eq!(fd.read(32), Err(Errno(11)));
                })
                .join()
                .unwrap();
        });
        v.epoll_ctl(epoll, 3, fd, 0x80000001, 43).unwrap();
        let direct = v.direct_descriptors();
        v.mkdir_at(AT_FDCWD, b"/b", 0o700).unwrap();
        assert_eq!(
            direct.get(epoll).unwrap().epoll_wait(1).unwrap(),
            vec![(1, 43)]
        );
        assert!(v.epoll_wait(epoll, 1, |_, _| Ok(None)).unwrap().is_empty());
    }
    #[test]
    fn consumed_watch_generation_is_stale_and_only_accepted_calls_retain_the_instance() {
        let mut v = Vfs::default();
        v.import_file(b"/data", vec![0; 8]).unwrap();
        let data = v.open_at(AT_FDCWD, b"/data", 2, 0).unwrap();
        let fd = v.inotify_init(O_NONBLOCK).unwrap();
        let old = v.inotify_add(fd, b"/data", MODIFY | 0x80000000).unwrap();
        let mut epoch = FileEpoch::default();
        let files = epoch.capture(&v, true);
        let mut cache = DiskReadCache::default();
        assert_eq!(
            files.get(data).unwrap().write(b"a", Some(0), &mut cache),
            Some(Ok(1))
        );
        assert_eq!(masks(&v.read(fd, 1024).unwrap()), vec![MODIFY, IGNORED]);
        assert_eq!(v.inotify_remove(fd, old), Err(Errno(22)));
        let new = v.inotify_add(fd, b"/data", MODIFY).unwrap();
        assert_ne!(old, new);
        // The original OFD delivers a later write to the replacement watch only.
        assert_eq!(
            files.get(data).unwrap().write(b"b", Some(0), &mut cache),
            Some(Ok(1))
        );
        let events = v.read(fd, 1024).unwrap();
        assert_eq!(masks(&events), vec![MODIFY]);
        assert_eq!(i32::from_le_bytes(events[..4].try_into().unwrap()), new);
        epoch.finish();
        let mut epoch = FileEpoch::default();
        let files = epoch.capture(&v, true);
        let bytes = v.direct_descriptors();
        let closed_queue = bytes.get(fd).unwrap();
        let instance = match &v.descriptor(fd).unwrap().open.borrow().anonymous {
            Some(Anonymous::Inotify(instance)) => Arc::downgrade(instance),
            _ => unreachable!(),
        };
        v.close(fd).unwrap();
        assert_eq!(
            files.get(data).unwrap().write(b"c", Some(0), &mut cache),
            Some(Ok(1))
        );
        assert!(bytes.get(fd).is_none());
        assert_eq!(masks(&closed_queue.read(1024).unwrap()), vec![MODIFY]);
        assert!(instance.upgrade().is_some());
        drop(closed_queue);
        assert!(instance.upgrade().is_none());
        assert_eq!(
            files.get(data).unwrap().write(b"d", Some(0), &mut cache),
            Some(Ok(1))
        );
        epoch.finish();
    }
    #[test]
    fn worker_removed_watches_release_registration_quota_and_node_marks() {
        let mut v = Vfs::default();
        let fd = v.inotify_init(O_NONBLOCK).unwrap();
        let direct = v.direct_descriptors();
        let cap = direct.get(fd).unwrap();
        for generation in 1..=8193 {
            let wd = v.inotify_add(fd, b"/", CREATE).unwrap();
            assert_eq!(wd, generation);
            assert_eq!(cap.inotify_remove(wd), Ok(0));
            assert_eq!(masks(&cap.read(16).unwrap()), vec![IGNORED]);
        }
        let instance = v.inotify_instance(fd).unwrap();
        assert_eq!(instance.queue.registered(), 0);
        let source = v.fs.borrow().paths[b"/".as_slice()]
            .borrow()
            .notifications
            .source()
            .clone();
        assert_eq!(source.snapshot().len(), 0);
        let wd = v.inotify_add(fd, b"/", CREATE).unwrap();
        assert_eq!(wd, 8194);
        v.mkdir_at(AT_FDCWD, b"/active", 0o700).unwrap();
        assert_eq!(masks(&cap.read(32).unwrap()), vec![CREATE | ISDIR]);
    }
    #[test]
    fn unlinked_open_description_and_excl_unlink() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/tmp", 0o777).unwrap();
        let a = v.inotify_init(O_NONBLOCK).unwrap();
        let b = v.inotify_init(O_NONBLOCK).unwrap();
        v.inotify_add(a, b"/tmp", ALL).unwrap();
        v.inotify_add(b, b"/tmp", ALL | 0x04000000).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/tmp/a", 0x42, 0o600).unwrap();
        v.read(a, 4096).unwrap();
        v.read(b, 4096).unwrap();
        v.unlink_at(AT_FDCWD, b"/tmp/a", false).unwrap();
        v.read(a, 4096).unwrap();
        v.read(b, 4096).unwrap();
        v.write(fd, b"x").unwrap();
        v.close(fd).unwrap();
        assert_eq!(masks(&v.read(a, 4096).unwrap()), vec![MODIFY, CLOSE_WRITE]);
        assert_eq!(v.read(b, 4096), Err(Errno(11)));
    }
    #[test]
    fn overflow_coalescing_and_new_edges_after_drain() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/tmp", 0o777).unwrap();
        let fd = v.inotify_init(O_NONBLOCK).unwrap();
        v.inotify_add(fd, b"/tmp", CREATE).unwrap();
        let instance = v.inotify_instance(fd).unwrap();
        for i in 0..MAX_EVENTS + 100 {
            instance
                .queue
                .send(1, CREATE, 0, i.to_string().as_bytes(), false);
        }
        let ep = v.epoll_create(0).unwrap();
        v.epoll_ctl(ep, 1, fd, 0x80000001, 77).unwrap();
        assert_eq!(v.epoll_wait(ep, 1, |_, _| Ok(None)).unwrap(), vec![(1, 77)]);
        assert_eq!(v.epoll_wait(ep, 1, |_, _| Ok(None)).unwrap(), vec![]);
        let events = v.read(fd, 1024 * 1024).unwrap();
        let masks = masks(&events);
        assert_eq!(masks.len(), MAX_EVENTS + 1);
        assert_eq!(masks[MAX_EVENTS], 0x4000);
        assert_eq!(
            i32::from_le_bytes(
                events[events.len() - 16..events.len() - 12]
                    .try_into()
                    .unwrap()
            ),
            -1
        );
        assert_eq!(v.poll(fd, 1), 0);
        instance.queue.send(1, CREATE, 0, b"after-overflow", false);
        assert_eq!(v.epoll_wait(ep, 1, |_, _| Ok(None)).unwrap(), vec![(1, 77)]);
    }
    #[test]
    fn denied_operations_do_not_emit_events_and_path_watch_lifetime() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/tmp", 0o777).unwrap();
        let fd = v.inotify_init(O_CLOEXEC | O_NONBLOCK).unwrap();
        let wd = v.inotify_add(fd, b"/tmp", CREATE).unwrap();
        assert_eq!(v.mkdir_at(AT_FDCWD, b"/tmp", 0o755), Err(Errno(17)));
        assert_eq!(v.read(fd, 4096), Err(Errno(11)));
        let alias = v.dup(fd, 0, false).unwrap();
        let mut fork = v.clone();
        fork.close_exec();
        assert_eq!(fork.fd_kind(fd), Err(Errno(9)));
        fork.mkdir_at(AT_FDCWD, b"/tmp/d", 0o700).unwrap();
        assert_eq!(masks(&v.read(alias, 4096).unwrap()), vec![CREATE | ISDIR]);
        v.inotify_remove(fd, wd).unwrap();
        assert_eq!(masks(&fork.read(alias, 4096).unwrap()), vec![IGNORED]);
    }
}
