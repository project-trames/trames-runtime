//! Slot storage, demultiplexing indexes and the ordered work queue.
//! A caller can change a binding through a mutable socket borrow. Remember
//! the touched slot and reconcile its keys before processing the next packet.
mod listeners;
use crate::{
    socket::{Shared, Socket, TypedSocket},
    time::Instant,
};
use alloc::{
    collections::{BTreeMap, BTreeSet, btree_map},
    vec::Vec,
};
use core::{
    num::{NonZeroU64, NonZeroUsize},
    ops::{Deref, DerefMut},
};

/// A slot and its generation, valid only in the set that created it.
/// Keep the full handle with delayed events. Two different socket sets
/// can issue identical handles.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SocketHandle(usize, u64);
impl SocketHandle {
    /// Current storage index for diagnostics. The full handle, including its
    /// generation, is required to access a socket.
    pub fn slot(self) -> usize {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Key {
    Datagram(u16),
    Raw(bool, u8),
    Echo(u16),
    Stream(core::net::SocketAddr, core::net::SocketAddr),
}

// Most transport tuples have exactly one owner. Shared bindings retain
// the same deterministic slot order when promoted to a tree.
enum Group {
    One(SocketHandle),
    Shared(BTreeSet<SocketHandle>),
}
impl Group {
    fn insert(&mut self, h: SocketHandle) {
        match self {
            Self::One(old) if *old != h => *self = Self::Shared(BTreeSet::from([*old, h])),
            Self::One(_) => {}
            Self::Shared(set) => {
                set.insert(h);
            }
        }
    }
    fn iter(&self) -> impl Iterator<Item = SocketHandle> + '_ {
        let (single, shared) = match self {
            Self::One(h) => (Some(*h), None),
            Self::Shared(set) => (None, Some(set)),
        };
        single
            .into_iter()
            .chain(shared.into_iter().flatten().copied())
    }
}

#[derive(Debug)]
struct Entry {
    socket: Socket,
    #[cfg(feature = "multicast")]
    subscription: Option<Shared<()>>,
    key: Option<Key>,
    listener: Option<u16>,
    work: Option<(Instant, NonZeroU64)>,
    // One-based so an idle slot needs no separate presence flag.
    touched: Option<NonZeroUsize>,
}
#[derive(Debug, Default)]
pub struct SocketStorage(Option<Entry>, u64);
impl SocketStorage {
    pub const EMPTY: Self = Self(None, 0);
}

pub enum Slots<'a> {
    Owned(Vec<SocketStorage>),
    Borrowed(&'a mut [SocketStorage]),
}
impl From<Vec<SocketStorage>> for Slots<'_> {
    fn from(items: Vec<SocketStorage>) -> Self {
        Self::Owned(items)
    }
}
impl<'a> From<&'a mut [SocketStorage]> for Slots<'a> {
    fn from(items: &'a mut [SocketStorage]) -> Self {
        Self::Borrowed(items)
    }
}
impl Deref for Slots<'_> {
    type Target = [SocketStorage];
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(v) => v,
            Self::Borrowed(v) => v,
        }
    }
}
impl DerefMut for Slots<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Owned(v) => v,
            Self::Borrowed(v) => v,
        }
    }
}
/// Indexed socket storage for a caller-driven interface.
///
/// Pass a `Vec<SocketStorage>` to grow on demand or a mutable slice for a
/// fixed socket count. Both forms allocate indexes and socket payloads.
/// [`Self::len`] includes slots held by TCP queues, even while those
/// sockets are unavailable to [`Self::iter`] and [`Self::try_get`].
pub struct SocketSet<'a> {
    slots: Slots<'a>,
    socket_limit: Option<usize>,
    // Allocated only when TCP queues borrow slots. Two socket sets may
    // contain exactly the same slot numbers and generations.
    pub(super) identity: Option<Shared<()>>,
    // Pointer identity distinguishes changes and switches between socket sets.
    #[cfg(feature = "multicast")]
    pub(super) subscriptions: Option<Shared<()>>,
    free: BTreeSet<usize>,
    index: BTreeMap<Key, Group>,
    listeners: BTreeMap<u16, listeners::Port>,
    // Survives trimming the suffix of an owned table. A newly allocated
    // slot at a retired index must never match an old delayed event.
    generation: u64,
    touched: Vec<SocketHandle>,
    queue: BTreeSet<(Instant, NonZeroU64, SocketHandle)>,
    order: NonZeroU64,
}
impl<'a> SocketSet<'a> {
    pub fn new(slots: impl Into<Slots<'a>>) -> Self {
        let slots = slots.into();
        let free = (0..slots.len()).collect();
        let mut set = Self {
            slots,
            socket_limit: None,
            identity: None,
            #[cfg(feature = "multicast")]
            subscriptions: None,
            free,
            index: BTreeMap::new(),
            listeners: BTreeMap::new(),
            generation: 0,
            touched: Vec::new(),
            queue: BTreeSet::new(),
            order: NonZeroU64::MIN,
        };
        for (i, slot) in set.slots.iter_mut().enumerate() {
            set.generation = set.generation.max(slot.1);
            if let Some(e) = &mut slot.0 {
                #[cfg(feature = "multicast")]
                {
                    e.subscription = None;
                }
                e.key = None;
                e.listener = None;
                e.work = None;
                e.touched = NonZeroUsize::new(set.touched.len() + 1);
                set.touched.push(SocketHandle(i, slot.1));
                set.free.remove(&i);
            }
        }
        set
    }
    /// Set an admission ceiling on occupied slots, including queue loans.
    /// Zero pauses new admissions. Reducing the ceiling never evicts a socket
    /// or prevents a loan from returning. A borrowed slice still imposes its
    /// physical bound. This does not preallocate storage or cap payload bytes.
    pub fn set_socket_limit(&mut self, limit: Option<usize>) {
        self.socket_limit = limit;
    }
    /// Configured admission ceiling, independent of [Self::capacity].
    pub fn socket_limit(&self) -> Option<usize> {
        self.socket_limit
    }
    /// Insert a socket and return its handle.
    ///
    /// # Panics
    ///
    /// Panics at the socket limit or if no slot or generation is available. Use [`Self::try_add`]
    /// to keep the socket on capacity exhaustion.
    #[track_caller]
    pub fn add(&mut self, socket: impl Into<Socket>) -> SocketHandle {
        assert!(self.below_limit(), "socket limit reached");
        let generation = self
            .generation
            .checked_add(1)
            .expect("socket generation exhausted");
        let socket = socket.into();
        let i = self.free.pop_first().unwrap_or_else(|| {
            let Slots::Owned(items) = &mut self.slots else {
                panic!("no available socket slots")
            };
            items.push(SocketStorage::EMPTY);
            items.len() - 1
        });
        self.generation = generation;
        self.slots[i].1 = generation;
        let h = SocketHandle(i, generation);
        self.put(h, socket);
        h
    }
    /// Return the input unchanged if no slot or generation is available.
    /// A full borrowed table rejects the socket before converting or
    /// boxing it. Allocation failures still follow the allocator's policy.
    ///
    /// ```
    /// use trames_tcpip_core::{iface::{SocketSet, SocketStorage}, socket::tcp};
    ///
    /// let mut slots = [SocketStorage::EMPTY];
    /// let mut sockets = SocketSet::new(&mut slots[..]);
    /// let first = sockets.try_add(tcp::Socket::new(4096, 4096)).unwrap();
    /// let waiting = sockets.try_add(tcp::Socket::new(4096, 4096)).unwrap_err();
    /// sockets.remove(first);
    /// let current = sockets.try_add(waiting).unwrap();
    /// assert!(sockets.try_remove(first).is_none());
    /// assert!(sockets.contains(current));
    /// ```
    pub fn try_add<T: Into<Socket>>(&mut self, socket: T) -> Result<SocketHandle, T> {
        if self.has_room() {
            Ok(self.add(socket))
        } else {
            Err(socket)
        }
    }
    pub(super) fn put(&mut self, h: SocketHandle, socket: Socket) {
        let slot = &mut self.slots[h.0];
        debug_assert!(slot.0.is_none() && slot.1 == h.1 && !self.free.contains(&h.0));
        slot.0 = Some(Entry {
            socket,
            #[cfg(feature = "multicast")]
            subscription: None,
            key: None,
            listener: None,
            work: None,
            touched: NonZeroUsize::new(self.touched.len() + 1),
        });
        self.touched.push(h);
    }
    fn link(&mut self, key: Key, h: SocketHandle) {
        self.index
            .entry(key)
            .and_modify(|g| g.insert(h))
            .or_insert(Group::One(h));
    }
    fn unlink(&mut self, key: Key, h: SocketHandle) {
        if let btree_map::Entry::Occupied(mut entry) = self.index.entry(key) {
            match entry.get_mut() {
                Group::One(owner) => {
                    debug_assert_eq!(*owner, h);
                    entry.remove();
                }
                Group::Shared(group) => {
                    group.remove(&h);
                    if group.len() == 1 {
                        let last = *group.first().unwrap();
                        entry.insert(Group::One(last));
                    }
                }
            }
        }
    }
    /// A readiness notification can outlive a socket. Slot reuse cannot
    /// turn such an event into a notification for the next occupant.
    pub fn contains(&self, h: SocketHandle) -> bool {
        self.slots
            .get(h.0)
            .is_some_and(|s| s.1 == h.1 && s.0.is_some())
    }
    /// Includes slots reserved by a TCP queue. Borrowed sockets are absent
    /// from lookups and iteration until that queue returns them.
    pub fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Number of slots backed by allocated storage, including free slots.
    /// An owned set can grow beyond this number on the next insertion.
    pub fn capacity(&self) -> usize {
        match &self.slots {
            Slots::Owned(items) => items.capacity(),
            Slots::Borrowed(items) => items.len(),
        }
    }
    /// Release an unused suffix of an owned table and spare work-list
    /// capacity. Live handles and slots loaned to a TCP queue stay put.
    /// Borrowed storage keeps its original length.
    pub fn shrink_to_fit(&mut self) {
        if let Slots::Owned(items) = &mut self.slots {
            while self.free.last().is_some_and(|&i| i + 1 == items.len()) {
                self.free.pop_last();
                items.pop();
            }
            items.shrink_to_fit();
        }
        self.touched.shrink_to_fit();
    }
    /// Explicit memory-pressure pass over resident TCP sockets with empty
    /// send and read queues. Skips slots loaned to a TCP queue. Returns
    /// released payload capacity in bytes. This never schedules protocol work.
    pub fn trim_idle_tcp_buffers(
        &mut self,
        now: Instant,
        idle_for: crate::time::Duration,
    ) -> usize {
        let mut released = 0usize;
        for slot in self.slots.iter_mut() {
            if let Some(Entry {
                socket: Socket::Tcp(tcp),
                ..
            }) = &mut slot.0
            {
                released = released.saturating_add(tcp.trim_idle_buffers(now, idle_for));
            }
        }
        released
    }
    #[cfg(any(feature = "async", feature = "dns"))]
    pub(crate) fn ephemeral_port(&self, tcp: bool, seed: u16) -> Option<u16> {
        let start = seed & 0x3fff;
        (0..16384u16)
            .map(|i| 49152 + ((start + i) & 0x3fff))
            .find(|p| {
                !self.iter().any(|(_, s)| match s {
                    Socket::Tcp(s) if tcp => {
                        s.local_endpoint().is_some_and(|a| a.port() == *p)
                            || s.listen_endpoint().port == *p
                    }
                    Socket::Udp(s) if !tcp => s.endpoint().port == *p,
                    _ => false,
                })
            })
    }

