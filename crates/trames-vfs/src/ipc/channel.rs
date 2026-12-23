// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared AF_UNIX bytes/state and original owning rights. No guest pointer or
//! mutable descriptor table crosses a queued message.
use super::super::*;
use super::shared_rights::{QueuedRights, SharedRights};
use crate::readiness::Readiness;
use trames_net::local_channel::{self, DEFAULT_BUFFER};
use trames_shared::{Custody, CustodyWrite};

pub(super) struct SenderReady(Arc<Readiness>);
impl local_channel::SenderWake for SenderReady {
    fn publish(&self) {
        // Releasing a packet from another receiver does not lock the sender.
        // Pair with Readiness::subscribe before the sender checks its budget.
        self.0.notify_atomic();
    }
}
type DatagramBudget = local_channel::DatagramBudget<SenderReady>;
pub(super) type DatagramSource = local_channel::DatagramSource<SenderReady>;
type DatagramCharge = local_channel::DatagramCharge<SenderReady>;
type Data = local_channel::Channel<QueuedRights, DatagramCharge>;

pub(crate) struct Received {
    pub data: Vec<u8>,
    pub length: usize,
    pub truncated: bool,
    pub has_sender: bool,
    pub(super) rights: Option<QueuedRights>,
    pub credentials: Option<[u32; 3]>,
    pub timestamp: Option<[u64; 2]>,
    pub source: Vec<u8>,
    pub(super) options: [u32; 2],
}

