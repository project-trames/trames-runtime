// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest user namespaces. Kernel-facing identities stay global; only ABI edges
//! translate them. The initial namespace requires no map lookup.
use super::*;
pub(super) use mapping::{IdMapping, MapKind};
mod accounts;
pub(super) use accounts::CreatorAccounts;
pub use task_credentials::namespace::transition::CLONE_NEWUSER;
use task_credentials::namespace::{self as mapping, quota};
use trames_shared::Published;
const INITIAL: u64 = 0xefff_fffd;
static NEXT: AtomicU64 = AtomicU64::new(0xb000_0000);
#[derive(Clone)]
pub struct UserNamespace(Namespace);
#[derive(Clone)]
enum Namespace {
    Initial(Arc<OverflowIds>),
    Child(Arc<UserSpace>),
}
pub(super) struct OverflowIds(
    [core::sync::atomic::AtomicU32; 2],
    pub(super) Arc<perf::Accounts>,
);
impl Default for OverflowIds {
    fn default() -> Self {
        Self(
            [65534, 65534].map(core::sync::atomic::AtomicU32::new),
            Arc::default(),
        )
    }
}
impl OverflowIds {
    pub(super) fn get(&self, group: bool) -> u32 {
        self.0[group as usize].load(Ordering::Relaxed)
    }
    pub(super) fn set(&self, group: bool, value: u32) {
        self.0[group as usize].store(value, Ordering::Relaxed);
    }
}
#[derive(Clone, Default)]
pub(super) enum WeakUserNamespace {
    #[default]
    Unspecified,
    Initial(alloc::sync::Weak<OverflowIds>),
    Child(alloc::sync::Weak<UserSpace>),
}
impl Default for UserNamespace {
    fn default() -> Self {
        Self(Namespace::Initial(Arc::default()))
    }
}
pub(super) struct UserSpace {
    key_sessions: Published<crate::keyrings::UserSessions>,
    overflow: Arc<OverflowIds>,
    id: u64,
    layer: mapping::Layer<UserNamespace>,
    limits: Arc<UserNamespaceLimits>,
    charges: quota::Charges<CreatorAccounts>,
}
pub(super) use quota::Kind as NamespaceKind;
pub(super) type NamespaceCharge = quota::Charges<CreatorAccounts>;
pub(super) type UserNamespaceLimits = quota::Limits<CreatorAccounts>;

