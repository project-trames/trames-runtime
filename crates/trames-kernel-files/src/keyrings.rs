// SPDX-License-Identifier: GPL-3.0-or-later
//! Session keyring metadata belongs to the guest. Worker views share a task's
//! selection. Fork copies that selection, while the ring itself stays shared.
use crate::{
    credentials::{capabilities, Identity, Namespace},
    Errno,
};
use alloc::{
    collections::BTreeMap,
    format,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    cell::{RefCell, RefMut},
    ops::DerefMut,
    sync::atomic::{AtomicU32, Ordering},
};
type Result<T> = core::result::Result<T, Errno>;

/// Object-level synchronization is supplied by the deployment. A guard
/// never spans user memory access, provider I/O or a scheduling point.
pub trait Cell<T> {
    type Guard<'a>: DerefMut<Target = T>
    where
        Self: 'a,
        T: 'a;
    fn new(value: T) -> Self;
    fn guard(&self) -> Self::Guard<'_>;
}
impl<T> Cell<T> for RefCell<T> {
    type Guard<'a>
        = RefMut<'a, T>
    where
        T: 'a;
    fn new(value: T) -> Self {
        RefCell::new(value)
    }
    fn guard(&self) -> Self::Guard<'_> {
        self.borrow_mut()
    }
}

pub trait Domain: Namespace + Default {
    type Lock<T>: Cell<T>;
    type Watch: crate::pipe::watch::Sink;
    fn key_namespace_id(&self) -> u64;
    fn key_sessions<'a>(&'a self, initial: &'a UserSessions<Self>) -> &'a UserSessions<Self> {
        initial
    }
}
mod links;
mod objects;
mod quota;
pub use quota::Setting;
mod syscall;
mod watch;
use objects::Type;
pub use syscall::{Input, Reply};
const VIEW: u32 = 1;
const READ: u32 = 2;
const WRITE: u32 = 4;
const LINK: u32 = 16;
const SEARCH: u32 = 8;
const SETATTR: u32 = 32;
const PERMISSIONS: u32 = 0x3f3f3f3f;

pub struct Ring<N: Domain> {
    id: i32,
    name: Arc<[u8]>,
    named: bool,
    uid: u32,
    gid: u32,
    namespace: u64,
    user_session: bool,
    charge: quota::Charge,
    subscriptions: N::Lock<Vec<watch::Subscription<N>>>,
    permissions: N::Lock<u32>,
    links: N::Lock<Members<N>>,
    kind: Type,
    payload: N::Lock<Vec<u8>>,
    state: core::sync::atomic::AtomicU8,
}

type Members<N> = BTreeMap<(Type, Arc<[u8]>), Arc<Ring<N>>>;

impl<N: Domain> Ring<N> {
    fn label(&self) -> (Type, Arc<[u8]>) {
        (self.kind, self.name.clone())
    }
    fn live(&self) -> Result<()> {
        match self.state.load(Ordering::Relaxed) {
            0 => Ok(()),
            code => Err(Errno(code.into())),
        }
    }
    fn directory(&self) -> Result<()> {
        self.live()?;
        if self.kind == Type::Ring {
            Ok(())
        } else {
            Err(Errno(20))
        }
    }
    fn allows(&self, c: &Identity<N>, mask: u32, possessed: bool, need: u32) -> bool {
        let class = if c.fsuid == self.uid {
            mask >> 16
        } else if mask & 0x3f00 != 0 && self.gid != u32::MAX && c.in_group(self.gid) {
            mask >> 8
        } else {
            mask
        };
        (class | if possessed { mask >> 24 } else { 0 }) & need != 0
    }
}

