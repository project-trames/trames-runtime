// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux namespace identities are owned objects, never host namespace handles.
use super::*;
use core::sync::atomic::{AtomicU64, Ordering};
use task_credentials::namespace::transition::{Join, Target};

pub use task_credentials::namespace::transition::CLONE_NEWCGROUP;
pub use task_credentials::namespace::transition::CLONE_NEWIPC;
pub use task_credentials::namespace::transition::CLONE_NEWNET;
pub use task_credentials::namespace::transition::CLONE_NEWUTS;
use user_namespace::{NamespaceCharge, NamespaceKind};
static NEXT_INODE: AtomicU64 = AtomicU64::new(0xf000_0000);

fn next_inode() -> Result<u64> {
    NEXT_INODE
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| Errno(28))
}

/// A network identity owns both its IP stack and abstract Unix address space.
/// Existing socket FDs retain their creating stack after unshare/setns.
pub(super) struct RootNetwork {
    pub(super) user_namespace: UserNamespace,
    pub(super) sys_super: fs_data::SuperSlot,
    inode: u64,
    network: trames_shared::state::Slot<trames_net::Network>,
    pub local: ipc::LocalNamespace,
    _charge: Option<Arc<NamespaceCharge>>,
}
impl RootNetwork {
    // Both backends clone only their namespace handles. Never run transport
    // controls or format sysctl output while holding the publication slot.
    pub(super) fn stack(&self) -> trames_net::Network {
        self.network.with(|network| network.clone())
    }
    pub(super) fn publish_stack(&self, stack: trames_net::Network) {
        self.network.replace(stack);
    }
}
impl Default for RootNetwork {
    fn default() -> Self {
        Self {
            user_namespace: UserNamespace::default(),
            sys_super: Default::default(),
            inode: NEXT_INODE.fetch_add(1, Ordering::Relaxed),
            network: trames_shared::state::Slot::default(),
            local: Default::default(),
            _charge: None,
        }
    }
}
pub(super) struct IpcNamespace {
    pub messages: crate::sysv_message::Messages,
    pub shm: crate::sysv_shm::Segments,
    pub semaphores: crate::sysv_semaphore::Semaphores,
    pub(super) user_namespace: UserNamespace,
    inode: u64,
    pub mqueue: mounts::SharedRamFs,
    pub queue_accounts: Arc<posix_mq::Accounts>,
    _charge: Option<NamespaceCharge>,
}
impl Default for IpcNamespace {
    fn default() -> Self {
        Self {
            messages: Default::default(),
            semaphores: Default::default(),
            shm: Default::default(),
            user_namespace: UserNamespace::default(),
            inode: NEXT_INODE.fetch_add(1, Ordering::Relaxed),
            mqueue: Default::default(),
            queue_accounts: Default::default(),
            _charge: None,
        }
    }
}
pub(super) struct CgroupNamespace {
    pub(super) user_namespace: UserNamespace,
    inode: u64,
    pub root: Option<NodeRef>,
    pub path: Vec<u8>,
    _charge: Option<NamespaceCharge>,
}
pub(super) fn relative_cgroup_path(root: &[u8], path: &[u8]) -> Vec<u8> {
    if root == b"/" {
        return path.to_vec();
    }
    let components = |p: &[u8]| {
        p.split(|b| *b == b'/')
            .filter(|p| !p.is_empty())
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>()
    };
    let root = components(root);
    let target = components(path);
    let common = root.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let mut parts = vec![b"..".to_vec(); root.len() - common];
    parts.extend_from_slice(&target[common..]);
    let mut out = b"/".to_vec();
    out.extend(parts.join(&b'/'));
    out
}
impl Default for CgroupNamespace {
    fn default() -> Self {
        Self {
            user_namespace: UserNamespace::default(),
            inode: NEXT_INODE.fetch_add(1, Ordering::Relaxed),
            root: None,
            path: b"/".to_vec(),
            _charge: None,
        }
    }
}

#[derive(Default)]
struct UtsFamily {
    // The kernel has one poll counter per sysctl table entry. Names themselves
    // belong to each UTS namespace, notifications span this guest kernel.
    changes: [trames_shared::Published<Arc<readiness::ProcEvents>>; 2],
}
// Linux __NEW_UTS_LEN. The explicit length preserves embedded NULs
// supplied to sethostname/setdomainname until a sysctl string write.
#[derive(Clone, Copy)]
struct UtsName {
    bytes: [u8; 64],
    len: u8,
}
impl UtsName {
    fn new(input: &[u8]) -> Self {
        let mut bytes = [0; 64];
        bytes[..input.len()].copy_from_slice(input);
        Self {
            bytes,
            len: input.len() as u8,
        }
    }
    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}
struct Uts {
    pub(super) user_namespace: UserNamespace,
    inode: u64,
    names: trames_shared::state::Slot<[UtsName; 2]>,
    _charge: Option<NamespaceCharge>,
    family: Arc<UtsFamily>,
}
#[derive(Clone)]
pub struct UtsNamespace(Arc<Uts>);
impl Default for UtsNamespace {
    fn default() -> Self {
        Self::new(
            [UtsName::new(b"trames"), UtsName::new(b"(none)")],
            Arc::default(),
        )
        .expect("initial UTS namespace")
    }
}
impl UtsNamespace {
    fn new(names: [UtsName; 2], family: Arc<UtsFamily>) -> Result<Self> {
        Self::with_owner(names, family, UserNamespace::default(), None)
    }
    fn with_owner(
        names: [UtsName; 2],
        family: Arc<UtsFamily>,
        user_namespace: UserNamespace,
        charge: Option<NamespaceCharge>,
    ) -> Result<Self> {
        let inode = next_inode()?;
        Ok(Self(Arc::new(Uts {
            user_namespace,
            inode,
            names: trames_shared::state::Slot::new(names),
            _charge: charge,
            family,
        })))
    }
    pub fn id(&self) -> u64 {
        self.0.inode
    }
    pub fn name(&self, domain: bool) -> Vec<u8> {
        self.0
            .names
            .with(|names| names[usize::from(domain)])
            .as_bytes()
            .to_vec()
    }
    pub(super) fn watch_name(&self, domain: bool) -> Arc<readiness::ProcWatch> {
        self.0.family.changes[usize::from(domain)]
            .get_or_publish(Default::default)
            .watch(poll_mask::READ_NORMAL | poll_mask::WRITE_NORMAL)
    }
    pub(super) fn notify_name(&self, domain: bool) {
        if let Some(events) = self.0.family.changes[usize::from(domain)].get() {
            events.changed();
        }
    }
    pub(super) fn write_sysctl(&self, domain: bool, bytes: &[u8], offset: &mut u64) {
        if bytes.is_empty() || *offset > 64 {
            return;
        }
        let start = *offset as usize;
        let input = &bytes[..bytes.len().min(64 - start)];
        let end = input
            .iter()
            .position(|&b| b == 0 || b == b'\n')
            .unwrap_or(input.len());
        let suffix = UtsName::new(&input[..end]);
        let written = self.0.names.with(|names| {
            let name = &mut names[usize::from(domain)];
            if start > name.len as usize || name.bytes[..start].contains(&0) {
                return false;
            }
            name.bytes[start..start + end].copy_from_slice(suffix.as_bytes());
            name.len = (start + end) as u8;
            true
        });
        if written {
            *offset += bytes.len() as u64;
        }
    }
    fn copy(&self, owner: UserNamespace, charge: NamespaceCharge) -> Result<Self> {
        Self::with_owner(
            self.0.names.get(),
            self.0.family.clone(),
            owner,
            Some(charge),
        )
    }
    fn inode(&self) -> u64 {
        if self.0._charge.is_none() {
            0xefff_fffe
        } else {
            self.id()
        }
    }
    pub(super) fn label(&self) -> Vec<u8> {
        format!("uts:[{}]", self.inode()).into_bytes()
    }
}
/// The UTS object is live and shared; only mutation authority is frozen for
/// a worker epoch. Credentials/unshare/setns still commit at the task boundary.
#[derive(Clone)]
pub struct UtsAccess {
    namespace: UtsNamespace,
    authorized: bool,
}
impl UtsAccess {
    pub fn writable(&self) -> Result<()> {
        if self.authorized {
            Ok(())
        } else {
            Err(Errno(1))
        }
    }
    pub fn names(&self) -> [Vec<u8>; 2] {
        self.namespace
            .0
            .names
            .get()
            .map(|name| name.as_bytes().to_vec())
    }
    pub fn set(&self, domain: bool, name: &[u8]) -> Result<()> {
        self.writable()?;
        if name.len() > 64 {
            return Err(Errno(22));
        }
        let value = UtsName::new(name);
        self.namespace
            .0
            .names
            .with(|names| names[usize::from(domain)] = value);
        self.namespace.notify_name(domain);
        Ok(())
    }
}