impl mapping::Hierarchy for UserNamespace {
    fn layer(&self) -> Option<&mapping::Layer<Self>> {
        self.child().map(|ns| &ns.layer)
    }
}
impl core::fmt::Debug for UserNamespace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("UserNamespace").field(&self.id()).finish()
    }
}
impl PartialEq for UserNamespace {
    fn eq(&self, other: &Self) -> bool {
        match (self.child(), other.child()) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}
impl Eq for UserNamespace {}
impl UserNamespace {
    pub(super) fn idmapping(&self) -> IdMapping {
        IdMapping::snapshot(self)
    }
    fn child(&self) -> Option<&Arc<UserSpace>> {
        match &self.0 {
            Namespace::Child(n) => Some(n),
            Namespace::Initial(_) => None,
        }
    }
    pub(super) fn overflow(&self) -> &Arc<OverflowIds> {
        match &self.0 {
            Namespace::Initial(ids) => ids,
            Namespace::Child(n) => &n.overflow,
        }
    }
    pub(super) fn key_sessions<'a>(
        &'a self,
        initial: &'a crate::keyrings::UserSessions,
    ) -> &'a crate::keyrings::UserSessions {
        self.child().map_or(initial, |ns| {
            ns.key_sessions.get_or_publish(Default::default)
        })
    }
    pub fn is_initial(&self) -> bool {
        matches!(self.0, Namespace::Initial(_))
    }
    pub fn id(&self) -> u64 {
        self.child().map_or(INITIAL, |n| n.id)
    }
    pub fn parent(&self) -> Option<Self> {
        self.child().map(|n| n.layer.parent().clone())
    }
    pub fn owner(&self) -> Option<u32> {
        self.child().map(|n| n.layer.owner())
    }
    pub fn contains(&self, target: &Self) -> bool {
        mapping::contains(self, target)
    }
    fn create(credentials: &Credentials, limits: &Arc<UserNamespaceLimits>) -> Result<Self> {
        let layer = mapping::Layer::<Self>::child(credentials).map_err(Errno)?;
        let parent = layer.parent();
        let charges = limits
            .charge(layer.owner(), parent.child().map(|n| &n.charges))
            .map_err(Errno)?;
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Errno(28))?;
        Ok(Self(Namespace::Child(Arc::new(UserSpace {
            key_sessions: Published::new(),
            overflow: parent.overflow().clone(),
            id,
            layer,
            limits: Arc::new(UserNamespaceLimits::new(i32::MAX as u32)),
            charges,
        }))))
    }
    pub fn to_global(&self, group: bool, id: u32) -> Option<u32> {
        mapping::global(self, group, id)
    }
    pub fn from_global(&self, group: bool, id: u32) -> Option<u32> {
        mapping::local(self, group, id)
    }
    pub fn visible(&self, group: bool, id: u32) -> u32 {
        self.from_global(group, id)
            .unwrap_or_else(|| self.overflow().get(group))
    }
    pub fn stat(&self, mut bytes: [u8; 128]) -> [u8; 128] {
        for (group, at) in [(false, 24), (true, 28)] {
            let id = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            if !self.is_initial() || id == u32::MAX {
                bytes[at..at + 4].copy_from_slice(&self.visible(group, id).to_le_bytes());
            }
        }
        bytes
    }
    pub fn groups_policy(&self) -> bool {
        mapping::groups_policy(self)
    }
    pub fn may_setgroups(&self) -> bool {
        mapping::may_setgroups(self)
    }
    pub fn capable(&self, caller: &Credentials, cap: u32) -> bool {
        mapping::capable(self, caller, cap)
    }
    pub(super) fn weak(&self) -> WeakUserNamespace {
        match &self.0 {
            Namespace::Initial(ids) => WeakUserNamespace::Initial(Arc::downgrade(ids)),
            Namespace::Child(ns) => WeakUserNamespace::Child(Arc::downgrade(ns)),
        }
    }
    pub(super) fn upgrade(weak: &WeakUserNamespace) -> Result<Self> {
        match weak {
            WeakUserNamespace::Initial(ids) => ids
                .upgrade()
                .map(|ids| Self(Namespace::Initial(ids)))
                .ok_or(Errno(2)),
            WeakUserNamespace::Child(ns) => ns
                .upgrade()
                .map(|ns| Self(Namespace::Child(ns)))
                .ok_or(Errno(2)),
            WeakUserNamespace::Unspecified => Ok(Self::default()),
        }
    }
}
pub(super) struct MapFile {
    namespace: UserNamespace,
    opener: Credentials,
    kind: MapKind,
}
impl MapFile {
    pub fn new(namespace: UserNamespace, opener: Credentials, kind: MapKind) -> Self {
        Self {
            namespace,
            opener,
            kind,
        }
    }
    pub fn authorized(&self, c: &Credentials) -> bool {
        mapping::authorized(&self.namespace, c)
    }
    pub fn reopen(&self, opener: &Credentials) -> Self {
        Self::new(self.namespace.clone(), opener.clone(), self.kind)
    }
    pub fn read(&self, offset: u64, count: usize) -> Result<Vec<u8>> {
        let bytes = mapping::read(&self.namespace, &self.opener.user_namespace, self.kind);
        let offset = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        Ok(bytes[offset..offset + count.min(bytes.len() - offset)].to_vec())
    }
    pub fn write(&self, bytes: &[u8], offset: u64, writer: &Credentials) -> Result<usize> {
        mapping::write(
            &self.namespace,
            &self.opener,
            writer,
            self.kind,
            bytes,
            offset,
        )
        .map_err(Errno)
    }
}

impl UserNamespace {
    pub(super) fn charge_owned(
        &self,
        initial: &Arc<UserNamespaceLimits>,
        kind: NamespaceKind,
        uid: u32,
    ) -> Result<NamespaceCharge> {
        let child = self.child();
        child
            .map_or(initial, |ns| &ns.limits)
            .charge_for(kind, uid, child.map(|ns| &ns.charges))
            .map_err(Errno)
    }
}
impl Vfs {
    pub(super) fn user_namespace_limits(&self) -> Arc<UserNamespaceLimits> {
        if let Some(ns) = self.credentials.user_namespace.child() {
            return ns.limits.clone();
        }
        self.next_open.user_limits.clone()
    }