#[derive(Default)]
struct Index<N: Domain> {
    last_id: i32,
    sweep: usize,
    watch_users: BTreeMap<u32, Weak<AtomicU32>>,
    accounts: BTreeMap<u32, Weak<quota::Usage>>,
    by_id: BTreeMap<i32, Weak<Ring<N>>>,
}
impl<N: Domain> Index<N> {
    fn slots(&self) -> usize {
        self.by_id.len() + self.accounts.len() + self.watch_users.len()
    }
    fn collect_if_needed(&mut self) {
        if self.slots() >= self.sweep {
            self.collect();
        }
    }
    fn collect(&mut self) {
        self.by_id.retain(|_, ring| ring.strong_count() != 0);
        self.watch_users.retain(|_, user| user.strong_count() != 0);
        self.accounts.retain(|_, user| user.strong_count() != 0);
        self.sweep = self.slots().saturating_mul(2).max(32);
    }
    fn next_id(&self) -> Result<i32> {
        let mut id = self.last_id;
        for _ in 0..=self.by_id.len() {
            id = id.checked_add(1).unwrap_or(1);
            if self
                .by_id
                .get(&id)
                .is_none_or(|weak| weak.strong_count() == 0)
            {
                return Ok(id);
            }
        }
        Err(Errno(28))
    }
}
pub type UserSessions<N> = <N as Domain>::Lock<BTreeMap<(u32, bool), Arc<Ring<N>>>>;
pub struct KeyRegistry<N: Domain> {
    initial_sessions: UserSessions<N>,
    index: N::Lock<Index<N>>,
    limits: [AtomicU32; 2],
    bytes: [AtomicU32; 2],
}
impl<N: Domain> Default for KeyRegistry<N> {
    fn default() -> Self {
        Self {
            initial_sessions: N::Lock::new(BTreeMap::new()),
            index: N::Lock::new(Index::default()),
            limits: [200, 1_000_000].map(AtomicU32::new),
            bytes: [20_000, 25_000_000].map(AtomicU32::new),
        }
    }
}
impl<N: Domain> KeyRegistry<N> {
    pub fn limit(&self, root: bool) -> u32 {
        self.limits[root as usize].load(Ordering::Relaxed)
    }
    pub fn set_limit(&self, root: bool, limit: u32) {
        self.limits[root as usize].store(limit, Ordering::Relaxed);
    }
    /// Reclaim dead weak slots before reporting real Guest memory pressure.
    pub fn collect(&self) {
        self.index.guard().collect();
    }
    fn user_ring(&self, c: &Identity<N>, session: bool) -> Result<Arc<Ring<N>>> {
        let mut rings = c
            .user_namespace
            .key_sessions(&self.initial_sessions)
            .guard();
        if let Some(ring) = rings.get(&(c.uid, session)) {
            return Ok(ring.clone());
        }
        let user = match rings.get(&(c.uid, false)) {
            Some(ring) => ring.clone(),
            None => {
                let ring = self.obtain(c, Kind::User, false)?;
                rings.insert((c.uid, false), ring.clone());
                ring
            }
        };
        if !session {
            return Ok(user);
        }
        let ring = self.obtain(c, Kind::UserSession, false)?;
        ring.insert(self, user)?;
        rings.insert((c.uid, true), ring.clone());
        Ok(ring)
    }
    fn obtain(&self, c: &Identity<N>, kind: Kind, overrun: bool) -> Result<Arc<Ring<N>>> {
        self.allocate(&mut self.index.guard(), c, kind, overrun)
    }
    fn allocate(
        &self,
        index: &mut Index<N>,
        c: &Identity<N>,
        kind: Kind,
        overrun: bool,
    ) -> Result<Arc<Ring<N>>> {
        let uid = if matches!(kind, Kind::Child(..)) {
            c.fsuid
        } else {
            c.uid
        };
        // Drop stale weak references amortized over object churn. A fresh
        // serial or payload update must not walk every key in the instance.
        index.collect_if_needed();
        if let Kind::Named(name) = &kind {
            for ring in index.by_id.values().filter_map(Weak::upgrade) {
                if ring.named
                    && ring.live().is_ok()
                    && ring.name.as_ref() == name.as_slice()
                    && ring.namespace == c.user_namespace.key_namespace_id()
                    && ring.allows(c, *ring.permissions.guard(), false, SEARCH)
                {
                    return Ok(ring);
                }
            }
        }
        let id = index.next_id()?;
        let named = matches!(kind, Kind::Named(_) | Kind::Child(Type::Ring, _, _));
        let mut ty = Type::Ring;
        let mut payload = Vec::new();
        let user_session = matches!(kind, Kind::UserSession);
        let (name, gid, permissions) = match kind {
            Kind::Child(t, name, data) => {
                ty = t;
                payload = data;
                (
                    name,
                    c.fsgid,
                    if t == Type::Logon {
                        0x3d010000
                    } else {
                        0x3f010000
                    },
                )
            }
            Kind::Named(name) => (name, c.gid, 0x3f130000),
            Kind::Anonymous => (b"_ses".to_vec(), c.gid, 0x3f030000),
            Kind::User => (
                format!("_uid.{}", c.user_namespace.visible(false, uid)).into_bytes(),
                u32::MAX,
                0x1f3f0000,
            ),
            Kind::UserSession => (
                format!("_uid_ses.{}", c.user_namespace.visible(false, uid)).into_bytes(),
                u32::MAX,
                0x1f3f0000,
            ),
        };
        let charge = quota::Charge::new(self, index, uid, name.len() + 1 + payload.len(), overrun)?;
        let ring = Arc::new(Ring {
            charge,
            subscriptions: N::Lock::new(Vec::new()),
            id,
            uid,
            gid,
            name: name.into(),
            named,
            namespace: c.user_namespace.key_namespace_id(),
            user_session,
            permissions: N::Lock::new(permissions),
            kind: ty,
            payload: N::Lock::new(payload),
            state: Default::default(),
            links: N::Lock::new(BTreeMap::new()),
        });
        index.last_id = id;
        index.by_id.insert(id, Arc::downgrade(&ring));
        Ok(ring)
    }
}
enum Kind {
    Child(Type, Vec<u8>, Vec<u8>),
    User,
    UserSession,
    Anonymous,
    Named(Vec<u8>),
}

