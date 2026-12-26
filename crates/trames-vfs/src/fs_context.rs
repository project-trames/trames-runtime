// SPDX-License-Identifier: GPL-3.0-or-later
//! One Linux fs_struct per CLONE_FS domain; no per-syscall peer propagation.
use super::*;
mod registry;
type SharedContext = registry::Member<Resources, Pivot>;
struct Pivot {
    previous: Arc<mounts::MountData>,
    new: Arc<mounts::MountData>,
}
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};

/// One original task's fs_struct membership, independently of path observers.
#[derive(Clone)]
pub struct FsOwner(Arc<TaskFs>);
struct TaskFs {
    users: Arc<AtomicUsize>,
    active: AtomicBool,
    paths: alloc::sync::Weak<SharedContext>,
}
impl FsOwner {
    fn new(paths: &PathStore) -> Self {
        paths.users.fetch_add(1, Ordering::Relaxed);
        Self(Arc::new(TaskFs {
            users: paths.users.clone(),
            active: AtomicBool::new(true),
            paths: Arc::downgrade(&paths.shared),
        }))
    }
    pub(super) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn retire(&self) {
        self.0.retire();
    }
}
impl TaskFs {
    fn retire(&self) {
        if self.active.swap(false, Ordering::Relaxed)
            && self.users.fetch_sub(1, Ordering::Relaxed) == 1
        {
            let Some(paths) = self.paths.upgrade() else {
                return;
            };
            // Observers retain inode/mount identity after the last original
            // fs_struct member exits, never directory use.
            paths.value.retire();
        }
    }
}
impl Drop for TaskFs {
    fn drop(&mut self) {
        self.retire();
    }
}