    pub(super) fn charge_namespace(
        &self,
        kind: user_namespace::NamespaceKind,
    ) -> Result<NamespaceCharge> {
        self.credentials.user_namespace.charge_owned(
            &self.next_open.user_limits,
            kind,
            self.credentials.euid,
        )
    }

    /// Construct a child from an embedding's initial kernel credentials.
    /// Both tables go through the procfs permission, range and quota checks.
    /// Only publish the namespace after both writes have succeeded.
    pub fn mapped_user_namespace(&self, uids: &[u8], gids: &[u8]) -> Result<UserNamespace> {
        let creator = &self.credentials;
        let namespace = UserNamespace::create(creator, &self.user_namespace_limits())?;
        for (kind, data) in [(MapKind::Uid, uids), (MapKind::Gid, gids)] {
            mapping::write(&namespace, creator, creator, kind, data, 0).map_err(Errno)?;
        }
        Ok(namespace)
    }
    pub fn unshare_user(&mut self) -> Result<()> {
        let paths = self.context.paths.borrow();
        if paths
            .root_mount
            .as_ref()
            .zip(paths.root_node.as_ref())
            .is_some_and(|(mount, root)| !Arc::ptr_eq(root, &mount.root))
        {
            return Err(Errno(1));
        }
        drop(paths);
        let namespace = UserNamespace::create(&self.credentials, &self.user_namespace_limits())?;
        self.credentials.enter_user_namespace(namespace);
        Ok(())
    }
}

impl Vfs {
    pub(super) fn user_map_control(&self, path: &ResolvedPath) -> Option<MapFile> {
        if !self.uses_pseudo(path) {
            return None;
        }
        let parts = path
            .strip_prefix(b"/proc/")?
            .split(|b| *b == b'/')
            .collect::<Vec<_>>();
        let (group, pid, key) = match parts.as_slice() {
            [pid, key] => (None, *pid, *key),
            [group, b"task", pid, key] => (Some(*group), *pid, *key),
            _ => return None,
        };
        let kind = match key {
            b"uid_map" => MapKind::Uid,
            b"gid_map" => MapKind::Gid,
            b"setgroups" => MapKind::Groups,
            _ => return None,
        };
        let number = |b: &[u8]| core::str::from_utf8(b).ok()?.parse::<u32>().ok();
        let pseudo = self.pseudo.borrow();
        let runtime = self.proc_runtime(path, &pseudo.runtime);
        let task = runtime.processes.iter().find(|p| {
            Some(p.pid) == number(pid) && group.is_none_or(|g| Some(p.tgid) == number(g))
        })?;
        Some(MapFile::new(
            task.credentials.user_namespace.clone(),
            self.credentials.clone(),
            kind,
        ))
    }
}

