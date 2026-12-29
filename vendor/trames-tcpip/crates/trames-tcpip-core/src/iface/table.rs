//! Slot storage, demultiplexing indexes and the ordered work queue.
//! A caller can change a binding through a mutable socket borrow. Remember
//! the touched slot and reconcile its keys before processing the next packet.
use crate::{
    socket::{Shared, Socket, TypedSocket},
    time::Instant,
};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::ops::{Deref, DerefMut};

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
    Listener(u16),
    Stream(core::net::SocketAddr, core::net::SocketAddr),
}

#[derive(Debug)]
struct Entry {
    socket: Socket,
    #[cfg(feature = "multicast")]
    subscription: Option<Shared<()>>,
    key: Option<Key>,
    listener: Option<Key>,
    work: Option<(Instant, u64)>,
    touched: Option<usize>,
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
pub struct SocketSet<'a> {
    slots: Slots<'a>,
    // Allocated only when TCP queues borrow slots. Two socket sets may
    // contain exactly the same slot numbers and generations.
    pub(super) identity: Option<Shared<()>>,
    // Pointer identity distinguishes changes and switches between socket sets.
    #[cfg(feature = "multicast")]
    pub(super) subscriptions: Option<Shared<()>>,
    free: BTreeSet<usize>,
    index: BTreeMap<Key, BTreeSet<SocketHandle>>,
    touched: Vec<SocketHandle>,
    queue: BTreeSet<(Instant, u64, SocketHandle)>,
    order: u64,
}
impl<'a> SocketSet<'a> {
    pub fn new(slots: impl Into<Slots<'a>>) -> Self {
        let slots = slots.into();
        let free = (0..slots.len()).collect();
        let mut set = Self {
            slots,
            identity: None,
            #[cfg(feature = "multicast")]
            subscriptions: None,
            free,
            index: BTreeMap::new(),
            touched: Vec::new(),
            queue: BTreeSet::new(),
            order: 0,
        };
        for (i, slot) in set.slots.iter_mut().enumerate() {
            if let Some(e) = &mut slot.0 {
                #[cfg(feature = "multicast")]
                {
                    e.subscription = None;
                }
                e.key = None;
                e.listener = None;
                e.work = None;
                e.touched = Some(set.touched.len());
                set.touched.push(SocketHandle(i, slot.1));
                set.free.remove(&i);
            }
        }
        set
    }
    /// A handle is valid until removal. All queued work is retired before
    /// recycling the slot.
    pub fn add(&mut self, socket: impl Into<Socket>) -> SocketHandle {
        let i = self.free.pop_first().unwrap_or_else(|| {
            let Slots::Owned(items) = &mut self.slots else {
                panic!("no available socket slots")
            };
            items.push(SocketStorage::EMPTY);
            items.len() - 1
        });
        self.slots[i].1 = self.slots[i].1.wrapping_add(1);
        let h = SocketHandle(i, self.slots[i].1);
        self.put(h, socket.into());
        h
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
            touched: Some(self.touched.len()),
        });
        self.touched.push(h);
    }
    fn unlink(&mut self, key: Key, h: SocketHandle) {
        if let Some(group) = self.index.get_mut(&key) {
            group.remove(&h);
            if group.is_empty() {
                self.index.remove(&key);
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
    pub fn has_room(&self) -> bool {
        !self.free.is_empty() || matches!(self.slots, Slots::Owned(_))
    }
    pub fn remove(&mut self, h: SocketHandle) -> Socket {
        let socket = self.take(h);
        self.free.insert(h.0);
        socket
    }
    // Detach the *original* transport and all of its indexes, retaining
    // exclusive ownership of the slot. Only remove() recycles a generation.
    pub(super) fn take(&mut self, h: SocketHandle) -> Socket {
        assert_eq!(self.slots[h.0].1, h.1, "stale socket handle");
        let entry = self.slots[h.0].0.take().expect("socket already removed");
        #[cfg(feature = "multicast")]
        if entry.subscription.is_some() {
            self.subscriptions = Some(Shared::new(()));
        }
        if let Some(i) = entry.touched {
            self.touched.swap_remove(i);
            if let Some(next) = self.touched.get(i) {
                self.slots[next.0].0.as_mut().unwrap().touched = Some(i);
            }
        }
        if let Some((at, order)) = entry.work {
            self.queue.remove(&(at, order, h));
        }
        if let Some(key) = entry.key {
            self.unlink(key, h);
        }
        if let Some(key) = entry.listener {
            self.unlink(key, h);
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
            entry.touched = Some(self.touched.len());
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
            entry.touched = Some(self.touched.len());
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
                e.touched = Some(touched.len());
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
        self.index.get(&key).into_iter().flatten().copied()
    }
    pub(super) fn reconcile(&mut self, now: Instant) {
        while let Some(h) = self.touched.pop() {
            let e = self.slots[h.0].0.as_mut().unwrap();
            debug_assert_eq!(e.touched, Some(self.touched.len()));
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
                        listener = Some(Key::Listener(s.listen_endpoint().port));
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
                    self.order = self.order.wrapping_add(1);
                    e.work = Some((at, self.order));
                    self.queue.insert((at, self.order, h));
                }
            }
            let old_listener = core::mem::replace(&mut e.listener, listener);
            if old_listener != listener {
                if let Some(k) = old_listener {
                    self.unlink(k, h);
                }
                if let Some(k) = listener {
                    self.index.entry(k).or_default().insert(h);
                }
            }
            if old != key {
                if let Some(k) = old {
                    self.unlink(k, h);
                }
                if let Some(k) = key {
                    self.index.entry(k).or_default().insert(h);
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
        e.touched = Some(self.touched.len());
        self.touched.push(h);
        Some((h, &mut e.socket))
    }
}

impl SocketSet<'_> {
    /// Receive-only deliveries do not affect bindings or protocol deadlines.
    pub(super) fn deliver(&mut self, key: Key, mut f: impl FnMut(&mut Socket)) {
        if let Some(group) = self.index.get(&key) {
            for h in group {
                f(&mut self.slots[h.0].0.as_mut().unwrap().socket);
            }
        }
    }
}

#[cfg(feature = "multicast")]
pub(super) fn same_token(a: Option<&Shared<()>>, b: Option<&Shared<()>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Shared::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}