/// A shared scalar, also usable by workers without retaining paths or a VFS.
#[derive(Clone)]
pub struct Umask(Arc<AtomicU32>);
impl Default for Umask {
    fn default() -> Self {
        Self(Arc::new(AtomicU32::new(0o022)))
    }
}
impl Umask {
    pub fn get(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
    pub fn swap(&self, mask: u32) -> u32 {
        self.0.swap(mask & 0o777, Ordering::Relaxed)
    }
    fn fork(&self) -> Self {
        Self(Arc::new(AtomicU32::new(self.get())))
    }
}

#[derive(Clone, Default)]
pub(super) struct Paths {
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    pub host_cwd: Option<Arc<hostfs::OpenFile>>,
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    pub host_root: Option<Arc<hostfs::OpenFile>>,
    pub cwd_node: Option<NodeRef>,
    pub root_node: Option<NodeRef>,
    pub cwd_mount: Option<Arc<Mount>>,
    pub root_mount: Option<Arc<Mount>>,
}
// Canonical fs_struct path resources contain no owner Rc. A control view may
// project mount topology locally, but cwd/root and their detached traversal pins
// belong to the one original shared fs_struct.
#[derive(Clone, Default)]
struct SharedPaths {
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    host_cwd: Option<Arc<hostfs::OpenFile>>,
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    host_root: Option<Arc<hostfs::OpenFile>>,
    cwd_node: Option<NodeRef>,
    root_node: Option<NodeRef>,
    cwd_mount: Option<Arc<mounts::MountData>>,
    root_mount: Option<Arc<mounts::MountData>>,
}
struct Pins {
    _directory: mounts::DirectoryPin,
    _usage: mounts::MountUse,
}
impl Pins {
    fn new(mount: &Option<Arc<mounts::MountData>>) -> Option<Self> {
        let mount = mount.as_ref()?;
        Some(Self {
            _directory: mounts::DirectoryPin::new(mount.clone()),
            _usage: mounts::MountUse::new(mount.identity.clone()),
        })
    }
}
#[derive(Default)]
struct State {
    paths: SharedPaths,
    cwd: Option<Pins>,
    root: Option<Pins>,
    revision: u64,
    retired: bool,
}
#[derive(Default)]
struct Resources(trames_shared::state::Slot<State>);
#[derive(Clone, Copy)]
pub(super) enum Update {
    Cwd,
    Root,
    Both,
}
impl Resources {
    fn snapshot(&self) -> SharedPaths {
        self.0.with(|s| s.paths.clone())
    }
    fn new(paths: SharedPaths) -> Self {
        Self(
            State {
                cwd: Pins::new(&paths.cwd_mount),
                root: Pins::new(&paths.root_mount),
                paths,
                ..Default::default()
            }
            .into(),
        )
    }
    fn retire(&self) {
        // Observations may survive task exit. They never preserve or restore
        // directory pins. Release overlay and daemon uses after the slot.
        let old = self.0.with(|state| {
            state.retired = true;
            state.revision = state.revision.wrapping_add(1);
            (state.cwd.take(), state.root.take())
        });
        drop(old);
    }
    fn edit(&self, change: impl Fn(&mut SharedPaths) -> Update) {
        self.publish(|paths, _| Some(change(paths)), None);
    }
    // Re-evaluate only the pure path change if a concurrent operation won.
    // Projection, allocation and the entire lifetime of discarded leases
    // remain outside the short slot. Mark pivot progress with the commit.
    fn publish(
        &self,
        change: impl Fn(&mut SharedPaths, bool) -> Option<Update>,
        progress: Option<registry::Progress<'_>>,
    ) {
        loop {
            let (mut paths, retired, revision) =
                self.0.with(|s| (s.paths.clone(), s.retired, s.revision));
            let update = change(&mut paths, retired);
            let mut cwd = if !retired && matches!(update, Some(Update::Cwd | Update::Both)) {
                Pins::new(&paths.cwd_mount)
            } else {
                None
            };
            let mut root = if !retired && matches!(update, Some(Update::Root | Update::Both)) {
                Pins::new(&paths.root_mount)
            } else {
                None
            };
            if self.0.with(|state| {
                if state.revision != revision {
                    return false;
                }
                if let Some(update) = update {
                    core::mem::swap(&mut state.paths, &mut paths);
                    if matches!(update, Update::Cwd | Update::Both) {
                        core::mem::swap(&mut state.cwd, &mut cwd);
                    }
                    if matches!(update, Update::Root | Update::Both) {
                        core::mem::swap(&mut state.root, &mut root);
                    }
                    state.revision = state.revision.wrapping_add(1);
                }
                if let Some(progress) = progress {
                    progress.complete();
                }
                true
            }) {
                return;
            }
        }
    }
}
/// Read-only authority over the original fs_struct paths, with fresh private
/// mount projections for each observer. It is not a task or namespace owner.
#[derive(Clone)]
pub(super) struct PathSource(alloc::sync::Weak<SharedContext>);
impl PathSource {
    pub(super) fn directories(&self) -> (Option<ProcDirectory>, Option<ProcDirectory>) {
        self.0
            .upgrade()
            .map_or((None, None), |paths| paths.value.snapshot().directories())
    }
    pub(super) fn observer(&self) -> PathStore {
        PathStore {
            shared: self
                .0
                .upgrade()
                .unwrap_or_else(|| SharedContext::new(Resources::default())),
            projections: RefCell::default(),
            registry: mounts::Registry::default(),
            users: Arc::default(),
        }
    }
}
impl SharedPaths {
    fn pivot(&mut self, pivot: &Pivot) -> Option<Update> {
        let matches = |mount: &Option<Arc<mounts::MountData>>, node: &Option<NodeRef>| {
            mount
                .as_ref()
                .is_some_and(|m| Arc::ptr_eq(m, &pivot.previous))
                && node
                    .as_ref()
                    .is_none_or(|n| Arc::ptr_eq(n, &pivot.previous.root))
        };
        let cwd = matches(&self.cwd_mount, &self.cwd_node);
        let root = matches(&self.root_mount, &self.root_node);
        if cwd {
            self.cwd_mount = Some(pivot.new.clone());
            self.cwd_node = Some(pivot.new.root.clone());
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            {
                self.host_cwd = None;
            }
        }
        if root {
            self.root_mount = Some(pivot.new.clone());
            self.root_node = Some(pivot.new.root.clone());
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            {
                self.host_root = None;
            }
        }
        match (cwd, root) {
            (true, true) => Some(Update::Both),
            (true, false) => Some(Update::Cwd),
            (false, true) => Some(Update::Root),
            (false, false) => None,
        }
    }