impl Vfs {
    pub fn namespace_ioctl(&self, fd: u32, command: u32) -> Result<u32> {
        let namespace = self
            .descriptor(fd)?
            .open
            .borrow()
            .namespace
            .clone()
            .ok_or(Errno(25))?;
        let target = match command {
            0xb701 => match &namespace {
                linux_namespace::NamespaceHandle::User(ns) => ns.parent().ok_or(Errno(1))?,
                _ => namespace.owner(),
            },
            0xb702 => match namespace {
                linux_namespace::NamespaceHandle::User(ref ns) => ns.parent().ok_or(Errno(1))?,
                _ => return Err(Errno(22)),
            },
            _ => return Err(Errno(25)),
        };
        if !self.credentials.user_namespace.contains(&target) {
            return Err(Errno(1));
        }
        let descriptor = Descriptor {
            open: self.namespace_description(linux_namespace::NamespaceHandle::User(target), None),
            cloexec: true.into(),
        };
        self.shared_files().reserve()?.publish(descriptor, None)
    }
    pub fn namespace_owner_uid(&self, fd: u32) -> Result<u32> {
        let namespace = self
            .descriptor(fd)?
            .open
            .borrow()
            .namespace
            .clone()
            .ok_or(Errno(25))?;
        let linux_namespace::NamespaceHandle::User(ns) = namespace else {
            return Err(Errno(22));
        };
        Ok(self.credentials.local_id(false, ns.owner().unwrap_or(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn child(parent: &Credentials) -> Credentials {
        let mut c = parent.clone();
        c.enter_user_namespace(
            UserNamespace::create(
                parent,
                &parent.user_namespace.child().map_or_else(
                    || Arc::new(UserNamespaceLimits::new(1024)),
                    |ns| ns.limits.clone(),
                ),
            )
            .unwrap(),
        );
        c
    }
    fn write(c: &Credentials, kind: MapKind, bytes: &[u8]) -> Result<usize> {
        MapFile::new(c.user_namespace.clone(), c.clone(), kind).write(bytes, 0, c)
    }
    fn own_maps(c: &Credentials, uid: u32, gid: u32) {
        write(c, MapKind::Uid, format!("0 {uid} 1").as_bytes()).unwrap();
        write(c, MapKind::Groups, b"deny").unwrap();
        write(c, MapKind::Gid, format!("0 {gid} 1").as_bytes()).unwrap();
    }
    #[test]
    fn namespace_quota_is_per_user_and_environment_and_follows_live_handles() {
        let root = Vfs::default();
        root.user_namespace_limits().set(1);
        let mut first = root.clone();
        first.unshare_user().unwrap();
        let handle = first.credentials.user_namespace.clone();
        drop(first);
        let mut retry = root.clone();
        assert_eq!(retry.unshare_user(), Err(Errno(28)));

        let mut different_user = root.clone();
        different_user.credentials = Credentials::user(1000, 1000);
        different_user.unshare_user().unwrap();
        let mut independent = Vfs::default();
        independent.user_namespace_limits().set(0);
        assert_eq!(independent.unshare_user(), Err(Errno(28)));

        root.user_namespace_limits().set(0);
        drop(handle);
        assert_eq!(retry.unshare_user(), Err(Errno(28)));
        root.user_namespace_limits().set(1);
        retry.unshare_user().unwrap();
    }

    #[test]
    fn user_namespace_quota_rolls_back_when_an_ancestor_is_full() {
        let limits = Arc::new(UserNamespaceLimits::new(2));
        let creator = Credentials::user(1000, 1001);
        let mut first = creator.clone();
        first.enter_user_namespace(UserNamespace::create(&creator, &limits).unwrap());
        own_maps(&first, 1000, 1001);
        let local = first.user_namespace.child().unwrap().limits.clone();
        local.set(1);
        let sibling = UserNamespace::create(&creator, &limits).unwrap();
        assert_eq!(
            UserNamespace::create(&first, &local).unwrap_err(),
            Errno(28)
        );
        drop(sibling);
        let second = UserNamespace::create(&first, &local).unwrap();
        let retained = second.clone();
        drop(second);
        limits.set(1);
        assert_eq!(
            UserNamespace::create(&creator, &limits).unwrap_err(),
            Errno(28)
        );
        drop(retained);
        assert_eq!(
            UserNamespace::create(&creator, &limits).unwrap_err(),
            Errno(28)
        );
        limits.set(2);
        assert!(UserNamespace::create(&first, &local).is_ok());
    }
    #[test]
    fn concurrent_namespace_creators_share_one_budget() {
        let limits = Arc::new(UserNamespaceLimits::new(3));
        let gate = std::sync::Barrier::new(9);
        let admitted = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        gate.wait();
                        UserNamespace::create(&Credentials::user(42, 42), &limits)
                    })
                })
                .collect();
            gate.wait();
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(admitted.iter().filter(|r| r.is_ok()).count(), 3);
        assert!(admitted
            .iter()
            .filter_map(|r| r.as_ref().err())
            .all(|e| *e == Errno(28)));
        drop(admitted);
        let _reused: Vec<_> = (0..3)
            .map(|_| UserNamespace::create(&Credentials::user(42, 42), &limits).unwrap())
            .collect();
        assert_eq!(
            UserNamespace::create(&Credentials::user(42, 42), &limits).unwrap_err(),
            Errno(28)
        );
    }