#[derive(Clone)]
pub(super) enum NamespaceHandle {
    User(UserNamespace),
    Uts(UtsNamespace),
    Mount(MountNamespace),
    Pid(PidNamespace),
    Net(Arc<RootNetwork>),
    Ipc(Arc<IpcNamespace>),
    Cgroup(Arc<CgroupNamespace>),
}
// A captured namespace has the same identity and ABI as the live handle.
// A mount projection must first be upgraded to its original table.
pub(super) type SharedNamespace = NamespaceHandle;
impl NamespaceHandle {
    pub(super) fn capture(namespace: &Self) -> Option<Self> {
        Some(match namespace {
            Self::Mount(n) => Self::Mount(n.original()?),
            other => other.clone(),
        })
    }
    pub(super) fn complete(&self) -> bool {
        true
    }
    pub(super) fn owner_projection(&self) -> Option<Self> {
        Some(self.clone())
    }
    /// Linux nsfs reserves fixed inode numbers for initial namespaces.
    /// Keep registry keys and mount ordering internal to their owners.
    pub fn id(&self) -> u64 {
        match self {
            Self::User(n) => n.id(),
            Self::Uts(n) => n.inode(),
            Self::Mount(n) => n.nsfs_inode(),
            Self::Pid(n) => n.nsfs_inode(),
            Self::Net(n) if n._charge.is_none() => 0xefff_fff9,
            Self::Ipc(n) if n._charge.is_none() => 0xefff_ffff,
            Self::Cgroup(n) if n._charge.is_none() => 0xefff_fffb,
            Self::Net(n) => n.inode,
            Self::Ipc(n) => n.inode,
            Self::Cgroup(n) => n.inode,
        }
    }
    pub(super) fn owner(&self) -> UserNamespace {
        match self {
            Self::User(n) => n.parent().unwrap_or_default(),
            Self::Uts(n) => n.0.user_namespace.clone(),
            Self::Mount(n) => n.0.borrow().user_namespace.clone(),
            Self::Pid(n) => n.0.user_namespace.clone(),
            Self::Net(n) => n.user_namespace.clone(),
            Self::Ipc(n) => n.user_namespace.clone(),
            Self::Cgroup(n) => n.user_namespace.clone(),
        }
    }
    pub fn kind(&self) -> u64 {
        match self {
            Self::User(_) => CLONE_NEWUSER,
            Self::Uts(_) => CLONE_NEWUTS,
            Self::Mount(_) => CLONE_NEWNS,
            Self::Pid(_) => CLONE_NEWPID,
            Self::Net(_) => CLONE_NEWNET,
            Self::Ipc(_) => CLONE_NEWIPC,
            Self::Cgroup(_) => CLONE_NEWCGROUP,
        }
    }
    pub fn label(&self) -> Vec<u8> {
        match self {
            Self::User(n) => format!("user:[{}]", n.id()).into_bytes(),
            Self::Uts(n) => n.label(),
            Self::Mount(_) => format!("mnt:[{}]", self.id()).into_bytes(),
            Self::Pid(n) => n.label(),
            Self::Net(_) => format!("net:[{}]", self.id()).into_bytes(),
            Self::Ipc(_) => format!("ipc:[{}]", self.id()).into_bytes(),
            Self::Cgroup(_) => format!("cgroup:[{}]", self.id()).into_bytes(),
        }
    }
}

#[derive(Clone, Default)]
pub struct NamespaceSnapshot {
    user: user_namespace::WeakUserNamespace,
    uts: alloc::sync::Weak<Uts>,
    pub(super) net: alloc::sync::Weak<RootNetwork>,
    ipc: alloc::sync::Weak<IpcNamespace>,
    cgroup: alloc::sync::Weak<CgroupNamespace>,
    pub(super) pid: alloc::sync::Weak<pid_namespace::PidSpace>,
    pub(super) pid_children: alloc::sync::Weak<pid_namespace::PidSpace>,
    pub(super) mount: alloc::sync::Weak<mounts::MountTable>,
    pub(super) root: Option<(alloc::sync::Weak<Mount>, alloc::sync::Weak<Inode>)>,
}

/// Weak original namespace resources for a dynamic proc observer. Metadata
/// does not retain a task or namespace; an accepted nsfs open acquires authority.
#[derive(Clone, Default)]
pub struct SharedNamespaceSnapshot {
    user: user_namespace::WeakUserNamespace,
    uts: alloc::sync::Weak<Uts>,
    net: alloc::sync::Weak<RootNetwork>,
    ipc: alloc::sync::Weak<IpcNamespace>,
    cgroup: alloc::sync::Weak<CgroupNamespace>,
    pid: alloc::sync::Weak<pid_namespace::PidSpace>,
    pid_children: alloc::sync::Weak<pid_namespace::PidSpace>,
    mount: alloc::sync::Weak<mounts::MountTable>,
    root: Option<(
        alloc::sync::Weak<mounts::MountData>,
        alloc::sync::Weak<Inode>,
    )>,
}

/// Query-local lifetime for freshly projected weak namespace metadata.
/// It is never stored in a shared task directory or transferred independently.
pub struct NamespaceProjection {
    pub(super) _mount: Option<MountNamespace>,
    pub(super) _root: Option<Arc<Mount>>,
}
impl NamespaceSnapshot {
    pub fn shared(&self) -> SharedNamespaceSnapshot {
        SharedNamespaceSnapshot {
            user: self.user.clone(),
            uts: self.uts.clone(),
            net: self.net.clone(),
            ipc: self.ipc.clone(),
            cgroup: self.cgroup.clone(),
            pid: self.pid.clone(),
            pid_children: self.pid_children.clone(),
            mount: self
                .mount
                .upgrade()
                .and_then(|n| MountNamespace(n).original())
                .map_or_else(alloc::sync::Weak::new, |n| Arc::downgrade(&n.0)),
            root: self
                .root
                .as_ref()
                .and_then(|(m, n)| Some((Arc::downgrade(&m.upgrade()?.shared), n.clone()))),
        }
    }
}
/// Strong references for one accepted pidfd setns, in Linux validation order.
pub struct PidfdNamespaces(pub(super) Vec<NamespaceHandle>);

