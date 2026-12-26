// SPDX-License-Identifier: GPL-3.0-or-later
//! Mount identity and metadata are separate from owner namespace controls.
use super::*;
use alloc::borrow::Cow;
pub(super) mod admin;
mod children;
mod detach;
pub(crate) mod fd;
mod groups;
pub(super) mod idmap;
mod propagation;

// A pending unmount owns only writeback cursors, never the admin lease or
// borrowed topology. Each retry recomputes the live propagation set.
#[derive(Default)]
#[expect(
    clippy::box_collection,
    reason = "Only a pending unmount needs a map. Keep the inactive cursor one word."
)]
pub(super) struct UnmountSync(Option<Box<BTreeMap<usize, storage::FilesystemSync>>>);
impl UnmountSync {
    pub(super) fn started(&self) -> bool {
        self.0.is_some()
    }
}
mod publication;
pub(crate) mod query;
mod registry;
mod special;
pub(super) use detach::{Invalidate, Retired};
pub(super) use registry::Registry;
#[cfg(test)]
mod propagation_tests;
pub(super) mod watch;
#[cfg(test)]
mod worker_tests;
use core::sync::atomic::{AtomicU64, Ordering};

pub use task_credentials::namespace::transition::CLONE_NEWNS;
use trames_kernel_files::mount as policy;
#[cfg(test)]
use trames_kernel_files::mount::MS_STRICTATIME;
pub(super) use trames_kernel_files::mount::{
    ATIME_FLAGS, MS_NOATIME, MS_NODEV, MS_NODIRATIME, MS_NOEXEC, MS_NOSUID, MS_NOSYMFOLLOW,
    MS_RDONLY, MS_RELATIME,
};
const LOCK_ATTACHMENT: u64 = 1 << 63;
fn hides_locked_child(mounts: &[Arc<Mount>], parent: &Arc<Mount>, key: &[u8]) -> bool {
    mounts.iter().any(|child| {
        child.inherited.load(Ordering::Relaxed) & LOCK_ATTACHMENT != 0
            && child
                .parent
                .borrow()
                .as_ref()
                .is_some_and(|a| Arc::ptr_eq(&a.parent, parent) && below(&a.key_view(), key))
    })
}
// This is an environment-wide setting applied separately to each mount table.
pub(super) struct MountPolicy {
    // Shared by mount namespaces and private path views. A partial /proc
    // observation may omit RAM and cannot redefine a tmpfs percentage.
    physical_bytes: AtomicU64,
    limit: core::sync::atomic::AtomicU32,
    groups: propagation::Groups,
    path_changes: AtomicU64,
    namespaces: trames_shared::state::Catalog<
        trames_shared::collections::CatalogMap<u64, alloc::sync::Weak<MountTable>>,
    >,
}
impl Default for MountPolicy {
    fn default() -> Self {
        Self {
            physical_bytes: AtomicU64::new(0),
            limit: core::sync::atomic::AtomicU32::new(policy::DEFAULT_MOUNT_MAX),
            groups: Default::default(),
            path_changes: AtomicU64::new(0),
            namespaces: Default::default(),
        }
    }
}
// The low word counts active writers, including overlapping renames on different
// filesystems. The high word distinguishes completed changes during a scoped walk.
pub(super) struct PathChange(Arc<MountPolicy>);
impl Drop for PathChange {
    fn drop(&mut self) {
        self.0
            .path_changes
            .fetch_add((1u64 << 32) - 1, Ordering::Release);
    }
}
impl Vfs {
    pub(super) fn path_change(&self) -> PathChange {
        let policy = self.pseudo.borrow().mount_policy.clone();
        policy.path_changes.fetch_add(1, Ordering::AcqRel);
        PathChange(policy)
    }
    pub(super) fn path_sequence(&self) -> u64 {
        self.pseudo
            .borrow()
            .mount_policy
            .path_changes
            .load(Ordering::Acquire)
    }
}
impl MountPolicy {
    pub(super) fn report_memory(&self, bytes: usize) {
        if bytes != 0 && self.physical_bytes.load(Ordering::Relaxed) != bytes as u64 {
            self.physical_bytes.store(bytes as u64, Ordering::Relaxed);
        }
    }
    pub(super) fn get(&self) -> u32 {
        self.limit.load(Ordering::Relaxed)
    }
    pub(super) fn set(&self, value: u32) {
        self.limit.store(value, Ordering::Relaxed);
    }
}
impl Vfs {
    fn tmpfs_memory(&self) -> u64 {
        self.pseudo
            .borrow()
            .mount_policy
            .physical_bytes
            .load(Ordering::Relaxed)
    }
    pub(super) fn mount_limit(&self) -> usize {
        self.pseudo.borrow().mount_policy.get() as usize
    }
}
static NEXT_MOUNT: AtomicU64 = AtomicU64::new(16);
static NEXT_NAMESPACE: AtomicU64 = AtomicU64::new(0xe000_0000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Root,
    Tmpfs,
    Ramfs,
    Debugfs,
    Fuse,
    FuseControl,
    Proc,
    Sysfs,
    Devpts,
    Cgroup,
    Nsfs,
    Mqueue,
    Overlay,
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    Host,
}
impl Kind {
    fn statfs_magic(self) -> u64 {
        match self {
            Kind::Root => trames_kernel_files::statfs::TRAMES,
            Kind::Tmpfs => trames_kernel_files::statfs::TMPFS,
            Kind::Ramfs => 0x858458f6,
            Kind::Debugfs => 0x64626720,
            Kind::Fuse => 0x65735546,
            Kind::FuseControl => 0x65735543,
            Kind::Proc => 0x9fa0,
            Kind::Sysfs => 0x62656572,
            Kind::Devpts => 0x1cd1,
            Kind::Cgroup => 0x63677270,
            Kind::Nsfs => 0x6e736673,
            Kind::Mqueue => 0x19800202,
            Kind::Overlay => 0x794c7630,
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            Kind::Host => 0x686f7374,
        }
    }
}
#[derive(Clone)]
pub(super) struct Attachment {
    pub parent: Arc<Mount>,
    pub node: NodeRef,
    pub fallback: Vec<u8>,
    pub fuse_entry: Option<Arc<fuse::Entry>>,
}
impl Attachment {
    fn key(&self) -> Vec<u8> {
        self.key_view().into_owned()
    }
    fn key_view(&self) -> Cow<'_, [u8]> {
        if self.node.borrow().volatile
            || self
                .parent
                .fs
                .borrow()
                .paths
                .get(&self.fallback)
                .is_some_and(|n| Arc::ptr_eq(n, &self.node))
        {
            return Cow::Borrowed(&self.fallback);
        }
        self.parent
            .key_of(&self.node)
            .map_or(Cow::Borrowed(&self.fallback), Cow::Owned)
    }
}
#[derive(Clone, Default)]
pub(super) struct MountDisplay {
    nsdelegate: Option<Arc<core::sync::atomic::AtomicBool>>,
    source: Option<Arc<[u8]>>,
    tmpfs_mode: Option<u32>,
}
pub(super) struct MountInit {
    pub idmap: Option<Arc<user_namespace::IdMapping>>,
    pub id: u64,
    pub fs: FsHandle,
    pub root: NodeRef,
    pub root_key: Vec<u8>,
    pub root_entry: Option<Arc<fuse::Entry>>,
    pub kind: Kind,
    pub display: MountDisplay,
    pub namespace: Option<linux_namespace::NamespaceHandle>,
    pub pid_namespace: Option<PidNamespace>,
    pub devpts: Option<Arc<pty::Devpts>>,
    pub flags: Cell<u64>,
    pub writers: Arc<mapped::Writers>,
    pub parent: RefCell<Option<Attachment>>,
}
// Resource identity is independent of parent topology. Overlay layers must
// retain this identity rather than the old root's parent chain after pivot.
pub(super) struct MountIdentity {
    pub idmap: trames_shared::Published<Arc<user_namespace::IdMapping>>,
    inherited: AtomicU64,
    anonymous_tree: trames_shared::Published<fd::TreeOrigin>,
    users: core::sync::atomic::AtomicUsize,
    has_children: core::sync::atomic::AtomicBool,
    pub id: u64,
    // Immutable mount identity; stat must not acquire the filesystem or root
    // inode lock while it already holds another inode guard.
    pub device: u64,
    pub fs: FsHandle,
    pub root: NodeRef,
    pub root_key: Vec<u8>,
    pub root_entry: Option<Arc<fuse::Entry>>,
    pub kind: Kind,
    pub display: MountDisplay,
    pub pid_namespace: Option<PidNamespace>,
    pub devpts: Option<Arc<pty::Devpts>>,
    pub flags: Arc<MountFlags>,
    propagation: propagation::Metadata,
    pub writers: Arc<mapped::Writers>,
    // Serialize a read-only transition with admission of new shared writers.
    pub(super) writer_admission: Arc<operation::Gate>,
}
pub(super) struct MountData {
    directory_users: core::sync::atomic::AtomicUsize,
    pub identity: Arc<MountIdentity>,
    parent: Arc<SharedParent>,
    // Complete original namespace authority; metadata projections normalize
    // this handle before a namespace descriptor is opened.
    namespace: Option<linux_namespace::NamespaceHandle>,
}
// One lease per actual shared directory OFD, independent of FD aliases.
// This retains detached traversal topology only while directory users need it.
pub(super) struct DirectoryPin(Arc<MountData>);
impl DirectoryPin {
    pub(super) fn new(mount: Arc<MountData>) -> Self {
        mount.directory_users.fetch_add(1, Ordering::Relaxed);
        Self(mount)
    }
}
/// A real file/fs/image use, independent of metadata allocation references.
/// One lease belongs to the actual OFD or fs_struct, not each query projection
/// or accepted alias. Plain resource Arcs keep bytes/metadata alive only.
pub(super) struct MountUse {
    mount: Arc<MountIdentity>,
    _layers: Option<Arc<overlay::LayerUses>>,
    _fuse: Option<Arc<fuse::ConnectionUse>>,
}
impl MountUse {
    pub(super) fn is_for(&self, mount: &Arc<MountIdentity>) -> bool {
        Arc::ptr_eq(&self.mount, mount)
    }
    pub(super) fn new(mount: Arc<MountIdentity>) -> Self {
        let layers = mount.fs.layer_uses();
        let fuse = mount.fs.fuse.as_ref().and_then(|fs| fs.usage());
        mount.users.fetch_add(1, Ordering::Relaxed);
        Self {
            mount,
            _layers: layers,
            _fuse: fuse,
        }
    }
}
impl MountIdentity {
    pub(super) fn in_use(&self) -> bool {
        self.users.load(Ordering::Relaxed) != 0
    }
    fn hold_mount_writers(&self) -> Result<mapped::WriterAdmission<'_>> {
        self.writers.hold(&self.writer_admission)
    }
}
impl Drop for MountUse {
    fn drop(&mut self) {
        self.mount.users.fetch_sub(1, Ordering::Relaxed);
    }
}
impl Drop for DirectoryPin {
    fn drop(&mut self) {
        self.0.directory_users.fetch_sub(1, Ordering::Relaxed);
    }
}
impl core::ops::Deref for MountData {
    type Target = MountIdentity;
    fn deref(&self) -> &Self::Target {
        &self.identity
    }
}
struct SharedAttachment {
    _parent: Arc<MountData>,
    _node: NodeRef,
    _fallback: Vec<u8>,
    _fuse_entry: Option<Arc<fuse::Entry>>,
}
pub(super) struct MountFlags(AtomicU64, Option<Arc<core::sync::atomic::AtomicBool>>);
impl MountFlags {
    pub fn get(&self) -> u64 {
        self.local() | u64::from(self.1.as_ref().is_some_and(|ro| ro.load(Ordering::Relaxed)))
    }
    pub(super) fn statfs(&self) -> u64 {
        policy::statfs_flags(self.get())
    }
    fn local(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    pub fn set(&self, flags: u64) {
        self.0.store(flags, Ordering::Relaxed);
    }
}
type SharedParent = trames_shared::state::Slot<Option<Arc<SharedAttachment>>>;
pub(super) struct MountParent {
    owner: trames_shared::state::Slot<Option<Arc<Attachment>>>,
    shared: Arc<SharedParent>,
}
impl MountParent {
    pub fn borrow(&self) -> Option<Arc<Attachment>> {
        self.owner.load()
    }
    fn snapshot(&self) -> Option<Attachment> {
        self.borrow().as_deref().cloned()
    }
    fn set(&self, attachment: Option<Attachment>) {
        if let Some(a) = &attachment {
            a.node.mount_target.store(true, Ordering::Relaxed);
            a.parent.has_children.store(true, Ordering::Relaxed);
        }
        let shared = attachment
            .as_ref()
            .map(|a| Arc::new(SharedAttachment::from_owner(a)));
        let owner = attachment.map(Arc::new);
        // Publish both views under the original parent order. Neither copying
        // the fallback path nor retiring the last mount runs under a short lock.
        let old = self.owner.with(|current| {
            let old = core::mem::replace(current, owner);
            (old, self.shared.replace(shared))
        });
        drop(old);
    }
    fn take_owner(&self) -> Option<Arc<Attachment>> {
        self.owner.replace(None)
    }
}
impl Drop for MountData {
    fn drop(&mut self) {
        let mut next = self.parent.replace(None);
        while let Some(shared_att) = next {
            next = match Arc::try_unwrap(shared_att) {
                Ok(a) => match Arc::try_unwrap(a._parent) {
                    Ok(data) => data.parent.replace(None),
                    Err(_) => None,
                },
                Err(_) => None,
            };
        }
    }
}
impl Drop for Mount {
    fn drop(&mut self) {
        let mut next = self.parent.take_owner();
        while let Some(attachment) = next {
            next = match Arc::try_unwrap(attachment) {
                Ok(a) => match Arc::try_unwrap(a.parent) {
                    Ok(parent) => parent.parent.take_owner(),
                    Err(_) => None,
                },
                Err(_) => None,
            };
        }
    }
}
impl SharedAttachment {
    fn from_owner(a: &Attachment) -> Self {
        Self {
            _parent: a.parent.shared.clone(),
            _node: a.node.clone(),
            _fallback: a.fallback.clone(),
            _fuse_entry: a.fuse_entry.clone(),
        }
    }
}
pub(super) struct Mount {
    // An installed/detached owner topology uses its overlay layers. Read-only
    // Rc projections leave this empty; retaining their FsHandle is observation.
    _layers: Option<Arc<overlay::LayerUses>>,
    _fuse: Option<Arc<fuse::ConnectionUse>>,
    pub shared: Arc<MountData>,
    pub namespace: Option<linux_namespace::NamespaceHandle>,
    pub parent: MountParent,
    children: children::Children,
}
impl core::ops::Deref for Mount {
    type Target = MountData;
    fn deref(&self) -> &Self::Target {
        &self.shared
    }
}
impl Mount {
    pub(super) fn push_child(&self, child: &Arc<Self>) {
        self.children.push(child);
    }
    pub(super) fn set_parent(self: &Arc<Self>, attachment: Option<Attachment>) {
        let previous = self.parent.borrow().filter(|old| {
            !attachment
                .as_ref()
                .is_some_and(|a| Arc::ptr_eq(&a.parent, &old.parent))
        });
        if let Some(a) = &attachment {
            a.parent.push_child(self);
        }
        self.parent.set(attachment);
        if let Some(old) = previous {
            old.parent.children.remove(self);
        }
    }
    pub(super) fn shared_resources(&self) -> Option<Arc<MountData>> {
        Some(self.shared.clone())
    }
    pub(super) fn new(init: MountInit) -> Self {
        if let Some(attachment) = init.parent.borrow().as_ref() {
            attachment.node.mount_target.store(true, Ordering::Relaxed);
            attachment
                .parent
                .has_children
                .store(true, Ordering::Relaxed);
        }
        let parent = Arc::new(SharedParent::new(
            init.parent
                .borrow()
                .as_ref()
                .map(|a| Arc::new(SharedAttachment::from_owner(a))),
        ));
        let namespace = init.namespace.clone();
        let identity = Arc::new(MountIdentity {
            idmap: init
                .idmap
                .map_or_else(Default::default, trames_shared::Published::from),
            inherited: AtomicU64::new(0),
            anonymous_tree: Default::default(),
            users: Default::default(),
            has_children: core::sync::atomic::AtomicBool::new(false),
            id: init.id,
            device: init
                .fs
                .overlay_device()
                .unwrap_or_else(|| init.root.borrow().device),
            flags: Arc::new(MountFlags(
                AtomicU64::new(init.flags.get()),
                init.fs.super_readonly.clone(),
            )),
            fs: init.fs,
            root: init.root,
            root_key: init.root_key,
            root_entry: init.root_entry,
            kind: init.kind,
            display: init.display,
            pid_namespace: init.pid_namespace,
            devpts: init.devpts,
            writer_admission: Default::default(),
            propagation: Default::default(),
            writers: init.writers,
        });
        let shared = Arc::new(MountData {
            directory_users: Default::default(),
            identity,
            parent: parent.clone(),
            namespace,
        });
        let parent = shared.parent.clone();
        let layers = shared.fs.layer_uses();
        let fuse = shared.fs.fuse.as_ref().and_then(|fs| fs.usage());
        Self {
            _layers: layers,
            _fuse: fuse,
            shared,
            namespace: init.namespace,
            parent: MountParent {
                owner: init.parent.into_inner().map(Arc::new).into(),
                shared: parent,
            },
            children: Default::default(),
        }
    }
    // Overlay layers retain validated directory capabilities. Their
    // byte/storage identity is independent of the current namespace ancestry.
    pub(super) fn layer_projection(identity: Arc<MountIdentity>) -> Arc<Self> {
        let parent = Arc::new(SharedParent::new(None));
        Arc::new(Self {
            _layers: None,
            _fuse: None,
            shared: Arc::new(MountData {
                directory_users: Default::default(),
                identity,
                parent: parent.clone(),
                namespace: None,
            }),
            namespace: None,
            parent: MountParent {
                owner: Default::default(),
                shared: parent,
            },
            children: Default::default(),
        })
    }
    /// A private Rc topology over shared resources. No owner Rc is retained.
    pub(super) fn query_projection(
        shared: Arc<MountData>,
        cache: &mut BTreeMap<usize, Arc<Self>>,
    ) -> Arc<Self> {
        let root_key = Arc::as_ptr(&shared) as usize;
        if let Some(mount) = cache.get(&root_key) {
            return mount.clone();
        }
        let mut chain: Vec<(usize, Arc<MountData>, Option<Arc<SharedAttachment>>)> = Vec::new();
        let mut cur = shared;
        loop {
            let key = Arc::as_ptr(&cur) as usize;
            if cache.contains_key(&key) {
                break;
            }
            let att = cur.parent.load();
            let next = att.as_ref().map(|a| a._parent.clone());
            chain.push((key, cur, att));
            let Some(next) = next else {
                break;
            };
            cur = next;
        }
        for (key, data, att) in chain.into_iter().rev() {
            let parent = att.as_ref().map(|a| Attachment {
                parent: cache[&(Arc::as_ptr(&a._parent) as usize)].clone(),
                node: a._node.clone(),
                fallback: a._fallback.clone(),
                fuse_entry: a._fuse_entry.clone(),
            });
            let parent_ref = parent.as_ref().map(|a| a.parent.clone());
            let mount = Arc::new(Self {
                _layers: None,
                _fuse: None,
                parent: MountParent {
                    owner: parent.map(Arc::new).into(),
                    shared: data.parent.clone(),
                },
                namespace: data.namespace.clone(),
                shared: data,
                children: Default::default(),
            });
            if let Some(p) = parent_ref {
                p.push_child(&mount);
            }
            cache.insert(key, mount);
        }
        cache[&root_key].clone()
    }
    pub(super) fn resource_projection(shared: Arc<MountData>) -> Arc<Self> {
        let mut chain: Vec<(Arc<MountData>, Option<Arc<SharedAttachment>>)> = Vec::new();
        let mut cur = shared;
        loop {
            let att = cur.parent.load();
            let next = att.as_ref().map(|a| a._parent.clone());
            chain.push((cur, att));
            let Some(next) = next else {
                break;
            };
            cur = next;
        }
        let mut built: Option<Arc<Self>> = None;
        for (data, att) in chain.into_iter().rev() {
            let parent = att.as_ref().map(|a| Attachment {
                parent: built.take().expect("projected parent"),
                node: a._node.clone(),
                fallback: a._fallback.clone(),
                fuse_entry: a._fuse_entry.clone(),
            });
            built = Some(Arc::new(Self {
                _layers: None,
                _fuse: None,
                parent: MountParent {
                    owner: parent.map(Arc::new).into(),
                    shared: data.parent.clone(),
                },
                namespace: data.namespace.clone(),
                shared: data,
                children: Default::default(),
            }));
        }
        built.expect("projected mount")
    }
}
pub(super) fn special_file(node: Option<&NodeRef>) -> bool {
    node.is_some_and(|node| {
        matches!(
            node.borrow().content,
            Content::Fifo(_)
                | Content::Socket(_)
                | Content::Null
                | Content::Terminal
                | Content::Device(_)
        )
    })
}
impl MountData {
    pub(super) fn device(&self) -> u64 {
        self.identity.device
    }
    pub fn readonly(&self) -> bool {
        self.flags.get() & MS_RDONLY != 0
    }
    pub fn writable(&self) -> Result<()> {
        if self.readonly() {
            Err(Errno(30))
        } else if self.kind == Kind::Fuse {
            Err(Errno(95))
        } else {
            Ok(())
        }
    }
    /// A FIFO or device write transfers data to its endpoint without writing the filesystem.
    pub(super) fn writable_data(&self, node: Option<&NodeRef>) -> Result<()> {
        if self.readonly() && !special_file(node) {
            return Err(Errno(30));
        }
        Ok(())
    }
    pub fn key_of(&self, node: &NodeRef) -> Option<Vec<u8>> {
        if Arc::ptr_eq(node, &self.root) {
            return Some(self.root_path());
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &self.fs.host {
            return host.key_of(&self.fs, node).ok();
        }
        let root = self.root_path_view();
        let fs = self.fs.borrow();
        let result = node.borrow().path_in(&fs.paths, &root);
        result
    }
    pub(super) fn root_path(&self) -> Vec<u8> {
        self.root_path_view().into_owned()
    }
    // A validated immutable key can be borrowed for comparisons. A moved root
    // still uses the same inode-based search and returns its owned current path.
    pub(super) fn root_path_view(&self) -> Cow<'_, [u8]> {
        if !self.root.directory && self.fs.fuse.is_some() {
            // A daemon file has no entry in the local namespace index. The
            // accepted mount key is a label; the retained inode selects I/O.
            return Cow::Borrowed(&self.root_key);
        }
        // Projected proc, sysfs and boot devpts roots live in PseudoFs.
        // Independent devpts instances and cgroups have their own indexes.
        if self.fs.is_pseudo_projection() && self.root.borrow().volatile {
            return Cow::Borrowed(&self.root_key);
        }
        let fs = self.fs.borrow();
        if fs
            .paths
            .get(&self.root_key)
            .is_some_and(|n| Arc::ptr_eq(n, &self.root))
        {
            return Cow::Borrowed(&self.root_key);
        }
        self.root
            .borrow()
            .path_in(&fs.paths, b"/")
            .map_or(Cow::Borrowed(&self.root_key), Cow::Owned)
    }
}
// The namespace owns the charge and weak registration exactly once. Read
// versions retain topology only. All edits are admitted by the original
// namespace admin (including shared propagation and FUSE invalidation).
pub(super) struct MountTable {
    current: trames_shared::state::SingleWriter<Table>,
    _charge: Option<user_namespace::NamespaceCharge>,
    registry: Option<alloc::sync::Weak<MountPolicy>>,
}
impl MountTable {
    pub(super) fn borrow(&self) -> impl core::ops::Deref<Target = Table> + '_ {
        self.current.read()
    }
    pub(super) fn projection(source: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self {
            current: trames_shared::state::SingleWriter::new(Table::project(source)),
            _charge: None,
            registry: None,
        })
    }
}
#[derive(Clone)]
pub(super) struct Table {
    initial: bool,
    pub(super) user_namespace: UserNamespace,
    pub id: u64,
    // The guest volume (/dev/vda1 at boot) is mounted at this namespace's
    // root slot. Its bootstrap parent has an ID but no guest-visible pathname.
    // Pivot replaces the volume in the slot and preserves the parent identity.
    root_parent_id: u64,
    pub root: Arc<Mount>,
    pub mounts: Vec<Arc<Mount>>,
    pub events: Arc<readiness::ProcEvents>,
    pub(super) admin: Arc<admin::Admin>,
    // A query-local topology snapshot is observation, never mutable authority.
    // Accepted nsfs opens upgrade this original resource instead.
    original: Option<alloc::sync::Weak<MountTable>>,
}
impl Table {
    fn new(root: Arc<Mount>, mounts: Vec<Arc<Mount>>, initial: bool) -> Result<Self> {
        Ok(Self {
            initial,
            root_parent_id: new_mount_id()?,
            user_namespace: UserNamespace::default(),
            id: NEXT_NAMESPACE.fetch_add(1, Ordering::Relaxed),
            root,
            mounts,
            events: Arc::default(),
            admin: Arc::default(),
            original: None,
        })
    }
    pub(super) fn project(source: &Arc<MountTable>) -> Self {
        let table = source.borrow();
        let mut cache = BTreeMap::new();
        let mut project =
            |mount: &Arc<Mount>| Mount::query_projection(mount.shared.clone(), &mut cache);
        Self {
            initial: table.initial,
            user_namespace: table.user_namespace.clone(),
            id: table.id,
            root_parent_id: table.root_parent_id,
            root: project(&table.root),
            mounts: table.mounts.iter().map(&mut project).collect(),
            events: table.events.clone(),
            admin: table.admin.clone(),
            original: Some(
                table
                    .original
                    .clone()
                    .unwrap_or_else(|| Arc::downgrade(source)),
            ),
        }
    }
}
impl Drop for MountTable {
    fn drop(&mut self) {
        if let Some(policy) = self.registry.as_ref().and_then(alloc::sync::Weak::upgrade) {
            let id = self.borrow().id;
            policy.namespaces.edit(|entries| entries.remove(&id));
        }
    }
}
#[derive(Clone)]
pub struct MountNamespace(pub(super) Arc<MountTable>);
impl MountNamespace {
    pub(super) fn original(&self) -> Option<Self> {
        let original = self.0.borrow().original.clone();
        match original {
            Some(weak) => weak.upgrade().map(Self),
            None => Some(self.clone()),
        }
    }
    pub fn id(&self) -> u64 {
        self.0.borrow().id
    }
    pub(super) fn nsfs_inode(&self) -> u64 {
        let table = self.0.borrow();
        if table.initial {
            0xefff_fff8
        } else {
            table.id
        }
    }
}