pub struct SessionKeys<N: Domain>(Arc<N::Lock<Option<Arc<Ring<N>>>>>);
impl<N: Domain> Clone for SessionKeys<N> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<N: Domain> Default for SessionKeys<N> {
    fn default() -> Self {
        Self(Arc::new(N::Lock::new(None)))
    }
}
impl<N: Domain> SessionKeys<N> {
    pub fn fork(&self) -> Self {
        let selected = self.0.guard().clone();
        Self(Arc::new(N::Lock::new(selected)))
    }
    pub fn retire(&self) {
        // Final ring destruction may detach watches and release quota.
        // Finish the selection change before entering those objects.
        let previous = self.0.guard().take();
        drop(previous);
    }
    pub fn join(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        name: Option<Vec<u8>>,
    ) -> Result<u64> {
        if name.as_ref().is_some_and(|n| n.first() == Some(&b'.')) {
            return Err(Errno(1));
        }
        let kind = match name {
            Some(name) if name.is_empty() => return Err(Errno(22)),
            Some(name) => Kind::Named(name),
            None => Kind::Anonymous,
        };
        let mut selection = self.0.guard();
        let overrun = selection.is_none() && matches!(kind, Kind::Anonymous);
        let ring = registry.obtain(c, kind, overrun)?;
        let id = ring.id;
        let previous = selection.replace(ring);
        drop(selection);
        drop(previous);
        Ok(id as u64)
    }
    fn resolve(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        id: i32,
        create: bool,
    ) -> Result<(Arc<Ring<N>>, bool)> {
        Ok({
            let mut selection = self.0.guard();
            match id {
                -3 => {
                    if selection.is_none() {
                        *selection = Some(registry.user_ring(c, true)?);
                    }
                    if create && selection.as_ref().is_some_and(|r| r.user_session) {
                        *selection = Some(registry.obtain(c, Kind::Anonymous, false)?);
                    }
                    (selection.as_ref().unwrap().clone(), true)
                }
                -4 => (registry.user_ring(c, false)?, true),
                -5 => (registry.user_ring(c, true)?, true),
                id if id > 0 => {
                    if let Some(ring) = selection.as_ref().filter(|r| r.id == id) {
                        (ring.clone(), true)
                    } else {
                        let ring = registry
                            .index
                            .guard()
                            .by_id
                            .get(&id)
                            .and_then(Weak::upgrade)
                            .ok_or(Errno(126))?;
                        let possessed = selection
                            .as_ref()
                            .is_some_and(|root| links::possessed(root, c, &ring));
                        (ring, possessed)
                    }
                }
                -1 | -2 | -7 | -8 => return Err(Errno(126)),
                _ => return Err(Errno(22)),
            }
        })
    }
    pub fn access(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        id: i32,
        op: KeyOperation,
    ) -> Result<KeyResult> {
        self.access_retained(registry, c, id, op)
            .map(|(value, _)| value)
    }
    /// The accepted key remains referenced until its original user copy ends.
    pub fn access_retained(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        id: i32,
        op: KeyOperation,
    ) -> Result<(KeyResult, Option<KeyLease<N>>)> {
        self.access_sized(registry, c, id, op, usize::MAX)
    }
    fn access_sized(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        id: i32,
        op: KeyOperation,
        capacity: usize,
    ) -> Result<(KeyResult, Option<KeyLease<N>>)> {
        let (ring, possessed) = self
            .resolve(registry, c, id, matches!(op, KeyOperation::Lookup(true)))
            .map_err(|e| {
                if e.0 == 22 && matches!(op, KeyOperation::Read) {
                    Errno(126)
                } else {
                    e
                }
            })?;
        let mut mask = ring.permissions.guard();
        ring.live()?;
        let need = match op {
            KeyOperation::Lookup(_) => SEARCH,
            KeyOperation::Describe => VIEW,
            KeyOperation::Read => READ,
            KeyOperation::SetPermissions(value) => {
                if value & !PERMISSIONS != 0 {
                    return Err(Errno(22));
                }
                SETATTR
            }
        };
        if matches!(op, KeyOperation::Read) && ring.kind == Type::Logon {
            return Err(Errno(95));
        }
        if !ring.allows(c, *mask, possessed, need)
            && !(matches!(op, KeyOperation::Read) && possessed)
        {
            return Err(Errno(13));
        }
        let retained =
            matches!(op, KeyOperation::Describe | KeyOperation::Read).then(|| KeyLease {
                _ring: ring.clone(),
            });
        let result = match op {
            KeyOperation::Lookup(_) => KeyResult::Number(ring.id as u64),
            KeyOperation::Read if ring.kind == Type::User => {
                let payload = ring.payload.guard();
                if capacity < payload.len() {
                    return Ok((KeyResult::Number(payload.len() as u64), None));
                }
                KeyResult::Payload(payload.clone())
            }
            KeyOperation::Read => {
                let links = ring.links.guard();
                let len = links.len() * size_of::<i32>();
                if capacity <= 4096 && capacity & 3 != 0 {
                    return Err(Errno(22));
                }
                if capacity < len {
                    return Ok((KeyResult::Number(len as u64), None));
                }
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(len).map_err(|_| Errno(12))?;
                for key in links.values() {
                    bytes.extend_from_slice(&key.id.to_le_bytes());
                }
                KeyResult::Bytes(bytes)
            }
            KeyOperation::Describe => {
                let uid = c.user_namespace.visible(false, ring.uid);
                let gid = c.user_namespace.visible(true, ring.gid);
                let mut desc =
                    format!("{};{uid};{gid};{:08x};", ring.kind.name(), *mask).into_bytes();
                desc.extend_from_slice(&ring.name);
                desc.push(0);
                KeyResult::Description(desc)
            }
            KeyOperation::SetPermissions(value) => {
                if c.fsuid != ring.uid && !c.has_cap(capabilities::SYS_ADMIN) {
                    return Err(Errno(1));
                }
                *mask = value;
                ring.notify(7, 0);
                KeyResult::Number(0)
            }
        };
        Ok((result, retained))
    }
}
pub struct KeyLease<N: Domain> {
    _ring: Arc<Ring<N>>,
}
pub enum KeyOperation {
    Lookup(bool),
    Describe,
    Read,
    SetPermissions(u32),
}
pub enum KeyResult {
    Payload(Vec<u8>),
    Number(u64),
    Description(Vec<u8>),
    Bytes(Vec<u8>),
}