impl SharedNamespaceSnapshot {
    pub(super) fn select(&self, flags: u64) -> Result<PidfdNamespaces> {
        let join = Join::pidfd(flags).map_err(Errno)?;
        let mut handles = Vec::with_capacity(flags.count_ones() as usize);
        for kind in join.kinds() {
            handles.push(match kind {
                CLONE_NEWUSER => {
                    NamespaceHandle::User(UserNamespace::upgrade(&self.user).map_err(|_| Errno(3))?)
                }
                CLONE_NEWNS => {
                    NamespaceHandle::Mount(MountNamespace(self.mount.upgrade().ok_or(Errno(3))?))
                }
                CLONE_NEWUTS => {
                    NamespaceHandle::Uts(UtsNamespace(self.uts.upgrade().ok_or(Errno(3))?))
                }
                CLONE_NEWIPC => NamespaceHandle::Ipc(self.ipc.upgrade().ok_or(Errno(3))?),
                CLONE_NEWPID => {
                    NamespaceHandle::Pid(PidNamespace(self.pid.upgrade().ok_or(Errno(3))?))
                }
                CLONE_NEWCGROUP => NamespaceHandle::Cgroup(self.cgroup.upgrade().ok_or(Errno(3))?),
                CLONE_NEWNET => NamespaceHandle::Net(self.net.upgrade().ok_or(Errno(3))?),
                _ => unreachable!("validated namespace kind"),
            });
        }
        Ok(PidfdNamespaces(handles))
    }

    pub fn metadata(&self) -> NamespaceSnapshot {
        NamespaceSnapshot {
            user: self.user.clone(),
            uts: self.uts.clone(),
            net: self.net.clone(),
            ipc: self.ipc.clone(),
            cgroup: self.cgroup.clone(),
            pid: self.pid.clone(),
            pid_children: self.pid_children.clone(),
            mount: alloc::sync::Weak::new(),
            root: None,
        }
    }
    pub fn project(&self) -> (NamespaceSnapshot, Arc<NamespaceProjection>) {
        let mount = self
            .mount
            .upgrade()
            .map(|table| MountNamespace(mounts::MountTable::projection(&table)));
        let mut cache = BTreeMap::new();
        if let Some(namespace) = &mount {
            for m in &namespace.0.borrow().mounts {
                cache.insert(Arc::as_ptr(&m.shared) as usize, m.clone());
            }
        }
        let root = self.root.as_ref().and_then(|(mount, node)| {
            Some((
                Mount::query_projection(mount.upgrade()?, &mut cache),
                node.clone(),
            ))
        });
        let snapshot = NamespaceSnapshot {
            user: self.user.clone(),
            uts: self.uts.clone(),
            net: self.net.clone(),
            ipc: self.ipc.clone(),
            cgroup: self.cgroup.clone(),
            pid: self.pid.clone(),
            pid_children: self.pid_children.clone(),
            mount: mount
                .as_ref()
                .map_or_else(alloc::sync::Weak::new, |n| Arc::downgrade(&n.0)),
            root: root.as_ref().map(|(m, n)| (Arc::downgrade(m), n.clone())),
        };
        (
            snapshot,
            Arc::new(NamespaceProjection {
                _mount: mount,
                _root: root.map(|(m, _)| m),
            }),
        )
    }
}