    #[test]
    fn user_namespace_authority_is_scoped_to_owned_descendants() {
        let parent = Credentials::user(1000, 1001);
        let c = child(&parent);
        assert!(c.has_local_cap(capabilities::SYS_ADMIN));
        assert!(!c.has_cap(capabilities::SYS_ADMIN));
        assert!(parent.has_ns_cap(&c.user_namespace, capabilities::SYS_ADMIN));
        assert!(!c.has_ns_cap(&parent.user_namespace, capabilities::SYS_ADMIN));
        let sibling = child(&parent);
        assert!(!c.has_ns_cap(&sibling.user_namespace, capabilities::SYS_ADMIN));
        own_maps(&c, 1000, 1001);
        let grandchild = child(&c);
        assert!(parent.has_ns_cap(&grandchild.user_namespace, capabilities::SYS_ADMIN));
        assert!(c.has_ns_cap(&grandchild.user_namespace, capabilities::SYS_ADMIN));
        assert!(!grandchild.has_ns_cap(&c.user_namespace, capabilities::SYS_ADMIN));
    }
    #[test]
    fn embedding_maps_commit_both_tables_and_preserve_the_creator() {
        let v = Vfs::default();
        let ns = v
            .mapped_user_namespace(b"0 502 1\n1 100000 65535\n", b"0 1000 1\n")
            .unwrap();
        assert_eq!(ns.to_global(false, 0), Some(502));
        assert_eq!(ns.to_global(false, 8), Some(100007));
        assert_eq!(ns.to_global(true, 8), None);
        assert_eq!(ns.from_global(true, 1000), Some(0));
        assert_eq!(ns.parent().unwrap(), v.credentials.user_namespace);
        assert!(v
            .mapped_user_namespace(b"0 502 1", b"0 1 2\n1 9 1")
            .is_err());
        assert!(v.credentials.user_namespace.is_initial());
        let mut denied = v.clone();
        denied.credentials = Credentials::user(1000, 1000);
        assert!(denied.mapped_user_namespace(b"0 0 1", b"0 0 1").is_err());
    }

    #[test]
    fn maps_are_live_write_once_and_keep_internal_identities_global() {
        let c = child(&Credentials::user(1000, 1001));
        let observer = c.clone();
        assert_eq!(c.local_id(false, c.uid), 65534);
        assert_eq!(write(&c, MapKind::Uid, b"0 2000 1"), Err(Errno(1)));
        assert_eq!(write(&c, MapKind::Uid, b"0 1000 1\n\0ignored"), Ok(17));
        assert_eq!(observer.local_id(false, 1000), 0);
        assert_eq!(c.uid, 1000);
        assert_eq!(c.mapped_id(false, 0), Ok(1000));
        assert_eq!(c.mapped_id(false, 1), Err(Errno(22)));
        assert_eq!(write(&c, MapKind::Uid, b"1 1000 1"), Err(Errno(1)));
    }
    #[test]
    fn nested_ids_flatten_once_but_map_reads_use_the_openers_view() {
        let root = Credentials::default();
        let parent = child(&root);
        for kind in [MapKind::Uid, MapKind::Gid] {
            let f = MapFile::new(parent.user_namespace.clone(), root.clone(), kind);
            f.write(b"100 0 1\n200 5000 3\n203 5003 1", 0, &root)
                .unwrap();
        }
        let c = child(&parent);
        let ns = &c.user_namespace;
        let before = ns.idmapping();
        let control = MapFile::new(ns.clone(), parent.clone(), MapKind::Uid);
        // Adjacent global IDs in separate parent extents cannot be joined.
        assert_eq!(control.write(b"0 201 3", 0, &parent), Err(Errno(1)));
        assert_eq!(control.read(0, 128).unwrap(), b"");
        control.write(b"0 201 2", 0, &parent).unwrap();
        assert_eq!(before.down(false, 0), None);
        assert_eq!(ns.idmapping().down(false, 1), Some(5002));
        assert_eq!(ns.to_global(false, 0), Some(5001));
        assert_eq!(ns.from_global(false, 5002), Some(1));
        assert_eq!(ns.from_global(false, 5003), None);
        for observer in [&parent, &c] {
            assert_eq!(
                control.reopen(observer).read(0, 128).unwrap(),
                b"         0        201          2\n"
            );
        }
        let from_root = control.reopen(&root);
        assert_eq!(
            from_root.read(0, 128).unwrap(),
            b"         0       5001          2\n"
        );
        assert_eq!(from_root.read(17, 4).unwrap(), b"5001");
    }