    fn directories(&self) -> (Option<ProcDirectory>, Option<ProcDirectory>) {
        let directory = |mount: &Option<Arc<mounts::MountData>>, node: &Option<NodeRef>| {
            let mount = mount.as_ref()?;
            Some(ProcDirectory {
                node: node.as_ref().unwrap_or(&mount.root).clone(),
                mount: mount.clone(),
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_file: None,
            })
        };
        let cwd = directory(&self.cwd_mount, &self.cwd_node);
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        let cwd = cwd.map(|mut directory| {
            directory.host_file = self.host_cwd.clone();
            directory
        });
        let root = directory(&self.root_mount, &self.root_node);
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        let root = root.map(|mut directory| {
            directory.host_file = self.host_root.clone();
            directory
        });
        (cwd, root)
    }
    fn from_paths(paths: &Paths) -> Self {
        let cwd_mount = paths.cwd_mount.as_ref().map(|m| m.shared.clone());
        let root_mount = paths.root_mount.as_ref().map(|m| m.shared.clone());
        Self {
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host_cwd: paths.host_cwd.clone(),
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host_root: paths.host_root.clone(),
            cwd_node: paths.cwd_node.clone(),
            root_node: paths.root_node.clone(),
            cwd_mount,
            root_mount,
        }
    }
}
pub(super) struct PathStore {
    shared: Arc<SharedContext>,
    // Cache only cwd/root projections. Real namespace, OFD and fs_struct
    // directory users retain topology; a stale observer must not keep an
    // unmounted filesystem (and its daemon connection) alive.
    projections: RefCell<Vec<alloc::sync::Weak<Mount>>>,
    pub(super) registry: mounts::Registry,
    users: Arc<AtomicUsize>,
}
impl Default for PathStore {
    fn default() -> Self {
        Self {
            shared: SharedContext::new(Resources::default()),
            users: Arc::default(),
            projections: RefCell::default(),
            registry: mounts::Registry::default(),
        }
    }
}
impl PathStore {
    pub(super) fn directories(&self) -> (Option<ProcDirectory>, Option<ProcDirectory>) {
        self.shared.value.snapshot().directories()
    }
    fn project(&self, state: SharedPaths) -> Paths {
        // Most reads keep the same mount resources, even when cwd's inode has
        // changed. Reuse this view's projections instead of rebuilding a mount
        // graph or scanning its registry on every pathname lookup.
        {
            let cached = self.projections.borrow();
            let lookup = |mount: &Option<Arc<mounts::MountData>>| match mount {
                None => Some(None),
                Some(mount) => cached
                    .iter()
                    .filter_map(alloc::sync::Weak::upgrade)
                    .find(|m| Arc::ptr_eq(&m.shared, mount))
                    .map(Some),
            };
            if let (Some(cwd_mount), Some(root_mount)) =
                (lookup(&state.cwd_mount), lookup(&state.root_mount))
            {
                return Paths {
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_cwd: state.host_cwd,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_root: state.host_root,
                    cwd_node: state.cwd_node,
                    root_node: state.root_node,
                    cwd_mount,
                    root_mount,
                };
            }
        }
        let mut cache = BTreeMap::new();
        // Actual owner mounts retain their original namespace controls and
        // mutable topology; a query's registry contains only fresh projections.
        for mount in self
            .registry
            .borrow()
            .iter()
            .filter_map(alloc::sync::Weak::upgrade)
        {
            cache.insert(Arc::as_ptr(&mount.shared) as usize, mount);
        }
        for mount in self
            .projections
            .borrow()
            .iter()
            .filter_map(alloc::sync::Weak::upgrade)
        {
            cache
                .entry(Arc::as_ptr(&mount.shared) as usize)
                .or_insert(mount);
        }
        let mut project =
            |mount: &Arc<mounts::MountData>| Mount::query_projection(mount.clone(), &mut cache);
        let paths = Paths {
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host_cwd: state.host_cwd,
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host_root: state.host_root,
            cwd_node: state.cwd_node,
            root_node: state.root_node,
            cwd_mount: state.cwd_mount.as_ref().map(&mut project),
            root_mount: state.root_mount.as_ref().map(&mut project),
        };
        self.remember(&paths);
        paths
    }
    fn remember(&self, paths: &Paths) {
        *self.projections.borrow_mut() = paths
            .cwd_mount
            .iter()
            .chain(paths.root_mount.iter())
            .map(Arc::downgrade)
            .collect();
    }
    pub fn borrow(&self) -> Paths {
        self.project(self.shared.value.snapshot())
    }
    pub(super) fn edit(&self, update: Update, change: impl Fn(&mut Paths)) {
        self.shared.value.edit(|state| {
            let mut paths = self.project(core::mem::take(state));
            change(&mut paths);
            self.remember(&paths);
            *state = SharedPaths::from_paths(&paths);
            update
        });
    }
    fn shared(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            users: self.users.clone(),
            projections: RefCell::default(),
            registry: self.registry.clone(),
        }
    }
    fn fork(&self) -> Self {
        let shared = self.shared.fork(|source, pending| {
            let mut paths = source.snapshot();
            for pivot in pending {
                paths.pivot(pivot);
            }
            Resources::new(paths)
        });
        Self {
            shared,
            users: Arc::default(),
            projections: RefCell::new(self.projections.borrow().clone()),
            registry: self.registry.clone(),
        }
    }
    pub(super) fn pivot(&self, previous: &Arc<mounts::MountData>, new: &Arc<mounts::MountData>) {
        self.shared.visit(
            Pivot {
                previous: previous.clone(),
                new: new.clone(),
            },
            |resources, pivot, mark| {
                resources.publish(
                    |paths, retired| if retired { None } else { paths.pivot(pivot) },
                    Some(mark),
                );
            },
        );
    }
    pub fn has_observers(&self) -> bool {
        Arc::strong_count(&self.shared) > 1
    }
}
/// Original fs_struct resources only; private pathname caches do not cross.
#[derive(Clone)]
pub(super) struct ContextPublication {
    shared: Arc<SharedContext>,
    users: Arc<AtomicUsize>,
    mask: Umask,
    owner: Option<FsOwner>,
}
impl ContextPublication {
    pub(super) fn set_root(&self, node: NodeRef, mount: Arc<mounts::MountData>) {
        self.shared.value.edit(|paths| {
            paths.root_mount = Some(mount.clone());
            paths.root_node = Some(node.clone());
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            {
                paths.host_root = None;
            }
            Update::Root
        });
    }
    pub(super) fn set_cwd(&self, node: NodeRef, mount: Arc<mounts::MountData>) {
        self.shared.value.edit(|paths| {
            paths.cwd_mount = Some(mount.clone());
            paths.cwd_node = Some(node.clone());
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            {
                paths.host_cwd = None;
            }
            Update::Cwd
        });
    }
    pub(super) fn observe(&self, registry: mounts::Registry) -> FsContext {
        FsContext {
            paths: PathStore {
                shared: self.shared.clone(),
                users: self.users.clone(),
                projections: RefCell::default(),
                registry,
            },
            mask: self.mask.clone(),
            owner: None,
        }
    }
    pub(super) fn same_owner(&self, context: &FsContext) -> bool {
        match (&self.owner, &context.owner) {
            (Some(a), Some(b)) => a.same(b),
            (None, None) => true,
            _ => false,
        }
    }
    pub(super) fn install(&self, registry: mounts::Registry) -> FsContext {
        FsContext {
            paths: PathStore {
                shared: self.shared.clone(),
                users: self.users.clone(),
                projections: RefCell::default(),
                registry,
            },
            mask: self.mask.clone(),
            owner: self.owner.clone(),
        }
    }
}
pub(super) struct FsContext {
    pub paths: PathStore,
    mask: Umask,
    owner: Option<FsOwner>,
}
impl Default for FsContext {
    fn default() -> Self {
        let paths = PathStore::default();
        Self {
            owner: Some(FsOwner::new(&paths)),
            paths,
            mask: Umask::default(),
        }
    }
}
impl FsContext {
    pub(super) fn publication(&self, owner: Option<FsOwner>) -> ContextPublication {
        ContextPublication {
            shared: self.paths.shared.clone(),
            users: self.paths.users.clone(),
            mask: self.mask.clone(),
            owner,
        }
    }