impl Vfs {
    /// PIDFD joins need the active namespace bindings only. Avoid projecting
    /// mount topology or looking up root/cwd when publishing a task.
    pub fn pidfd_namespace_source(&self) -> SharedNamespaceSnapshot {
        SharedNamespaceSnapshot {
            user: self.credentials.user_namespace.weak(),
            uts: Arc::downgrade(&self.uts.0),
            net: Arc::downgrade(&self.root_network),
            ipc: Arc::downgrade(&self.ipc_namespace),
            cgroup: Arc::downgrade(&self.cgroup_namespace),
            pid: Arc::downgrade(&self.pid_ns.0),
            mount: self
                .mounts
                .as_ref()
                .and_then(MountNamespace::original)
                .map_or_else(Default::default, |ns| Arc::downgrade(&ns.0)),
            ..Default::default()
        }
    }
    pub fn namespace_snapshot(&self) -> NamespaceSnapshot {
        let paths = self.context.paths.borrow();
        NamespaceSnapshot {
            user: self.credentials.user_namespace.weak(),
            uts: Arc::downgrade(&self.uts.0),
            net: Arc::downgrade(&self.root_network),
            ipc: Arc::downgrade(&self.ipc_namespace),
            cgroup: Arc::downgrade(&self.cgroup_namespace),
            pid: Arc::downgrade(&self.pid_ns.0),
            pid_children: Arc::downgrade(&self.pid_children.0),
            mount: self
                .mounts
                .as_ref()
                .map_or_else(alloc::sync::Weak::new, |n| Arc::downgrade(&n.0)),
            root: paths.root_mount.as_ref().map(|m| {
                (
                    Arc::downgrade(m),
                    Arc::downgrade(paths.root_node.as_ref().unwrap_or(&m.root)),
                )
            }),
        }
    }
    pub fn unshare_net(&mut self) -> Result<()> {
        if !self.credentials.has_local_cap(capabilities::SYS_ADMIN) {
            return Err(Errno(1));
        }
        let charge = Arc::new(self.charge_namespace(NamespaceKind::Network)?);
        let inode = next_inode()?;
        // Sockets can keep the stack alive after the last nsfs handle closes.
        let network = self
            .network
            .isolated_with_owner(charge.clone())
            .map_err(|e| Errno(e.0))?;
        self.root_network = Arc::new(RootNetwork {
            user_namespace: self.credentials.user_namespace.clone(),
            sys_super: Default::default(),
            inode,
            network: trames_shared::state::Slot::new(network.clone()),
            local: Default::default(),
            _charge: Some(charge),
        });
        self.network = network;
        Ok(())
    }
    pub fn unshare_ipc(&mut self) -> Result<()> {
        if !self.credentials.has_local_cap(capabilities::SYS_ADMIN) {
            return Err(Errno(1));
        }
        let charge = self.charge_namespace(NamespaceKind::Ipc)?;
        let inode = next_inode()?;
        self.ipc_namespace = Arc::new(IpcNamespace {
            messages: Default::default(),
            semaphores: Default::default(),
            shm: Default::default(),
            user_namespace: self.credentials.user_namespace.clone(),
            inode,
            mqueue: Default::default(),
            queue_accounts: self.ipc_namespace.queue_accounts.clone(),
            _charge: Some(charge),
        });
        Ok(())
    }
    pub fn unshare_cgroup(&mut self) -> Result<()> {
        self.unshare_cgroup_at(None)
    }
    pub fn unshare_cgroup_at(&mut self, target: Option<&CgroupDestination>) -> Result<()> {
        if !self.credentials.has_local_cap(capabilities::SYS_ADMIN) {
            return Err(Errno(1));
        }
        let charge = self.charge_namespace(NamespaceKind::Cgroup)?;
        let (path, root) = self.cgroup_root_for_namespace(target)?;
        let inode = next_inode()?;
        self.cgroup_namespace = Arc::new(CgroupNamespace {
            user_namespace: self.credentials.user_namespace.clone(),
            inode,
            root: Some(root),
            path,
            _charge: Some(charge),
        });
        Ok(())
    }
    #[cfg(test)]
    pub(super) fn cgroup_view_path(&self, path: &[u8]) -> Vec<u8> {
        relative_cgroup_path(&self.cgroup_namespace.path, path)
    }
    pub fn unshare_uts(&mut self) -> Result<()> {
        if !self.credentials.has_local_cap(capabilities::SYS_ADMIN) {
            return Err(Errno(1));
        }
        self.uts = self.uts.copy(
            self.credentials.user_namespace.clone(),
            self.charge_namespace(NamespaceKind::Uts)?,
        )?;
        Ok(())
    }
    pub fn set_uts_name(&mut self, domain: bool, name: &[u8]) -> Result<()> {
        self.uts_capability().set(domain, name)
    }
    pub fn uts_capability(&self) -> UtsAccess {
        UtsAccess {
            namespace: self.uts.clone(),
            authorized: self
                .credentials
                .has_ns_cap(&self.uts.0.user_namespace, capabilities::SYS_ADMIN),
        }
    }
    pub fn uts_name(&self, domain: bool) -> Vec<u8> {
        self.uts.name(domain)
    }
    pub fn setns(&mut self, fd: u32, kind: u64) -> Result<()> {
        let ns = self
            .descriptor(fd)?
            .open
            .borrow()
            .namespace
            .clone()
            .ok_or(Errno(22))?;
        self.set_namespace(ns, kind, true)
    }
    pub(super) fn authorize_join(
        &self,
        join: Join,
        targets: &[NamespaceHandle],
        single_threaded: bool,
    ) -> Result<()> {
        join.authorize(&self.credentials, single_threaded, || self.context_shared(),
            targets.iter().map(|ns| Target {
                kind: ns.kind(),
                authority: match ns {
                    NamespaceHandle::User(user) => user.clone(),
                    _ => ns.owner(),
                },
                pid_descendant: !matches!(ns, NamespaceHandle::Pid(pid) if !self.pid_ns.contains(pid)),
            })).map_err(Errno)
    }
    pub(super) fn check_namespace(
        &self,
        ns: &NamespaceHandle,
        kind: u64,
        single_threaded: bool,
    ) -> Result<()> {
        let join = Join::descriptor(kind, ns.kind()).map_err(Errno)?;
        self.authorize_join(join, core::slice::from_ref(ns), single_threaded)
    }
    pub(super) fn set_namespace(
        &mut self,
        ns: NamespaceHandle,
        kind: u64,
        single_threaded: bool,
    ) -> Result<()> {
        self.check_namespace(&ns, kind, single_threaded)?;
        self.install_single_namespace(ns)
    }
    pub(super) fn install_single_namespace(&mut self, ns: NamespaceHandle) -> Result<()> {
        let ipc = matches!(ns, NamespaceHandle::Ipc(_));
        self.install_namespace(ns)?;
        if ipc {
            self.retire_sem_undo(self.lock_owner);
        }
        Ok(())
    }
    pub(super) fn install_namespace(&mut self, ns: NamespaceHandle) -> Result<()> {
        match ns {
            NamespaceHandle::User(ns) => self.credentials.enter_user_namespace(ns),
            NamespaceHandle::Net(ns) => {
                self.network = ns.stack();
                self.root_network = ns;
            }
            NamespaceHandle::Ipc(ns) => self.ipc_namespace = ns,
            NamespaceHandle::Cgroup(ns) => self.cgroup_namespace = ns,
            NamespaceHandle::Uts(ns) => self.uts = ns,
            NamespaceHandle::Pid(ns) => {
                self.pid_children = ns;
            }
            NamespaceHandle::Mount(ns) => {
                let ns = ns.original().ok_or(Errno(2))?;
                let (root, mounts) = {
                    let table = ns.0.borrow();
                    (table.root.clone(), table.mounts.clone())
                };
                self.register_mounts(&mounts)?;
                self.mounts = Some(ns);
                self.context.paths.edit(fs_context::Update::Both, |paths| {
                    // A previous host-directory lease cannot resolve a path
                    // under the newly installed namespace's root.
                    *paths = fs_context::Paths {
                        root_node: Some(root.root.clone()),
                        cwd_node: Some(root.root.clone()),
                        root_mount: Some(root.clone()),
                        cwd_mount: Some(root.clone()),
                        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                        host_cwd: None,
                        #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                        host_root: None,
                    };
                });
            }
        }
        Ok(())
    }
    pub fn namespace_type(&self, fd: u32) -> Result<Option<u64>> {
        Ok(self
            .descriptor(fd)?
            .open
            .borrow()
            .namespace
            .as_ref()
            .map(NamespaceHandle::kind))
    }
    pub(super) fn namespace_target_released(process: &ProcessInfo, kind: &[u8]) -> bool {
        // exit_task_namespaces drops nsproxy. Credentials and the active PID
        // namespace remain observable until the zombie is reaped.
        process.state == 'Z' && !matches!(kind, b"user" | b"pid")
    }
    pub(super) fn namespace_for_path(
        &self,
        path: &ResolvedPath,
    ) -> Result<Option<NamespaceHandle>> {
        if let Some(ns) = path.mount.as_ref().and_then(|m| m.namespace.clone()) {
            return Ok(Some(ns));
        }
        let Some(rest) = path.strip_prefix(b"/proc/") else {
            return Ok(None);
        };
        let parts: Vec<_> = rest.split(|b| *b == b'/').collect();
        let (group, pid, kind) = match parts.as_slice() {
            [pid, b"ns", kind @ (b"user" | b"uts" | b"mnt" | b"pid" | b"pid_for_children" | b"net" | b"ipc"
            | b"cgroup")] => (None, *pid, *kind),
            [group, b"task", pid, b"ns", kind @ (b"user" | b"uts" | b"mnt" | b"pid" | b"pid_for_children" | b"net" | b"ipc"
            | b"cgroup")] => (Some(*group), *pid, *kind),
            _ => return Ok(None),
        };
        let parse = |p: &[u8]| {
            core::str::from_utf8(p)
                .ok()
                .and_then(|p| p.parse::<u32>().ok())
        };
        let pseudo = self.pseudo.borrow();
        if !pseudo.enabled {
            return Ok(None);
        }
        let runtime = self.proc_runtime(path, &pseudo.runtime);
        let process = runtime
            .processes
            .iter()
            .find(|p| Some(p.pid) == parse(pid) && group.is_none_or(|g| Some(p.tgid) == parse(g)))
            .ok_or(Errno(2))?;
        if !self.may_inspect(path, &runtime, process) {
            return Err(Errno(13));
        }
        if Self::namespace_target_released(process, kind) {
            return Err(Errno(2));
        }
        Ok(Some(match kind {
            b"user" => NamespaceHandle::User(UserNamespace::upgrade(&process.namespaces.user)?),
            b"net" => NamespaceHandle::Net(process.namespaces.net.upgrade().ok_or(Errno(2))?),
            b"ipc" => NamespaceHandle::Ipc(process.namespaces.ipc.upgrade().ok_or(Errno(2))?),
            b"cgroup" => {
                NamespaceHandle::Cgroup(process.namespaces.cgroup.upgrade().ok_or(Errno(2))?)
            }
            b"uts" => NamespaceHandle::Uts(UtsNamespace(
                process.namespaces.uts.upgrade().ok_or(Errno(2))?,
            )),
            b"pid" | b"pid_for_children" => NamespaceHandle::Pid(PidNamespace(
                if kind == b"pid" {
                    &process.namespaces.pid
                } else {
                    &process.namespaces.pid_children
                }
                .upgrade()
                .ok_or(Errno(2))?,
            )),
            _ => NamespaceHandle::Mount(
                MountNamespace(process.namespaces.mount.upgrade().ok_or(Errno(2))?)
                    .original()
                    .ok_or(Errno(2))?,
            ),
        }))
    }
    pub(super) fn namespace_description(
        &self,
        ns: NamespaceHandle,
        mount: Option<OpenMount>,
    ) -> OpenHandle {
        OpenHandle::new(OpenDescription {
            shared: Arc::new(SharedOpenDescription {
                _write_access: None,
                console: Default::default(),
                oom: None,
                sysctl_control: None,
                mount_file: None,
                runtime_file: None,
                socket: None,
                _disk_file: None,
                #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
                host_file: None,
                native_image: None,
                mount_resource: trames_shared::Published::new(),
                mount_use: Default::default(),
                directory_mount: Default::default(),
                namespace_resource: SharedNamespace::capture(&ns),
                landlock_denied: 0,
                link_credentials: None,
                file_authority: Default::default(),
                epoll_parents: Default::default(),
                socket_namespace: None,
                control: None,
                read_node: None,
                id: ns.id(),
                owner: (0, 0),
                kind: FdKind::Anonymous,
                flags: (0).into(),
                file_position: Arc::default(),
                flock: trames_shared::Published::new(),
                ofd_records: Default::default(),
                node: None,
                pipe: None,
                pty: None,
                local: None,
                bridge: None,
                kernel_log: None,
                notification: None,
            }),
            anonymous: None,
            namespace: Some(ns),
            mount,
        })
    }
    /// Linux chroot changes only fs.root. Existing cwd/dirfds remain capabilities.
    pub fn chroot(&mut self, path: &[u8]) -> Result<()> {
        if !self.credentials.has_local_cap(capabilities::SYS_CHROOT) {
            return Err(Errno(1));
        }
        let entry = self.resolve_entry_operation(
            AT_FDCWD,
            path,
            true,
            true,
            0,
            true,
            Some(ResolveOperation::Fuse(fuse::PathOperation::Chroot)),
            None,
        )?;
        let result = self.change_directory_resolved(entry, true);
        fuse::PathRetry::arm(
            self,
            AT_FDCWD,
            path,
            true,
            true,
            0,
            true,
            fuse::PathOperation::Chroot,
            None,
            true,
        );
        result
    }
}