    #[test]
    fn first_gid_map_and_deny_race_publish_one_complete_policy() {
        let root = Credentials::default();
        for _ in 0..32 {
            let c = child(&root);
            let ns = &c.user_namespace;
            let gid = MapFile::new(ns.clone(), root.clone(), MapKind::Gid);
            let gate = std::sync::Barrier::new(3);
            let (first, second, deny) = std::thread::scope(|s| {
                let a = s.spawn(|| {
                    gate.wait();
                    gid.write(b"0 4000 2", 0, &root)
                });
                let b = s.spawn(|| {
                    gate.wait();
                    gid.write(b"0 5000 2", 0, &root)
                });
                gate.wait();
                let deny = write(&c, MapKind::Groups, b"deny");
                (a.join().unwrap(), b.join().unwrap(), deny)
            });
            let base = match (first, second) {
                (Ok(8), Err(Errno(1))) => 4000,
                (Err(Errno(1)), Ok(8)) => 5000,
                other => panic!("both gid_map writes must compete for the same slot: {other:?}"),
            };
            assert_eq!(ns.to_global(true, 0), Some(base));
            assert_eq!(ns.from_global(true, base + 1), Some(1));
            let allowed = match deny {
                Ok(4) => false,
                Err(Errno(1)) => true,
                other => panic!("unexpected deny result {other:?}"),
            };
            assert_eq!(ns.groups_policy(), allowed);
            assert_eq!(ns.may_setgroups(), allowed);
            assert_eq!(write(&c, MapKind::Groups, b"deny"), Err(Errno(1)));
        }
    }
    #[test]
    fn group_mapping_and_setgroups_policy_commit_atomically() {
        let c = child(&Credentials::user(1000, 1001));
        assert!(c.user_namespace.groups_policy());
        assert!(!c.user_namespace.may_setgroups());
        assert_eq!(write(&c, MapKind::Gid, b"0 1001 1"), Err(Errno(1)));
        assert_eq!(write(&c, MapKind::Groups, b"deny\0"), Ok(5));
        assert_eq!(write(&c, MapKind::Gid, b"0 1001 1"), Ok(8));
        assert!(!c.user_namespace.may_setgroups());
        assert_eq!(write(&c, MapKind::Groups, b"allow"), Err(Errno(1)));
        assert_eq!(write(&c, MapKind::Groups, b"deny"), Err(Errno(1)));
        write(&c, MapKind::Uid, b"0 1000 1").unwrap();
        assert!(!child(&c).user_namespace.groups_policy());
    }
    #[test]
    fn malformed_or_unmapped_ranges_do_not_publish_a_partial_map() {
        let root = Credentials::default();
        let c = child(&root);
        for text in [
            b"0 0 0".as_slice(),
            b"0 0 2\n1 5 1",
            b"0 0 2\n5 1 1",
            b"4294967295 0 1",
            b"0 4294967295 1",
            b"0 0 4294967296",
        ] {
            assert_eq!(write(&c, MapKind::Uid, text), Err(Errno(22)));
        }
        MapFile::new(c.user_namespace.clone(), root.clone(), MapKind::Uid)
            .write(b"4000000000 1000 1", 0, &root)
            .unwrap();
        assert_eq!(c.mapped_id(false, 4_000_000_000), Ok(1000));
        assert_eq!(c.local_id(false, 1000), 4_000_000_000);
    }
    #[test]
    fn inode_capabilities_require_mapped_ids_and_cannot_reach_parent_objects() {
        let c = child(&Credentials::user(1000, 1001));
        own_maps(&c, 1000, 1001);
        assert!(c.inode_cap(capabilities::DAC_OVERRIDE, 1000, 1001));
        assert!(!c.inode_cap(capabilities::DAC_OVERRIDE, 0, 1001));
        assert!(!c.inode_cap(capabilities::DAC_OVERRIDE, 1000, 0));
        assert!(c.inode_cap(capabilities::FOWNER, 1000, 0));
        assert!(!c.inode_cap(capabilities::FOWNER, 0, 1001));
        assert!(!c.has_cap(capabilities::NET_ADMIN));
    }
    #[test]
    fn inherited_uts_and_network_keep_their_original_user_namespace_owner() {
        let mut parent = Vfs::default();
        parent.configure_network(NetworkMode::Loopback).unwrap();
        let old_socket = parent.socket(2, 2, 0).unwrap();
        let original = parent.socket_operation(old_socket).unwrap();
        let mut c = parent.clone();
        c.unshare_user().unwrap();
        assert_eq!(c.set_uts_name(false, b"no"), Err(Errno(1)));
        assert!(!c.descriptor_factory().can_admin_network());
        assert!(!c
            .credentials
            .has_ns_cap(original.user_namespace(), capabilities::NET_ADMIN));
        c.unshare_uts().unwrap();
        c.set_uts_name(false, b"child").unwrap();
        assert_ne!(parent.uts_name(false), b"child");
        c.unshare_net().unwrap();
        assert!(c.descriptor_factory().can_admin_network());
        assert!(!c
            .credentials
            .has_ns_cap(original.user_namespace(), capabilities::NET_ADMIN));
    }
    #[test]
    fn overflow_sysctls_belong_to_each_environment_and_follow_live_mappings() {
        let mut v = Vfs::default();
        v.set_runtime_info(1, RuntimeInfo::default());
        let fd = v
            .open_at(AT_FDCWD, b"/proc/sys/kernel/overflowuid", 2, 0)
            .unwrap();
        let gid = v
            .open_at(AT_FDCWD, b"/proc/sys/kernel/overflowgid", 2, 0)
            .unwrap();
        let file = v.open_at(AT_FDCWD, b"/owner", 0x42, 0o600).unwrap();
        let mut child = v.clone();
        child.unshare_user().unwrap();
        assert_eq!(v.pread(fd, 32, 0).unwrap(), b"65534\n");
        assert_eq!(v.pwrite(fd, b"65536", 0), Err(Errno(22)));
        assert_eq!(v.pwrite(fd, b"0", 0), Ok(1));
        assert_eq!(v.pwrite(gid, b"65535", 0), Ok(5));
        assert_eq!(child.pread(gid, 32, 0).unwrap(), b"65535\n");
        assert_eq!(child.pwrite(fd, b"123", 0), Err(Errno(13)));
        let c = &child.credentials;
        assert_eq!(c.local_id(false, c.uid), 0);
        assert_eq!(c.user_namespace.to_global(false, 0), None);
        assert_eq!(c.user_namespace.from_global(false, c.uid), None);
        assert_eq!(
            &child.stat_fd(file).unwrap()[24..32],
            &[0, 0, 0, 0, 255, 255, 0, 0]
        );
        let map = MapFile::new(
            v.credentials.user_namespace.clone(),
            c.clone(),
            MapKind::Uid,
        );
        assert_eq!(
            map.read(0, 100).unwrap(),
            b"         0 4294967295 4294967295\n"
        );
        for (kind, text) in [(MapKind::Uid, b"71 0 1"), (MapKind::Gid, b"72 0 1")] {
            MapFile::new(c.user_namespace.clone(), v.credentials.clone(), kind)
                .write(text, 0, &v.credentials)
                .unwrap();
        }
        assert_eq!(
            &child.stat_fd(file).unwrap()[24..32],
            &[71, 0, 0, 0, 72, 0, 0, 0]
        );
        assert_eq!(c.local_id(false, u32::MAX), 0);
        assert_eq!(Vfs::default().credentials.local_id(false, u32::MAX), 65534);
    }