impl From<local_channel::Received<QueuedRights>> for Received {
    fn from(value: local_channel::Received<QueuedRights>) -> Self {
        Self {
            data: value.data,
            length: value.length,
            truncated: value.truncated,
            has_sender: value.has_sender,
            rights: value.rights,
            credentials: value.credentials,
            timestamp: value.timestamp,
            source: value.source,
            options: value.options,
        }
    }
}
pub(crate) struct Resource {
    pub(super) ends: [alloc::sync::Weak<super::LocalResource>; 2],
    kind: u32,
    // Serialize only this endpoint pair's synchronous queue transitions.
    // Peer notification, rights retirement and Linux waits run outside.
    data: Custody<Data>,
    pub readiness: Arc<Readiness>,
    datagram_budget: Option<Arc<DatagramBudget>>,
}
impl Resource {
    pub fn kind(&self) -> u32 {
        self.kind
    }
    pub fn new(kind: u32, connected: bool) -> Arc<Self> {
        Self::with_readiness(kind, connected, Arc::default())
    }
    pub(super) fn with_readiness(
        kind: u32,
        connected: bool,
        readiness: Arc<Readiness>,
    ) -> Arc<Self> {
        Arc::new(Self {
            datagram_budget: (kind == 2 && !connected).then(|| {
                Arc::new(DatagramBudget::new(
                    DEFAULT_BUFFER,
                    SenderReady(readiness.clone()),
                ))
            }),
            ends: Default::default(),
            kind,
            data: Custody::new(Data::new(kind, connected, DEFAULT_BUFFER)),
            readiness,
        })
    }
    // Notifications must leave the channel lock before entering the run queue.
    fn change<T>(&self, f: impl FnOnce(&mut Data) -> T) -> T {
        self.update(self.data.borrow_mut_control(), f)
    }
    fn update<T>(&self, mut data: CustodyWrite<'_, Data>, f: impl FnOnce(&mut Data) -> T) -> T {
        let before = data.epochs();
        let result = f(&mut data);
        let changed = before != data.epochs();
        drop(data);
        if changed {
            self.readiness.notify_locked();
        }
        result
    }
    pub fn readable_bytes(&self, side: usize) -> usize {
        self.data.borrow_mut_control().readable_bytes(side)
    }
    pub fn set_passcred(&self, side: usize, enabled: bool) {
        self.data.borrow_mut_control().set_passcred(side, enabled);
    }
    pub fn set_timestamp(&self, side: usize, mode: u32) {
        self.data.borrow_mut_control().set_timestamp(side, mode);
    }
    pub fn set_low_water(&self, side: usize, value: u32) {
        self.data.borrow_mut_control().set_low_water(side, value);
    }
    pub fn low_water(&self, side: usize) -> u32 {
        self.data.borrow_mut_control().low_water(side)
    }
    pub fn buffer_size(&self, side: usize, receive: bool) -> usize {
        self.data.borrow_mut_control().buffer_size(side, receive)
    }
    pub(super) fn inherit_options(&self, side: usize, original: &Resource, from: usize) {
        let values = original.data.borrow_mut_control().options(from);
        self.data.borrow_mut_control().inherit_options(side, values);
    }
    pub(super) fn set_buffer_unnotified(&self, side: usize, option: u32, value: u32) {
        let receive = matches!(option, 8 | 33);
        let bytes = local_channel::socket_buffer_size(option, value as i32);
        if !receive {
            if let Some(budget) = &self.datagram_budget {
                budget.set_limit_unnotified(bytes);
            }
        }
        self.data
            .borrow_mut_control()
            .set_buffer(side, receive, bytes);
    }
    pub fn shutdown(&self, side: usize, how: u32) -> Result<()> {
        self.change(|data| data.shutdown(side, how))
            .map_err(|e| Errno(e.0))
    }
    pub fn close(&self, side: usize) {
        self.close_mode(side, false);
    }
    pub(super) fn abort(&self, side: usize) {
        self.close_mode(side, true);
    }
    fn close_mode(&self, side: usize, reset: bool) {
        let packets = self.change(|data| data.close(side, reset));
        drop(packets); // Final close and owning-graph retirement run outside Data.
    }
    pub(super) fn take_error(&self, side: usize) -> u32 {
        self.data.borrow_mut_control().take_error(side)
    }
    pub fn send_check(&self, side: usize, flags: u32) -> Result<()> {
        local_channel::check_send_flags(flags).map_err(|e| Errno(e.0))?;
        crate::resource_io::data(&self.data)?
            .send_check(side)
            .map_err(|e| Errno(e.0))
    }
    pub fn send_credentials(
        &self,
        side: usize,
        bytes: &[u8],
        flags: u32,
        identity: Option<[u32; 3]>,
    ) -> Result<usize> {
        self.send_ancillary(side, bytes, flags, None, identity, false)
    }
    /// The immediate syscall path can only commit a whole blocking write.
    /// Decide while holding the same queue lock as the enqueue.
    pub(crate) fn try_send_whole(
        &self,
        side: usize,
        bytes: &[u8],
        flags: u32,
        identity: Option<[u32; 3]>,
    ) -> Result<usize> {
        local_channel::check_send_flags(flags).map_err(|e| Errno(e.0))?;
        self.send_ancillary_charged::<false, true>(side, bytes, flags, None, identity, false, None)
    }
    pub(super) fn send_shared(
        &self,
        side: usize,
        bytes: &[u8],
        flags: u32,
        rights: SharedRights,
        identity: Option<[u32; 3]>,
    ) -> Result<usize> {
        self.send_shared_mode(side, bytes, flags, rights, identity, false)
    }
    pub(super) fn send_shared_mode(
        &self,
        side: usize,
        bytes: &[u8],
        flags: u32,
        rights: SharedRights,
        identity: Option<[u32; 3]>,
        explicit: bool,
    ) -> Result<usize> {
        let rights = if rights.owns_unix() {
            self.send_check(side, flags)?;
            let receiver = self.ends[1 - side]
                .upgrade()
                .ok_or(Errno(if self.kind == 2 { 111 } else { 32 }))?;
            QueuedRights::for_receiver(&receiver, rights)?
        } else {
            (!rights.is_empty()).then_some(QueuedRights::Shared(rights))
        };
        self.send_ancillary(side, bytes, flags, rights, identity, explicit)
    }
    pub(super) fn datagram_source(&self, name: Vec<u8>) -> Arc<DatagramSource> {
        self.datagram_budget
            .as_ref()
            .expect("addressed datagram")
            .source(name)
    }
    pub(super) fn check_datagram_send(&self, length: usize) -> Result<()> {
        self.data
            .borrow_mut_control()
            .check_datagram_send(length)
            .map_err(|e| Errno(e.0))
    }
    pub fn outgoing_bytes(&self, side: usize) -> usize {
        self.datagram_budget.as_ref().map_or_else(
            || self.data.borrow_mut_control().outgoing_bytes(side),
            |budget| budget.used(),
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_addressed(
        &self,
        bytes: &[u8],
        flags: u32,
        rights: Option<QueuedRights>,
        identity: [u32; 3],
        source: Arc<DatagramSource>,
        explicit: bool,
    ) -> Result<usize> {
        self.send_ancillary_charged::<true, false>(
            1,
            bytes,
            flags,
            rights,
            Some(identity),
            explicit,
            Some(source),
        )
    }
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_ancillary(
        &self,
        side: usize,
        bytes: &[u8],
        flags: u32,
        rights: Option<QueuedRights>,
        identity: Option<[u32; 3]>,
        explicit: bool,
    ) -> Result<usize> {
        local_channel::check_send_flags(flags).map_err(|e| Errno(e.0))?;
        self.send_ancillary_charged::<false, false>(
            side, bytes, flags, rights, identity, explicit, None,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn send_ancillary_charged<const ADDRESSED: bool, const WHOLE: bool>(
        &self,
        side: usize,
        bytes: &[u8],
        flags: u32,
        rights: Option<QueuedRights>,
        identity: Option<[u32; 3]>,
        explicit: bool,
        mut source: Option<Arc<DatagramSource>>,
    ) -> Result<usize> {
        debug_assert!(local_channel::check_send_flags(flags).is_ok());
        self.update(crate::resource_io::data(&self.data)?, |data| {
            data.send::<ADDRESSED, WHOLE>(
                side,
                bytes,
                rights.as_ref(),
                identity,
                explicit,
                || {
                    let now = trames_shared::time::SystemTime::now()
                        .duration_since(trames_shared::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    [now.as_secs(), u64::from(now.subsec_nanos())]
                },
                |count| {
                    source
                        .take()
                        .expect("addressed sender source")
                        .charge::<QueuedRights>(count)
                },
            )
        })
        .map_err(|e| Errno(e.0))
    }
    /// Ancillary data leaves Data before final-close callbacks. Plain byte
    /// projections may defer before consuming a packet requiring ancillary ABI.
    pub fn recv(
        &self,
        side: usize,
        count: usize,
        flags: u32,
        allow_rights: bool,
    ) -> Option<Result<Received>> {
        if self.datagram_budget.is_some() {
            self.recv_mode::<true>(side, count, flags, allow_rights, false)
        } else {
            self.recv_mode::<false>(side, count, flags, allow_rights, false)
        }
    }
    pub(crate) fn recv_portable(
        &self,
        side: usize,
        count: usize,
        flags: u32,
    ) -> Option<Result<Received>> {
        self.recv_mode::<true>(side, count, flags, true, false)
    }
    pub(crate) fn recv_paired_portable(
        &self,
        side: usize,
        count: usize,
        flags: u32,
    ) -> Option<Result<Received>> {
        self.recv_mode::<false>(side, count, flags, true, false)
    }
    pub(crate) fn recv_message(
        &self,
        side: usize,
        count: usize,
        flags: u32,
    ) -> Option<Result<Received>> {
        if self.datagram_budget.is_some() {
            self.recv_mode::<true>(side, count, flags, true, true)
        } else {
            self.recv_mode::<false>(side, count, flags, true, true)
        }
    }
    pub(crate) fn recv_message_bytes(
        &self,
        side: usize,
        count: usize,
        flags: u32,
    ) -> Option<Result<Received>> {
        self.recv_mode::<false>(side, count, flags, false, true)
    }
    fn recv_mode<const ADDRESSED: bool>(
        &self,
        side: usize,
        count: usize,
        flags: u32,
        ancillary: bool,
        message: bool,
    ) -> Option<Result<Received>> {
        if let Err(e) = local_channel::check_receive(self.kind, count, flags, PIPE_CAPACITY) {
            return Some(Err(Errno(e.0)));
        }
        let data = match crate::resource_io::data(&self.data) {
            Ok(data) => data,
            Err(error) => return Some(Err(error)),
        };
        let (result, retired) = self.update(data, |data| {
            data.receive::<ADDRESSED>(side, count, flags, ancillary, message)
        });
        drop(retired);
        result.map(|result| result.map(Into::into).map_err(|e| Errno(e.0)))
    }
    pub fn poll(&self, side: usize, events: u16) -> (u16, [u64; 2]) {
        let data = self.data.borrow_mut_control();

        let budget = self.datagram_budget.as_ref().map(|b| b.snapshot());
        data.poll(side, events, budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unix_admission_wakes_without_resending() {
        for kind in [1, 2, 5] {
            let socket = Resource::new(kind, true);
            let held = socket.data.borrow_mut_control();
            let attempt = || {
                crate::byte_attempt(|| {
                    Some(
                        socket
                            .send_credentials(0, b"hi", 0x40, None)
                            .map(|n| n as u64),
                    )
                })
            };
            let check =
                crate::byte_attempt(|| Some(socket.send_check(0, 0).map(|_| 0))).unwrap_err();
            let send = attempt().unwrap_err();
            let read =
                crate::byte_attempt(|| socket.recv(1, 8, 0, true).map(|result| result.map(|_| 0)))
                    .unwrap_err();
            assert!(!check.ready() && !send.ready() && !read.ready());
            drop(held);
            assert!(check.ready() && send.ready() && read.ready());
            assert!(matches!(attempt(), Ok(Some(Ok(2)))));
            assert_eq!(socket.recv(1, 8, 0, true).unwrap().unwrap().data, b"hi");
            assert!(matches!(socket.recv(1, 8, 0, true), Some(Err(Errno(11)))));
        }
    }
    #[test]
    fn local_socket_limits_follow_shared_linux_options_and_keep_peer_independence() {
        for kind in [1, 2, 5] {
            let mut v = Vfs::default();
            let [a, b] = v.socketpair(1, kind, 0).unwrap();
            let tx = v.local_socket(a).unwrap().unwrap();
            let rx = v.local_socket(b).unwrap().unwrap();
            for option in [7u32, 8] {
                assert_eq!(tx.buffer_size(option == 8), 212992);
                for (name, request, expected) in [
                    (option, 1 << 20, 2 << 20),
                    (option, u32::MAX, 8 << 20),
                    (option + 25, 1 << 24, 2 << 24),
                    (option + 25, u32::MAX, if option == 7 { 4608 } else { 2304 }),
                ] {
                    tx.set_reuse(name, request).unwrap();
                    assert_eq!(tx.buffer_size(option == 8), expected);
                    assert_eq!(rx.buffer_size(option == 8), 212992);
                }
            }
        }
    }
    #[test]
    fn addressed_validation_preserves_error_priority_after_shutdown() {
        let socket = Resource::new(2, false);
        socket.set_buffer_unnotified(0, 7, 1024);
        assert_eq!(socket.check_datagram_send(4576), Ok(()));
        socket.shutdown(0, 1).unwrap();
        assert_eq!(socket.check_datagram_send(4577), Err(Errno(90)));
        assert_eq!(socket.check_datagram_send(4576), Err(Errno(32)));
    }
    #[test]
    fn sender_retry_observes_retirement_or_a_wake_across_independent_channels() {
        struct Wake;
        impl IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let sender = Resource::new(2, false);
        let receiver = Resource::new(2, false);
        sender.set_buffer_unnotified(0, 7, 1024);
        let source = sender.datagram_source(Vec::new());
        let (start, started) = std::sync::mpsc::sync_channel(0);
        let (finish, finished) = std::sync::mpsc::sync_channel(0);
        let mut missed = 0;
        const ROUNDS: usize = 4096;
        std::thread::scope(|scope| {
            let rx = receiver.clone();
            scope.spawn(move || {
                for _ in 0..ROUNDS {
                    started.recv().unwrap();
                    let out = rx.recv_portable(0, 0, 0).unwrap().unwrap();
                    finish.send(()).unwrap();
                    assert!(out.truncated);
                }
            });
            for _ in 0..ROUNDS {
                receiver
                    .send_addressed(&[0; 4576], 0, None, [0; 3], source.clone(), false)
                    .unwrap();
                assert_eq!(sender.poll(0, 4).0, 0);
                let signal = IoSignal::new(1, alloc::sync::Weak::<Wake>::new());
                start.send(()).unwrap();
                let subscription = sender.readiness.subscribe(&signal);
                let writable = sender.poll(0, 4).0;
                finished.recv().unwrap();
                missed += usize::from(writable == 0 && !signal.ready());
                drop(subscription);
            }
        });
        assert_eq!(missed, 0);
        assert_eq!(sender.outgoing_bytes(0), 0);
    }
    #[test]
    fn raw_unix_sockets_are_datagrams_before_publication_and_keep_fd_flags() {
        let mut v = Vfs::default();
        let flags = 3 | O_NONBLOCK | O_CLOEXEC;
        let fd = v.socket(1, flags, 0).unwrap();
        assert_eq!(v.local_socket(fd).unwrap().unwrap().kind(), 2);
        assert_ne!(v.flags(fd).unwrap() & O_NONBLOCK, 0);
        assert_eq!(v.fd_flags_snapshot().fcntl(fd, 1, 0), Ok(1));
        let [a, b] = v.socketpair(1, flags, 0).unwrap();
        assert_eq!(v.local_socket(a).unwrap().unwrap().kind(), 2);
        let direct = v.direct_descriptors();
        assert_eq!(direct.get(a).unwrap().write(b"packet"), Ok(6));
        assert_eq!(direct.get(b).unwrap().read(2), Ok(b"pa".to_vec()));
        assert_eq!(direct.get(b).unwrap().read(9), Err(Errno(11)));
        assert_eq!(v.socket(1, flags, 2), Err(Errno(93)));
        assert_eq!(v.socket(1, 4, 0), Err(Errno(94)));
        assert_eq!(v.socket(1, 4, 2), Err(Errno(93)));
        assert_eq!(v.socketpair(1, 11, 2), Err(Errno(22)));
        assert_eq!(v.socketpair(16, 2, 0), Err(Errno(95)));
        assert_eq!(v.socketpair(16, 1, 1), Err(Errno(94)));
        assert_eq!(v.socketpair(999, 16, 0), Err(Errno(22)));
        assert_eq!(v.socket(2, 1, u32::MAX), Err(Errno(22)));
    }
    #[test]
    fn addressed_datagrams_can_reconnect_to_the_same_or_a_new_peer_but_cannot_accept() {
        let mut v = Vfs::default();
        let a = v.socket(1, 2, 0).unwrap();
        let b = v.socket(1, 2, 0).unwrap();
        let c = v.socket(1, 3, 0).unwrap();
        let first = v.local_socket(a).unwrap().unwrap();
        let second = v.local_socket(b).unwrap().unwrap();
        let sender = v.local_socket(c).unwrap().unwrap();
        let address_a = b"\x01\x00\0reconnect-a";
        let address_b = b"\x01\x00\0reconnect-b";
        v.local_bind(&first, address_a).unwrap();
        v.local_bind(&second, address_b).unwrap();
        assert_eq!(v.local_accept(&first, 0), Err(Errno(95)));
        assert_eq!(v.local_accept(&first, 4), Err(Errno(22)));
        for address in [address_a, address_a, address_b] {
            v.local_connect(&sender, address).unwrap();
            assert_eq!(sender.name(true).unwrap(), address);
            assert_eq!(sender.send(b"x", 0), Ok(1));
            let receiver = if address == address_a {
                &first
            } else {
                &second
            };
            assert_eq!(receiver.recv(1, 0).unwrap().data, b"x");
        }
        assert_eq!(first.recv(1, 0).err(), Some(Errno(11)));
    }
    #[test]
    fn shutdown_notifies_existing_waiters_and_propagates_only_on_connected_transports() {
        struct Wake;
        impl IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let target: Arc<dyn IoWake> = Arc::new(Wake);
        for kind in [1, 2, 5] {
            let resource = Resource::new(kind, true);
            let signal = IoSignal::new(1, Arc::downgrade(&target));
            let _subscription = resource.readiness.subscribe(&signal);
            resource.shutdown(0, 0).unwrap();
            assert!(signal.ready());
            assert_eq!(resource.poll(0, 0x2005).0, 0x2005);
            assert_eq!(resource.poll(1, 0).0, 0);
            assert_eq!(resource.send_credentials(1, b"x", 0, None), Err(Errno(32)));
            resource.shutdown(0, 1).unwrap();
            assert_eq!(resource.poll(0, 0x2005).0, 0x2015);
            assert_eq!(resource.poll(1, 0).0, if kind == 2 { 0 } else { 16 });
            let received = resource.recv_message(1, 0, 0x40).unwrap();
            if kind == 2 {
                assert!(matches!(received, Err(Errno(11))));
            } else {
                assert!(received.unwrap().data.is_empty());
            }
        }
    }
    #[test]
    fn empty_zero_length_message_waits_but_plain_read_does_not_consume_pending_error() {
        let data = Resource::new(1, true);
        for flags in [0, 2, 0x20, 0x22] {
            assert!(matches!(
                data.recv_message(0, 0, flags),
                Some(Err(Errno(11)))
            ));
            assert!(matches!(
                data.recv_message_bytes(0, 0, flags),
                Some(Err(Errno(11)))
            ));
            assert!(data
                .recv(0, 0, flags, false)
                .unwrap()
                .unwrap()
                .data
                .is_empty());
        }
        data.send_credentials(0, b"unread", 0, None).unwrap();
        data.shutdown(1, 2).unwrap();
        assert!(data.recv_message(0, 1, 0).unwrap().unwrap().data.is_empty());
        data.close(1);
        assert_ne!(data.poll(0, 0).0 & 8, 0);
        assert!(data.recv(0, 0, 0, false).unwrap().unwrap().data.is_empty());
        assert!(matches!(data.recv(0, 1, 0, false), Some(Err(Errno(104)))));
        assert_eq!(data.take_error(0), 0);
        assert_eq!(data.poll(0, 0).0, 16);
        assert!(data.recv_message(0, 1, 0).unwrap().unwrap().data.is_empty());
    }
    #[test]
    fn closing_listener_resets_only_its_unaccepted_connections_and_error_is_consumed_once() {
        let mut v = Vfs::default();
        for accepted in [false, true] {
            let listener = v.socket(1, 1, 0).unwrap();
            let endpoint = v.local_socket(listener).unwrap().unwrap();
            v.local_bind(&endpoint, &[1, 0, 0, if accepted { b'a' } else { b'b' }])
                .unwrap();
            endpoint.listen(1).unwrap();
            let client = v.socket(1, 1, 0).unwrap();
            let peer = v.local_socket(client).unwrap().unwrap();
            v.local_connect(&peer, &endpoint.name(false).unwrap())
                .unwrap();
            let server = accepted.then(|| v.local_accept(&endpoint, 0).unwrap().0);
            drop(endpoint);
            v.close(listener).unwrap();
            if let Some(server) = server {
                assert_eq!(peer.take_error(), 0);
                assert_eq!(v.write(client, b"ok"), Ok(2));
                assert_eq!(v.read(server, 2), Ok(b"ok".to_vec()));
            } else {
                assert_ne!(v.poll(client, 0) & 8, 0);
                assert_eq!(peer.take_error(), 104);
                assert_eq!(peer.take_error(), 0);
                assert_eq!(v.read(client, 1), Ok(Vec::new()));
            }
        }
    }
    #[test]
    fn unix_sender_budget_ignores_receive_buffer_and_growing_it_unblocks_poll() {
        for kind in [1, 2, 5] {
            let data = Resource::new(kind, true);
            data.set_buffer_unnotified(1, 8, 128);
            let bytes = vec![7; DEFAULT_BUFFER / 4];
            for _ in 0..4 {
                assert_eq!(
                    data.send_credentials(0, &bytes, 0x40, None),
                    Ok(bytes.len())
                );
            }
            assert_eq!(data.poll(0, 4).0, 0);
            assert_eq!(data.send_credentials(0, &bytes, 0x40, None), Err(Errno(11)));
            data.set_buffer_unnotified(0, 7, DEFAULT_BUFFER as u32);
            assert_eq!(data.poll(0, 4).0, 4);
            assert_eq!(
                data.send_credentials(0, &bytes, 0x40, None),
                Ok(bytes.len())
            );
            let out = data.recv_message(1, bytes.len(), 0).unwrap().unwrap();
            assert_eq!(out.data, bytes);
        }
    }
    #[test]
    fn explicit_credentials_and_sender_passcred_are_distinct_from_late_receive_enable() {
        for kind in [1, 2, 5] {
            for mode in 0..3 {
                let mut vfs = Vfs::default();
                let [a, b] = vfs.socketpair(1, kind, 0).unwrap();
                let tx = vfs.direct_descriptors().get(a).unwrap();
                let receiver = vfs.local_socket(b).unwrap().unwrap();
                if mode == 1 {
                    vfs.local_socket(a)
                        .unwrap()
                        .unwrap()
                        .set_reuse(16, 1)
                        .unwrap();
                }
                let rights = SharedRights::default();
                let result = if mode == 2 {
                    tx.send_local_message_explicit(b"x", 0, &rights, [42, 1000, 1001])
                } else {
                    tx.send_local_message(b"x", 0, &rights, [42, 1000, 1001])
                };
                assert_eq!(result, Some(Ok(1)));
                receiver.set_reuse(16, 1).unwrap();
                assert_eq!(
                    receiver.recv(1, 0).unwrap().credentials,
                    Some(if mode == 0 {
                        [0, u32::MAX, u32::MAX]
                    } else {
                        [42, 1000, 1001]
                    })
                );
            }
        }
    }
    #[test]
    fn credentials_survive_partial_reads_and_cached_worker_capabilities() {
        let mut vfs = Vfs::default();
        let [a, b] = vfs.socketpair(1, 1, 0).unwrap();
        let direct = vfs.direct_descriptors();
        let tx = direct.get(a).unwrap();
        let rx = direct.get(b).unwrap();
        let receiver = vfs.local_socket(b).unwrap().unwrap();
        receiver.set_reuse(16, 1).unwrap();
        assert_eq!(
            tx.send_credentials(b"abc", 0, Some([42, 1000, 1001])),
            Ok(3)
        );
        assert_eq!(
            tx.send_credentials(b"def", 0, Some([43, 1002, 1003])),
            Ok(3)
        );
        assert_eq!(rx.recv_local_message(9, 2).unwrap().unwrap().data, b"abc");
        let first = receiver.recv(1, 0).unwrap();
        assert_eq!(first.data, b"a");
        assert_eq!(first.credentials, Some([42, 1000, 1001]));
        let rest = receiver.recv(9, 0).unwrap();
        assert_eq!(rest.data, b"bc");
        assert_eq!(rest.credentials, first.credentials);
        let next = receiver.recv(9, 0).unwrap();
        assert_eq!(next.data, b"def");
        assert_eq!(next.credentials, Some([43, 1002, 1003]));
        tx.send_credentials(b"raw", 0, Some([44, 1003, 1004]))
            .unwrap();
        assert_eq!(rx.read_attempt(9).unwrap().unwrap(), b"raw");
        assert_eq!(tx.send(b"missing-identity", 0), Err(Errno(95)));
        assert_eq!(vfs.readable_bytes(b), Ok(Some(0)));
    }
    #[test]
    fn worker_and_owner_share_bytes_offsets_and_shutdown_without_endpoint_leases() {
        let mut vfs = Vfs::default();
        let [a, b] = vfs.socketpair(1, 1, 0).unwrap();
        let snapshot = vfs.direct_descriptors();
        let tx = DirectFd::snapshot(&vfs.descriptor(a).unwrap().open.borrow()).unwrap();
        let rx = DirectFd::snapshot(&vfs.descriptor(b).unwrap().open.borrow()).unwrap();
        assert_eq!(tx.write(b"abc"), Ok(3));
        assert_eq!(vfs.readable_bytes(b), Ok(Some(3)));
        assert_eq!(vfs.read(b, 1).unwrap(), b"a");
        vfs.write(a, b"def").unwrap();
        assert_eq!(rx.recv_local_message(9, 2).unwrap().unwrap().data, b"bcdef");
        assert_eq!(rx.readable_bytes(), 5);
        assert_eq!(rx.read(2).unwrap(), b"bc");
        assert_eq!(vfs.read(b, 9).unwrap(), b"def");
        vfs.close(a).unwrap();
        // Retaining the capability is not another open socket endpoint.
        assert_eq!(rx.read(1), Ok(Vec::new()));
        assert_eq!(rx.send(b"x", 0x4000), Err(Errno(32)));
        assert_ne!(vfs.poll(b, 0x2001) & 16, 0);
        assert!(snapshot.get(a).is_none());
    }
    #[test]
    fn zero_length_peeks_alias_original_rights_and_consumption_detaches_only_metadata() {
        let mut v = Vfs::default();
        let [tx, rx] = v.socketpair(1, 1, 0).unwrap();
        let event = v.eventfd(42, 0).unwrap();
        let sender = v.local_socket(tx).unwrap().unwrap();
        sender
            .send_rights(b"xyz", 0, v.send_rights(&[event]).unwrap())
            .unwrap();
        let receiver = v.direct_descriptors().get(rx).unwrap();
        let factory = v.descriptor_factory();
        let mut aliases = Vec::new();
        for _ in 0..2 {
            let peek = receiver.recv_local_message(0, 2).unwrap().unwrap();
            assert!(peek.data.is_empty());
            let (fds, truncated) = factory.receive_local_rights(peek.rights, 1, true);
            assert!(!truncated);
            assert_eq!(fds.len(), 1);
            aliases.push(fds[0]);
            assert_eq!(v.readable_bytes(rx), Ok(Some(3)));
        }
        v.close(event).unwrap();
        let message = receiver.recv_local_message(0, 0).unwrap().unwrap();
        let (fds, truncated) = factory.receive_local_rights(message.rights, 1, false);
        assert!(!truncated);
        assert_eq!(fds.len(), 1);
        aliases.push(fds[0]);
        let payload = receiver.recv_local_message(3, 0).unwrap().unwrap();
        assert_eq!(payload.data, b"xyz");
        assert!(payload.rights.is_empty());
        assert_eq!(v.read(aliases[0], 8).unwrap(), 42u64.to_le_bytes());
        v.write(aliases[1], &5u64.to_le_bytes()).unwrap();
        assert_eq!(v.read(aliases[2], 8).unwrap(), 5u64.to_le_bytes());
    }
    #[test]
    fn shared_rights_keep_original_peek_and_partial_delivery_on_workers() {
        let mut vfs = Vfs::default();
        let [a, b] = vfs.socketpair(1, 1, 0).unwrap();
        let [reader, writer] = vfs.pipe(0).unwrap();
        let snapshot = vfs.direct_descriptors();
        let sender = vfs.local_socket(a).unwrap().unwrap();
        sender.send(b"prefix", 0).unwrap();
        sender
            .send_rights(b"abc", 0, vfs.send_rights(&[writer]).unwrap())
            .unwrap();
        snapshot.get(a).unwrap().write(b"def").unwrap();
        let rx = snapshot.get(b).unwrap();
        assert_eq!(rx.read_attempt(3).unwrap().unwrap(), b"pre");
        assert_eq!(
            rx.recv_local_message(8, 2).unwrap().unwrap().data,
            b"fixabc"
        );
        assert_eq!(rx.read_attempt(3).unwrap().unwrap(), b"fix");
        assert_eq!(rx.recv_local_message(2, 2).unwrap().unwrap().data, b"ab");
        assert_eq!(vfs.readable_bytes(b), Ok(Some(6)));
        let receiver = vfs.local_socket(b).unwrap().unwrap();
        let peek = receiver.recv(2, 2).unwrap();
        assert_eq!(peek.data, b"ab");
        assert!(!peek.rights.is_empty());
        drop(peek);
        assert_eq!(rx.recv_local_message(2, 2).unwrap().unwrap().data, b"ab");
        let received = receiver.recv(1, 0).unwrap();
        assert_eq!(received.data, b"a");
        let (fds, truncated) = vfs.receive_rights(received.rights, 1, false);
        assert_eq!(fds.len(), 1);
        assert!(!truncated);
        assert_eq!(rx.read_attempt(9).unwrap().unwrap(), b"bcdef");
        vfs.close(writer).unwrap();
        vfs.write(fds[0], b"alive").unwrap();
        assert_eq!(vfs.read(reader, 9).unwrap(), b"alive");
    }
    #[test]
    fn concurrent_stream_writers_preserve_records_and_bounded_backpressure() {
        let mut vfs = Vfs::default();
        let [a, b] = vfs.socketpair(1, 1 | O_NONBLOCK, 0).unwrap();
        let snapshot = vfs.direct_descriptors();
        std::thread::scope(|scope| {
            for writer in 0..4u64 {
                let tx = snapshot.get(a).unwrap();
                scope.spawn(move || {
                    for i in 0..128u64 {
                        assert_eq!(tx.write(&((writer << 32) | i).to_le_bytes()), Ok(8));
                    }
                });
            }
        });
        let bytes = vfs.read(b, DEFAULT_BUFFER).unwrap();
        let mut records: Vec<_> = bytes
            .chunks_exact(8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
            .collect();
        records.sort_unstable();
        assert_eq!(
            records,
            (0..4u64)
                .flat_map(|w| (0..128u64).map(move |i| w << 32 | i))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            snapshot.get(a).unwrap().write(&vec![7; DEFAULT_BUFFER + 1]),
            Ok(DEFAULT_BUFFER)
        );
        assert_eq!(snapshot.get(a).unwrap().write(b"x"), Err(Errno(11)));
        assert_eq!(vfs.read(b, 1).unwrap(), [7]);
        assert_eq!(snapshot.get(a).unwrap().write(b"xy"), Ok(1));
    }
    #[test]
    fn connect_and_last_close_refresh_shared_fd_and_epoll_snapshots() {
        let mut vfs = Vfs::default();
        let listener = vfs.local_create(1, 0).unwrap();
        let server = vfs.local_socket(listener).unwrap().unwrap();
        vfs.local_bind(&server, b"\x01\x00\0worker-local-connect")
            .unwrap();
        vfs.local_listen(&server, 1).unwrap();
        let client = vfs.local_create(1, 0).unwrap();
        let old = vfs.direct_descriptors();
        assert!(old.get(client).unwrap().is_poll_only());
        assert!(!old.get(client).unwrap().is_unix());
        let socket = vfs.local_socket(client).unwrap().unwrap();
        vfs.local_connect(&socket, b"\x01\x00\0worker-local-connect")
            .unwrap();
        let (accepted, _) = vfs.local_accept(&server, 0).unwrap();
        assert!(vfs.direct_descriptors().get(client).unwrap().is_unix());
        let ep = vfs.epoll_create(0).unwrap();
        vfs.epoll_ctl(ep, 1, accepted, 1, 55).unwrap();
        let mut child = vfs.clone();
        child.close(accepted).unwrap();
        let cached = child.direct_descriptors();
        vfs.write(client, b"x").unwrap();
        assert_eq!(cached.get(ep).unwrap().epoll_wait(1).unwrap(), [(1, 55)]);
        vfs.close(accepted).unwrap();
        assert!(child
            .direct_descriptors()
            .get(ep)
            .unwrap()
            .epoll_wait(1)
            .unwrap()
            .is_empty());
    }
}