/// A resolved storage key together with the exact mount used to reach it.
/// Plain byte paths are reserved for the embedding/storage implementation.
#[derive(Clone)]
pub struct ResolvedPath {
    pub(super) key: Vec<u8>,
    pub(super) mount: Option<Arc<Mount>>,
    pub(super) proc_binding: Option<Arc<proc_source::ProcPath>>,
    pub(super) retained_directory: Option<NodeRef>,
    pub(super) directory_inode: Option<NodeRef>,
    pub(super) fuse_entry: Option<Arc<fuse::Entry>>,
    pub(super) indexed_position: Option<Arc<path_position::Position>>,
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    pub(super) host_position: Option<Arc<hostfs::Position>>,
}
impl core::fmt::Debug for ResolvedPath {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ResolvedPath")
            .field("key", &self.key)
            .field("mount", &self.mount.as_ref().map(|m| m.id))
            .finish()
    }
}
impl core::ops::Deref for ResolvedPath {
    type Target = Vec<u8>;
    fn deref(&self) -> &Vec<u8> {
        &self.key
    }
}
impl core::ops::DerefMut for ResolvedPath {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        self.directory_inode = None;
        self.fuse_entry = None;
        self.indexed_position = None;
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        {
            self.host_position = None;
        }
        &mut self.key
    }
}
impl AsRef<[u8]> for ResolvedPath {
    fn as_ref(&self) -> &[u8] {
        &self.key
    }
}
impl PartialEq for ResolvedPath {
    fn eq(&self, other: &Self) -> bool {
        if let Some((left, right)) = self
            .directory_inode
            .as_ref()
            .or_else(|| self.indexed_position.as_ref().and_then(|p| p.known_node()))
            .zip(
                other
                    .directory_inode
                    .as_ref()
                    .or_else(|| other.indexed_position.as_ref().and_then(|p| p.known_node())),
            )
        {
            return self.mount.as_ref().map(|m| m.id) == other.mount.as_ref().map(|m| m.id)
                && Arc::ptr_eq(left, right);
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some((left, right)) = self
            .host_position
            .as_ref()
            .and_then(|p| p.known_node())
            .zip(other.host_position.as_ref().and_then(|p| p.known_node()))
        {
            return self.mount.as_ref().map(|m| m.id) == other.mount.as_ref().map(|m| m.id)
                && Arc::ptr_eq(left, right);
        }
        self.key == other.key
            && self.mount.as_ref().map(|m| m.id) == other.mount.as_ref().map(|m| m.id)
            && self.retained_directory.as_ref().map(Arc::as_ptr)
                == other.retained_directory.as_ref().map(Arc::as_ptr)
    }
}
impl<const N: usize> PartialEq<&[u8; N]> for ResolvedPath {
    fn eq(&self, other: &&[u8; N]) -> bool {
        self.key == *other
    }
}
impl From<Vec<u8>> for ResolvedPath {
    fn from(key: Vec<u8>) -> Self {
        Self {
            key,
            mount: None,
            directory_inode: None,
            fuse_entry: None,
            indexed_position: None,
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host_position: None,
            retained_directory: None,
            proc_binding: None,
        }
    }
}
impl ResolvedPath {
    fn root_inode(mount: &Arc<Mount>) -> Option<NodeRef> {
        if !mount.root.directory
            || mount.root.borrow().volatile
            || matches!(
                mount.kind,
                Kind::Proc | Kind::Sysfs | Kind::Devpts | Kind::Cgroup
            )
        {
            return None;
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if mount.fs.host.is_some() {
            return None;
        }
        Some(mount.root.clone())
    }
    pub(super) fn host_position_present(&self) -> bool {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        {
            self.host_position.is_some()
        }
        #[cfg(not(all(feature = "hostfs", any(unix, target_os = "none"))))]
        {
            false
        }
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.key
    }
    pub(super) fn filesystem(&self, vfs: &Vfs) -> FsHandle {
        self.filesystem_ref(vfs).clone()
    }
    #[inline]
    pub(super) fn filesystem_ref<'a>(&'a self, vfs: &'a Vfs) -> &'a FsHandle {
        self.mount.as_ref().map_or(&vfs.fs, |m| &m.fs)
    }
    pub(super) fn writable(&self) -> Result<()> {
        self.mount.as_ref().map_or(Ok(()), |m| m.writable())
    }
    pub(super) fn parent(&self) -> Self {
        let mut p = self.clone();
        p.indexed_position = self
            .indexed_position
            .as_ref()
            .and_then(|p| p.lookup_parent());
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        {
            p.host_position = self.host_position.as_ref().and_then(|p| p.lookup_parent());
        }
        p.directory_inode = self
            .directory_inode
            .as_ref()
            .and_then(|node| node.fuse_directory.get())
            .and_then(|directory| directory.parent());
        p.fuse_entry = p.directory_inode.as_ref().and_then(fuse::Entry::directory);
        p.key
            .truncate(p.key.iter().rposition(|b| *b == b'/').unwrap_or(0).max(1));
        p
    }
}
pub(super) trait PathArg {
    fn indexed_position(&self) -> Option<&Arc<path_position::Position>> {
        None
    }
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    fn host_position(&self) -> Option<&Arc<hostfs::Position>> {
        None
    }
    fn key(&self) -> &[u8];
    fn mount(&self) -> Option<&Arc<Mount>> {
        None
    }
    fn proc_binding(&self) -> Option<&Arc<proc_source::ProcPath>> {
        None
    }
    fn retained_directory(&self) -> Option<&NodeRef> {
        None
    }
    fn directory_inode(&self) -> Option<&NodeRef> {
        None
    }
}
impl PathArg for [u8] {
    fn key(&self) -> &[u8] {
        self
    }
}
impl<const N: usize> PathArg for [u8; N] {
    fn key(&self) -> &[u8] {
        self
    }
}
impl PathArg for Vec<u8> {
    fn key(&self) -> &[u8] {
        self
    }
}
impl PathArg for ResolvedPath {
    fn indexed_position(&self) -> Option<&Arc<path_position::Position>> {
        self.indexed_position.as_ref()
    }
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    fn host_position(&self) -> Option<&Arc<hostfs::Position>> {
        self.host_position.as_ref()
    }
    fn directory_inode(&self) -> Option<&NodeRef> {
        self.directory_inode.as_ref()
    }
    fn retained_directory(&self) -> Option<&NodeRef> {
        self.retained_directory.as_ref()
    }
    fn proc_binding(&self) -> Option<&Arc<proc_source::ProcPath>> {
        self.proc_binding.as_ref()
    }
    fn key(&self) -> &[u8] {
        &self.key
    }
    fn mount(&self) -> Option<&Arc<Mount>> {
        self.mount.as_ref()
    }
}

impl Vfs {
    fn initial_mount_namespace(&self) -> bool {
        self.mounts.as_ref().is_none_or(|ns| ns.0.borrow().initial)
    }
    pub(super) fn initialize_mounts(&mut self) -> Result<()> {
        let root = self
            .fs
            .borrow()
            .paths
            .get(b"/".as_slice())
            .cloned()
            .ok_or(Errno(2))?;
        let root = Arc::new(Mount::new(MountInit {
            idmap: None,
            id: 1,
            fs: self.fs.clone(),
            root,
            root_key: b"/".to_vec(),
            root_entry: None,
            kind: Kind::Root,
            display: Default::default(),
            namespace: None,
            pid_namespace: None,
            devpts: None,
            flags: Cell::new(MS_RELATIME),
            writers: Arc::default(),
            parent: RefCell::new(None),
        }));
        let mut mounts = vec![root.clone()];
        let enabled = self.pseudo.borrow().enabled;
        self.pseudo.borrow_mut().enabled = true;
        for (id, path, kind, flags) in [
            (2, b"/proc".as_slice(), Kind::Proc, 14),
            (3, b"/sys".as_slice(), Kind::Sysfs, 15),
            (4, b"/dev/pts".as_slice(), Kind::Devpts, 10),
        ] {
            let node = self.pseudo_node(path)?.ok_or(Errno(2))?;
            mounts.push(Arc::new(Mount::new(MountInit {
                idmap: None,
                id,
                fs: self.pseudo_mount_filesystem(kind, &self.fs, None, false),
                root: node.clone(),
                root_key: path.to_vec(),
                root_entry: None,
                kind,
                display: Default::default(),
                namespace: None,
                pid_namespace: (kind == Kind::Proc).then(|| self.pid_ns.clone()),
                devpts: None,
                flags: Cell::new(flags | MS_RELATIME),
                writers: Arc::default(),
                parent: RefCell::new(Some(Attachment {
                    parent: root.clone(),
                    node,
                    fuse_entry: None,
                    fallback: path.to_vec(),
                })),
            })));
        }
        let point = self.pseudo_node(b"/sys/fs/cgroup")?.ok_or(Errno(2))?;
        let fs = self.cgroups.borrow().fs.clone();
        let cgroup_root = fs.borrow().paths[b"/".as_slice()].clone();
        mounts.push(Arc::new(Mount::new(MountInit {
            idmap: None,
            id: 5,
            fs,
            root: cgroup_root,
            root_key: b"/".to_vec(),
            root_entry: None,
            kind: Kind::Cgroup,
            display: MountDisplay {
                nsdelegate: Some(self.cgroups.borrow().nsdelegate.clone()),
                ..Default::default()
            },
            namespace: None,
            pid_namespace: None,
            devpts: None,
            flags: Cell::new(14),
            writers: Arc::default(),
            parent: RefCell::new(Some(Attachment {
                parent: mounts[2].clone(),
                node: point,
                fuse_entry: None,
                fallback: b"/sys/fs/cgroup".to_vec(),
            })),
        })));
        self.pseudo.borrow_mut().enabled = enabled;
        let table = Table::new(root.clone(), mounts, true)?;
        self.register_mounts(&table.mounts)?;
        self.context.paths.edit(fs_context::Update::Both, |paths| {
            paths.cwd_mount = Some(root.clone());
            paths.root_mount = Some(root.clone());
        });
        self.mounts = Some(MountNamespace::create(
            table,
            None,
            &self.pseudo.borrow().mount_policy,
        ));
        Ok(())
    }
    // Resolve owner topology only for pathname/namespace operations. Ordinary
    // OFD data/flag access uses shared mount resources without Rc projections.
    pub(super) fn mount_for_path(&self, mount: Option<&OpenMount>) -> Option<Arc<Mount>> {
        self.display().mount_for_path(mount)
    }
    pub(super) fn location(
        &self,
        node: &NodeRef,
        mount: &Option<Arc<Mount>>,
    ) -> Result<ResolvedPath> {
        self.display().location(node, mount)
    }
    pub(super) fn root_location(&self) -> Result<ResolvedPath> {
        self.display().root_location()
    }
}
impl PathDisplay<'_> {
    pub(super) fn mount_for_path(&self, mount: Option<&OpenMount>) -> Option<Arc<Mount>> {
        mount.map(|mount| match mount {
            OpenMount::Owner(owner) => owner.clone(),
            OpenMount::Shared(shared) => self
                .mount_registry
                .borrow()
                .iter()
                .filter_map(alloc::sync::Weak::upgrade)
                .find(|owner| Arc::ptr_eq(&owner.shared, shared))
                .unwrap_or_else(|| Mount::resource_projection(shared.clone())),
        })
    }
    pub(super) fn location(
        &self,
        node: &NodeRef,
        mount: &Option<Arc<Mount>>,
    ) -> Result<ResolvedPath> {
        if node.fuse_leaf.get().is_some() {
            let mount = mount
                .as_ref()
                .filter(|m| Arc::ptr_eq(&m.root, node))
                .ok_or(Errno(2))?;
            return Ok(ResolvedPath {
                key: mount.root_path(),
                mount: Some(mount.clone()),
                directory_inode: Some(node.clone()),
                fuse_entry: mount.root_entry.clone(),
                indexed_position: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_position: None,
                retained_directory: None,
                proc_binding: None,
            });
        }
        if let Some(directory) = node.fuse_directory.get() {
            let (key, retained) = match directory.path() {
                Ok(key) => (key, false),
                Err(Errno(2)) => (Vec::new(), true),
                Err(error) => return Err(error),
            };
            return Ok(ResolvedPath {
                key,
                mount: mount.clone(),
                directory_inode: Some(node.clone()),
                fuse_entry: fuse::Entry::directory(node),
                indexed_position: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_position: None,
                retained_directory: retained.then(|| node.clone()),
                proc_binding: None,
            });
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some((mount, host)) = mount
            .as_ref()
            .filter(|_| node.directory)
            .and_then(|m| m.fs.host.as_ref().map(|host| (m, host)))
        {
            let file = node.host.get().ok_or(Errno(2))?.any_file()?;
            let (key, removed) = match host.key_of(&mount.fs, node) {
                Ok(key) => (key, false),
                Err(Errno(2)) => (Vec::new(), true),
                Err(error) => return Err(error),
            };
            return Ok(ResolvedPath {
                key,
                mount: Some(mount.clone()),
                host_position: Some(hostfs::Position::inode(node.clone(), file)),
                directory_inode: None,
                fuse_entry: None,
                indexed_position: None,
                proc_binding: None,
                retained_directory: removed.then(|| node.clone()),
            });
        }
        // Pseudo endpoints are stored separately. Looking in an unrelated disk
        // map first turns every proc FD snapshot into a full rootfs scan.
        let volatile = node.borrow().volatile;
        if volatile {
            // A retained mount root already identifies its original object.
            // In particular, a devpts root belongs to that instance's FS, not
            // this process's pseudo cache. Deferring to that unrelated cache
            // loses the operand again after a disk-backed walk resumes.
            if let Some(mount) = mount.as_ref().filter(|m| Arc::ptr_eq(&m.root, node)) {
                return Ok(ResolvedPath {
                    key: mount.root_path(),
                    mount: Some(mount.clone()),
                    directory_inode: Some(node.clone()),
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: None,
                });
            }
            if let Some(mount) = mount.as_ref().filter(|m| m.kind == Kind::Cgroup) {
                // cgroup directories and control files have original shared
                // filesystem identities; no process/proc snapshot is needed.
                return Ok(ResolvedPath {
                    key: mount.key_of(node).ok_or(Errno(2))?,
                    mount: Some(mount.clone()),
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: None,
                });
            }
            if let Some(proc) = node.proc_node.get() {
                return Ok(ResolvedPath {
                    key: proc.path.clone(),
                    mount: mount.clone(),
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: proc.binding.clone(),
                });
            }
            if let Some(key) = self.pseudo_path(node) {
                return Ok(ResolvedPath {
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: None,
                    key,
                    mount: mount.clone(),
                });
            }
            if let Some(query) = self.task.and_then(|v| v.query.as_ref()) {
                return query.defer();
            }
        }
        let key = match mount {
            Some(m) => m.key_of(node).or_else(|| self.pseudo_path(node)),
            None => self.path_of(node).ok(),
        };
        let (key, retained_directory) = match key {
            Some(key) => (key, None),
            None if node.removed_directory_parent.get().is_some() => {
                (Vec::new(), Some(node.clone()))
            }
            None => return Err(Errno(2)),
        };
        Ok(ResolvedPath {
            directory_inode: (!volatile && node.directory).then(|| node.clone()),
            fuse_entry: None,
            indexed_position: None,
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host_position: None,
            retained_directory,
            proc_binding: None,
            key,
            mount: mount.clone(),
        })
    }
    pub(super) fn root_location(&self) -> Result<ResolvedPath> {
        self.root_location_in(&self.paths.borrow())
    }
    pub(super) fn root_location_in(&self, paths: &fs_context::Paths) -> Result<ResolvedPath> {
        if let Some(n) = &paths.root_node {
            self.location(n, &paths.root_mount)
        } else {
            let root = self
                .mounts
                .as_ref()
                .ok_or(Errno(2))?
                .0
                .borrow()
                .root
                .clone();
            Ok(ResolvedPath {
                directory_inode: None,
                fuse_entry: None,
                indexed_position: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_position: None,
                retained_directory: None,
                proc_binding: None,
                key: root.root_path(),
                mount: Some(root),
            })
        }
    }
}
impl Vfs {
    pub(super) fn follow_mounts(&self, mut path: ResolvedPath) -> Result<ResolvedPath> {
        if path.retained_directory.is_some() {
            return Ok(path);
        }
        for _ in self.mount_registry.walk() {
            let Some(current) = &path.mount else {
                return Ok(path);
            };
            if !current.has_children.load(Ordering::Relaxed) {
                return Ok(path);
            }
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            let local = current.fs.host.is_none();
            #[cfg(not(all(feature = "hostfs", any(unix, target_os = "none"))))]
            let local = true;
            if local
                && self.node(&path).is_ok_and(|node| {
                    !node
                        .live
                        .get()
                        .is_some_and(|live| live.mount_target.load(Ordering::Relaxed))
                })
            {
                // A monotonic inode marker avoids scanning unrelated mounts.
                // Rename keeps inode identity; another namespace may mark a
                // false positive, which simply uses the existing full lookup.
                return Ok(path);
            }
            let indexed_node = if path.indexed_position.is_some() {
                match self.node(&path) {
                    Ok(node) => Some(node),
                    Err(Errno(2)) => None,
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            let native_node = if current.fs.host.is_some() {
                if path.host_position.is_none()
                    && path.key.as_slice() == current.root_path_view().as_ref()
                {
                    Some(current.root.clone())
                } else {
                    match self.node(&path) {
                        Ok(node) => Some(node),
                        Err(Errno(2)) => None,
                        Err(error) => return Err(error),
                    }
                }
            } else {
                None
            };
            let matches_child = |m: &Arc<Mount>| {
                (self.pseudo.borrow().enabled
                    || !matches!(
                        m.kind,
                        Kind::Proc | Kind::Sysfs | Kind::Devpts | Kind::Cgroup
                    ))
                    && m.parent.borrow().as_ref().is_some_and(|a| {
                        Arc::ptr_eq(&a.parent, current) && {
                            if path.indexed_position.is_some() {
                                return indexed_node
                                    .as_ref()
                                    .is_some_and(|node| Arc::ptr_eq(node, &a.node));
                            }
                            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                            if current.fs.host.is_some() {
                                return native_node
                                    .as_ref()
                                    .is_some_and(|node| Arc::ptr_eq(node, &a.node));
                            }
                            a.key_view().as_ref() == path.key.as_slice()
                        }
                    })
            };
            let next = current.children.find(matches_child);
            let Some(next) = next else {
                return Ok(path);
            };
            let binding = next
                .root
                .proc_node
                .get()
                .and_then(|proc| proc.binding.clone());
            path = ResolvedPath {
                directory_inode: ResolvedPath::root_inode(&next),
                fuse_entry: next
                    .root_entry
                    .clone()
                    .or_else(|| fuse::Entry::directory(&next.root)),
                indexed_position: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_position: None,
                retained_directory: None,
                proc_binding: binding,
                key: next.root_path(),
                mount: Some(next),
            };
        }
        Err(Errno(40))
    }
    pub(super) fn parent_location(&self, path: &ResolvedPath) -> Result<ResolvedPath> {
        self.parent_location_in(path, &self.root_location()?)
    }
    pub(super) fn parent_location_in(
        &self,
        path: &ResolvedPath,
        root: &ResolvedPath,
    ) -> Result<ResolvedPath> {
        if path == root {
            return Ok(path.clone());
        }
        if let Some(position) = &path.indexed_position {
            let root_node = path.mount.as_ref().map(|mount| &mount.root);
            if !position
                .known_node()
                .zip(root_node)
                .is_some_and(|(node, root)| Arc::ptr_eq(node, root))
            {
                let filesystem = path.filesystem(self);
                let parent = position.parent(&filesystem)?;
                let node = parent.node(&filesystem)?;
                let mut location = self.location(&node, &path.mount)?;
                location.indexed_position = Some(parent);
                return Ok(location);
            }
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(position) = &path.host_position {
            let mount = path.mount.as_ref().ok_or(Errno(5))?;
            if !position
                .known_node()
                .is_some_and(|node| Arc::ptr_eq(node, &mount.root))
            {
                let (key, position) = position.climb(
                    mount.fs.host.as_ref().ok_or(Errno(5))?,
                    &mount.fs,
                    &path.key,
                )?;
                return Ok(ResolvedPath {
                    key,
                    mount: path.mount.clone(),
                    host_position: Some(position),
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    retained_directory: None,
                    proc_binding: None,
                });
            }
        }
        if let Some(directory) = &path.retained_directory {
            let parent = directory.removed_directory_parent.get().ok_or(Errno(2))?;
            return self.location(parent, &path.mount);
        }
        let mut at = path.clone();
        for _ in self.mount_registry.walk() {
            let Some(m) = &at.mount else {
                return Ok(at.parent());
            };
            if at.key.as_slice() != m.root_path_view().as_ref() {
                if let Some(parent) = at
                    .directory_inode
                    .as_ref()
                    .and_then(|node| node.fuse_directory.get())
                    .and_then(|directory| directory.parent())
                {
                    return self.location(&parent, &at.mount);
                }
                return Ok(at.parent());
            }
            let attachment = m.parent.snapshot();
            let Some(a) = attachment else {
                return Ok(at);
            };
            at = ResolvedPath {
                directory_inode: None,
                fuse_entry: None,
                indexed_position: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_position: None,
                retained_directory: None,
                proc_binding: None,
                key: a.key(),
                mount: Some(a.parent),
            };
            if &at == root {
                return Ok(at);
            }
        }
        Err(Errno(40))
    }
    pub(super) fn landlock_parent(&self, path: &ResolvedPath) -> Option<ResolvedPath> {
        if path.host_position_present() || path.indexed_position.is_some() {
            let parent = path.parent();
            return if parent.host_position_present() || parent.indexed_position.is_some() {
                Some(parent)
            } else {
                self.parent_location(path)
                    .ok()
                    .filter(|parent| parent != path)
            };
        }
        if let Some(directory) = &path.retained_directory {
            return self
                .location(directory.removed_directory_parent.get()?, &path.mount)
                .ok();
        }
        if let Some(mount) = &path.mount {
            if path.key.as_slice() == mount.root_path_view().as_ref() {
                let attachment = mount.parent.snapshot()?;
                return Some(ResolvedPath {
                    directory_inode: None,
                    fuse_entry: None,
                    indexed_position: None,
                    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                    host_position: None,
                    retained_directory: None,
                    proc_binding: None,
                    key: attachment.key(),
                    mount: Some(attachment.parent),
                });
            }
        }
        (path.key != b"/").then(|| path.parent())
    }
    pub(super) fn path_visible(&self, path: &ResolvedPath) -> Result<Vec<u8>> {
        self.display().path_visible(path)
    }
}
impl PathDisplay<'_> {
    pub(super) fn path_visible(&self, path: &ResolvedPath) -> Result<Vec<u8>> {
        self.render_path::<false>(path, &self.root_location()?)
    }
    pub(super) fn render_path<const GETCWD: bool>(
        &self,
        path: &ResolvedPath,
        root: &ResolvedPath,
    ) -> Result<Vec<u8>> {
        if path.retained_directory.is_some() {
            return Err(Errno(2));
        }
        let mut at = path.clone();
        let mut suffix = Vec::new();
        for _ in self.mount_registry.walk() {
            // An OFD opened before CLONE_NEWNS retains its original mount tree.
            // Both namespace roots can still name the same filesystem root;
            // finish that original ancestry rather than exposing its backing
            // bind source (e.g. /system/apex instead of /apex) on proc FD links.
            let same_root = !GETCWD
                && at
                    .mount
                    .as_ref()
                    .zip(root.mount.as_ref())
                    .is_some_and(|(a, b)| {
                        a.parent.borrow().is_none()
                            && b.parent.borrow().is_none()
                            && a.fs.same_data(&b.fs)
                            && Arc::ptr_eq(&a.root, &b.root)
                    });
            if (at.mount.as_ref().map(|m| m.id) == root.mount.as_ref().map(|m| m.id) || same_root)
                && below(&at.key, &root.key)
            {
                let cut = if root.key == b"/" { 0 } else { root.key.len() };
                let mut out = at.key[cut..].to_vec();
                // Crossing a mount installed at / joins two absolute pieces.
                // Keep one separator, including for getcwd and proc FD names.
                if out.last() == Some(&b'/') && suffix.first() == Some(&b'/') {
                    out.pop();
                }
                out.extend(suffix);
                return Ok(if out.is_empty() { b"/".to_vec() } else { out });
            }
            let m = at.mount.as_ref().ok_or(Errno(2))?;
            let prefix = m.root_path_view();
            if !at.key.starts_with(&prefix) {
                return Err(Errno(2));
            }
            let cut = if at.key.as_slice() == prefix.as_ref() {
                prefix.len()
            } else if prefix.as_ref() == b"/" {
                0
            } else {
                prefix.len()
            };
            drop(prefix);
            let mut tail = at.key[cut..].to_vec();
            tail.extend(suffix);
            suffix = tail;
            let Some(a) = m.parent.snapshot() else {
                if GETCWD {
                    // Linux getcwd labels a still-linked cwd outside fs.root.
                    let mut out = b"(unreachable)".to_vec();
                    if suffix.is_empty() {
                        out.push(b'/');
                    } else {
                        out.extend(suffix);
                    }
                    return Ok(out);
                }
                return Err(Errno(2));
            };
            at = ResolvedPath {
                directory_inode: None,
                fuse_entry: None,
                indexed_position: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_position: None,
                retained_directory: None,
                proc_binding: None,
                key: a.key(),
                mount: Some(a.parent),
            };
        }
        Err(Errno(40))
    }
}
impl Vfs {
    pub fn unshare_mounts(&mut self) -> Result<()> {
        if !self.credentials.has_local_cap(capabilities::SYS_ADMIN) {
            return Err(Errno(1));
        }
        let admin = self.mount_admin()?;
        let _lease = admin.for_caller()?;
        self.unshare_mounts_locked()
    }
    pub(super) fn unshare_mounts_locked(&mut self) -> Result<()> {
        let charge = self.charge_namespace(user_namespace::NamespaceKind::Mount)?;
        let old = self.mounts.as_ref().ok_or(Errno(22))?.0.borrow();
        // Linux copy_mnt_ns omits mount-namespace nsfs bindings and everything
        // mounted on them. Retaining an older namespace here would defeat the
        // ordered bind rule and allow reference cycles after unshare.
        let mounts: Vec<_> = old
            .mounts
            .iter()
            .filter(|mount| {
                let mut current = Some((*mount).clone());
                while let Some(mount) = current {
                    if matches!(
                        mount.namespace,
                        Some(linux_namespace::NamespaceHandle::Mount(_))
                    ) {
                        return false;
                    }
                    current = mount.parent.borrow().as_ref().map(|a| a.parent.clone());
                }
                true
            })
            .collect();
        let mut copies = BTreeMap::new();
        for m in &mounts {
            let copy = copy_mount(m)?;
            if old.user_namespace != self.credentials.user_namespace {
                copy.set_propagation(m.propagation().inherited_slave());
                copy.inherited.fetch_or(
                    LOCK_ATTACHMENT | ATIME_FLAGS | (m.flags.get() & 15),
                    Ordering::Relaxed,
                );
            }
            copies.insert(m.id, copy);
        }
        let shared_admin = mounts
            .iter()
            .any(|m| m.propagation().has_relations())
            .then(|| old.admin.clone());
        for m in &mounts {
            if let Some(a) = m.parent.borrow().as_ref() {
                copies[&m.id].set_parent(Some(Attachment {
                    parent: copies[&a.parent.id].clone(),
                    node: a.node.clone(),
                    fuse_entry: a.fuse_entry.clone(),
                    fallback: a.fallback.clone(),
                }));
            }
        }
        let remap = |mount: &mut Option<Arc<Mount>>| {
            if let Some(new) = mount.as_ref().and_then(|m| copies.get(&m.id)) {
                *mount = Some(new.clone());
            }
        };
        let root = copies[&old.root.id].clone();
        let mounts: Vec<_> = mounts.iter().map(|m| copies[&m.id].clone()).collect();
        let original_admin = old.admin.clone();
        drop(old);
        let mut table = Table::new(root, mounts, false)?;
        let _publication = self
            .mount_registry
            .publishing(&original_admin, &table.mounts);
        self.register_mounts(&table.mounts)?;
        // CLONE_NEWNS/unshare also detaches fs_struct. Keep the VFS API correct
        // when called directly with a shared context, not only through Kernel.
        if self.context.paths.has_observers() {
            self.unshare_context();
        }
        self.context.paths.edit(fs_context::Update::Both, |paths| {
            remap(&mut paths.cwd_mount);
            remap(&mut paths.root_mount);
        });
        table.user_namespace = self.credentials.user_namespace.clone();
        if let Some(admin) = shared_admin {
            table.admin = admin;
        }
        self.mounts = Some(MountNamespace::create(
            table,
            Some(charge),
            &self.pseudo.borrow().mount_policy,
        ));
        Ok(())
    }
}

impl Vfs {
    pub(super) fn uses_pseudo<P: PathArg + ?Sized>(&self, path: &P) -> bool {
        if path.mount().is_some_and(|m| m.devpts.is_some()) {
            return false;
        }
        match path.mount().map(|m| m.kind) {
            Some(
                Kind::Tmpfs
                | Kind::Ramfs
                | Kind::Debugfs
                | Kind::Fuse
                | Kind::FuseControl
                | Kind::Cgroup
                | Kind::Nsfs
                | Kind::Mqueue
                | Kind::Overlay,
            ) => false,
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            Some(Kind::Host) => false,
            Some(Kind::Root) => {
                let p = path.key();
                !p.starts_with(b"/proc/")
                    && !p.starts_with(b"/sys/")
                    && !p.starts_with(b"/dev/pts/")
            }
            _ => true,
        }
    }
    pub(super) fn is_mount_root(&self, path: &ResolvedPath) -> bool {
        if path.indexed_position.is_some() {
            return path.mount.as_ref().is_some_and(|mount| {
                self.node(path)
                    .is_ok_and(|node| Arc::ptr_eq(&node, &mount.root))
            });
        }
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if path.host_position.is_some() {
            return path.mount.as_ref().is_some_and(|mount| {
                self.node(path)
                    .is_ok_and(|node| Arc::ptr_eq(&node, &mount.root))
            });
        }
        path.mount
            .as_ref()
            .is_some_and(|m| path.key.as_slice() == m.root_path_view().as_ref())
    }
    pub(super) fn empty_data_at(
        &self,
        path: &ResolvedPath,
        creation: &mut storage::Creation,
    ) -> Result<storage::FileData> {
        Self::filesystem_empty_data(&mut path.filesystem(self).borrow_mut(), creation)
    }
    pub(super) fn fd_writable(&self, fd: u32) -> Result<()> {
        self.descriptor(fd)?
            .open
            .borrow()
            .mount
            .as_ref()
            .map_or(Ok(()), |m| m.writable())
    }
}
impl DataAccess<'_> {
    pub(super) fn description_available_bytes(&self, open: &OpenDescription) -> u64 {
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if open.mount.as_ref().is_some_and(|m| m.fs.host.is_some()) {
            // Native volume/quota admission belongs to the actual write. Never
            // scan cached host inodes or charge them to the private store.
            return u64::MAX;
        }
        Vfs::filesystem_bytes(&open.mount.as_ref().map_or(self.fs, |m| &m.fs).borrow()).2
    }
}
impl Vfs {
    pub fn mapping_executable(&self, fd: u32) -> Result<bool> {
        if self.uring(fd).is_ok() {
            return Ok(false);
        }
        Ok(self
            .descriptor(fd)?
            .open
            .borrow()
            .mount
            .as_ref()
            .is_none_or(|m| m.flags.get() & MS_NOEXEC == 0))
    }
}

impl Vfs {
    // A proc FD magic link is a retained mount/inode capability. Its display
    // label may have been renamed or replaced and must not select the target.
    pub(super) fn mount_location(&self, path: &[u8], follow: bool) -> Result<ResolvedPath> {
        self.mount_location_at(AT_FDCWD, path, follow)
    }
    fn mount_location_at(&self, fd: i32, path: &[u8], follow: bool) -> Result<ResolvedPath> {
        self.mount_entry_location(self.resolve_entry_policy(fd, path, follow, true, 0, true)?)
    }
    fn mount_entry_location(&self, (path, magic): ResolvedEntry) -> Result<ResolvedPath> {
        match magic {
            Some(ResolvedTarget::Inode(file)) => self.mount_inode_location(file),
            Some(ResolvedTarget::Descriptor(open)) => {
                if open.borrow().namespace_resource.is_some() {
                    return Ok(path);
                }
                if open.borrow().node.is_none()
                    && !matches!(
                        open.borrow().control,
                        Some(events::SharedControl::FuseFile(_))
                    )
                {
                    // Anonymous inodes have no mountpoint in the caller's tree.
                    return Err(Errno(2));
                }
                let file = self.proc_open_node(&open, &path)?;
                self.mount_inode_location(file)
            }
            // Mount syscalls select the top mount even when pathname walking
            // starts at a retained cwd and consumes only ".". In particular,
            // pivot_root(".", ".") stacks the old root on that cwd until
            // umount2(".", MNT_DETACH) reveals the new root.
            None => self.follow_mounts(path),
        }
    }
    fn mount_inode_location(&self, file: ResolvedInode) -> Result<ResolvedPath> {
        if file.node.fuse_leaf.get().is_none() {
            return self.location(&file.node, &file.mount);
        }
        // The original OFD carries its accepted spelling. A disposable inode
        // path-search cache must never determine whether its capability exists.
        let fuse_entry = file.fuse_entry();
        Ok(ResolvedPath {
            key: file.label,
            mount: file.mount,
            directory_inode: Some(file.node),
            fuse_entry,
            indexed_position: None,
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host_position: None,
            retained_directory: None,
            proc_binding: None,
        })
    }
    fn cgroup_mount_options(&self, data: Option<&[u8]>) -> Result<Option<bool>> {
        if !self.credentials.has_ns_cap(
            &self.cgroup_namespace.user_namespace,
            capabilities::SYS_ADMIN,
        ) {
            return Err(Errno(1));
        }
        let mut delegate = false;
        for option in data.unwrap_or_default().split(|&b| b == b',') {
            match option {
                b"" => {}
                b"nsdelegate" => delegate = true,
                _ => return Err(Errno(95)),
            }
        }
        Ok(self.cgroup_namespace.root.is_none().then_some(delegate))
    }
    /// Mounts belong entirely to the guest. No host mount or pathname is used.
    pub fn mount(
        &mut self,
        source: Option<&[u8]>,
        target: &[u8],
        kind: Option<&[u8]>,
        flags: u64,
        data: Option<&[u8]>,
    ) -> Result<()> {
        let admin = self.mount_admin()?;
        let _lease = admin.for_caller()?;
        self.mount_locked(source, target, kind, flags, data)
    }
    pub(super) fn mount_locked(
        &mut self,
        source: Option<&[u8]>,
        target: &[u8],
        kind: Option<&[u8]>,
        flags: u64,
        data: Option<&[u8]>,
    ) -> Result<()> {
        use policy::{ATTRS, BIND, REMOUNT};
        use trames_kernel_files::mount::propagation::{MASK, REC};
        if !self.credentials.has_ns_cap(
            &self
                .mounts
                .as_ref()
                .map_or_else(UserNamespace::default, |n| {
                    n.0.borrow().user_namespace.clone()
                }),
            capabilities::SYS_ADMIN,
        ) {
            return Err(Errno(1));
        }
        self.landlock_check_mount()?;
        let policy::Options {
            flags,
            preserve_atime,
            strict_atime,
        } = policy::normalize(flags);
        let target = self.mount_location(target, true)?;
        let target_node = self.node(&target)?;
        let parent = target.mount.as_ref().ok_or(Errno(22))?.clone();
        if self
            .mounts
            .as_ref()
            .is_none_or(|ns| !ns.0.borrow().mounts.iter().any(|m| Arc::ptr_eq(m, &parent)))
        {
            return Err(Errno(22));
        }
        if flags & MASK != 0 {
            let _change = self.path_change();
            return self.change_propagation(&target, flags);
        }
        let lazytime = flags & policy::MS_LAZYTIME != 0;
        let flags = if (flags & REMOUNT != 0 && parent.kind == Kind::Fuse)
            || (flags & (REMOUNT | BIND | 8192) == 0 && kind == Some(b"fuse"))
        {
            flags & !policy::MS_LAZYTIME
        } else {
            flags
        };
        if flags & REMOUNT != 0 {
            let _change = self.path_change();
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            if flags & MS_RDONLY == 0 && parent.fs.host.as_ref().is_some_and(|host| host.readonly())
            {
                return Err(Errno(30));
            }
            // Linux accepts MS_REC here but MS_REMOUNT|MS_BIND updates only
            // this mount. Recursive attribute changes require mount_setattr.
            let ignored = if flags & BIND != 0 { REC } else { 0 };
            if flags & !(REMOUNT | BIND | ATTRS | ignored) != 0 {
                return Err(Errno(95));
            }
            if !self.is_mount_root(&target) {
                return Err(Errno(22));
            }
            if flags & MS_RDONLY == 0
                && parent
                    .fs
                    .borrow()
                    .overlay
                    .as_ref()
                    .is_some_and(|o| !o.has_upper())
            {
                return Err(Errno(30));
            }
            let mut attrs = flags & ATTRS;
            if preserve_atime {
                attrs |= parent.flags.get() & ATIME_FLAGS;
            }
            let locked = parent.inherited.load(Ordering::Relaxed);
            if (attrs ^ parent.flags.get()) & locked != 0 {
                return Err(Errno(1));
            }
            let _super_writers =
                (flags & BIND == 0 && attrs & MS_RDONLY != 0 && !parent.super_readonly())
                    .then(|| parent.fs.hold_writers())
                    .transpose()?;
            let _writers = (attrs & MS_RDONLY != 0 && !parent.readonly())
                .then(|| parent.hold_mount_writers())
                .transpose()?;
            if flags & BIND == 0 {
                let parameters = self.mount_parameters(parent.kind, data.unwrap_or_default())?;
                self.reconfigure_filesystem(
                    parent.kind,
                    &parent.fs,
                    parent.devpts.as_deref(),
                    &parameters,
                    Some(attrs & MS_RDONLY != 0),
                )?;
                if let Some(fuse) = &parent.fs.fuse {
                    fuse.lazytime.store(lazytime, Ordering::Relaxed);
                }
            }
            parent.flags.set(attrs);
            let events = self.mounts.as_ref().unwrap().0.borrow().events.clone();
            events.changed();
            return Ok(());
        }
        if flags & 8192 != 0 && flags & BIND == 0 {
            if flags & !8192 != 0 {
                return Err(Errno(95));
            }
            let source = self.mount_location(source.ok_or(Errno(22))?, true)?;
            let _change = self.path_change();
            return self.move_attached(&source, &target, parent, target_node);
        }
        if flags & !(ATTRS | BIND | REC) != 0 {
            return Err(Errno(95));
        }
        if flags & REC != 0 && flags & BIND == 0 {
            return Err(Errno(22));
        }
        let ns = self.mounts.as_ref().ok_or(Errno(22))?.clone();
        let mut additions = Vec::new();
        let mut devpts = None;
        let mut bind_origin = None;
        let mut fuse_binding = None;
        let mut tmpfs_mode = None;
        let mut cgroup_options = None;
        let bind_source = if flags & BIND != 0 {
            Some(self.resolve_entry_policy(
                AT_FDCWD,
                source.ok_or(Errno(22))?,
                true,
                true,
                0,
                true,
            )?)
        } else {
            None
        };
        let namespace = bind_source.as_ref().and_then(|(_, target)| match target {
            Some(ResolvedTarget::Descriptor(open)) => open.borrow().namespace.clone(),
            _ => None,
        });
        // Linux mnt_ns_loop: bindings point strictly toward newer namespaces.
        // This preserves actual ownership without a cycle collector/service.
        if let Some(linux_namespace::NamespaceHandle::Mount(target)) = &namespace {
            if ns.id() >= target.id() {
                return Err(Errno(22));
            }
        }
        let mut root_entry = None;
        let (fs, root, root_key, mount_kind, attrs) = if let Some(handle) = &namespace {
            if matches!(target_node.borrow().content, Content::Directory) {
                return Err(Errno(20));
            }
            let root = Arc::new(Inode::new(Node {
                identity: 0,
                record_locks: trames_shared::Published::new(),
                whole_locks: trames_shared::Published::new(),
                notifications: inotify::Marks::default(),
                path_hint: Default::default(),
                device: 17,
                inode: handle.id(),
                content: Content::Null,
                mode: 0o100444,
                uid: 0,
                gid: 0,
                volatile: true,
                links: 1,
                times: [storage::Timestamp::default(); 3],
                xattrs: BTreeMap::new(),
                seals: None,
            }));
            let fs = FsHandle::new(Filesystem {
                shared_budget: trames_shared::SharedBudget::default(),
                paths: BTreeMap::from([(b"/".to_vec(), root.clone())]).into(),
                live_inodes: Arc::new(()),
                inodes: vec![Arc::downgrade(&root)],
                next_inode: handle.id() + 1,
                limits: StorageLimits::memory(),
                disk: None,
                volume: None,
            });
            (
                fs,
                root,
                b"/".to_vec(),
                Kind::Nsfs,
                MS_NOSUID | MS_NODEV | MS_NOEXEC,
            )
        } else if flags & BIND != 0 {
            let source = self.mount_entry_location(bind_source.unwrap())?;
            root_entry = source.fuse_entry.clone();
            let node = self.node(&source)?;
            if matches!(node.borrow().content, Content::Directory)
                != matches!(target_node.borrow().content, Content::Directory)
            {
                return Err(Errno(20));
            }
            let m = source.mount.as_ref().ok_or(Errno(22))?;
            if m.propagation().unbindable {
                return Err(Errno(22));
            }
            if !ns
                .0
                .borrow()
                .mounts
                .iter()
                .any(|attached| Arc::ptr_eq(attached, m))
            {
                return Err(Errno(22));
            }
            if flags & REC == 0 && hides_locked_child(&ns.0.borrow().mounts, m, &source.key) {
                return Err(Errno(22));
            }
            devpts = m.devpts.clone();
            bind_origin = Some(m.clone());
            if flags & REC != 0 {
                let mut children: trames_shared::collections::HashMap<u64, Vec<Arc<Mount>>> =
                    trames_shared::collections::HashMap::default();
                for child in &ns.0.borrow().mounts {
                    if let Some(a) = child.parent.borrow().as_ref() {
                        children.entry(a.parent.id).or_default().push(child.clone());
                    }
                }
                let mut queue = Vec::new();
                if let Some(direct) = children.remove(&m.id) {
                    for child in direct {
                        let Some(a) = child.parent.snapshot() else {
                            continue;
                        };
                        if !below(&a.key_view(), &source.key) {
                            continue;
                        }
                        if child.propagation().unbindable {
                            if child.inherited.load(Ordering::Relaxed) & LOCK_ATTACHMENT != 0 {
                                return Err(Errno(1));
                            }
                            continue;
                        }
                        additions.push(child.clone());
                        queue.push(child);
                    }
                }
                let mut idx = 0;
                while idx < queue.len() {
                    let parent_id = queue[idx].id;
                    idx += 1;
                    if let Some(nested) = children.remove(&parent_id) {
                        for child in nested {
                            if child.propagation().unbindable {
                                if child.inherited.load(Ordering::Relaxed) & LOCK_ATTACHMENT != 0 {
                                    return Err(Errno(1));
                                }
                                continue;
                            }
                            additions.push(child.clone());
                            queue.push(child);
                        }
                    }
                }
            }
            (m.fs.clone(), node, source.key, m.kind, m.flags.local())
        } else {
            if !matches!(target_node.borrow().content, Content::Directory) {
                return Err(Errno(20));
            }
            let flags = if !strict_atime && flags & MS_NOATIME == 0 {
                flags | MS_RELATIME
            } else {
                flags
            };
            match kind.ok_or(Errno(22))? {
                b"fuse" => {
                    let (fs, binding) = fuse::prepare(self, data.ok_or(Errno(22))?)?;
                    // The first mount creates the superblock; a reused FUSE
                    // connection keeps its existing state across aliases.
                    if binding.as_ref().is_some_and(|b| b.is_new()) {
                        fs.fuse
                            .as_ref()
                            .unwrap()
                            .lazytime
                            .store(lazytime, Ordering::Relaxed);
                        fs.super_readonly
                            .as_ref()
                            .unwrap()
                            .store(flags & MS_RDONLY != 0, Ordering::Relaxed);
                    }
                    fuse_binding = binding;
                    let root = fs.borrow().paths[b"/".as_slice()].clone();
                    (fs, root, b"/".to_vec(), Kind::Fuse, flags & ATTRS)
                }
                b"fusectl" => {
                    if !self.credentials.has_cap(capabilities::SYS_ADMIN) {
                        return Err(Errno(1));
                    }
                    if data.is_some_and(|data| !data.is_empty()) {
                        return Err(Errno(22));
                    }
                    let fs = self.pseudo.borrow().fuse_control.filesystem()?;
                    let root = fs.borrow().paths[b"/".as_slice()].clone();
                    (
                        fs,
                        root,
                        b"/".to_vec(),
                        Kind::FuseControl,
                        (flags & ATTRS) | MS_NOSUID | MS_NODEV | MS_NOEXEC,
                    )
                }
                b"overlay" => {
                    let (fs, readonly) =
                        self.overlay_mount(data.ok_or(Errno(22))?, flags & MS_RDONLY != 0)?;
                    let root = fs.borrow().paths[b"/".as_slice()].clone();
                    (
                        fs,
                        root,
                        b"/".to_vec(),
                        Kind::Overlay,
                        (flags & ATTRS) | if readonly { MS_RDONLY } else { 0 },
                    )
                }
                b"mqueue" => {
                    if data.is_some_and(|d| !d.is_empty()) {
                        return Err(Errno(95));
                    }
                    let fs = self.mqueue_fs()?;
                    let root = fs.borrow().paths[b"/".as_slice()].clone();
                    (fs, root, b"/".to_vec(), Kind::Mqueue, flags & ATTRS)
                }
                b"tmpfs" => {
                    let parameters =
                        self.mount_parameters(Kind::Tmpfs, data.unwrap_or_default())?;
                    let options: Vec<_> = parameters.values().map(Vec::as_slice).collect();
                    let options = options.join(&b',');
                    let (limit, nodes, mode, uid, gid) =
                        tmpfs_options(&options, self.tmpfs_memory())?;
                    tmpfs_mode = (mode != 0o1777).then_some(mode);
                    let mut fs = ram_filesystem(
                        limit,
                        nodes,
                        mode,
                        uid.unwrap_or(self.credentials.fsuid),
                        gid.unwrap_or(self.credentials.fsgid),
                        true,
                    )?;
                    fs.owner = self.credentials.user_namespace.clone();
                    fs.super_readonly = Some(Arc::new(core::sync::atomic::AtomicBool::new(
                        flags & MS_RDONLY != 0,
                    )));
                    let root = fs.borrow().paths[b"/".as_slice()].clone();
                    (fs, root, b"/".to_vec(), Kind::Tmpfs, flags & ATTRS)
                }
                b"ramfs" => {
                    let fs = special::ramfs(
                        &self.credentials,
                        data.unwrap_or_default(),
                        flags & MS_RDONLY != 0,
                    )?;
                    let root = fs.borrow().paths[b"/".as_slice()].clone();
                    (fs, root, b"/".to_vec(), Kind::Ramfs, flags & ATTRS)
                }
                b"debugfs" => {
                    let parameters =
                        self.mount_parameters(Kind::Debugfs, data.unwrap_or_default())?;
                    let options: Vec<_> = parameters.values().map(Vec::as_slice).collect();
                    let fs = self.debug_filesystem(&options.join(&b','), flags & MS_RDONLY != 0)?;
                    let root = fs.borrow().paths[b"/".as_slice()].clone();
                    (fs, root, b"/".to_vec(), Kind::Debugfs, flags & ATTRS)
                }
                b"cgroup" if self.cgroup_v1_conflicts(data.unwrap_or_default()) => {
                    return Err(Errno(16));
                }
                b"cgroup2" => {
                    cgroup_options = self.cgroup_mount_options(data)?;
                    let fs = self.cgroups.borrow().fs.clone();
                    let (root, key) = if let Some(root) = &self.cgroup_namespace.root {
                        let key = fs
                            .borrow()
                            .paths
                            .iter()
                            .find(|(_, n)| Arc::ptr_eq(n, root))
                            .map(|(p, _)| p.clone())
                            .ok_or(Errno(2))?;
                        (root.clone(), key)
                    } else {
                        (fs.borrow().paths[b"/".as_slice()].clone(), b"/".to_vec())
                    };
                    if parent.kind == Kind::Cgroup && Arc::ptr_eq(&target_node, &root) {
                        return Err(Errno(16));
                    }
                    (fs, root, key, Kind::Cgroup, flags & ATTRS)
                }
                b"devpts" => {
                    let parameters =
                        self.mount_parameters(Kind::Devpts, data.unwrap_or_default())?;
                    let options: Vec<_> = parameters.values().map(Vec::as_slice).collect();
                    let pts = pty::Devpts::new(
                        new_mount_id()?,
                        &options.join(&b','),
                        self.initial_mount_namespace(),
                    )?;
                    let mut fs = pts.fs.clone();
                    fs.owner = self.credentials.user_namespace.clone();
                    fs.super_readonly
                        .as_ref()
                        .unwrap()
                        .store(flags & MS_RDONLY != 0, Ordering::Relaxed);
                    let root = fs.borrow().paths[b"/".as_slice()].clone();
                    devpts = Some(Arc::new(pts));
                    (fs, root, b"/".to_vec(), Kind::Devpts, flags & ATTRS)
                }
                b"proc" | b"sysfs" => {
                    if data.is_some_and(|d| !d.is_empty()) {
                        return Err(Errno(95));
                    }
                    let (key, k) = match kind.unwrap() {
                        b"proc" => (b"/proc".as_slice(), Kind::Proc),
                        b"sysfs" => (b"/sys".as_slice(), Kind::Sysfs),
                        _ => unreachable!(),
                    };
                    let node = self.pseudo_node(key)?.ok_or(Errno(19))?;
                    (
                        self.pseudo_mount_filesystem(k, &self.fs, None, flags & MS_RDONLY != 0),
                        node,
                        key.to_vec(),
                        k,
                        flags & ATTRS,
                    )
                }
                _ => return Err(Errno(19)),
            }
        };
        let fs = if mount_kind == Kind::Nsfs {
            self.pseudo_mount_filesystem(mount_kind, &fs, namespace.as_ref(), false)
        } else {
            fs
        };
        if ns.0.borrow().mounts.len() + additions.len() + 1 > self.mount_limit() {
            return Err(Errno(28));
        }
        if additions.iter().any(|mount| {
            matches!(&mount.namespace,
            Some(linux_namespace::NamespaceHandle::Mount(target)) if ns.id() >= target.id())
        }) {
            return Err(Errno(22));
        }
        let proc_ns = if namespace.is_some() {
            None
        } else if let Some(m) = &bind_origin {
            m.pid_namespace.clone()
        } else {
            (mount_kind == Kind::Proc).then(|| self.pid_ns.clone())
        };
        let locked_visible = if bind_origin.is_none() {
            self.visible_pseudo_flags(mount_kind, attrs)?
        } else {
            0
        };
        let root = Arc::new(Mount::new(MountInit {
            idmap: bind_origin.as_ref().and_then(|m| m.idmap.get().cloned()),
            id: new_mount_id()?,
            fs,
            root,
            root_key,
            root_entry,
            kind: mount_kind,
            display: if let Some(m) = &bind_origin {
                m.display.clone()
            } else if namespace.is_some() {
                MountDisplay::default()
            } else {
                MountDisplay {
                    source: Some(Arc::from(
                        source.filter(|s| !s.is_empty()).unwrap_or(b"none"),
                    )),
                    nsdelegate: (mount_kind == Kind::Cgroup)
                        .then(|| self.cgroups.borrow().nsdelegate.clone()),
                    tmpfs_mode,
                }
            },
            namespace,
            pid_namespace: proc_ns,
            devpts,
            flags: Cell::new(attrs),
            writers: Arc::default(),
            parent: RefCell::new(Some(Attachment {
                parent,
                node: target_node,
                fuse_entry: target.fuse_entry.clone(),
                fallback: target.key,
            })),
        }));
        root.inherited.store(locked_visible, Ordering::Relaxed);
        if let Some(source_mount) = &bind_origin {
            root.set_propagation(source_mount.propagation());
            root.inherited.store(
                source_mount.inherited.load(Ordering::Relaxed) & !LOCK_ATTACHMENT,
                Ordering::Relaxed,
            );
        }
        let mut copies = BTreeMap::new();
        if !additions.is_empty() {
            copies.insert(bind_origin.as_ref().ok_or(Errno(22))?.id, root.clone());
            for m in &additions {
                copies.insert(m.id, copy_mount(m)?);
            }
            for m in &additions {
                let a = m.parent.snapshot().ok_or(Errno(22))?;
                copies[&m.id].set_parent(Some(Attachment {
                    parent: copies.get(&a.parent.id).ok_or(Errno(22))?.clone(),
                    node: a.node,
                    fuse_entry: a.fuse_entry.clone(),
                    fallback: a.fallback,
                }));
            }
        }
        let mut added = vec![root];
        added.extend(additions.iter().map(|m| copies[&m.id].clone()));
        let _change = self.path_change();
        self.publish_mounts(&ns, added, || {
            if let Some(value) = cgroup_options {
                self.cgroups
                    .borrow()
                    .nsdelegate
                    .store(value, Ordering::Relaxed);
            }
        })?;
        if let Some(binding) = fuse_binding {
            binding.publish();
        }
        Ok(())
    }
    fn visible_pseudo_flags(&self, kind: Kind, attrs: u64) -> Result<u64> {
        if !matches!(kind, Kind::Proc | Kind::Sysfs) {
            return Ok(0);
        }
        let table = self.mounts.as_ref().ok_or(Errno(22))?.0.borrow();
        if table.user_namespace.is_initial() {
            return Ok(0);
        }
        let root = if kind == Kind::Proc {
            b"/proc".as_slice()
        } else {
            b"/sys"
        };
        for m in &table.mounts {
            if m.kind != kind || m.root_key != root {
                continue;
            }
            let locked = m.inherited.load(Ordering::Relaxed) & (MS_RDONLY | ATIME_FLAGS);
            if (m.flags.get() ^ attrs) & locked != 0 {
                continue;
            }
            if table.mounts.iter().any(|child| {
                child.inherited.load(Ordering::Relaxed) & LOCK_ATTACHMENT != 0
                    && child.parent.borrow().as_ref().is_some_and(|a| {
                        // sysfs deliberately exposes an empty mountpoint for cgroupfs.
                        Arc::ptr_eq(&a.parent, m)
                            && !(kind == Kind::Sysfs && a.key_view().as_ref() == b"/sys/fs/cgroup")
                    })
            }) {
                continue;
            }
            return Ok(locked);
        }
        Err(Errno(1))
    }
    fn move_attached(
        &self,
        source: &ResolvedPath,
        target: &ResolvedPath,
        parent: Arc<Mount>,
        target_node: NodeRef,
    ) -> Result<()> {
        let moved = source.mount.as_ref().ok_or(Errno(22))?;
        if moved.inherited.load(Ordering::Relaxed) & LOCK_ATTACHMENT != 0 {
            return Err(Errno(22));
        }
        if moved
            .parent
            .borrow()
            .as_ref()
            .is_some_and(|a| a.parent.propagation().shared.is_some())
        {
            return Err(Errno(22));
        }
        let namespace = self.mounts.as_ref().ok_or(Errno(22))?;
        let table = namespace.0.borrow();
        if !self.is_mount_root(source)
            || Arc::ptr_eq(moved, &table.root)
            || !table.mounts.iter().any(|mount| Arc::ptr_eq(mount, moved))
        {
            return Err(Errno(22));
        }
        if matches!(moved.root.borrow().content, Content::Directory)
            != matches!(target_node.borrow().content, Content::Directory)
        {
            return Err(Errno(20));
        }
        let mut ancestor = Some(parent.clone());
        while let Some(mount) = ancestor {
            if Arc::ptr_eq(&mount, moved) {
                return Err(Errno(40));
            }
            ancestor = mount.parent.borrow().as_ref().map(|a| a.parent.clone());
        }
        let link = Attachment {
            parent,
            node: target_node,
            fuse_entry: target.fuse_entry.clone(),
            fallback: target.key.clone(),
        };
        // Only a shared destination broadcasts the attachment. A slave
        // receives events from its master but never sends a local move back.
        if link.parent.propagation().shared.is_some() {
            drop(table);
            let tree = propagation::subtree(namespace, moved);
            return self.publish_mounts_at(
                namespace,
                tree,
                link,
                propagation::Placement::Move,
                || {},
            );
        }
        let events = table.events.clone();
        drop(table);
        let entry = link.fuse_entry.clone();
        fuse::Entry::attach(entry.as_ref(), || {
            moved.set_parent(Some(link));
            Ok(())
        })?;
        events.changed();
        Ok(())
    }
    pub fn umount(&mut self, target: &[u8], flags: u64) -> Result<()> {
        let admin = self.mount_admin()?;
        let _lease = admin.for_caller()?;
        self.umount_locked(target, flags, &mut UnmountSync::default())
    }
    pub(super) fn umount_locked(
        &mut self,
        target: &[u8],
        flags: u64,
        sync: &mut UnmountSync,
    ) -> Result<()> {
        if !self.credentials.has_ns_cap(
            &self
                .mounts
                .as_ref()
                .map_or_else(UserNamespace::default, |n| {
                    n.0.borrow().user_namespace.clone()
                }),
            capabilities::SYS_ADMIN,
        ) {
            return Err(Errno(1));
        }
        if !policy::valid_umount(flags) {
            return Err(Errno(22));
        }
        self.landlock_check_mount()?;
        let target = self.mount_location(target, flags & 8 == 0)?;
        let mount = target.mount.as_ref().ok_or(Errno(22))?;
        if !self.is_mount_root(&target) {
            return Err(Errno(22));
        }
        let _change = self.path_change();
        let result = self.unmount_propagated(mount, flags, sync);
        drop(target);
        self.reap_detached_mounts();
        result
    }
    pub fn pivot_root(&mut self, new_root: &[u8], put_old: &[u8]) -> Result<()> {
        let admin = self.mount_admin()?;
        let _lease = admin.for_caller()?;
        self.pivot_root_locked(new_root, put_old)
    }
    pub(super) fn pivot_root_locked(&mut self, new_root: &[u8], put_old: &[u8]) -> Result<()> {
        let ns = self.mounts.as_ref().ok_or(Errno(22))?;
        if !self
            .credentials
            .has_ns_cap(&ns.0.borrow().user_namespace, capabilities::SYS_ADMIN)
        {
            return Err(Errno(1));
        }
        self.landlock_check_mount()?;
        let new = self.resolve(AT_FDCWD, new_root)?;
        if !matches!(self.node(&new)?.borrow().content, Content::Directory) {
            return Err(Errno(20));
        }
        let old = self.mount_location(put_old, true)?;
        let old_node = self.node(&old)?;
        if !matches!(old_node.borrow().content, Content::Directory) {
            return Err(Errno(20));
        }
        let current = self.root_location()?;
        let previous = current.mount.as_ref().ok_or(Errno(22))?;
        let new_mount = new.mount.as_ref().ok_or(Errno(22))?;
        let old_mount = old.mount.as_ref().ok_or(Errno(22))?;
        let original_link = previous.parent.snapshot();
        let source_link = new_mount.parent.snapshot();
        let shared_parent = |link: &Attachment| link.parent.propagation().shared.is_some();
        let _change = self.path_change();
        let table = ns.0.borrow();
        if old_mount.propagation().shared.is_some()
            || original_link.as_ref().is_some_and(shared_parent)
            || source_link.as_ref().is_some_and(shared_parent)
            || new_mount.inherited.load(Ordering::Relaxed) & LOCK_ATTACHMENT != 0
            || [previous, new_mount, old_mount]
                .iter()
                .any(|m| !table.mounts.iter().any(|entry| Arc::ptr_eq(entry, m)))
        {
            return Err(Errno(22));
        }
        if Arc::ptr_eq(previous, new_mount) || Arc::ptr_eq(previous, old_mount) {
            return Err(Errno(16));
        }
        if source_link.is_none()
            || !self.is_mount_root(&current)
            || !self.is_mount_root(&new)
            || mount_absolute(new_mount, &new.key, previous, table.mounts.len()).is_none()
            || mount_absolute(old_mount, &old.key, new_mount, table.mounts.len()).is_none()
        {
            return Err(Errno(22));
        }

        // Replace the caller's root at its original attachment. Other roots
        // in this namespace keep their own mount and see the exchanged subtree.
        // Check both ancestry chains before moving either edge.
        let events = table.events.clone();
        drop(table);
        fuse::Entry::attach_pair(new.fuse_entry.as_ref(), old.fuse_entry.as_ref(), || {
            ns.0.current.edit(|table| {
                new_mount.set_parent(original_link);
                previous.set_parent(Some(Attachment {
                    parent: old_mount.clone(),
                    node: old_node,
                    fuse_entry: old.fuse_entry.clone(),
                    fallback: old.key,
                }));
                if previous
                    .inherited
                    .fetch_and(!LOCK_ATTACHMENT, Ordering::Relaxed)
                    & LOCK_ATTACHMENT
                    != 0
                {
                    new_mount
                        .inherited
                        .fetch_or(LOCK_ATTACHMENT, Ordering::Relaxed);
                }
                if Arc::ptr_eq(&table.root, previous) {
                    table.root = new_mount.clone();
                }
            });
            Ok(())
        })?;
        events.changed();
        self.context
            .paths
            .pivot(&previous.shared, &new_mount.shared);
        Ok(())
    }
    pub(super) fn mount_admin(&self) -> Result<Arc<admin::Admin>> {
        Ok(self
            .mounts
            .as_ref()
            .ok_or(Errno(22))?
            .0
            .borrow()
            .admin
            .clone())
    }
    pub fn mount_id_at(&self, dirfd: i32, path: &[u8], nofollow: bool) -> Result<u64> {
        let (path, target) =
            self.resolve_entry_policy(dirfd, path, !nofollow, !nofollow, 0, !nofollow)?;
        match target {
            Some(ResolvedTarget::Descriptor(open)) => Ok(Self::open_mount_id(&open.borrow())),
            Some(ResolvedTarget::Inode(file)) => Ok(file.mount.as_ref().map_or(1, |m| m.id)),
            None => Ok(path.mount.as_ref().map_or(1, |m| m.id)),
        }
    }
    pub fn mount_id_fd(&self, fd: u32) -> Result<u64> {
        let o_descriptor = self.descriptor(fd)?;
        let o = o_descriptor.open.borrow();
        Ok(Self::open_mount_id(&o))
    }
    pub(super) fn open_mount_id(o: &OpenDescription) -> u64 {
        o.mount.as_ref().map_or(
            if o.namespace.is_some() {
                17
            } else if matches!(o.kind, FdKind::Terminal) {
                4
            } else {
                1
            },
            |m| m.id,
        )
    }
    pub(super) fn mounted_pseudo_children(&self, path: &ResolvedPath) -> Result<Vec<Vec<u8>>> {
        if path.mount.as_ref().is_some_and(|m| m.devpts.is_some()) {
            return Ok(Vec::new());
        }
        if !self.uses_pseudo(path)
            || path.mount.as_ref().is_some_and(|m| m.kind == Kind::Root)
                && matches!(path.key.as_slice(), b"/proc" | b"/sys" | b"/dev/pts")
        {
            return Ok(Vec::new());
        }
        self.pseudo_children(path)
    }
}
pub(super) fn ram_filesystem(
    limit: u64,
    nodes: usize,
    mode: u32,
    uid: u32,
    gid: u32,
    tmpfs: bool,
) -> Result<FsHandle> {
    Ok(ram_filesystem_at(
        new_mount_id()?,
        limit,
        nodes,
        mode,
        uid,
        gid,
        tmpfs,
    ))
}

/// One device per shared superblock. Preparing competing private trees is
/// harmless, consuming another device number for each candidate is not.
#[derive(Default)]
pub(super) struct SharedRamFs {
    device: trames_shared::state::Slot<Option<u64>>,
    root: trames_shared::Published<FsHandle>,
}
impl SharedRamFs {
    pub(super) fn get(&self) -> Option<&FsHandle> {
        self.root.get()
    }
    pub(super) fn get_or_create(
        &self,
        build: impl FnOnce(u64) -> Result<FsHandle>,
    ) -> Result<FsHandle> {
        if let Some(fs) = self.get() {
            return Ok(fs.clone());
        }
        let id = self.device.with(|id| {
            if let Some(id) = *id {
                return Ok(id);
            }
            let device = new_mount_id()?;
            *id = Some(device);
            Ok::<_, Errno>(device)
        })?;
        let fs = build(id)?;
        Ok(self.root.get_or_publish(|| fs).clone())
    }
}
pub(super) fn ram_filesystem_at(
    id: u64,
    limit: u64,
    nodes: usize,
    mode: u32,
    uid: u32,
    gid: u32,
    tmpfs: bool,
) -> FsHandle {
    let inode = id << 32;
    let root = Arc::new(Inode::new(Node {
        identity: 0,
        record_locks: trames_shared::Published::new(),
        whole_locks: trames_shared::Published::new(),
        notifications: inotify::Marks::default(),
        path_hint: Default::default(),
        device: id,
        content: Content::Directory,
        mode: 0o40000 | mode,
        uid,
        gid,
        volatile: false,
        inode,
        links: 1,
        times: [storage::Timestamp::now(); 3],
        xattrs: BTreeMap::new(),
        seals: None,
    }));
    FsHandle::with_page_accounting(
        Filesystem {
            shared_budget: trames_shared::SharedBudget::default(),
            paths: BTreeMap::from([(b"/".to_vec(), root.clone())]).into(),
            live_inodes: Arc::new(()),
            inodes: vec![Arc::downgrade(&root)],
            next_inode: inode + 1,
            limits: StorageLimits {
                file_bytes: limit,
                nodes,
            },
            disk: None,
            volume: None,
        },
        tmpfs,
    )
}

pub(super) fn new_mount_id() -> Result<u64> {
    NEXT_MOUNT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            n.checked_add(1).filter(|n| *n < 0x1000_0000)
        })
        .map_err(|_| Errno(28))
}
fn copy_mount(m: &Mount) -> Result<Arc<Mount>> {
    copy_mount_root(m, m.root.clone(), m.root_key.clone(), m.root_entry.clone())
}
fn copy_mount_root(
    m: &Mount,
    root: NodeRef,
    key: Vec<u8>,
    root_entry: Option<Arc<fuse::Entry>>,
) -> Result<Arc<Mount>> {
    let copy = Arc::new(Mount::new(MountInit {
        idmap: m.idmap.get().cloned(),
        id: new_mount_id()?,
        fs: m.fs.clone(),
        root,
        root_key: key,
        root_entry,
        kind: m.kind,
        display: m.display.clone(),
        namespace: m.namespace.clone(),
        pid_namespace: m.pid_namespace.clone(),
        devpts: m.devpts.clone(),
        flags: Cell::new(m.flags.local()),
        writers: Arc::default(),
        parent: RefCell::new(None),
    }));
    copy.inherited
        .store(m.inherited.load(Ordering::Relaxed), Ordering::Relaxed);
    copy.set_propagation(m.propagation());
    Ok(copy)
}
pub(super) fn below(path: &[u8], root: &[u8]) -> bool {
    path == root || path.starts_with(root) && (root == b"/" || path.get(root.len()) == Some(&b'/'))
}
type TmpfsOptions = (u64, usize, u32, Option<u32>, Option<u32>);
fn tmpfs_options(data: &[u8], memory: u64) -> Result<TmpfsOptions> {
    let o =
        trames_kernel_files::tmpfs::Options::mount(data, memory, 0o1777).map_err(|e| Errno(e.0))?;
    Ok((o.bytes, o.nodes, o.mode, o.uid, o.gid))
}

fn escape_mount_field(bytes: &[u8]) -> String {
    let mut result = String::new();
    for &b in bytes {
        match b {
            b' ' => result.push_str("\\040"),
            b'\t' => result.push_str("\\011"),
            b'\n' => result.push_str("\\012"),
            b'\\' => result.push_str("\\134"),
            0x21..=0x5b | 0x5d..=0x7e => result.push(b as char),
            _ => result.push_str(&format!("\\{b:03o}")),
        }
    }
    result
}
impl Mount {
    fn fs_name(&self) -> &'static str {
        match self.kind {
            Kind::Root => "rootfs",
            Kind::Tmpfs => "tmpfs",
            Kind::Ramfs => "ramfs",
            Kind::Debugfs => "debugfs",
            Kind::Fuse => "fuse",
            Kind::FuseControl => "fusectl",
            Kind::Proc => "proc",
            Kind::Sysfs => "sysfs",
            Kind::Devpts => "devpts",
            Kind::Cgroup => "cgroup2",
            Kind::Nsfs => "nsfs",
            Kind::Mqueue => "mqueue",
            Kind::Overlay => "overlay",
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            Kind::Host => "trames-host",
        }
    }
    fn source(&self) -> &[u8] {
        self.display.source.as_deref().unwrap_or_else(|| {
            if self.kind == Kind::Root {
                b"/dev/vda1"
            } else {
                self.fs_name().as_bytes()
            }
        })
    }
    fn super_options(&self) -> String {
        if self
            .fs
            .fuse
            .as_ref()
            .is_some_and(|f| f.lazytime.load(Ordering::Relaxed))
        {
            return "lazytime".to_owned();
        }
        if matches!(self.kind, Kind::Ramfs | Kind::Debugfs) {
            let root = self.root.borrow();
            let mut options = Vec::new();
            if self.kind == Kind::Debugfs {
                if root.uid != 0 {
                    options.push(format!("uid={}", root.uid));
                }
                if root.gid != 0 {
                    options.push(format!("gid={}", root.gid));
                }
            }
            let default = if self.kind == Kind::Ramfs {
                0o755
            } else {
                0o700
            };
            if root.mode & 0o7777 != default {
                options.push(format!("mode={:o}", root.mode & 0o7777));
            }
            return options.join(",");
        }
        if self
            .display
            .nsdelegate
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            "nsdelegate".to_owned()
        } else if let Some(mode) = self.display.tmpfs_mode {
            format!("mode={mode:o}")
        } else {
            self.fs
                .borrow()
                .overlay
                .as_ref()
                .map(|o| escape_mount_field(o.options()))
                .unwrap_or_default()
        }
    }
    fn super_readonly(&self) -> bool {
        self.fs
            .super_readonly
            .as_ref()
            .map_or_else(|| self.readonly(), |ro| ro.load(Ordering::Relaxed))
    }
    fn reported_root(&self, filesystem_root: Vec<u8>, cgroup_root: &[u8]) -> Vec<u8> {
        let root = match self.kind {
            Kind::Cgroup => linux_namespace::relative_cgroup_path(cgroup_root, &filesystem_root),
            // A bind of a pseudo subtree is rooted at its filesystem-relative
            // key, even when mounted at another path or viewed after chroot.
            Kind::Proc | Kind::Sysfs | Kind::Devpts if self.fs.is_pseudo_projection() => {
                let base = match self.kind {
                    Kind::Proc => b"/proc".as_slice(),
                    Kind::Sysfs => b"/sys",
                    _ => b"/dev/pts",
                };
                filesystem_root
                    .strip_prefix(base)
                    .unwrap_or(&filesystem_root)
                    .to_vec()
            }
            _ => filesystem_root,
        };
        if root.is_empty() {
            b"/".to_vec()
        } else {
            root
        }
    }
    fn options(&self) -> String {
        let flags = self.flags.get();
        let mut out = if flags & MS_RDONLY != 0 { "ro" } else { "rw" }.to_owned();
        for (bit, label) in [
            (MS_NOSUID, ",nosuid"),
            (MS_NODEV, ",nodev"),
            (MS_NOEXEC, ",noexec"),
            (MS_NOSYMFOLLOW, ",nosymfollow"),
            (MS_NOATIME, ",noatime"),
            (MS_NODIRATIME, ",nodiratime"),
            (MS_RELATIME, ",relatime"),
        ] {
            if flags & bit != 0 {
                out.push_str(label);
            }
        }
        out
    }
}

