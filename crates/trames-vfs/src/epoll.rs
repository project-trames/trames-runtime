// SPDX-License-Identifier: GPL-3.0-or-later
//! One original interest index and topology for source and solo execution.
use super::direct_io::{DirectWatch, WatchResource};
use super::*;
use crate::operation::Gate;
use trames_shared::state::Slot;
mod index;
pub(super) mod quota;
use index::Watches;
pub(super) use index::{Interest, Reverse};
mod delivery;
pub use delivery::{EpollBlocked, EpollDelivery, EpollObservations, EpollPrepareError};

type Observation = ((u32, u64), [u64; 2]);

use trames_kernel_files::epoll::Scan;
pub(super) use trames_kernel_files::epoll::{validate, EXCLUSIVE};

trames_shared::thread_local! { static WALK: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) }; }
/// Concurrent DEL/reverse-ADD may overlap a retired immutable snapshot. Bound
/// that mixed-generation traversal without a global read lock or guest errno.
pub(super) struct Traversal;
impl Traversal {
    pub(super) fn enter(live: &Arc<LiveEpoll>) -> Option<Self> {
        let id = Arc::as_ptr(live) as usize;
        WALK.with(|stack| {
            let mut stack = stack.borrow_mut();
            if stack.len() >= 5 || stack.contains(&id) {
                return None;
            }
            stack.push(id);
            Some(Self)
        })
    }
}
impl Drop for Traversal {
    fn drop(&mut self) {
        WALK.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}
/// Only admitted deliveries can consume. Peek may run concurrently with
/// MOD or DEL, so apply the latest mask and armed bit after the provider
/// returns. No watch loan spans a provider call or a nested traversal.
pub(super) fn inspect(
    scan: Scan,
    interest: &Interest,
    nested: bool,
    peek: impl FnOnce(u16) -> Result<Option<(u16, [u64; 2])>>,
) -> Result<Option<Observation>> {
    let before = interest.state.get();
    if !before.armed {
        return Ok(None);
    }
    let Some((ready, epoch)) = peek(before.events as u16)? else {
        return Ok(None);
    };
    Ok(interest.state.with(|state| {
        let ready = if nested || state.events != before.events {
            ready & (state.events as u16 | 8 | 16 | 32)
        } else {
            ready
        };
        state.scan(scan, ready, epoch).map(|event| (event, epoch))
    }))
}
pub(super) struct LiveEpoll {
    pub(super) gate: Arc<Gate>,
    pub(super) graph: Arc<epoll_graph::Graph>,
    open: trames_shared::Published<alloc::sync::Weak<SharedOpenDescription>>,
    watches: Watches,
    user: Arc<quota::User>,
    pub(super) cursor: Slot<Option<(u32, u64)>>,
    revision: AtomicU64,
    pub(super) changed: Arc<Readiness>,
}
impl LiveEpoll {
    pub(super) fn new(ids: &descriptor_factory::OpenIds, uid: u32) -> Arc<Self> {
        Arc::new(Self {
            gate: Arc::default(),
            graph: ids.epolls.clone(),
            user: ids.epoll_limits.user(uid),
            open: Default::default(),
            watches: Default::default(),
            cursor: Default::default(),
            revision: AtomicU64::new(0),
            changed: Arc::default(),
        })
    }
    pub(super) fn bind(self: &Arc<Self>, open: &Arc<SharedOpenDescription>) {
        let _ = self.open.set(Arc::downgrade(open));
    }
    pub(super) fn parents(&self) -> Vec<Arc<Self>> {
        self.open
            .get()
            .and_then(alloc::sync::Weak::upgrade)
            .map_or_else(Vec::new, |open| open.epoll_parents.parents())
    }
    pub(super) fn children(&self) -> Vec<Arc<LiveEpoll>> {
        self.snapshot()
            .iter()
            .filter_map(|watch| watch.2.nested())
            .collect()
    }
    pub(super) fn snapshot(&self) -> Arc<Vec<DirectWatch>> {
        self.watches.snapshot()
    }
    pub(super) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }
    /// Only interest mutations propagate topology/subscription revisions. Data
    /// notifications still follow the original leaf readiness subscriptions.
    fn publish(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
        let parents = self.parents();
        self.changed.notify_atomic();
        if parents.is_empty() {
            return;
        }
        let mut seen = alloc::collections::BTreeSet::new();
        let mut pending = parents;
        while let Some(parent) = pending.pop() {
            if !seen.insert(Arc::as_ptr(&parent) as usize) {
                continue;
            }
            parent.revision.fetch_add(1, Ordering::Relaxed);
            pending.extend(parent.parents());
            parent.changed.notify_atomic();
        }
    }
    fn update_index(self: &Arc<Self>, call: &EpollControl) -> Result<()> {
        let key = call.key;
        let previous = self.watches.get(key);
        validate(
            call.op,
            call.events,
            previous.as_ref().map(|w| w.state.get().events),
            call.target.is_nested(),
        )?;
        let target = &call._files[1].open;
        let new_state = || {
            let change_error = call.events & 0x80000000 != 0 && target.proc_watch().is_some();
            events::WatchState::new(call.events, call.data, change_error)
        };
        match (call.op, previous) {
            (1, Some(_)) => return Err(Errno(17)),
            (2 | 3, None) => return Err(Errno(2)),
            (2, Some(_)) => {
                self.watches.remove(key);
                target
                    .epoll_parents
                    .remove(Arc::as_ptr(self) as usize, key.0);
            }
            (3, Some(watch)) => {
                watch.state.replace(new_state());
            }
            (1, None) => {
                let charge = self.user.charge()?;
                self.watches
                    .add(key, call.target.clone(), new_state(), charge);
                target.epoll_parents.add(self, key.0);
            }
            _ => unreachable!(),
        }
        Ok(())
    }
    pub(super) fn wait_with(
        &self,
        max: usize,
        reader: Option<&Arc<dyn SignalReader>>,
    ) -> Result<Vec<(u32, u64)>> {
        let _permit = self.gate.for_caller()?;
        let cursor = self.cursor.get();
        let shared = self.snapshot();
        let mut result = Vec::new();
        for (key, state, target) in ordered(&shared, cursor) {
            let mut accepted = None;
            if let Some((event, epoch)) =
                inspect(Scan::Consume, state, target.is_nested(), |events| {
                    let Some(fd) = target.resolve_with(reader) else {
                        return Ok(None);
                    };
                    let ready = fd.peek_poll(events);
                    accepted = Some(fd);
                    Ok(Some(ready))
                })?
            {
                if let Some(fd) = accepted {
                    fd.acknowledge(epoch);
                }
                self.cursor.replace(Some(*key));
                result.push(event);
                if result.len() == max {
                    break;
                }
            }
        }
        Ok(result)
    }
}
/// One source/solo control body over accepted original OFDs. FD validation
/// precedes this function; target type/ET checks retain their canonical order.
pub(super) fn prepare_control(
    epoll: OpenHandle,
    target: OpenHandle,
    number: u32,
    op: u32,
    events: u32,
    data: u64,
) -> Result<EpollControl> {
    if OpenHandle::ptr_eq(&epoll, &target) {
        return Err(Errno(22));
    }
    let t = target.borrow();
    let resource_control = matches!(
        t.control,
        Some(
            events::SharedControl::Userfault(_)
                | events::SharedControl::Pid(_)
                | events::SharedControl::MessageQueue(_)
                | events::SharedControl::Fuse(_)
                | events::SharedControl::Tun(..)
                | events::SharedControl::Pressure(_)
                | events::SharedControl::Cgroup(_)
                | events::SharedControl::Binder(_)
                | events::SharedControl::Sync(_)
        )
    );
    if t.namespace.is_some()
        || matches!(t.kind, FdKind::Node(_))
            && t.bridge.is_none()
            && t.pipe.is_none()
            && t.kernel_log.is_none()
            && t.proc_watch().is_none()
            && !resource_control
            && !t
                .node
                .as_ref()
                .is_some_and(|n| n.simple_device == Some(simple_device::Kind::Random))
    {
        return Err(Errno(1));
    }
    if op != 2
        && events & 0x80000000 != 0
        && !matches!(t.kind, FdKind::Terminal)
        && t.local.is_none()
        && t.pipe.is_none()
        && t.kernel_log.is_none()
        && t.proc_watch().is_none()
        && !resource_control
        && t.socket.as_ref().and_then(|s| s.poll_epoch()).is_none()
        && !matches!(
            t.anonymous,
            Some(
                events::Anonymous::Event(_)
                    | events::Anonymous::Perf(_)
                    | events::Anonymous::Timer(_)
                    | events::Anonymous::Inotify(_)
                    | events::Anonymous::Uring(_)
                    | events::Anonymous::Epoll(_)
            )
        )
    {
        return Err(Errno(95));
    }
    if matches!(t.anonymous, Some(events::Anonymous::Bpf(_))) {
        return Err(Errno(1));
    }
    // Weak OFD identity prevents a foreign descriptor with a colliding local
    // open-id from retargeting a registration after close/reuse or FD transfer.
    let key = (number, Arc::as_ptr(&t.shared) as u64);
    drop(t);
    let live = match &epoll.borrow().anonymous {
        Some(events::Anonymous::Epoll(live)) => live.clone(),
        _ => return Err(Errno(22)),
    };
    let nested = matches!(
        &target.borrow().anonymous,
        Some(events::Anonymous::Epoll(_))
    );
    let epoll_file = SharedFd::new(epoll.borrow().shared.clone());
    let target_file = SharedFd::new(target.borrow().shared.clone());
    let target_open = OpenHandle::Shared(target_file.open.clone());
    let target = if nested {
        WatchResource::Nested(target_open.downgrade())
    } else {
        WatchResource::Original(target_open.downgrade())
    };
    Ok(EpollControl {
        live,
        key,
        op,
        events,
        data,
        target,
        _files: [epoll_file, target_file],
    })
}
/// Captured epoll_ctl file references survive its original mutex wait. No
/// numeric descriptor or guest event structure is revisited after admission.
pub struct EpollControl {
    live: Arc<LiveEpoll>,
    key: (u32, u64),
    op: u32,
    events: u32,
    data: u64,
    target: WatchResource,
    _files: [SharedFd; 2],
}
impl EpollControl {
    pub fn run_blocking(&self) -> Result<()> {
        while let Some(blocked) = self.attempt_wait()? {
            #[cfg(not(target_os = "none"))]
            drop(blocked.gate.enter_blocking());
            #[cfg(target_os = "none")]
            return Err(blocked.gate.pending());
        }
        Ok(())
    }
    pub fn attempt(&self) -> Result<bool> {
        self.attempt_wait().map(|blocked| blocked.is_none())
    }
    /// A nested update may wait on a different graph after an FD transfer.
    /// Return that exact object, retaining both original files on the call.
    pub fn attempt_wait(&self) -> Result<Option<EpollBlocked>> {
        let blocked = |gate| Ok(Some(EpollBlocked::new(gate, Some(self._files[0].clone()))));
        let Some(_permit) = self.live.gate.try_enter() else {
            return blocked(self.live.gate.clone());
        };
        if let Some(child) = self.target.nested() {
            let joined = match epoll_graph::Graph::join(&self.live.graph, &child.graph) {
                Ok(permit) => permit,
                Err(gate) => return blocked(gate),
            };
            if self.op == 1 {
                joined.validate(&self.live, &child)?;
            }
            self.live.update_index(self)?;
        } else {
            self.live.update_index(self)?;
        }
        self.live.publish();
        Ok(None)
    }
}
impl SharedFd {
    pub fn observe_epolls(&self, observations: &mut EpollObservations) {
        if let Some(events::SharedControl::Epoll(live)) = &self.open.control {
            observations.collect(live, Some(self.clone()));
        }
    }
}
pub(super) fn control(
    epoll: OpenHandle,
    target: OpenHandle,
    number: u32,
    op: u32,
    events: u32,
    data: u64,
) -> Result<()> {
    let call = prepare_control(epoll, target, number, op, events, data)?;
    call.run_blocking()
}
pub(super) fn ordered(
    watches: &[DirectWatch],
    cursor: Option<(u32, u64)>,
) -> impl Iterator<Item = &DirectWatch> {
    let at = cursor.map_or(0, |cursor| {
        watches.partition_point(|watch| watch.0 <= cursor)
    });
    watches[at..].iter().chain(watches[..at].iter())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    #[test]
    fn exclusive_waiters_wake_one_eligible_interest_and_all_ordinary_interests() {
        let mut v = Vfs::default();
        let event = v.eventfd(0, 0).unwrap();
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        let mut waits = Vec::new();
        for (i, interest) in [EXCLUSIVE | 4, EXCLUSIVE | 1, EXCLUSIVE | 1, 1]
            .into_iter()
            .enumerate()
        {
            let epoll = v.epoll_create(0).unwrap();
            v.epoll_ctl(epoll, 1, event, interest, i as u64).unwrap();
            let fd = v.direct_descriptors().get(epoll).unwrap();
            let signal = IoSignal::new(i as u32 + 1, Arc::downgrade(&wake));
            let subscriptions = fd.subscribe(&signal);
            waits.push((signal, subscriptions));
        }
        // OUT was already ready; a counter increment must notify IN listeners,
        // not let the first, OUT-only exclusive interest consume their wakeup.
        v.write(event, &1u64.to_le_bytes()).unwrap();
        assert!(waits[3].0.ready());
        assert_eq!(waits[1..3].iter().filter(|w| w.0.ready()).count(), 1);
    }
    #[test]
    fn driven_tcp_listener_wakes_exclusive_epoll_without_a_poll_timer() {
        use trames_shared::ProtocolEntry;
        let mut v = Vfs::default();
        let fabric = trames_net::Fabric::new().unwrap();
        v.configure_virtual_network(&fabric, 2, NetworkMode::Full)
            .unwrap();
        let listener = v.socket(2, 1, 0).unwrap();
        let client = v.socket(2, 1, 0).unwrap();
        let addr = trames_net::encode_address("127.0.0.1:34815".parse().unwrap());
        let server = v.socket_fd(listener).unwrap();
        server.bind_bytes(&addr).unwrap();
        server.listen(8).unwrap();
        let ep = v.epoll_create(0).unwrap();
        v.epoll_ctl(ep, 1, listener, EXCLUSIVE | 1, 23).unwrap();
        let fd = v.direct_descriptors().get(ep).unwrap();
        assert!(fd.next_deadline().is_some());
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        let mut driver = ProtocolEntry::new(
            v.descriptor_factory().network_protocol(),
            Arc::downgrade(&wake),
        );
        let signal = IoSignal::new(1, Arc::downgrade(&wake));
        let _subscriptions = fd.subscribe(&signal);
        assert!(fd.epoll_wait(1).unwrap().is_empty());
        assert!(fd.next_deadline().is_none());
        assert!(!signal.ready());
        let client = v.socket_fd(client).unwrap();
        assert_eq!(client.connect_bytes(&addr), Err(trames_net::NetError(115)));
        driver.progress(&|| panic!("local connection")).unwrap();
        assert!(signal.ready());
        assert_eq!(fd.epoll_wait(1).unwrap(), vec![(1, 23)]);
        server.accept().unwrap();
        drop(driver);
        assert!(fd.next_deadline().is_some());
    }

    #[test]
    fn exclusive_virtual_socket_wakes_on_each_fresh_datagram() {
        let mut v = Vfs::default();
        let fabric = trames_net::Fabric::new().unwrap();
        v.configure_virtual_network(&fabric, 2, NetworkMode::Full)
            .unwrap();
        let rx = v.socket(2, 2, 0).unwrap();
        let tx = v.socket(2, 2, 0).unwrap();
        let addr = "127.0.0.1:34814".parse().unwrap();
        let receiver = v.socket_fd(rx).unwrap();
        receiver
            .bind_bytes(&trames_net::encode_address(addr))
            .unwrap();
        let sender = v.socket_fd(tx).unwrap();
        let ep = v.epoll_create(0).unwrap();
        v.epoll_ctl(ep, 1, rx, EXCLUSIVE | 1, 23).unwrap();
        let fd = v.direct_descriptors().get(ep).unwrap();
        let wake: Arc<dyn IoWake> = Arc::new(Wake);
        for byte in [42, 43] {
            let signal = IoSignal::new(1, Arc::downgrade(&wake));
            let _subscriptions = fd.subscribe(&signal);
            assert!(!signal.ready());
            sender.send(&[byte], 0, Some(addr)).unwrap();
            assert!(signal.ready());
            assert_eq!(fd.epoll_wait(1).unwrap(), vec![(1, 23)]);
            assert_eq!(receiver.recv(1, 0).unwrap().data, [byte]);
        }
    }
    #[test]
    fn exclusive_registration_is_add_only_and_cannot_target_another_epoll() {
        let mut v = Vfs::default();
        let event = v.eventfd(0, 0).unwrap();
        let epoll = v.epoll_create(0).unwrap();
        let nested = v.epoll_create(0).unwrap();
        assert_eq!(
            v.epoll_ctl(epoll, 1, event, EXCLUSIVE | 0x40000001, 0),
            Err(Errno(22))
        );
        assert_eq!(
            v.epoll_ctl(epoll, 1, nested, EXCLUSIVE | 1, 0),
            Err(Errno(22))
        );
        v.epoll_ctl(epoll, 1, event, EXCLUSIVE | 1, 0).unwrap();
        assert_eq!(v.epoll_ctl(epoll, 3, event, 1, 0), Err(Errno(22)));
        v.epoll_ctl(epoll, 2, event, u32::MAX, 0).unwrap();
        v.epoll_ctl(epoll, 1, event, 1, 0).unwrap();
        assert_eq!(
            v.epoll_ctl(epoll, 3, event, EXCLUSIVE | 1, 0),
            Err(Errno(22))
        );
    }
}

#[cfg(test)]
#[path = "epoll_graph_tests.rs"]
mod graph_tests;