    #[test]
    fn metadata_translation_observes_late_maps_without_changing_inode_ids() {
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/mapped-stat", 0x242, 0o600).unwrap();
        v.unshare_user().unwrap();
        assert_eq!(
            u32::from_le_bytes(v.stat_fd(fd).unwrap()[24..28].try_into().unwrap()),
            65534
        );
        write(&v.credentials, MapKind::Uid, b"123 0 1").unwrap();
        write(&v.credentials, MapKind::Groups, b"deny").unwrap();
        write(&v.credentials, MapKind::Gid, b"456 0 1").unwrap();
        let bytes = v.stat_fd(fd).unwrap();
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 123);
        assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 456);
        assert_eq!(v.credentials.uid, 0);
    }
    fn snapshot(v: &mut Vfs) {
        v.set_runtime_info(
            1,
            RuntimeInfo {
                processes: vec![ProcessInfo {
                    pid: 1,
                    tgid: 1,
                    credentials: v.credentials.clone(),
                    fds: v.fd_snapshot(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
    }
    #[test]
    fn proc_map_ofd_retains_its_namespace_and_reopen_uses_new_opener() {
        let mut v = Vfs::default();
        snapshot(&mut v);
        let initial = v.open_at(AT_FDCWD, b"/proc/self/uid_map", 2, 0).unwrap();
        v.unshare_user().unwrap();
        snapshot(&mut v);
        let uid = v.open_at(AT_FDCWD, b"/proc/self/uid_map", 2, 0).unwrap();
        assert_eq!(v.read(uid, 128).unwrap(), b"");
        assert_eq!(v.write(initial, b"0 0 1"), Err(Errno(1)));
        assert_eq!(v.write(uid, b"123 0 1"), Ok(7));
        v.seek(uid, 0, 0).unwrap();
        assert_eq!(
            v.read(uid, 128).unwrap(),
            b"       123          0          1\n"
        );
        // A new open file captures the new opener, while dup/SCM_RIGHTS keep
        // the old opener. Retain the original target even after its task exits.
        let map = MapFile::new(
            v.credentials.user_namespace.clone(),
            Credentials::default(),
            MapKind::Uid,
        );
        assert!(map.opener.user_namespace.is_initial());
        assert_eq!(
            map.reopen(&v.credentials).opener.user_namespace,
            v.credentials.user_namespace
        );
        let mut outsider = Credentials::user(2000, 2000);
        outsider.enter_user_namespace(
            UserNamespace::create(&outsider, &Arc::new(UserNamespaceLimits::new(1024))).unwrap(),
        );
        assert_eq!(map.write(b"0 0 1", 0, &outsider), Err(Errno(1)));
    }
    #[test]
    fn nsfs_owner_queries_and_setns_cannot_escape_user_namespace() {
        let mut v = Vfs::default();
        snapshot(&mut v);
        let initial = v.open_at(AT_FDCWD, b"/proc/self/ns/user", 0, 0).unwrap();
        v.unshare_user().unwrap();
        snapshot(&mut v);
        let current = v.open_at(AT_FDCWD, b"/proc/self/ns/user", 0, 0).unwrap();
        assert_eq!(v.namespace_ioctl(current, 0xb702), Err(Errno(1)));
        assert_eq!(v.namespace_owner_uid(current), Ok(65534));
        assert!(matches!(
            v.setns_task(initial, CLONE_NEWUSER, true),
            TaskNamespaceOwnerAttempt::Complete(Err(Errno(1)))
        ));
        assert!(matches!(
            v.setns_task(current, CLONE_NEWUSER, true),
            TaskNamespaceOwnerAttempt::Complete(Err(Errno(22)))
        ));
        assert!(matches!(
            v.setns_task(current, CLONE_NEWUSER, false),
            TaskNamespaceOwnerAttempt::Complete(Err(Errno(22)))
        ));
        own_maps(&v.credentials, 0, 0);
        assert_eq!(v.namespace_owner_uid(current), Ok(0));
        v.unshare_uts().unwrap();
        snapshot(&mut v);
        let uts = v.open_at(AT_FDCWD, b"/proc/self/ns/uts", 0, 0).unwrap();
        let owner = v.namespace_ioctl(uts, 0xb701).unwrap();
        assert_eq!(v.namespace_owner_uid(owner), Ok(0));
    }
    #[test]
    fn inherited_tun_control_keeps_its_network_owner_after_unshare() {
        let mut v = Vfs::default();
        snapshot(&mut v);
        v.configure_network(NetworkMode::Loopback).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/dev/net/tun", 2, 0).unwrap();
        let original = v.tun_file(fd).unwrap().unwrap();
        v.unshare_user().unwrap();
        v.unshare_net().unwrap();
        assert!(!v
            .credentials
            .has_ns_cap(original.user_namespace(), capabilities::NET_ADMIN));
        let next = v.open_at(AT_FDCWD, b"/dev/net/tun", 2, 0).unwrap();
        assert!(v.credentials.has_ns_cap(
            v.tun_file(next).unwrap().unwrap().user_namespace(),
            capabilities::NET_ADMIN
        ));
        assert!(v
            .tun_file(fd)
            .unwrap()
            .unwrap()
            .user_namespace()
            .is_initial());
    }
}