    fn below_limit(&self) -> bool {
        self.socket_limit.is_none_or(|limit| self.len() < limit)
    }
    /// Can an insertion acquire a slot and a fresh generation within the limit?
    pub fn has_room(&self) -> bool {
        self.generation != u64::MAX
            && self.below_limit()
            && (!self.free.is_empty() || matches!(self.slots, Slots::Owned(_)))
    }
    /// Retire the socket's indexes and queued work before recycling its slot.
    ///
    /// # Panics
    ///
    /// Panics on a stale, vacant or loaned slot. Use [`Self::try_remove`]
    /// when a callback can outlive the socket.
    #[track_caller]
    pub fn remove(&mut self, h: SocketHandle) -> Socket {
        let socket = self.take(h);
        self.free.insert(h.0);
        socket
    }
    /// Remove a resident socket, returning `None` if it has been removed
    /// or currently belongs to a TCP queue. Use handles from this set only.
    pub fn try_remove(&mut self, h: SocketHandle) -> Option<Socket> {
        self.contains(h).then(|| self.remove(h))
    }
    /// Recover reserved slots after a worker dropped its TCP queue. Stop
    /// steering and drop all queues for this table first. Returns `None`
    /// without changing the table while any queue still exists, even an
    /// empty one. This explicit scan cannot recover the lost transports.
    pub fn reclaim_abandoned_tcp(&mut self) -> Option<usize> {
        let Some(token) = self.identity.as_mut() else {
            return Some(0);
        };
        Shared::get_mut(token)?;
        let before = self.free.len();
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.0.is_none() {
                self.free.insert(index);
            }
        }
        self.identity = None;
        Some(self.free.len() - before)
    }

    pub(super) fn retire_loan(&mut self, h: SocketHandle) {
        debug_assert_eq!(self.slots[h.0].1, h.1);
        debug_assert!(self.slots[h.0].0.is_none());
        let inserted = self.free.insert(h.0);
        debug_assert!(inserted);
    }
    // Detach the *original* transport and all of its indexes, retaining
    // exclusive ownership of the slot. Restoration preserves the generation.
    pub(super) fn take(&mut self, h: SocketHandle) -> Socket {
        assert_eq!(self.slots[h.0].1, h.1, "stale socket handle");
        let entry = self.slots[h.0].0.take().expect("socket already removed");
        #[cfg(feature = "multicast")]
        if entry.subscription.is_some() {
            self.subscriptions = Some(Shared::new(()));
        }
        if let Some(position) = entry.touched {
            let i = position.get() - 1;
            self.touched.swap_remove(i);
            if let Some(next) = self.touched.get(i) {
                self.slots[next.0].0.as_mut().unwrap().touched = Some(position);
            }
        }
        if let Some((at, order)) = entry.work {
            self.queue.remove(&(at, order, h));
        }
        if let Some(key) = entry.key {
            self.unlink(key, h);
        }
        if let Some(port) = entry.listener {
            self.remove_listener(port, h);
        }
        entry.socket
    }
    /// A fallible borrow for delayed work that may outlive its socket.
    /// Both a changed generation and a mismatched transport return None.
    pub fn try_get<T: TypedSocket>(&self, h: SocketHandle) -> Option<&T> {
        let slot = self.slots.get(h.0)?;
        if slot.1 != h.1 {
            return None;
        }
        T::get(&slot.0.as_ref()?.socket)
    }
    /// Mutable counterpart of [`Self::try_get`]. Only successful borrows
    /// enqueue work for index and deadline reconciliation.
    pub fn try_get_mut<T: TypedSocket>(&mut self, h: SocketHandle) -> Option<&mut T> {
        let slot = self.slots.get_mut(h.0)?;
        if slot.1 != h.1 {
            return None;
        }
        let entry = slot.0.as_mut()?;
        let socket = T::get_mut(&mut entry.socket)?;
        if entry.touched.is_none() {
            entry.touched = NonZeroUsize::new(self.touched.len() + 1);
            self.touched.push(h);
        }
        Some(socket)
    }
    pub fn get<T: TypedSocket>(&self, h: SocketHandle) -> &T {
        assert_eq!(self.slots[h.0].1, h.1, "stale socket handle");
        T::get(
            &self.slots[h.0]
                .0
                .as_ref()
                .expect("vacant socket slot")
                .socket,
        )
        .expect("wrong socket type")
    }
    pub fn get_mut<T: TypedSocket>(&mut self, h: SocketHandle) -> &mut T {
        assert_eq!(self.slots[h.0].1, h.1, "stale socket handle");
        let entry = self.slots[h.0].0.as_mut().expect("vacant socket slot");
        if entry.touched.is_none() {
            entry.touched = NonZeroUsize::new(self.touched.len() + 1);
            self.touched.push(h);
        }
        T::get_mut(&mut entry.socket).expect("wrong socket type")
    }
    // Receive-only UDP operations cannot change the binding, peer or next
    // transmission. Do not enqueue a slot for index/deadline reconciliation.
    pub(super) fn udp_receiver(&mut self, h: SocketHandle) -> &mut crate::socket::udp::Socket {
        assert_eq!(self.slots[h.0].1, h.1, "stale socket handle");
        let entry = self.slots[h.0].0.as_mut().expect("vacant socket slot");
        TypedSocket::get_mut(&mut entry.socket).expect("wrong socket type")
    }
    /// Consume one datagram without scheduling protocol work.
    pub fn recv_udp(
        &mut self,
        h: SocketHandle,
    ) -> crate::wire::Result<(Vec<u8>, crate::socket::udp::UdpMetadata)> {
        self.udp_receiver(h).recv()
    }
    pub fn iter(&self) -> impl Iterator<Item = (SocketHandle, &Socket)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| Some((SocketHandle(i, s.1), &s.0.as_ref()?.socket)))
    }
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (SocketHandle, &mut Socket)> {
        let touched = &mut self.touched;
        self.slots.iter_mut().enumerate().filter_map(move |(i, s)| {
            let e = s.0.as_mut()?;
            let h = SocketHandle(i, s.1);
            if e.touched.is_none() {
                e.touched = NonZeroUsize::new(touched.len() + 1);
                touched.push(h);
            }
            Some((h, &mut e.socket))
        })
    }
    /// Look up an active stream using the receive demultiplexer, including
    /// changes made after the most recent call to Interface::poll.
    pub fn tcp_flow(
        &mut self,
        now: Instant,
        local: core::net::SocketAddr,
        peer: core::net::SocketAddr,
        ingress: u32,
    ) -> Option<SocketHandle> {
        self.reconcile(now);
        self.stream(local, peer, ingress)
    }
    pub(super) fn stream(
        &self,
        local: core::net::SocketAddr,
        peer: core::net::SocketAddr,
        ingress: u32,
    ) -> Option<SocketHandle> {
        self.candidates(Key::Stream(local, peer)).find(|&h| {
            self.get::<crate::socket::tcp::Socket>(h)
                .accepts_device(ingress)
        })
    }
    pub(super) fn candidates(&self, key: Key) -> impl Iterator<Item = SocketHandle> + '_ {
        self.index.get(&key).into_iter().flat_map(Group::iter)
    }
    pub(super) fn reconcile(&mut self, now: Instant) {
        while let Some(h) = self.touched.pop() {
            let e = self.slots[h.0].0.as_mut().unwrap();
            debug_assert_eq!(e.touched, NonZeroUsize::new(self.touched.len() + 1));
            e.touched = None;
            #[cfg(feature = "multicast")]
            {
                // Detect replacement through a mutable borrow, including
                // swaps of two sockets with already reconciled subscriptions.
                let token = match &e.socket {
                    Socket::Udp(s) => s.multicast.as_ref().and_then(|o| o.token.as_ref()),
                    _ => None,
                };
                if !same_token(e.subscription.as_ref(), token) {
                    e.subscription = token.cloned();
                    self.subscriptions = Some(Shared::new(()));
                }
            }
            let mut listener = None;
            let (key, at) = match &mut e.socket {
                Socket::Tcp(s) => {
                    if s.is_listening() || s.queued || s.passive_since().is_some() {
                        listener = Some((s.listen_endpoint().port, listeners::Membership::new(s)));
                    }
                    let key = if s.is_active() {
                        s.local_endpoint()
                            .zip(s.remote_endpoint())
                            .map(|(a, b)| Key::Stream(a, b))
                    } else {
                        None
                    };
                    (key, s.deadline(now))
                }
                Socket::Udp(s) => (
                    Some(s.endpoint().port)
                        .filter(|p| *p != 0)
                        .map(Key::Datagram),
                    s.pending().then_some(now),
                ),
                Socket::Raw(s) => (
                    Some(Key::Raw(s.ipv6, s.protocol)),
                    s.pending().then_some(now),
                ),
                Socket::Icmp(s) => (s.ident.map(Key::Echo), s.pending().then_some(now)),
            };
            let old = core::mem::replace(&mut e.key, key);
            if e.work.map(|w| w.0) != at {
                if let Some((at, k)) = e.work.take() {
                    self.queue.remove(&(at, k, h));
                }
                if let Some(at) = at {
                    self.order = self.order.checked_add(1).unwrap_or(NonZeroU64::MIN);
                    e.work = Some((at, self.order));
                    self.queue.insert((at, self.order, h));
                }
            }
            let port = listener.map(|(port, _)| port);
            if let Some(old) = core::mem::replace(&mut e.listener, port)
                && Some(old) != port
            {
                self.remove_listener(old, h);
            }
            if let Some((port, member)) = listener {
                self.listeners.entry(port).or_default().update(h, member);
            }
            if old != key {
                if let Some(k) = old {
                    self.unlink(k, h);
                }
                if let Some(k) = key {
                    self.link(k, h);
                }
            }
        }
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.queue.first().map(|item| item.0)
    }
    pub(super) fn pop_due(&mut self, now: Instant) -> Option<(SocketHandle, &mut Socket)> {
        if self.deadline()? > now {
            return None;
        }
        let (_, _, h) = self.queue.pop_first()?;
        let e = self.slots[h.0].0.as_mut().unwrap();
        e.work = None;
        e.touched = NonZeroUsize::new(self.touched.len() + 1);
        self.touched.push(h);
        Some((h, &mut e.socket))
    }
}

impl SocketSet<'_> {
    /// Receive-only deliveries do not affect bindings or protocol deadlines.
    pub(super) fn deliver(&mut self, key: Key, mut f: impl FnMut(&mut Socket)) {
        if let Some(group) = self.index.get(&key) {
            for h in group.iter() {
                f(&mut self.slots[h.0].0.as_mut().unwrap().socket);
            }
        }
    }
}

#[test]
fn last_socket_generation_cannot_wrap_during_fallible_insertion() {
    use crate::socket::tcp;
    let mut set = SocketSet::new(Vec::new());
    set.generation = u64::MAX - 1;
    let last = set.try_add(tcp::Socket::new(1, 1)).unwrap();
    let socket = set.try_remove(last).unwrap();
    assert!(!set.has_room());
    assert!(set.try_add(socket).is_err());
    assert!(set.is_empty() && !set.contains(last));
}

#[cfg(feature = "multicast")]
pub(super) fn same_token(a: Option<&Shared<()>>, b: Option<&Shared<()>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Shared::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}