// Memoization is optional. A failed reservation must not make a valid
// namespace unreadable or turn into an infallible growth on first insert.
struct MountPaths {
    paths: trames_shared::collections::HashMap<u64, Option<Vec<u8>>>,
    max_steps: usize,
}

impl MountPaths {
    fn new(root: &Mount, max_steps: usize) -> Self {
        let mut paths = trames_shared::collections::HashMap::default();
        if paths.try_reserve(max_steps).is_ok() {
            paths.insert(root.id, Some(b"/".to_vec()));
        }
        Self { paths, max_steps }
    }

    fn target(&mut self, m: &Arc<Mount>, root: &Arc<Mount>) -> Option<Vec<u8>> {
        if self.paths.is_empty() {
            return mount_absolute(m, &m.root_path_view(), root, self.max_steps);
        }
        if !self.paths.contains_key(&m.id) {
            let mut chain: Vec<Arc<Mount>> = Vec::new();
            let mut cur = m.clone();
            let mut steps = 0usize;
            let mut base_path: Option<Vec<u8>> = None;
            while steps <= self.max_steps {
                if let Some(cached) = self.paths.get(&cur.id) {
                    base_path = cached.clone();
                    break;
                }
                chain.push(cur.clone());
                let Some(a) = cur.parent.borrow() else {
                    break;
                };
                cur = a.parent.clone();
                steps += 1;
            }
            for node in chain.into_iter().rev() {
                let next = base_path.and_then(|mut parent_abs| {
                    let a = node.parent.borrow()?;
                    let key = a.key_view();
                    let base = a.parent.root_path_view();
                    if !below(key.as_ref(), base.as_ref()) {
                        return None;
                    }
                    let cut = if key.as_ref() == base.as_ref() || base.as_ref() != b"/" {
                        base.len()
                    } else {
                        0
                    };
                    let seg = &key.as_ref()[cut..];
                    if !seg.is_empty() {
                        if parent_abs == b"/" {
                            parent_abs.clear();
                        }
                        parent_abs.extend_from_slice(seg);
                    }
                    Some(parent_abs)
                });
                self.paths.insert(node.id, next.clone());
                base_path = next;
            }
        }
        self.paths.get(&m.id).cloned().flatten()
    }
}