pub(super) fn snapshot_label(snapshot: &NamespaceSnapshot, kind: &[u8]) -> Option<Vec<u8>> {
    match kind {
        b"user" => UserNamespace::upgrade(&snapshot.user)
            .ok()
            .map(|n| format!("user:[{}]", n.id()).into_bytes()),
        b"net" => snapshot
            .net
            .upgrade()
            .map(|ns| NamespaceHandle::Net(ns).label()),
        b"ipc" => snapshot
            .ipc
            .upgrade()
            .map(|ns| NamespaceHandle::Ipc(ns).label()),
        b"cgroup" => snapshot
            .cgroup
            .upgrade()
            .map(|ns| NamespaceHandle::Cgroup(ns).label()),
        b"uts" => snapshot.uts.upgrade().map(|ns| UtsNamespace(ns).label()),
        b"pid" => snapshot.pid.upgrade().map(|ns| PidNamespace(ns).label()),
        b"pid_for_children" => snapshot
            .pid_children
            .upgrade()
            .filter(|ns| {
                PidNamespace(ns.clone()).init() != 1 || !PidNamespace(ns.clone()).is_nested()
            })
            .map(|ns| PidNamespace(ns).label()),
        b"mnt" => snapshot
            .mount
            .upgrade()
            .map(|ns| NamespaceHandle::Mount(MountNamespace(ns)).label()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    fn snapshot(v: &mut Vfs) {
        v.set_runtime_info(
            1,
            RuntimeInfo {
                processes: vec![ProcessInfo {
                    pid: 1,
                    tgid: 1,
                    namespaces: v.namespace_snapshot(),
                    ..ProcessInfo::default()
                }],
                ..RuntimeInfo::default()
            },
        );
    }
    #[test]
    fn initial_nsfs_inodes_match_linux_through_proc_and_open_files() {
        let mut v = Vfs::default();
        snapshot(&mut v);
        for (name, inode) in [
            ("ipc", 0xefff_ffffu64),
            ("uts", 0xefff_fffe),
            ("user", 0xefff_fffd),
            ("pid", 0xefff_fffc),
            ("pid_for_children", 0xefff_fffc),
            ("cgroup", 0xefff_fffb),
            ("net", 0xefff_fff9),
            ("mnt", 0xefff_fff8),
        ] {
            let path = format!("/proc/self/ns/{name}");
            let kind = name.strip_suffix("_for_children").unwrap_or(name);
            assert_eq!(
                v.readlink_at(AT_FDCWD, path.as_bytes()).unwrap(),
                format!("{kind}:[{inode}]").as_bytes()
            );
            let fd = v.open_at(AT_FDCWD, path.as_bytes(), 0, 0).unwrap();
            let stat = v.stat_at(AT_FDCWD, path.as_bytes()).unwrap();
            assert_eq!(v.stat_fd(fd).unwrap(), stat, "{name}");
            assert_eq!(&stat[8..16], &inode.to_le_bytes(), "{name}");
            assert_eq!(
                v.fd_snapshot()
                    .into_iter()
                    .find(|f| f.fd == fd)
                    .unwrap()
                    .inode,
                inode,
                "{name}"
            );
            v.close(fd).unwrap();
        }
    }
    #[test]
    fn root_network_handle_binds_pins_and_reenters_without_creating_isolation() {
        let mut v = Vfs::default();
        snapshot(&mut v);
        assert!(v.accesses_proc(AT_FDCWD, b"/proc/self/ns/net"));
        let fd = v.open_at(AT_FDCWD, b"/proc/self/ns/net", 0, 0).unwrap();
        let before = v.stat_fd(fd).unwrap();
        assert_eq!(v.namespace_type(fd), Ok(Some(CLONE_NEWNET)));
        v.import_file(b"/network", vec![]).unwrap();
        v.mount(Some(b"/proc/self/ns/net"), b"/network", None, 4096, None)
            .unwrap();
        let bound = v.open_at(AT_FDCWD, b"/network", 0, 0).unwrap();
        assert_eq!(v.stat_fd(bound).unwrap(), before);
        assert_eq!(v.stat_at(AT_FDCWD, b"/network").unwrap(), before);
        assert_eq!(
            u64::from_le_bytes(v.statfs_at(b"/network").unwrap()[..8].try_into().unwrap()),
            0x6e736673
        );
        assert_eq!(v.read(bound, 1), Err(Errno(22)));
        assert_eq!(v.setns(bound, CLONE_NEWUTS), Err(Errno(22)));
        v.unshare_mounts().unwrap();
        v.umount(b"/network", 2).unwrap();
        v.close(fd).unwrap();
        v.setns(bound, CLONE_NEWNET).unwrap();
        assert_eq!(v.namespace_type(bound), Ok(Some(CLONE_NEWNET)));
        v.credentials = Credentials::user(1000, 1000);
        assert_eq!(v.setns(bound, CLONE_NEWNET), Err(Errno(1)));
    }
    #[test]
    fn isolated_network_has_private_ports_abstract_names_and_retains_old_fds() {
        let mut root = Vfs::default();
        root.configure_network(NetworkMode::Loopback).unwrap();
        snapshot(&mut root);
        let nsfd = root.open_at(AT_FDCWD, b"/proc/self/ns/net", 0, 0).unwrap();
        let server = root.socket(2, 1, 0).unwrap();
        let server = root.socket_fd(server).unwrap();
        server.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        server.listen(2).unwrap();
        let address = server.local_addr().unwrap();
        let old = root.socket(2, 1, 0).unwrap();
        let name = b"\x01\0\0isolated";
        let abstract_fd = root.socket(1, 1, 0).unwrap();
        let abstract_socket = root.local_socket(abstract_fd).unwrap().unwrap();
        root.local_bind(&abstract_socket, name).unwrap();
        abstract_socket.listen(2).unwrap();
        let old_abstract = root.socket(1, 1, 0).unwrap();
        let mut child = root.clone();
        child.unshare_net().unwrap();
        assert!(!child.loopback_up());
        assert!(child.network_info().is_none());
        assert_ne!(root.network.namespace_id(), child.network.namespace_id());
        let fd = child.socket(2, 1, 0).unwrap();
        let private = child.socket_fd(fd).unwrap();
        assert_eq!(private.bind(address), Err(trames_net::NetError(99)));
        child.set_loopback_up(true).unwrap();
        private.bind(address).unwrap();
        private.listen(2).unwrap();
        let client = child.socket(2, 1, 0).unwrap();
        let client = child.socket_fd(client).unwrap();
        assert_eq!(client.connect(address), Err(trames_net::NetError(115)));
        let end = trames_shared::time::Instant::now() + Duration::from_secs(2);
        let accepted = loop {
            if let Ok((s, _)) = private.accept() {
                break s;
            }
            assert!(trames_shared::time::Instant::now() < end);
            trames_net::wait(&[(private.clone(), 1)], Duration::from_millis(1)).unwrap();
        };
        assert_eq!(server.poll(1), Ok(0));
        client.send(b"private", 0, None).unwrap();
        let received = loop {
            if let Ok(r) = accepted.recv(7, 0) {
                break r.data;
            }
            assert!(trames_shared::time::Instant::now() < end);
            trames_net::wait(&[(accepted.clone(), 1)], Duration::from_millis(1)).unwrap();
        };
        assert_eq!(received, b"private");
        assert_eq!(
            client.info().unwrap().namespace_id,
            child.network.namespace_id()
        );
        assert_eq!(
            child.socket_fd(old).unwrap().info().unwrap().namespace_id,
            root.network.namespace_id()
        );
        let local = child.socket(1, 1, 0).unwrap();
        let local = child.local_socket(local).unwrap().unwrap();
        assert_eq!(child.local_connect(&local, name), Err(Errno(111)));
        child.local_bind(&local, name).unwrap();
        local.listen(1).unwrap();
        let inherited = child.local_socket(old_abstract).unwrap().unwrap();
        child.local_connect(&inherited, name).unwrap();
        assert!(abstract_socket.poll(1) & 1 != 0);
        assert_eq!(local.poll(1) & 1, 0);
        child.setns(nsfd, CLONE_NEWNET).unwrap();
        assert_eq!(child.network.namespace_id(), root.network.namespace_id());
        assert_eq!(private.local_addr(), Ok(address));
        child.credentials = Credentials::user(1000, 1000);
        let previous = child.network.namespace_id();
        assert_eq!(child.unshare_net(), Err(Errno(1)));
        assert_eq!(child.network.namespace_id(), previous);
    }
    #[test]
    fn ipc_namespace_mqueue_identity_and_pinned_mounts_are_independent() {
        let mut v = Vfs::default();
        snapshot(&mut v);
        let original = v.open_at(AT_FDCWD, b"/proc/self/ns/ipc", 0, 0).unwrap();
        v.mkdir_at(AT_FDCWD, b"/a", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/b", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/c", 0o755).unwrap();
        v.mount(None, b"/a", Some(b"mqueue"), 0, None).unwrap();
        let a = v.open_at(AT_FDCWD, b"/a", 0, 0).unwrap();
        v.unshare_ipc().unwrap();
        snapshot(&mut v);
        let own = v.open_at(AT_FDCWD, b"/proc/self/ns/ipc", 0, 0).unwrap();
        assert_ne!(
            v.stat_fd(original).unwrap()[8..16],
            v.stat_fd(own).unwrap()[8..16]
        );
        assert_eq!(v.namespace_type(own), Ok(Some(CLONE_NEWIPC)));
        v.mount(None, b"/b", Some(b"mqueue"), 0, None).unwrap();
        let b = v.open_at(AT_FDCWD, b"/b", 0, 0).unwrap();
        assert_ne!(v.stat_fd(a).unwrap()[0..8], v.stat_fd(b).unwrap()[0..8]);
        v.setns(original, 0).unwrap();
        v.mount(None, b"/c", Some(b"mqueue"), 0, None).unwrap();
        let c = v.open_at(AT_FDCWD, b"/c", 0, 0).unwrap();
        assert_eq!(v.stat_fd(a).unwrap()[0..8], v.stat_fd(c).unwrap()[0..8]);
    }
    #[test]
    fn somaxconn_stays_with_the_original_listener_and_control_file() {
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        snapshot(&mut v);
        let path = b"/proc/sys/net/core/somaxconn";
        let control = v.open_at(AT_FDCWD, path, 2, 0).unwrap();
        assert_eq!(v.read(control, 32).unwrap(), b"4096\n");
        v.seek(control, 0, 0).unwrap();
        assert_eq!(v.write(control, b"-1"), Err(Errno(22)));
        assert_eq!(v.write(control, b"0\n"), Ok(2));
        let fd = v.local_create(1, 0).unwrap();
        let server = v.local_socket(fd).unwrap().unwrap();
        let name = b"\x01\x00\0somaxconn";
        v.local_bind(&server, name).unwrap();
        v.local_listen(&server, u32::MAX).unwrap();
        let a = v.local_create(1, 0).unwrap();
        let b = v.local_create(1, 0).unwrap();
        let first = v.local_socket(a).unwrap().unwrap();
        let second = v.local_socket(b).unwrap().unwrap();
        v.local_connect(&first, name).unwrap();
        assert_eq!(v.local_connect(&second, name), Err(Errno(11)));
        v.seek(control, 0, 0).unwrap();
        v.write(control, b"512").unwrap();
        assert_eq!(v.local_connect(&second, name), Err(Errno(11)));
        v.local_listen(&server, u32::MAX).unwrap();
        v.local_connect(&second, name).unwrap();
        v.unshare_net().unwrap();
        let own = v.open_at(AT_FDCWD, path, 2, 0).unwrap();
        assert_eq!(v.read(own, 32).unwrap(), b"4096\n");
        v.seek(control, 0, 0).unwrap();
        assert_eq!(v.read(control, 32).unwrap(), b"512\n");
    }
    #[test]
    fn network_sysctls_pin_their_namespace_and_change_actual_ping_policy() {
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        snapshot(&mut v);
        let root = v.open_at(AT_FDCWD, b"/proc/self/ns/net", 0, 0).unwrap();
        let original = v
            .open_at(AT_FDCWD, b"/proc/sys/net/ipv4/ping_group_range", 2, 0)
            .unwrap();
        v.unshare_net().unwrap();
        assert_eq!(v.socket(2, 2, 1), Err(Errno(13)));
        let own = v
            .open_at(AT_FDCWD, b"/proc/sys/net/ipv4/ping_group_range", 2, 0)
            .unwrap();
        assert_eq!(v.read(own, 100).unwrap(), b"1\t0\n");
        v.seek(own, 0, 0).unwrap();
        v.write(own, b"0 2147483647\n").unwrap();
        let ping = v.socket(2, 2, 1).unwrap();
        v.close(ping).unwrap();
        v.write(original, b"1000 2000\n").unwrap();
        assert_eq!(v.network.ping_range(), [0, 2147483647]);
        let port = v
            .open_at(
                AT_FDCWD,
                b"/proc/sys/net/ipv4/ip_unprivileged_port_start",
                2,
                0,
            )
            .unwrap();
        assert_eq!(v.write(port, b"65536\n"), Err(Errno(22)));
        v.write(port, b"0\n").unwrap();
        assert_eq!(v.network.unprivileged_port(), 0);
        v.setns(root, CLONE_NEWNET).unwrap();
        assert_eq!(v.network.ping_range(), [1000, 2000]);
        assert_eq!(v.network.unprivileged_port(), 1024);
        v.credentials.caps.effective &= !(1 << capabilities::NET_ADMIN);
        v.seek(own, 0, 0).unwrap();
        assert_eq!(v.write(own, b"0 0"), Ok(3));
        v.credentials = Credentials::user(1000, 1000);
        v.seek(own, 0, 0).unwrap();
        assert_eq!(v.write(own, b"0 0"), Err(Errno(13)));
    }
    #[test]
    fn private_cgroup_namespace_rebases_proc_and_new_mount_without_moving_tasks() {
        let mut v = Vfs::default();
        snapshot(&mut v);
        v.mkdir_at(AT_FDCWD, b"/sys/fs/cgroup/outer", 0o755)
            .unwrap();
        v.mkdir_at(AT_FDCWD, b"/sys/fs/cgroup/outer/inner", 0o755)
            .unwrap();
        let membership = v
            .open_at(AT_FDCWD, b"/sys/fs/cgroup/outer/cgroup.procs", 1, 0)
            .unwrap();
        v.write(membership, b"1").unwrap();
        v.close(membership).unwrap();
        let root = v.open_at(AT_FDCWD, b"/proc/self/ns/cgroup", 0, 0).unwrap();
        v.unshare_cgroup().unwrap();
        assert_eq!(v.cgroup_path(1), b"/outer");
        assert_eq!(v.cgroup_view_path(b"/outer"), b"/");
        assert_eq!(v.cgroup_view_path(b"/outer/inner"), b"/inner");
        assert_eq!(v.cgroup_view_path(b"/"), b"/..");
        v.mkdir_at(AT_FDCWD, b"/private-cgroup", 0o755).unwrap();
        v.mount(None, b"/private-cgroup", Some(b"cgroup2"), 0, None)
            .unwrap();
        assert_eq!(
            &v.stat_at(AT_FDCWD, b"/private-cgroup").unwrap()[..16],
            &v.stat_at(AT_FDCWD, b"/sys/fs/cgroup/outer").unwrap()[..16]
        );
        assert!(v.stat_at(AT_FDCWD, b"/private-cgroup/inner").is_ok());
        assert!(v.stat_at(AT_FDCWD, b"/private-cgroup/outer").is_err());
        let fd = v.open_at(AT_FDCWD, b"/proc/self/mountinfo", 0, 0).unwrap();
        let roots = |v: &mut Vfs| {
            String::from_utf8(v.pread(fd, 65536, 0).unwrap())
                .unwrap()
                .lines()
                .filter(|l| l.contains(" - cgroup2 "))
                .map(|l| l.split_whitespace().nth(3).unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(roots(&mut v), ["/..", "/"]);
        v.setns(root, CLONE_NEWCGROUP).unwrap();
        assert_eq!(roots(&mut v), ["/", "/outer"]);
        assert_eq!(v.cgroup_view_path(b"/outer"), b"/outer");
    }
    #[test]
    fn uts_writes_preserve_linux_length_and_string_boundaries() {
        let v = Vfs::default();
        let access = v.uts_capability();
        access.set(false, b"abc\0def").unwrap();
        assert_eq!(access.names()[0], b"abc\0def");
        let mut offset = 4;
        v.uts.write_sysctl(false, b"tail", &mut offset);
        assert_eq!(offset, 4);
        assert_eq!(v.uts_name(false), b"abc\0def");
        offset = 3;
        v.uts.write_sysctl(false, b"xyz\nskip", &mut offset);
        assert_eq!(offset, 11);
        assert_eq!(v.uts_name(false), b"abcxyz");
        access.set(true, &[b'a'; 64]).unwrap();
        assert_eq!(access.set(true, &[b'b'; 65]), Err(Errno(22)));
        offset = 63;
        v.uts.write_sysctl(true, b"xy", &mut offset);
        assert_eq!(offset, 65);
        assert_eq!(v.uts_name(true).len(), 64);
        assert_eq!(v.uts_name(true)[63], b'x');
        assert_eq!(v.uts_name(false), b"abcxyz");
    }
    #[test]
    fn worker_uts_names_and_last_namespace_reference_share_real_state() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<UtsNamespace>();
        send_sync::<UtsAccess>();
        let mut v = Vfs::default();
        let root = v.uts_capability();
        let old = v.namespace_snapshot().uts;
        let quota = v.user_namespace_limits();
        quota.set_for(NamespaceKind::Uts, 1);
        v.unshare_uts().unwrap();
        let isolated = v.uts_capability();
        std::thread::scope(|scope| {
            scope.spawn(|| root.set(false, b"original-worker").unwrap());
            scope.spawn(|| isolated.set(false, b"private-worker").unwrap());
        });
        assert_eq!(v.uts_name(false), b"private-worker");
        assert_eq!(root.names()[0], b"original-worker");
        assert!(old.upgrade().is_some());
        v.credentials = Credentials::user(1000, 1000);
        let denied = v.uts_capability();
        std::thread::spawn(move || {
            assert_eq!(denied.set(false, b"denied"), Err(Errno(1)));
            drop(root);
        })
        .join()
        .unwrap();
        assert!(old.upgrade().is_none());
        drop(v);
        assert!(matches!(
            quota.charge_for(NamespaceKind::Uts, 0, None),
            Err(28)
        ));
        std::thread::spawn(move || drop(isolated)).join().unwrap();
        assert!(quota.charge_for(NamespaceKind::Uts, 0, None).is_ok());
    }
    #[test]
    fn concurrent_namespace_reservations_do_not_exceed_quota() {
        let ns = UtsNamespace::default();
        let limits = Arc::new(user_namespace::UserNamespaceLimits::new(1));
        let gate = Arc::new(std::sync::Barrier::new(8));
        let results = std::thread::scope(|scope| {
            let mut threads = Vec::new();
            for _ in 0..8 {
                let ns = ns.clone();
                let limits = limits.clone();
                let gate = gate.clone();
                threads.push(scope.spawn(move || {
                    gate.wait();
                    let charge = limits
                        .charge_for(NamespaceKind::Uts, 0, None)
                        .map_err(Errno)?;
                    ns.copy(ns.0.user_namespace.clone(), charge)
                }));
            }
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(results
            .iter()
            .filter_map(|r| r.as_ref().err())
            .all(|e| *e == Errno(28)));
        std::thread::spawn(move || drop(results)).join().unwrap();
        assert!(limits.charge_for(NamespaceKind::Uts, 0, None).is_ok());
    }
    #[test]
    fn namespace_fd_pins_identity_across_unshare_and_setns() {
        let mut v = Vfs::default();
        snapshot(&mut v);
        let original = v.uts.id();
        let inode = v.uts.inode();
        let fd = v
            .open_at(AT_FDCWD, b"/proc/self/ns/uts", O_CLOEXEC, 0)
            .unwrap();
        let before = v.stat_fd(fd).unwrap();
        assert_eq!(
            v.fd_snapshot()
                .into_iter()
                .find(|f| f.fd == fd)
                .unwrap()
                .inode,
            inode
        );
        v.symlink_at(b"/proc/self/ns/uts", AT_FDCWD, b"/uts")
            .unwrap();
        let alias = v.open_at(AT_FDCWD, b"/uts", O_PATH, 0).unwrap();
        assert_eq!(v.stat_fd(alias).unwrap(), before);
        assert_eq!(v.namespace_type(alias), Ok(Some(CLONE_NEWUTS)));
        v.close(alias).unwrap();
        assert_eq!(u64::from_le_bytes(before[8..16].try_into().unwrap()), inode);
        assert_eq!(v.read(fd, 16), Err(Errno(22)));
        let epoll = v.epoll_create(0).unwrap();
        assert_eq!(v.epoll_ctl(epoll, 1, fd, 1, 0), Err(Errno(1)));
        v.close(epoll).unwrap();
        v.unshare_uts().unwrap();
        v.set_uts_name(false, b"child").unwrap();
        assert_ne!(v.uts.id(), original);
        snapshot(&mut v);
        assert_ne!(
            v.readlink_at(AT_FDCWD, b"/proc/self/ns/uts").unwrap(),
            format!("uts:[{inode}]").as_bytes()
        );
        assert_eq!(v.setns(fd, 0x20000), Err(Errno(22)));
        v.setns(fd, 0).unwrap();
        assert_eq!(v.uts.id(), original);
        assert_eq!(v.uts_name(false), b"trames");
        assert_eq!(v.stat_fd(fd).unwrap(), before);
        assert_eq!(
            u64::from_le_bytes(v.statfs_fd(fd).unwrap()[..8].try_into().unwrap()),
            0x6e736673
        );
        v.close(fd).unwrap();
    }
    #[test]
    fn namespace_sysctls_set_independent_live_limits() {
        for kind in NamespaceKind::ALL {
            let mut v = Vfs::default();
            snapshot(&mut v);
            let initial = |kind| match kind {
                NamespaceKind::InotifyInstances => 128,
                NamespaceKind::InotifyWatches => 1 << 20,
                _ => (MAX_TASKS / 2) as u32,
            };
            let mut path = b"/proc/sys/user/".to_vec();
            path.extend_from_slice(kind.name());
            let fd = v.open_at(AT_FDCWD, &path, 2, 0).unwrap();
            assert_eq!(
                v.read(fd, 32).unwrap(),
                format!("{}\n", initial(kind)).as_bytes()
            );
            v.seek(fd, 0, 0).unwrap();
            assert_eq!(v.write(fd, b"2147483648\n"), Err(Errno(22)));
            v.write(fd, b"0\n").unwrap();
            for other in NamespaceKind::ALL {
                assert_eq!(
                    v.user_namespace_limits().max_for(other),
                    if other == kind { 0 } else { initial(other) }
                );
            }
            let create = match kind {
                NamespaceKind::Network => Vfs::unshare_net,
                NamespaceKind::Mount => Vfs::unshare_mounts,
                NamespaceKind::Ipc => Vfs::unshare_ipc,
                NamespaceKind::Cgroup => Vfs::unshare_cgroup,
                NamespaceKind::Uts => Vfs::unshare_uts,
                NamespaceKind::Pid => Vfs::unshare_pid,
                NamespaceKind::User => Vfs::unshare_user,
                NamespaceKind::InotifyWatches | NamespaceKind::InotifyInstances => {
                    assert_eq!(v.charge_namespace(kind).err(), Some(Errno(28)));
                    v.seek(fd, 0, 0).unwrap();
                    v.write(fd, b"1\n").unwrap();
                    assert!(v.charge_namespace(kind).is_ok());
                    continue;
                }
            };
            assert_eq!(create(&mut v), Err(Errno(28)), "{kind:?}");
            v.seek(fd, 0, 0).unwrap();
            v.write(fd, b"1\n").unwrap();
            assert_eq!(create(&mut v), Ok(()), "{kind:?}");
        }
    }
    #[test]
    fn namespace_sysctls_are_scoped_to_the_opening_user_namespace() {
        let mut v = Vfs::default();
        snapshot(&mut v);
        let path = b"/proc/sys/user/max_uts_namespaces";
        let root = v.open_at(AT_FDCWD, path, 2, 0).unwrap();
        v.write(root, b"1\n").unwrap();
        v.unshare_user().unwrap();
        let child = v.open_at(AT_FDCWD, path, 2, 0).unwrap();
        assert_eq!(v.read(child, 32).unwrap(), b"2147483647\n");
        v.seek(root, 0, 0).unwrap();
        assert_eq!(v.read(root, 32).unwrap(), b"1\n");
        v.seek(root, 0, 0).unwrap();
        assert_eq!(v.write(root, b"2\n"), Err(Errno(13)));
        v.unshare_uts().unwrap();
        assert_eq!(v.unshare_uts(), Err(Errno(28)));
    }
    #[test]
    fn network_namespace_charge_survives_setns_until_last_socket_closes() {
        let mut v = Vfs::default();
        v.configure_network(NetworkMode::Loopback).unwrap();
        snapshot(&mut v);
        let root = v.open_at(AT_FDCWD, b"/proc/self/ns/net", 0, 0).unwrap();
        v.user_namespace_limits().set_for(NamespaceKind::Network, 1);
        v.unshare_net().unwrap();
        let socket = v.socket(2, 2, 0).unwrap();
        v.setns(root, CLONE_NEWNET).unwrap();
        assert_eq!(v.unshare_net(), Err(Errno(28)));
        v.close(socket).unwrap();
        v.unshare_net().unwrap();
    }
    #[test]
    fn namespace_quota_is_released_with_last_object_reference() {
        let mut v = Vfs::default();
        let mut retained = Vec::new();
        v.user_namespace_limits().set_for(NamespaceKind::Uts, 300);
        for _ in 0..300 {
            retained.push(v.uts.clone());
            v.unshare_uts().unwrap();
        }
        let before = v.uts.id();
        assert_eq!(v.unshare_uts(), Err(Errno(28)));
        assert_eq!(v.uts.id(), before);
        retained.clear();
        v.unshare_uts().unwrap();
        assert_ne!(v.uts.id(), before);
    }
    #[test]
    fn clone_shares_names_until_unshare_and_checks_privilege() {
        let mut parent = Vfs::default();
        let mut child = parent.clone();
        child.set_uts_name(false, b"shared").unwrap();
        assert_eq!(parent.uts_name(false), b"shared");
        child.unshare_uts().unwrap();
        child.set_uts_name(false, b"isolated").unwrap();
        assert_eq!(parent.uts_name(false), b"shared");
        parent.credentials = Credentials::user(1000, 1000);
        assert_eq!(parent.unshare_uts(), Err(Errno(1)));
        assert_eq!(parent.set_uts_name(false, b"denied"), Err(Errno(1)));
    }
    #[test]
    fn chroot_clamps_dotdot_and_absolute_links_but_preserves_open_dirfds() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/jail", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/jail/sub", 0o755).unwrap();
        v.import_file(b"/jail/inside", b"yes".to_vec()).unwrap();
        v.import_file(b"/outside", b"outside".to_vec()).unwrap();
        v.symlink_at(b"/inside", AT_FDCWD, b"/jail/link").unwrap();
        let rootfd = v.open_at(AT_FDCWD, b"/", O_PATH | O_DIRECTORY, 0).unwrap();
        let parent = v.clone();
        v.chroot(b"/jail").unwrap();
        assert_eq!(v.cwd(), Err(Errno(2))); // chroot does not chdir
        v.chdir(b"/").unwrap();
        assert_eq!(v.cwd().unwrap(), b"/");
        assert_eq!(
            v.resolve(AT_FDCWD, b"/../../inside").unwrap(),
            b"/jail/inside"
        );
        let fd = v.open_at(AT_FDCWD, b"/link", 0, 0).unwrap();
        assert_eq!(v.read(fd, 8).unwrap(), b"yes");
        assert_eq!(v.open_at(AT_FDCWD, b"/outside", 0, 0), Err(Errno(2)));
        assert!(v.open_at(rootfd as i32, b"outside", 0, 0).is_ok());
        assert!(parent.stat_at(AT_FDCWD, b"/outside").is_ok());
        v.chdir(b"sub").unwrap();
        assert_eq!(v.cwd().unwrap(), b"/sub");
        v.credentials = Credentials::user(1000, 1000);
        assert_eq!(v.chroot(b"/"), Err(Errno(1)));
    }
}