    pub(super) fn disown(&mut self) {
        self.owner = None;
    }

    pub(super) fn observer(&self) -> Self {
        Self {
            owner: None,
            paths: self.paths.shared(),
            mask: self.mask.clone(),
        }
    }
    pub(super) fn shared(&self) -> Self {
        Self {
            paths: self.paths.shared(),
            mask: self.mask.clone(),
            owner: Some(FsOwner::new(&self.paths)),
        }
    }
}
impl Drop for FsContext {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            owner.retire();
        }
    }
}
impl Clone for FsContext {
    fn clone(&self) -> Self {
        let paths = self.paths.fork();
        Self {
            owner: Some(FsOwner::new(&paths)),
            paths,
            mask: self.mask.fork(),
        }
    }
}
impl Vfs {
    pub(super) fn path_source(&self) -> PathSource {
        PathSource(Arc::downgrade(&self.context.paths.shared))
    }
    pub fn shares_context_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.context.paths.shared, &other.context.paths.shared)
    }
    pub fn context_owner(&self) -> Option<FsOwner> {
        self.context.owner.clone()
    }
    pub fn retire_context(&self) {
        if let Some(owner) = &self.context.owner {
            owner.retire();
        }
    }
    /// Completed non-root tasks keep their credential/proc metadata, but no
    /// longer own a mount namespace or cached mutable traversal projections.
    /// Real nsfs/directory/file opens retain their own original resources.
    pub fn retire_task_namespace(&mut self) {
        self.retire_context();
        self.context.paths.projections.borrow_mut().clear();
        self.mounts = None;
    }
    pub fn live_context_users(&self) -> usize {
        self.context.paths.users.load(Ordering::Relaxed)
    }
    pub fn owns_context_of(&self, other: &Self) -> bool {
        self.shares_context_with(other)
            && self
                .context
                .owner
                .as_ref()
                .is_some_and(|o| o.0.active.load(Ordering::Relaxed))
    }
    pub fn context_shared(&self) -> bool {
        self.live_context_users() > 1
    }
    pub fn unshare_context(&mut self) {
        self.context = self.context.clone();
    }
    pub fn umask(&self) -> u32 {
        self.context.mask.get()
    }
    pub fn set_umask(&self, mask: u32) -> u32 {
        self.context.mask.swap(mask)
    }
    pub fn umask_capability(&self) -> Umask {
        self.context.mask.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_membership_counts_tasks_not_queries_and_retires_before_collection() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<FsOwner>();
        let mut task = Vfs::default();
        let queries = task.path_queries();
        let retained = queries.retain_context();
        assert!(!task.context_shared());
        let peer = task.clone_with_resources(false, true);
        assert!(task.context_shared());
        let identity = peer.context_owner().unwrap();
        std::thread::spawn(move || identity.retire())
            .join()
            .unwrap();
        assert!(!task.context_shared(), "a departed task is not an fs user");
        assert!(
            task.shares_context_with(&peer),
            "cold projections still exist"
        );
        let peer = task.clone_with_resources(false, true);
        assert!(task.context_shared());
        let old = task.context_owner().unwrap();
        task.unshare_context();
        assert!(!task.context_shared());
        assert!(
            !peer.context_shared(),
            "replacement retires its old membership"
        );
        old.retire();
        assert!(!peer.context_shared(), "duplicate retirement is idempotent");
        drop((queries, retained));
    }

    #[test]
    fn pivot_and_late_query_writes_never_reactivate_retired_fs_structs() {
        let mut task = Vfs::default();
        task.mkdir_at(AT_FDCWD, b"/next", 0o755).unwrap();
        task.mount(None, b"/next", Some(b"tmpfs"), 0, None).unwrap();
        let retired = task.clone();
        let observer = retired.path_queries();
        let old = task
            .context
            .paths
            .borrow()
            .root_mount
            .unwrap()
            .shared
            .clone();
        let new = task
            .resolve(AT_FDCWD, b"/next")
            .unwrap()
            .mount
            .unwrap()
            .shared
            .clone();
        retired.retire_context();
        task.context.paths.pivot(&old, &new);
        assert!(
            Arc::ptr_eq(
                &task
                    .context
                    .paths
                    .shared
                    .value
                    .snapshot()
                    .root_mount
                    .clone()
                    .unwrap(),
                &new
            ),
            "live fs_structs follow the pivot"
        );
        let state = &retired.context.paths.shared.value;
        let assert_retired = || {
            let (retired, pinned) = state
                .0
                .with(|s| (s.retired, s.cwd.is_some() || s.root.is_some()));
            assert!(retired && !pinned);
        };
        assert_retired();
        assert!(Arc::ptr_eq(
            state.snapshot().root_mount.as_ref().unwrap(),
            &old
        ));
        // A previously accepted resolver may still finish a path mutation.
        observer
            .view
            .borrow()
            .context
            .paths
            .edit(Update::Root, |paths| {
                paths.root_node = Some(old.root.clone())
            });
        assert_retired();
    }

    #[test]
    fn mount_unshare_preserves_an_accepted_observers_original_context() {
        let mut task = Vfs::default();
        let observer = task.path_queries();
        let old_namespace = task.mounts.as_ref().unwrap().id();
        assert!(!task.context_shared());
        task.unshare_mounts().unwrap();
        assert_ne!(task.mounts.as_ref().unwrap().id(), old_namespace);
        let old = observer.view.borrow();
        assert_eq!(old.mounts.as_ref().unwrap().id(), old_namespace);
        assert!(!task.shares_context_with(&old));
        assert_eq!(old.cwd().unwrap(), b"/");
        assert_eq!(task.cwd().unwrap(), b"/");
    }

    #[test]
    fn shared_paths_and_mask_are_live_while_fork_copies_the_context() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<SharedPaths>();
        send_sync::<SharedContext>();
        let mut parent = Vfs::default();
        parent.mkdir_at(AT_FDCWD, b"/a", 0o755).unwrap();
        parent.mkdir_at(AT_FDCWD, b"/b", 0o755).unwrap();
        let root = parent.context.paths.borrow().cwd_node.clone().unwrap();
        let refs = Arc::strong_count(&root);
        let mut shared = parent.clone_with_resources(false, true);
        let peers: Vec<_> = (0..32)
            .map(|_| parent.clone_with_resources(true, true))
            .collect();
        assert_eq!(Arc::strong_count(&root), refs);
        let fork = parent.clone();
        shared.chdir(b"/a").unwrap();
        assert_eq!(shared.set_umask(0o1077), 0o022);
        assert_eq!(parent.cwd().unwrap(), b"/a");
        assert_eq!(parent.umask(), 0o077);
        for peer in peers {
            assert!(peer.shares_context_with(&parent));
            assert_eq!(peer.cwd().unwrap(), b"/a");
        }
        assert_eq!(fork.cwd().unwrap(), b"/");
        assert_eq!(fork.umask(), 0o022);
        let directory = parent.open_at(AT_FDCWD, b"/b", 0, 0).unwrap();
        parent.chdir_fd(directory).unwrap();
        assert_eq!(shared.cwd().unwrap(), b"/b");
        assert_eq!(shared.chdir(b"/missing"), Err(Errno(2)));
        assert_eq!(parent.cwd().unwrap(), b"/b");
    }

    #[test]
    fn chroot_and_unshare_keep_paths_mask_and_files_domains_independent() {
        let mut parent = Vfs::default();
        parent.mkdir_at(AT_FDCWD, b"/jail", 0o755).unwrap();
        parent.mkdir_at(AT_FDCWD, b"/jail/inside", 0o755).unwrap();
        let mut shared = parent.clone_with_resources(true, true);
        shared.chroot(b"/jail").unwrap();
        parent.chdir(b"/inside").unwrap();
        assert_eq!(shared.cwd().unwrap(), b"/inside");
        let old_mask = parent.umask_capability();
        shared.unshare_context();
        assert!(!shared.shares_context_with(&parent));
        assert!(shared.shares_descriptors_with(&parent));
        shared.chdir(b"/").unwrap();
        shared.set_umask(0o077);
        assert_eq!(parent.cwd().unwrap(), b"/inside");
        assert_eq!(old_mask.get(), 0o022);
        old_mask.swap(0o027);
        assert_eq!(parent.umask(), 0o027);
        assert_eq!(shared.umask(), 0o077);
        let file = parent
            .open_at(AT_FDCWD, b"/shared-fd", 0x42, 0o666)
            .unwrap();
        assert!(shared.flags(file).is_ok());
    }

    #[test]
    fn mount_unshare_remaps_only_the_callers_context() {
        let parent = Vfs::default();
        let mut child = parent.clone_with_resources(false, true);
        let old = parent.mount_id_at(AT_FDCWD, b"/", false).unwrap();
        child.unshare_mounts().unwrap();
        assert!(!child.shares_context_with(&parent));
        assert_eq!(parent.mount_id_at(AT_FDCWD, b"/", false).unwrap(), old);
        assert_ne!(child.mount_id_at(AT_FDCWD, b"/", false).unwrap(), old);
        child.set_umask(0o077);
        assert_eq!(parent.umask(), 0o022);
        assert_eq!(child.cwd().unwrap(), b"/");
    }

    #[test]
    fn concurrent_cwd_and_root_publications_merge_without_replaying_path_resolution() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/jail", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/jail/work", 0o755).unwrap();
        let root = v.node(b"/jail").unwrap();
        let cwd = v.node(b"/jail/work").unwrap();
        let paths = v.context.paths.shared.clone();
        let original = paths.value.snapshot().root_mount.unwrap();
        let publication = v.context.publication(None);
        let attempts = core::cell::Cell::new(0);
        paths.value.edit(|candidate| {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                std::thread::scope(|scope| {
                    scope.spawn(|| publication.set_root(root.clone(), original.clone()));
                });
            }
            candidate.cwd_node = Some(cwd.clone());
            Update::Cwd
        });
        let after = paths.value.snapshot();
        assert_eq!(attempts.get(), 2);
        assert!(Arc::ptr_eq(after.root_node.as_ref().unwrap(), &root));
        assert!(Arc::ptr_eq(after.cwd_node.as_ref().unwrap(), &cwd));
        assert_eq!(v.cwd().unwrap(), b"/work");
    }

    #[test]
    fn fork_during_pivot_copies_both_references_and_preserves_a_later_chdir() {
        let mut task = Vfs::default();
        task.mkdir_at(AT_FDCWD, b"/next", 0o755).unwrap();
        task.mount(None, b"/next", Some(b"tmpfs"), 0, None).unwrap();
        let paths = &task.context.paths;
        let old = paths.shared.value.snapshot().root_mount.unwrap();
        let new = task
            .resolve(AT_FDCWD, b"/next")
            .unwrap()
            .mount
            .unwrap()
            .shared
            .clone();
        let child = paths.fork();
        let visited = core::cell::Cell::new(0);
        paths.shared.visit(
            Pivot {
                previous: old.clone(),
                new: new.clone(),
            },
            |state, pivot, progress| {
                visited.set(visited.get() + 1);
                if visited.get() == 1 {
                    // The sweep has its snapshot, but this child has not been visited.
                    let late = child.fork();
                    let captured = late.shared.value.snapshot();
                    assert!(Arc::ptr_eq(captured.cwd_mount.as_ref().unwrap(), &new));
                    assert!(Arc::ptr_eq(captured.root_mount.as_ref().unwrap(), &new));
                    assert!(Arc::ptr_eq(
                        child.shared.value.snapshot().root_mount.as_ref().unwrap(),
                        &old
                    ));
                }
                state.publish(|pair, _| pair.pivot(pivot), Some(progress));
                if visited.get() == 1 {
                    task.context
                        .publication(None)
                        .set_cwd(old.root.clone(), old.clone());
                    let explicit = paths.fork().shared.value.snapshot();
                    assert!(Arc::ptr_eq(explicit.cwd_mount.as_ref().unwrap(), &old));
                    assert!(Arc::ptr_eq(explicit.root_mount.as_ref().unwrap(), &new));
                }
            },
        );
        assert_eq!(visited.get(), 2);
        assert!(Arc::ptr_eq(
            child.shared.value.snapshot().root_mount.as_ref().unwrap(),
            &new
        ));
    }

    #[test]
    fn concurrent_umask_exchanges_return_each_predecessor_exactly_once() {
        let mask = Umask::default();
        mask.swap(0);
        let mut results = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|thread| {
                    let mask = &mask;
                    scope.spawn(move || {
                        (1..=32)
                            .map(|i| mask.swap(thread * 32 + i))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            threads
                .into_iter()
                .flat_map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        results.push(mask.get());
        results.sort_unstable();
        assert_eq!(results, (0..=256).collect::<Vec<_>>());
    }
}