pub(super) fn table_text(snapshot: &NamespaceSnapshot, info: bool, cgroup_root: &[u8]) -> Vec<u8> {
    let Some(table) = snapshot.mount.upgrade() else {
        return Vec::new();
    };
    let table = table.borrow();
    let alive = if table
        .mounts
        .iter()
        .any(|m| m.propagation().master.is_some())
    {
        propagation::live_groups(&table.admin.namespaces())
    } else {
        Default::default()
    };
    let mut text = String::new();
    let max_steps = table.mounts.len();
    let mut resolved = MountPaths::new(&table.root, max_steps);
    let view_root = snapshot
        .root
        .as_ref()
        .and_then(|(m, n)| Some((m.upgrade()?, n.upgrade()?)));
    let view_root_info = view_root.as_ref().and_then(|(root_mount, root_node)| {
        let root_key = root_mount.key_of(root_node)?;
        let root_path = mount_absolute(root_mount, &root_key, &table.root, max_steps)?;
        Some((root_mount.clone(), root_key, root_path))
    });
    for m in &table.mounts {
        let Some(mut target) = resolved.target(m, &table.root) else {
            continue;
        };
        let mut filesystem_root = m.root_path();
        if view_root.is_some() {
            let Some((root_mount, root_key, root_path)) = &view_root_info else {
                continue;
            };
            if Arc::ptr_eq(m, root_mount) {
                target = b"/".to_vec();
                filesystem_root = root_key.clone();
            } else {
                if !below(&target, root_path) {
                    continue;
                }
                if root_path != b"/" {
                    target = target[root_path.len()..].to_vec();
                }
            }
        }
        if target.is_empty() {
            target.push(b'/');
        }
        let source = escape_mount_field(m.source());
        let flags = m.options();
        let super_options = m.super_options();
        let separator = if super_options.is_empty() { "" } else { "," };
        if info {
            let root = m.reported_root(filesystem_root, cgroup_root);
            let dev = m.device();
            let parent = m
                .parent
                .borrow()
                .as_ref()
                .map_or(table.root_parent_id, |a| a.parent.id);
            text.push_str(&format!(
                "{} {} {}:{} {} {} {}{} - {} {} {}{}{}\n",
                m.id,
                parent,
                (dev >> 8) & 0xfff,
                (dev & 0xff) | ((dev >> 12) & !0xff),
                escape_mount_field(&root),
                escape_mount_field(&target),
                flags,
                {
                    let p = m.propagation().resolved(|g| alive.contains(&g.id));
                    let mut tags = String::new();
                    if let Some(group) = p.shared {
                        tags.push_str(&format!(" shared:{}", group.id));
                    }
                    if let Some(group) = p.master {
                        tags.push_str(&format!(" master:{}", group.id));
                    }
                    if p.unbindable {
                        tags.push_str(" unbindable");
                    }
                    tags
                },
                m.fs_name(),
                source,
                if m.super_readonly() { "ro" } else { "rw" },
                separator,
                super_options,
            ));
        } else {
            text.push_str(&format!(
                "{} {} {} {}{}{} 0 0\n",
                source,
                escape_mount_field(&target),
                m.fs_name(),
                flags,
                separator,
                super_options,
            ));
        }
    }
    text.into_bytes()
}
impl Vfs {
    pub(super) fn mount_statfs(
        &self,
        mount: Option<&MountData>,
        inode: Option<NodeRef>,
    ) -> Result<[u8; 120]> {
        let Some(m) = mount else {
            if let Some(inode) = inode {
                let node = inode.borrow();
                if node.seals.is_some() {
                    return Ok(trames_kernel_files::statfs::shmem(node.device));
                }
            }
            return Ok(self.storage_stat());
        };
        let stat_flags = m.flags.statfs();
        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
        if let Some(host) = &m.fs.host {
            return host.statfs(stat_flags);
        }
        if let Some(fs) = &m.fs.fuse {
            let query = self.query.as_ref().ok_or(Errno(95))?;
            query.prepare(
                |p| &mut p.fuse,
                Some(Box::new(fuse::Metadata::statfs(
                    self,
                    m,
                    fs,
                    inode.unwrap_or_else(|| m.root.clone()),
                )?)),
            );
            return query.defer();
        }
        let capacity = if matches!(m.kind, Kind::Root | Kind::Tmpfs | Kind::Overlay) {
            // Root and its bind mounts report the actual backing volume,
            // capped by any explicit quota. Query outside the namespace loan.
            Self::capacity_for(&m.fs).statfs()
        } else {
            Default::default()
        };
        Ok(capacity.encode(m.kind.statfs_magic(), m.device(), stat_flags))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> Vfs {
        let mut v = Vfs::default();
        v.set_runtime_info(
            1,
            RuntimeInfo {
                processes: vec![ProcessInfo {
                    pid: 1,
                    tgid: 1,
                    ..ProcessInfo::default()
                }],
                ..RuntimeInfo::default()
            },
        );
        for d in [b"/src".as_slice(), b"/dst", b"/new", b"/other"] {
            v.mkdir_at(AT_FDCWD, d, 0o755).unwrap();
        }
        v.import_file(b"/src/file", b"shared".to_vec()).unwrap();
        v
    }
    #[test]
    fn getcwd_renders_an_outside_bind_directory_until_its_name_is_removed() {
        let mut v = setup();
        v.mkdir_at(AT_FDCWD, b"/src/sub", 0o755).unwrap();
        v.mount(Some(b"/src"), b"/dst", None, 4096, None).unwrap();
        v.chdir(b"/dst/sub").unwrap();
        let mut peer = v.clone();
        v.chroot(b"/new").unwrap();
        assert_eq!(
            v.cwd_name::<true>(&v.context.paths.borrow()).unwrap(),
            b"(unreachable)/dst/sub"
        );
        assert_eq!(v.cwd(), Err(Errno(2)));
        assert_eq!(
            peer.cwd_name::<true>(&peer.context.paths.borrow()).unwrap(),
            b"/dst/sub"
        );
        peer.unlink_at(AT_FDCWD, b"/src/sub", true).unwrap();
        assert_eq!(v.cwd_name::<true>(&v.context.paths.borrow()), Err(Errno(2)));
    }

    #[test]
    fn proc_lookup_follows_the_mount_across_bind_and_overmount() {
        let mut v = setup();
        v.mount(Some(b"/proc/fs"), b"/dst", None, 4096, None)
            .unwrap();
        v.mount(None, b"/proc/fs", Some(b"tmpfs"), 0, None).unwrap();

        let dir = v.open_at(AT_FDCWD, b"/dst", 0, 0).unwrap() as i32;
        assert_eq!(v.mkdir_at(dir, b"child", 0o755), Err(Errno(2)));
        assert_eq!(v.open_at(dir, &[b'x'; 256], 0, 0), Err(Errno(2)));
        v.mkdir_at(AT_FDCWD, b"/proc/fs/child", 0o755).unwrap();
        let covered = v.open_at(AT_FDCWD, b"/proc/fs", 0, 0).unwrap() as i32;
        assert_eq!(v.open_at(covered, &[b'x'; 256], 0, 0), Err(Errno(36)));
        assert_eq!(v.open_at(dir, b"child", 0, 0), Err(Errno(2)));
    }
    #[test]
    fn shared_mount_data_observes_remount_detach_and_releases_filesystem_on_worker() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<MountData>();
        send_sync::<MountIdentity>();
        let mut v = setup();
        v.mount(None, b"/dst", Some(b"tmpfs"), 0, None).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/dst/file", 0x42, 0o600).unwrap();
        v.close(fd).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/dst/file", 0, 0).unwrap();
        let at = v.mount_location(b"/dst", true).unwrap();
        let mount = at.mount.as_ref().unwrap();
        let shared = mount.shared.clone();
        assert!(shared.namespace.is_none());
        assert_eq!(shared.parent.load().as_ref().unwrap()._parent.id, 1);
        let filesystem = Arc::downgrade(&shared.fs.shared);
        let root = Arc::downgrade(&shared.root);
        v.mount(None, b"/dst", None, 32 | MS_RDONLY, None).unwrap();
        assert_eq!(v.open_at(AT_FDCWD, b"/dst/file", 2, 0), Err(Errno(30)));
        let reader = shared.clone();
        assert!(
            std::thread::spawn(move || reader.flags.get() & MS_RDONLY != 0)
                .join()
                .unwrap()
        );
        v.close(fd).unwrap();
        drop(at);
        v.umount(b"/dst", 2).unwrap();
        assert!(shared.parent.load().is_none());
        v.reap_detached_mounts();
        assert!(filesystem.upgrade().is_some());
        std::thread::spawn(move || drop(shared)).join().unwrap();
        assert!(filesystem.upgrade().is_none());
        assert!(root.upgrade().is_none());
    }
    fn bind(v: &mut Vfs, source: &[u8], target: &[u8]) {
        v.mount(Some(source), target, None, 4096, None).unwrap();
    }
    fn read(v: &mut Vfs, p: &[u8]) -> Vec<u8> {
        let fd = v.open_at(AT_FDCWD, p, 0, 0).unwrap();
        let b = v.read(fd, 65536).unwrap();
        v.close(fd).unwrap();
        b
    }
    #[test]
    fn bind_identity_readonly_and_inode_updates() {
        let mut v = setup();
        bind(&mut v, b"/src", b"/dst");
        assert_eq!(read(&mut v, b"/dst/file"), b"shared");
        assert_eq!(
            &v.stat_at(AT_FDCWD, b"/src/file").unwrap()[..16],
            &v.stat_at(AT_FDCWD, b"/dst/file").unwrap()[..16]
        );
        assert_ne!(
            v.mount_id_at(AT_FDCWD, b"/src/file", false),
            v.mount_id_at(AT_FDCWD, b"/dst/file", false)
        );
        v.chdir(b"/dst").unwrap();
        assert_eq!(v.cwd().unwrap(), b"/dst");
        v.chdir(b"..").unwrap();
        assert_eq!(v.cwd().unwrap(), b"/");
        v.mount(None, b"/dst", None, 4096 | 32 | 1, None).unwrap();
        assert_eq!(v.open_at(AT_FDCWD, b"/dst/file", 2, 0), Err(Errno(30)));
        assert_eq!(v.chmod_at(AT_FDCWD, b"/dst/file", 0o600), Err(Errno(30)));
        let fd = v.open_at(AT_FDCWD, b"/src/file", 2, 0).unwrap();
        v.write(fd, b"native").unwrap();
        v.close(fd).unwrap();
        assert_eq!(read(&mut v, b"/dst/file"), b"native");
        assert_eq!(
            v.rename_at(AT_FDCWD, b"/dst/file", AT_FDCWD, b"/src/a", 0),
            Err(Errno(18))
        );
        assert_eq!(v.unlink_at(AT_FDCWD, b"/dst", true), Err(Errno(16)));
        v.umount(b"/dst", 0).unwrap();
        assert!(v.stat_at(AT_FDCWD, b"/dst/file").is_err());
    }
    #[test]
    fn tmpfs_quota_hardlinks_rename_and_lazy_unmount_keep_fd() {
        let mut v = setup();
        let before = v.capacity();
        v.mount(
            None,
            b"/dst",
            Some(b"tmpfs"),
            0,
            Some(b"size=4k,nr_inodes=8,mode=0700"),
        )
        .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/dst/a", 0x42, 0o600).unwrap();
        v.write(fd, &[42; 4096]).unwrap();
        assert_eq!(v.write(fd, &[0]), Err(Errno(28)));
        v.link_at(AT_FDCWD, b"/dst/a", AT_FDCWD, b"/dst/b").unwrap();
        v.rename_at(AT_FDCWD, b"/dst/a", AT_FDCWD, b"/dst/c", 0)
            .unwrap();
        assert_eq!(v.capacity().used_bytes, before.used_bytes);
        assert_eq!(v.umount(b"/dst", 0), Err(Errno(16)));
        v.umount(b"/dst", 2).unwrap();
        assert!(v.stat_at(AT_FDCWD, b"/dst/b").is_err());
        assert_eq!(v.pread(fd, 1, 0).unwrap(), [42]);
        assert_eq!(&v.statfs_fd(fd).unwrap()[..8], &0x01021994u64.to_le_bytes());
        v.close(fd).unwrap();
    }
    #[test]
    fn unshare_mount_table_and_namespace_fd_lifetime() {
        let mut parent = setup();
        let nsfd = parent
            .open_at(AT_FDCWD, b"/proc/self/ns/mnt", 0, 0)
            .unwrap();
        assert_eq!(parent.namespace_type(nsfd).unwrap(), Some(CLONE_NEWNS));
        let mut child = parent.clone();
        child.unshare_mounts().unwrap();
        bind(&mut child, b"/src", b"/dst");
        assert!(parent.stat_at(AT_FDCWD, b"/dst/file").is_err());
        assert_eq!(read(&mut child, b"/dst/file"), b"shared");
        child.setns(nsfd, CLONE_NEWNS).unwrap();
        assert!(child.stat_at(AT_FDCWD, b"/dst/file").is_err());
        bind(&mut parent, b"/src", b"/dst");
        assert_eq!(read(&mut child, b"/dst/file"), b"shared");
    }
    #[test]
    fn namespace_bind_order_unshare_and_last_close_match_linux() {
        fn refresh(v: &mut Vfs) {
            v.set_runtime_info(
                1,
                RuntimeInfo {
                    processes: vec![ProcessInfo {
                        pid: 1,
                        tgid: 1,
                        fds: v.fd_snapshot(),
                        namespaces: v.namespace_snapshot(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            );
        }
        let mut older = setup();
        older.import_file(b"/ns-alias", Vec::new()).unwrap();
        let oldfd = older.open_at(AT_FDCWD, b"/proc/self/ns/mnt", 0, 0).unwrap();
        let mut newer = older.clone();
        newer.unshare_mounts().unwrap();
        refresh(&mut newer);
        let original = Arc::downgrade(&newer.mounts.as_ref().unwrap().0);
        let open = older.namespace_description(
            linux_namespace::NamespaceHandle::Mount(newer.mounts.as_ref().unwrap().clone()),
            None,
        );
        let newfd = older
            .shared_files()
            .reserve()
            .unwrap()
            .publish(
                Descriptor {
                    open,
                    cloexec: false.into(),
                },
                None,
            )
            .unwrap();
        refresh(&mut older);
        let oldpath = format!("/proc/self/fd/{oldfd}");
        let newpath = format!("/proc/self/fd/{newfd}");
        assert_eq!(
            older.mount(Some(oldpath.as_bytes()), b"/ns-alias", None, 4096, None),
            Err(Errno(22))
        );
        assert_eq!(
            newer.mount(Some(oldpath.as_bytes()), b"/ns-alias", None, 4096, None),
            Err(Errno(22))
        );
        older
            .mount(Some(newpath.as_bytes()), b"/ns-alias", None, 4096, None)
            .unwrap();
        let bound = older.open_at(AT_FDCWD, b"/ns-alias", 0, 0).unwrap();
        assert_eq!(older.stat_fd(bound).unwrap(), older.stat_fd(newfd).unwrap());
        // Hidden namespace bindings and their children are omitted together.
        older
            .mount(Some(b"/src/file"), b"/ns-alias", None, 4096, None)
            .unwrap();
        older.unshare_mounts().unwrap();
        let plain = older.open_at(AT_FDCWD, b"/ns-alias", 0, 0).unwrap();
        assert_eq!(older.namespace_type(plain), Ok(None));
        assert_eq!(older.read(plain, 16).unwrap(), b"");
        older.close(plain).unwrap();
        older.close(oldfd).unwrap();
        older.close(newfd).unwrap();
        drop(newer);
        assert!(
            original.upgrade().is_some(),
            "opened nsfs alias retains original table"
        );
        older.close(bound).unwrap();
        older.reap_detached_mounts();
        assert!(
            original.upgrade().is_none(),
            "no mount namespace reference cycle"
        );
    }
    #[test]
    fn pivot_preserves_the_root_slot_and_unrelated_fs_roots() {
        let mut parent = setup();
        let slot = parent.mounts.as_ref().unwrap().0.borrow().root_parent_id;
        let original = parent.root_location().unwrap().mount.unwrap().id;
        assert_ne!(slot, original);
        parent
            .mount(None, b"/new", Some(b"tmpfs"), 0, None)
            .unwrap();
        parent.mkdir_at(AT_FDCWD, b"/new/next", 0o755).unwrap();
        parent
            .mount(None, b"/new/next", Some(b"tmpfs"), 0, None)
            .unwrap();
        parent.mkdir_at(AT_FDCWD, b"/new/next/old", 0o755).unwrap();
        let next = parent.mount_id_at(AT_FDCWD, b"/new/next", false).unwrap();
        let mut child = parent.clone();
        child.chroot(b"/new").unwrap();
        child.pivot_root(b"/next", b"/next/old").unwrap();
        assert_eq!(parent.root_location().unwrap().mount.unwrap().id, original);
        assert_eq!(child.root_location().unwrap().mount.unwrap().id, next);
        assert_eq!(parent.mount_id_at(AT_FDCWD, b"/new", false).unwrap(), next);
        parent.pivot_root(b"/new", b"/new/old").unwrap();
        let table = parent.mounts.as_ref().unwrap().0.borrow();
        assert_eq!(table.root.id, next);
        assert_eq!(table.root_parent_id, slot);
    }
    #[test]
    fn recursive_bind_preserves_nested_tmpfs_and_pivot_root() {
        let mut v = setup();
        v.mkdir_at(AT_FDCWD, b"/src/sub", 0o755).unwrap();
        v.mount(None, b"/src/sub", Some(b"tmpfs"), 0, None).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/src/sub/inner", 0x42, 0o600).unwrap();
        v.write(fd, b"nested").unwrap();
        v.close(fd).unwrap();
        v.mount(Some(b"/src"), b"/dst", None, 4096 | 16384, None)
            .unwrap();
        assert_eq!(read(&mut v, b"/dst/sub/inner"), b"nested");
        bind(&mut v, b"/src", b"/new");
        v.mkdir_at(AT_FDCWD, b"/new/old", 0o755).unwrap();
        v.pivot_root(b"/new", b"/new/old").unwrap();
        assert_eq!(v.cwd().unwrap(), b"/");
        assert_eq!(read(&mut v, b"/file"), b"shared");
        assert_eq!(read(&mut v, b"/old/dst/sub/inner"), b"nested");
        v.umount(b"/old", 2).unwrap();
        assert!(v.stat_at(AT_FDCWD, b"/old/dst").is_err());
        assert_eq!(read(&mut v, b"/file"), b"shared");
    }
    #[test]
    fn pivot_root_dot_dot_detaches_old_root_from_retained_cwd() {
        let mut v = setup();
        v.import_file(b"/outside", b"old root".to_vec()).unwrap();
        bind(&mut v, b"/src", b"/new");
        v.chdir(b"/new").unwrap();
        let retained = v.open_at(AT_FDCWD, b".", O_DIRECTORY, 0).unwrap();
        v.pivot_root(b".", b".").unwrap();
        v.umount(b".", 2).unwrap();
        v.chroot(b".").unwrap();
        assert_eq!(read(&mut v, b"/file"), b"shared");
        assert!(v.stat_at(AT_FDCWD, b"/outside").is_err());
        assert_eq!(v.cwd().unwrap(), b"/");
        v.chdir_fd(retained).unwrap();
        assert_eq!(read(&mut v, b"file"), b"shared");
    }
    #[test]
    fn bind_remount_accepts_rec_without_changing_nested_or_source_mounts() {
        let mut v = setup();
        v.mkdir_at(AT_FDCWD, b"/src/sub", 0o755).unwrap();
        v.mount(None, b"/src/sub", Some(b"tmpfs"), 0, None).unwrap();
        v.mount(Some(b"/src"), b"/dst", None, 4096 | 16384, None)
            .unwrap();
        v.mount(
            None,
            b"/dst",
            None,
            32 | 4096 | 16384 | 1 | MS_RELATIME,
            None,
        )
        .unwrap();
        assert_eq!(v.open_at(AT_FDCWD, b"/dst/file", 1, 0), Err(Errno(30)));
        // MS_REC does not make the nested tmpfs read-only on a bind remount.
        let child = v.open_at(AT_FDCWD, b"/dst/sub/new", 0x41, 0o600).unwrap();
        v.close(child).unwrap();
        let source = v.open_at(AT_FDCWD, b"/src/file", 1, 0).unwrap();
        v.close(source).unwrap();
        // Clearing read-only is likewise confined to this mount.
        v.mount(None, b"/dst", None, 32 | 4096 | 16384 | MS_RELATIME, None)
            .unwrap();
        let reopened = v.open_at(AT_FDCWD, b"/dst/file", 1, 0).unwrap();
        v.close(reopened).unwrap();
    }
    #[test]
    fn shared_mapping_pins_mount_and_blocks_readonly_remount() {
        let mut v = setup();
        bind(&mut v, b"/src", b"/dst");
        let fd = v.open_at(AT_FDCWD, b"/dst/file", 2, 0).unwrap();
        let pages = v.mapping_pages(fd, 0, 4096, true, true).unwrap();
        v.close(fd).unwrap();
        assert_eq!(v.umount(b"/dst", 0), Err(Errno(16)));
        assert_eq!(
            v.mount(None, b"/dst", None, 4096 | 32 | 1, None),
            Err(Errno(16))
        );
        drop(pages);
        v.umount(b"/dst", 0).unwrap();
    }
}

impl Vfs {
    pub(super) fn register_mounts(&self, mounts: &[Arc<Mount>]) -> Result<()> {
        self.reap_detached_mounts();
        self.register_mounts_unreaped(mounts)
    }
    pub(super) fn register_mounts_unreaped(&self, mounts: &[Arc<Mount>]) -> Result<()> {
        // The weak lookup index spans namespaces. Limits apply to individual
        // mount tables, never to the combined retirement index.
        self.mount_registry.register(mounts);
        Ok(())
    }
    pub(super) fn reap_detached_mounts(&self) {
        // The retained tree owns one reference per mount. Attachment edges
        // own their parents; anything else is an fd/cwd/root/exec/mapping pin.
        self.detached_mounts.reap();
    }
}

// Map labels are captured once per VMA. Give both the backing file and
// the proc reader's chroot a common namespace-relative coordinate system.
pub(super) fn mapping_path(shared: &Arc<MountData>, key: &[u8]) -> Option<(u64, Vec<u8>)> {
    shared.parent.load()?;
    let mut cache = BTreeMap::new();
    let mount = Mount::query_projection(shared.clone(), &mut cache);
    let mut root = mount.clone();
    loop {
        let parent = root.parent.borrow().as_ref().map(|a| a.parent.clone());
        let Some(parent) = parent else { break };
        root = parent;
    }
    Some((root.id, mount_absolute(&mount, key, &root, cache.len())?))
}

pub(super) fn mount_absolute(
    mount: &Arc<Mount>,
    key: &[u8],
    root: &Arc<Mount>,
    max_steps: usize,
) -> Option<Vec<u8>> {
    let mut at = mount.clone();
    let mut key = key.to_vec();
    let mut suffix = Vec::new();
    for _ in 0..=max_steps {
        let base = at.root_path_view();
        if !below(&key, &base) {
            return None;
        }
        let cut = if key.as_slice() == base.as_ref() {
            base.len()
        } else if base.as_ref() == b"/" {
            0
        } else {
            base.len()
        };
        drop(base);
        let mut tail = key[cut..].to_vec();
        tail.extend(suffix);
        suffix = tail;
        if Arc::ptr_eq(&at, root) {
            return Some(if suffix.is_empty() {
                b"/".to_vec()
            } else {
                suffix
            });
        }
        let attachment = at.parent.snapshot()?;
        key = attachment.key();
        at = attachment.parent;
    }
    None
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    fn vfs() -> Vfs {
        let mut v = Vfs::default();
        v.set_runtime_info(
            1,
            RuntimeInfo {
                processes: vec![ProcessInfo {
                    pid: 1,
                    tgid: 1,
                    ..ProcessInfo::default()
                }],
                ..RuntimeInfo::default()
            },
        );
        for d in [b"/a".as_slice(), b"/a/sub", b"/b"] {
            v.mkdir_at(-100, d, 0o755).unwrap();
        }
        v
    }
    #[test]
    fn mount_paths_survive_failed_cache_reservation() {
        let mut v = vfs();
        v.mount(None, b"/a/sub", Some(b"tmpfs"), 0, None).unwrap();
        v.mount(Some(b"/a"), b"/b", None, 4096 | 16384, None)
            .unwrap();
        let table = v.mounts.as_ref().unwrap().0.borrow();
        let mut uncached = MountPaths::new(&table.root, usize::MAX);
        assert!(uncached.paths.is_empty());
        let mut cached = MountPaths::new(&table.root, table.mounts.len());
        for m in table.mounts.iter().rev() {
            assert_eq!(
                uncached.target(m, &table.root),
                cached.target(m, &table.root)
            );
        }
        assert!(uncached.paths.is_empty());
    }

    #[test]
    fn mount_children_keep_order_across_reentry_removal_and_draft_retirement() {
        let v = vfs();
        let root = v.mounts.as_ref().unwrap().0.borrow().root.clone();
        let index = children::Children::default();
        let children: Vec<_> = (0..257).map(|_| copy_mount(&root).unwrap()).collect();
        for child in &children {
            index.push(child);
        }
        let mut visited = Vec::new();
        index.find(|child| {
            if visited.is_empty() {
                // A reader pins its order without excluding a publisher.
                index.push(&children[0]);
                index.remove(&children[1]);
            }
            visited.push(child.id);
            false
        });
        assert_eq!(
            visited,
            children.iter().rev().map(|c| c.id).collect::<Vec<_>>()
        );
        assert_eq!(index.find(|_| true).unwrap().id, children[0].id);
        assert_eq!(index.count_slots(), children.len() - 1);
        index.remove(&children[0]);
        assert_eq!(index.find(|_| true).unwrap().id, children[256].id);
        assert_eq!(index.count_slots(), children.len() - 2);
        drop(children);
        assert!(index.find(|_| true).is_none());
        // Once growth triggers a sweep, even the expired weak slots are gone.
        let replacements: Vec<_> = (0..600).map(|_| copy_mount(&root).unwrap()).collect();
        for child in &replacements {
            index.push(child);
        }
        assert_eq!(index.count_slots(), replacements.len());
        let mut count = 0;
        index.find(|_| {
            count += 1;
            false
        });
        assert_eq!(count, replacements.len());
    }

    #[test]
    fn concurrent_mount_child_publications_keep_every_sibling_once() {
        let v = vfs();
        let root = v.mounts.as_ref().unwrap().0.borrow().root.clone();
        let children: Vec<_> = (0..512).map(|_| copy_mount(&root).unwrap()).collect();
        let index = children::Children::default();
        std::thread::scope(|scope| {
            for group in children.chunks(128) {
                let index = &index;
                scope.spawn(move || {
                    for child in group.iter().chain(group.iter().rev()) {
                        index.push(child);
                    }
                });
            }
        });
        let mut seen = alloc::collections::BTreeSet::new();
        index.find(|child| {
            assert!(seen.insert(child.id));
            false
        });
        assert_eq!(seen.len(), children.len());
    }

    #[test]
    fn proc_paths_keep_their_mount_identity_after_bind_and_namespace_clone() {
        let mut v = vfs();
        v.mount(Some(b"/proc"), b"/b", None, 4096, None).unwrap();
        v.chdir(b"/b/1").unwrap();
        let fd = v.open_at(-100, b"status", 0, 0).unwrap();
        assert_eq!(v.cwd().unwrap(), b"/b/1");
        assert_eq!(
            v.fd_snapshot().iter().find(|f| f.fd == fd).unwrap().target,
            b"/b/1/status"
        );
        v.unshare_mounts().unwrap();
        assert_eq!(v.cwd().unwrap(), b"/b/1");
        assert_eq!(
            v.fd_snapshot().iter().find(|f| f.fd == fd).unwrap().target,
            b"/b/1/status"
        );
        let after = v.open_at(-100, b"status", 0, 0).unwrap();
        assert_eq!(
            v.fd_snapshot()
                .iter()
                .find(|f| f.fd == after)
                .unwrap()
                .target,
            b"/b/1/status"
        );
        assert!(v.read(fd, 4096).unwrap().starts_with(b"Name:"));
    }
    #[test]
    fn detached_subtree_remains_traversable_and_releases_its_quota() {
        for retirement in 0..4 {
            let mut v = vfs();
            v.mount(None, b"/a/sub", Some(b"tmpfs"), 0, None).unwrap();
            let fd = v.open_at(-100, b"/a/sub/data", 0x42, 0o600).unwrap();
            v.write(fd, b"live").unwrap();
            v.close(fd).unwrap();
            v.mount(Some(b"/a"), b"/b", None, 4096 | 16384, None)
                .unwrap();
            let dir = v.open_at(-100, b"/b", O_DIRECTORY | O_CLOEXEC, 0).unwrap();
            v.umount(b"/b", 2).unwrap();
            assert!(!v.detached_mounts.is_empty());
            let fd = v.open_at(dir as i32, b"sub/data", 0, 0).unwrap();
            assert_eq!(v.read(fd, 4).unwrap(), b"live");
            v.close(fd).unwrap();
            match retirement {
                0 => v.close(dir).unwrap(),
                1 => {
                    let replacement = v.memfd_create(b"replacement", 0).unwrap();
                    v.dup3(replacement, dir, 0).unwrap();
                }
                2 => v.close_all(),
                _ => v.close_exec(),
            }
            assert!(v.detached_mounts.is_empty());
        }
    }
    #[test]
    fn sibling_namespaces_do_not_share_the_mount_table_quota() {
        let mut parent = vfs();
        parent.pseudo.borrow().mount_policy.set(128);
        parent.mount(None, b"/a", Some(b"tmpfs"), 0, None).unwrap();
        let initial = parent
            .mount_registry
            .resources()
            .iter()
            .filter(|w| w.strong_count() != 0)
            .count();
        let mut siblings = Vec::new();
        for _ in 0..parent.mount_limit() + 16 {
            let mut child = parent.clone();
            child.unshare_mounts().unwrap();
            child.mount(None, b"/b", Some(b"tmpfs"), 0, None).unwrap();
            siblings.push(child);
        }
        assert!(parent.mount_registry.resources().len() > parent.mount_limit());
        for child in &siblings {
            assert_eq!(
                child.mounts.as_ref().unwrap().0.borrow().mounts.len(),
                initial + 1
            );
        }
        drop(siblings);
        parent.register_mounts(&[]).unwrap();
        assert_eq!(parent.mount_registry.resources().len(), initial);
    }
    #[test]
    fn mount_max_tracks_live_sysctl_across_namespaces_and_existing_trees() {
        let mut parent = vfs();
        let path = b"/proc/sys/fs/mount-max";
        let mut sibling = parent.clone();
        sibling.unshare_mounts().unwrap();
        let fd = parent.open_at(AT_FDCWD, path, 1, 0).unwrap();
        parent.write(fd, b"1\n").unwrap();
        parent.close(fd).unwrap();
        assert_eq!(
            sibling.mount(None, b"/b", Some(b"tmpfs"), 0, None),
            Err(Errno(28))
        );
        let fd = sibling.open_at(AT_FDCWD, path, 0, 0).unwrap();
        assert_eq!(sibling.read(fd, 16).unwrap(), b"1\n");
        sibling.close(fd).unwrap();
        let fd = sibling.open_at(AT_FDCWD, path, 1, 0).unwrap();
        assert_eq!(sibling.write(fd, b"0"), Err(Errno(22)));
        sibling.write(fd, b"512").unwrap();
        sibling.close(fd).unwrap();
        parent.mount(None, b"/b", Some(b"tmpfs"), 0, None).unwrap();
        sibling.mount(None, b"/b", Some(b"tmpfs"), 0, None).unwrap();
    }
    #[test]
    fn per_namespace_mount_limit_failure_is_atomic_and_recoverable() {
        let mut v = vfs();
        assert_eq!(v.mount_limit(), 100_000);
        v.pseudo.borrow().mount_policy.set(128);
        while v.mounts.as_ref().unwrap().0.borrow().mounts.len() < v.mount_limit() {
            v.mount(None, b"/a", Some(b"tmpfs"), 0, None).unwrap();
        }
        let id = v.mounts.as_ref().unwrap().id();
        let cwd = v.cwd().unwrap();
        assert_eq!(
            v.mount(None, b"/a", Some(b"tmpfs"), 0, None),
            Err(Errno(28))
        );
        assert_eq!(v.mounts.as_ref().unwrap().id(), id);
        assert_eq!(v.cwd().unwrap(), cwd);
        let mut child = v.clone();
        child.unshare_mounts().unwrap();
        assert_eq!(
            child.mounts.as_ref().unwrap().0.borrow().mounts.len(),
            v.mount_limit()
        );
        v.umount(b"/a", 0).unwrap();
        v.mount(None, b"/a", Some(b"tmpfs"), 0, None).unwrap();
    }
    #[test]
    fn shared_self_bind_reaches_default_mount_limit_without_quadratic_blowup() {
        let mut v = vfs();
        v.mount(None, b"/a", Some(b"tmpfs"), 0, None).unwrap();
        v.mkdir_at(AT_FDCWD, b"/a/sub", 0o755).unwrap();
        v.mount(Some(b"/a/sub"), b"/a/sub", None, 4096, None)
            .unwrap();
        v.mount(None, b"/a/sub", None, 1 << 20, None).unwrap();
        let start = trames_shared::time::Instant::now();
        let mut steps = 0;
        loop {
            match v.mount(Some(b"/a/sub"), b"/a/sub", None, 4096, None) {
                Ok(()) => steps += 1,
                Err(Errno(28)) => break,
                Err(other) => panic!("unexpected mount error at step {steps}: {other:?}"),
            }
            assert!(
                steps < 32,
                "expected exponential doubling to hit 100k limit"
            );
        }
        assert!(steps >= 15);
        let fd = v.open_at(AT_FDCWD, b"/proc/self/mountinfo", 0, 0).unwrap();
        let mut total = 0usize;
        loop {
            let chunk = v.read(fd, 4096).unwrap();
            if chunk.is_empty() {
                break;
            }
            total += chunk.len();
        }
        v.close(fd).unwrap();
        assert!(total > 100_000);
        // Detaching the parent tmpfs unmounts the entire 65k-mount subtree at once.
        v.umount(b"/a", 2).unwrap();
        assert!(
            start.elapsed() < core::time::Duration::from_secs(10),
            "100k mount+read+umount took {:?}",
            start.elapsed()
        );
    }
    #[test]
    fn tmpfs_directory_links_and_hardlink_outside_bind_do_not_confuse_paths() {
        let mut v = vfs();
        v.import_file(b"/a/z", b"data".to_vec()).unwrap();
        v.link_at(-100, b"/a/z", -100, b"/outside").unwrap();
        v.mount(Some(b"/a"), b"/b", None, 4096, None).unwrap();
        let fd = v.open_at(-100, b"/b/z", 0, 0).unwrap();
        assert_eq!(
            v.fd_snapshot().iter().find(|f| f.fd == fd).unwrap().target,
            b"/b/z"
        );
        v.mount(None, b"/a/sub", Some(b"tmpfs"), 0, None).unwrap();
        v.mkdir_at(-100, b"/a/sub/child", 0o755).unwrap();
        assert_eq!(
            &v.stat_at(-100, b"/a/sub").unwrap()[20..24],
            &3u32.to_le_bytes()
        );
    }
    #[test]
    fn noexec_mapping_rejects_later_mprotect_without_changing_other_pages() {
        let mut v = vfs();
        v.import_file(b"/a/data", vec![0; 4096]).unwrap();
        v.mount(Some(b"/a"), b"/b", None, 4096, None).unwrap();
        v.mount(None, b"/b", None, 4096 | 32 | MS_NOEXEC, None)
            .unwrap();
        let fd = v.open_at(-100, b"/b/data", 0, 0).unwrap();
        let mut memory = trames_memory::Memory::default();
        memory
            .map_backed(
                0x1000,
                v.mapping_pages(fd, 0, 4096, false, false).unwrap(),
                false,
                trames_memory::Permissions::R,
                false,
            )
            .unwrap();
        assert!(memory
            .protect(0x1000, 4096, trames_memory::Permissions::RX)
            .is_err());
    }
    #[test]
    fn retained_directory_exec_is_valid_outside_the_new_root() {
        let mut v = vfs();
        v.import_executable(b"/a/program", b"payload".to_vec())
            .unwrap();
        let dir = v.open_at(-100, b"/a", O_PATH | O_DIRECTORY, 0).unwrap();
        v.unshare_mounts().unwrap();
        v.chroot(b"/b").unwrap();
        v.chdir(b"/").unwrap();
        let file = v.executable_file_at(dir as i32, b"program", 0).unwrap();
        assert_eq!(file.bytes().unwrap(), b"payload");
        assert!(!v.executable_display(&file).ends_with(b" (deleted)"));
    }
    #[test]
    fn reporting_pseudo_mount_roots_never_searches_the_backing_tree() {
        let v = vfs();
        let snapshot = v.namespace_snapshot();
        let before = PATH_SEARCHES.with(Cell::get);
        for info in [false, true] {
            let text = String::from_utf8(table_text(&snapshot, info, b"/")).unwrap();
            for target in [" /proc ", " /sys ", " /dev/pts "] {
                assert!(text.contains(target), "{text}");
            }
        }
        assert_eq!(PATH_SEARCHES.with(Cell::get), before);
    }
    #[test]
    fn mountinfo_is_relative_to_chroot_and_escapes_field_bytes() {
        let mut v = vfs();
        v.mkdir_at(-100, b"/a/space here", 0o755).unwrap();
        v.mount(None, b"/a/space here", Some(b"tmpfs"), 0, None)
            .unwrap();
        v.chroot(b"/a").unwrap();
        v.chdir(b"/").unwrap();
        let text = String::from_utf8(table_text(&v.namespace_snapshot(), true, b"/")).unwrap();
        assert!(text.contains(" /a / "));
        assert!(text.contains(" /space\\040here "));
        assert!(!text.contains(" /proc "));
    }
    #[test]
    fn systemd_tmpfs_percentage_and_inode_suffix_are_lazy_limits() {
        let mut v = vfs();
        v.set_runtime_info(
            1,
            RuntimeInfo {
                memory_limit: 8usize << 30,
                ..Default::default()
            },
        );
        v.set_runtime_info(1, RuntimeInfo::default());
        v.mount(
            None,
            b"/a",
            Some(b"tmpfs"),
            6,
            Some(b"mode=01777,size=20%,nr_inodes=800k"),
        )
        .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/a/f", 0x42, 0o600).unwrap();
        let open = v.descriptor(fd).unwrap().open.clone();
        let mount = open.borrow().mount.clone().unwrap();
        let capacity = Vfs::filesystem_capacity(&mount.fs.borrow());
        assert_eq!(
            capacity.budget_bytes,
            ((8u64 << 30) / 5).div_ceil(4096) * 4096
        );
        assert_eq!(capacity.node_limit, 800 * 1024);
        assert_eq!(capacity.used_bytes, 0);
        v.write(fd, b"x").unwrap();
        assert_eq!(
            Vfs::filesystem_capacity(&mount.fs.borrow()).used_bytes,
            4096
        );
        assert_eq!(tmpfs_options(b"size=invalid%", 1 << 30), Err(Errno(22)));
        assert_eq!(tmpfs_options(b"size=200%", 1 << 30).unwrap().0, 2 << 30);
        assert_eq!(
            tmpfs_options(b"size=18446744073709551615k", 0),
            Err(Errno(22))
        );
        assert_eq!(tmpfs_options(b"nr_inodes=1%", 0), Err(Errno(22)));
        assert_eq!(
            tmpfs_options(b"size=0,nr_inodes=0", 0),
            Ok((i64::MAX as u64, usize::MAX, 0o1777, None, None))
        );
    }
    #[test]
    fn docker_tmpfs_size_is_lazy_and_strictatime_overrides_relatime() {
        let mut v = vfs();
        v.mount(
            None,
            b"/a",
            Some(b"tmpfs"),
            MS_RELATIME,
            Some(b"size=65536k,mode=755"),
        )
        .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/a/f", 0x42, 0o600).unwrap();
        v.write(fd, b"x").unwrap();
        let open = v.descriptor(fd).unwrap().open.clone();
        let mount = open.borrow().mount.clone().unwrap();
        let capacity = Vfs::filesystem_capacity(&mount.fs.borrow());
        assert_eq!(capacity.budget_bytes, 64 * 1024 * 1024);
        assert_eq!(capacity.used_bytes, 4096);
        let node = open.borrow().node.clone().unwrap();
        let future = storage::Timestamp {
            seconds: storage::Timestamp::now().seconds + 100000,
            nanos: 0,
        };
        node.borrow_mut().times[0] = future;
        v.seek(fd, 0, 0).unwrap();
        assert_eq!(v.read(fd, 1).unwrap(), b"x");
        assert_eq!(node.borrow().times[0], future);
        v.mount(None, b"/a", None, 32 | MS_RELATIME | (1 << 24), None)
            .unwrap();
        assert_eq!(mount.flags.get() & MS_RELATIME, 0);
        v.seek(fd, 0, 0).unwrap();
        v.read(fd, 1).unwrap();
        assert!(node.borrow().file_metadata().times[0].seconds < future.seconds);
    }
    #[test]
    fn directory_atime_survives_remount_and_bind_keeps_its_own_policy() {
        let mut v = vfs();
        v.mount(
            Some(b"ram disk"),
            b"/a",
            Some(b"tmpfs"),
            MS_NODIRATIME,
            Some(b"mode=755"),
        )
        .unwrap();
        v.mount(Some(b"/a"), b"/b", None, 4096, None).unwrap();
        v.mount(None, b"/a", None, 4096 | 32 | MS_RDONLY, None)
            .unwrap();
        let dir = v.open_at(AT_FDCWD, b"/b", O_DIRECTORY, 0).unwrap();
        let open = v.descriptor(dir).unwrap().open.clone();
        let node = open.borrow().node.clone().unwrap();
        let old = storage::Timestamp {
            seconds: 5,
            nanos: 0,
        };
        node.borrow_mut().times[0] = old;
        v.getdents(dir, 4096).unwrap();
        assert_eq!(node.borrow().times[0], old);
        v.mount(None, b"/b", None, 4096 | 32 | MS_STRICTATIME, None)
            .unwrap();
        v.getdents(dir, 4096).unwrap();
        assert!(node.borrow().times[0].seconds > old.seconds);
        let text = String::from_utf8(table_text(&v.namespace_snapshot(), false, b"/")).unwrap();
        assert!(text.contains("ram\\040disk /a tmpfs ro,nodiratime,relatime,mode=755 "));
        assert!(text.contains("ram\\040disk /b tmpfs rw,mode=755 "));
    }
    #[test]
    fn empty_mqueue_mounts_share_identity_without_creatable_regular_files() {
        let mut v = vfs();
        v.mount(None, b"/a", Some(b"mqueue"), 14, None).unwrap();
        v.mount(None, b"/b", Some(b"mqueue"), 14, None).unwrap();
        assert_eq!(
            &v.stat_at(AT_FDCWD, b"/a").unwrap()[..16],
            &v.stat_at(AT_FDCWD, b"/b").unwrap()[..16]
        );
        let fd = v.open_at(AT_FDCWD, b"/a", O_DIRECTORY, 0).unwrap();
        let descriptor = v.descriptor(fd).unwrap();
        let open = descriptor.open.borrow();
        let fs = v
            .mount_statfs(open.mount.as_deref(), open.node.clone())
            .unwrap();
        assert_eq!(u64::from_le_bytes(fs[..8].try_into().unwrap()), 0x19800202);
        drop(open);
        assert_eq!(v.open_at(AT_FDCWD, b"/a/queue", 0x42, 0o600), Err(Errno(1)));
        assert_eq!(v.mkdir_at(AT_FDCWD, b"/b/dir", 0o700), Err(Errno(1)));
        assert_eq!(v.mknod_at(AT_FDCWD, b"/b/fifo", 0o10600, 0), Err(Errno(1)));
        v.mount(None, b"/b", None, 32 | MS_RDONLY, None).unwrap();
        assert_eq!(
            v.open_at(AT_FDCWD, b"/b/queue", 0x42, 0o600),
            Err(Errno(30))
        );
        v.umount(b"/a", 2).unwrap();
        assert!(v.stat_fd(fd).is_ok());
        assert!(v.stat_at(AT_FDCWD, b"/b").is_ok());
    }
}

fn atime_enabled(node: &Node, flags: u64) -> bool {
    !node.volatile
        && flags & (MS_RDONLY | MS_NOATIME) == 0
        && (flags & MS_NODIRATIME == 0 || !matches!(node.content, Content::Directory))
}

fn relatime_due(node: &Node, now: storage::Timestamp) -> bool {
    let atime = node.times[0];
    node.times[1..]
        .iter()
        .any(|t| (t.seconds, t.nanos) >= (atime.seconds, atime.nanos))
        || now.seconds.saturating_sub(atime.seconds) >= 86400
}

pub(super) fn link_accessed(
    node: &NodeRef,
    state: impl core::ops::Deref<Target = Node>,
    mount: Option<&MountData>,
) {
    let flags = mount.map_or(0, |m| m.flags.get());
    if !atime_enabled(&state, flags)
        || flags & MS_RELATIME != 0 && !relatime_due(&state, storage::Timestamp::now())
    {
        return;
    }
    drop(state);
    accessed(&mut node.borrow_mut(), mount);
}

pub(super) fn accessed(node: &mut Node, mount: Option<&MountData>) {
    let flags = mount.map_or(0, |m| m.flags.get());
    if !atime_enabled(node, flags) {
        return;
    }
    if let Content::File(storage::FileData::Plain(data)) = &node.content {
        if data.accessed(flags & MS_RELATIME != 0).is_some() {
            return; // The original shared file metadata is canonical already.
        }
    }
    let now = storage::Timestamp::now();
    if flags & MS_RELATIME != 0 && !relatime_due(node, now) {
        return;
    }
    node.times[0] = now;
}

impl Registry {
    // Only deep traversals need the size of the live and detached trees.
    fn walk(&self) -> impl Iterator<Item = usize> + '_ {
        (0..8).chain(core::iter::once_with(|| 8..=self.borrow().len()).flatten())
    }
}
