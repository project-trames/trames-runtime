// SPDX-License-Identifier: GPL-3.0-or-later
//! A physical request outlives the submitting task. Copy a reply off the
//! shared window before releasing the lane. Settle the original inode and
//! charge exactly once, before publishing completion to any subscriber.
use super::*;
use crate::{
    cgroup, resource_io,
    storage::{DiskBacking, DiskLease},
};
use trames_shared::{state::Slot, IoSignal, IoSubscription, Readiness, ResourceWait};

pub(crate) const PAYLOAD: usize = 4096;
type Abandon = Box<dyn FnOnce(usize, Result<[u64; 3]>) + Send>;
type Commit = Box<dyn FnOnce(Result<&[u8]>, [u64; 3]) + Send>;
pub struct Submission {
    speculative: bool,
    _source: Option<Arc<DiskBacking>>,
    state: Slot<Status>,
    signal: Arc<Readiness>,
    len: usize,
    request: Request,
}
struct Transfer {
    bytes: Vec<u8>,
    permit: Option<cgroup::IoPermit>,
    commit: Option<Commit>,
}
struct Status {
    phase: State,
    abandon: Option<Abandon>,
    malformed: bool,
    reply: [u64; 3],
}
enum State {
    Issued(Transfer),
    Completing,
    Received(Transfer, Result<()>),
    Done(Result<Vec<u8>>),
    Consumed,
}
impl ResourceWait for Submission {
    fn event_only(&self) -> bool {
        true
    }
    fn ready(&self) -> bool {
        self.state
            .with(|s| matches!(s.phase, State::Done(_) | State::Consumed))
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        alloc::vec![self.signal.subscribe(signal).with_external_completion()]
    }
}
impl Submission {
    pub fn length(&self) -> usize {
        self.len
    }
    pub(super) fn prepare(
        source: Option<Arc<DiskBacking>>,
        request: Request,
        len: usize,
        commit: Option<Commit>,
    ) -> Result<Arc<Self>> {
        let data_write = matches!(request.op, WRITE_AT | WRITE_ONCE);
        if len > if data_write { MAX_WRITE } else { PAYLOAD } {
            return Err(Errno(22));
        }
        let mut bytes = Vec::new();
        if request.op != REPLACE_MANIFEST {
            bytes.try_reserve_exact(len).map_err(|_| Errno(12))?;
        }
        // The journal has one permit per complete frame, including all
        // packets in a short transfer. Its owner settles the actual prefix.
        let permit = if len == 0 || matches!(request.op, WRITE | REPLACE_MANIFEST) {
            None
        } else {
            cgroup::admit_io(len as u64, data_write).map_err(resource_io::host_errno)?
        };
        Ok(Arc::new(Self {
            _source: source,
            speculative: false,
            state: Slot::new(Status {
                phase: State::Issued(Transfer {
                    bytes,
                    permit,
                    commit,
                }),
                abandon: None,
                malformed: false,
                reply: [0; 3],
            }),
            signal: Arc::default(),
            len,
            request,
        }))
    }
    fn issue(self: Arc<Self>, channel: &dyn Channel, bytes: &[u8]) -> Result<Arc<Self>> {
        self.try_issue(channel, bytes)
            .map_err(|busy| busy.pending())
    }
    fn try_issue(
        mut self: Arc<Self>,
        channel: &dyn Channel,
        bytes: &[u8],
    ) -> core::result::Result<Arc<Self>, Arc<Self>> {
        // Keep the submitted bytes. The board owns its window until the
        // reply and cannot be the source of bytes published to the cache.
        if !bytes.is_empty() && self.request.op != REPLACE_MANIFEST {
            let State::Issued(transfer) =
                &mut Arc::get_mut(&mut self).unwrap().state.get_mut().phase
            else {
                unreachable!()
            };
            transfer.bytes.extend_from_slice(bytes);
        }
        channel.submit(self.request, bytes, self.clone())?;
        Ok(self)
    }
    pub fn request(&self) -> Request {
        self.request
    }
    pub(crate) fn speculative(&self) -> bool {
        self.speculative
    }
    pub(crate) fn prepare_read(
        source: &Arc<DiskBacking>,
        offset: u64,
        len: usize,
        speculative: bool,
    ) -> Result<Arc<Self>> {
        let mut request = Request::key(READ_ONCE, Key::Data(source.inode));
        request.args[0] = offset;
        let mut read = Self::prepare(Some(source.clone()), request, len, None)?;
        Arc::get_mut(&mut read).unwrap().speculative = speculative;
        Ok(read)
    }
    pub(crate) fn barrier(
        source: &Arc<DiskBacking>,
        channel: &dyn Channel,
        data_only: bool,
    ) -> Result<Arc<Self>> {
        let mut request = Request::key(SYNC_ONCE, Key::Data(source.inode));
        let mut commit: Option<Commit> = None;
        if channel.async_writes() {
            if let Some(file) = source.writer() {
                if let Some(id) = file.device_handle() {
                    request = Request::new(SYNC);
                    request.handle = id;
                    // Last close can race a submitted fsync.
                    commit = Some(Box::new(move |_, _| drop(file)));
                }
            }
        }
        request.args[0] = u64::from(data_only);
        Self::prepare(Some(source.clone()), request, 0, commit)?.issue(channel, &[])
    }
    pub(crate) fn write(
        source: &Arc<DiskBacking>,
        channel: &Arc<dyn Channel>,
        offset: u64,
        input: &[u8],
        retain: bool,
        publish: impl FnOnce(Result<&[u8]>, Option<DiskLease>) + Send + 'static,
    ) -> Result<Arc<Self>> {
        let mut request = Request::key(WRITE_ONCE, Key::Data(source.inode));
        // Only the backing can identify the current physical object. The OFD
        // pins it, but is not an authority for a different copy-up target.
        let file = source.writer();
        let mut opening = None;
        if let Some(id) = file.as_ref().and_then(|f| f.device_handle()) {
            request = Request::new(WRITE_AT);
            request.handle = id;
        } else if retain {
            request.args[1] = RETAIN_WRITER;
            opening = Some(channel.clone());
        }
        request.args[0] = offset;
        let commit: Commit = Box::new(move |result, reply| {
            // Keep a used handle alive until completion, even after cancel.
            let file = match opening {
                Some(channel) if result.is_ok() => Some(Arc::new(Lease {
                    channel,
                    id: reply[1],
                    kind: LeaseKind::Writer,
                }) as DiskLease),
                _ => file,
            };
            publish(result, file);
        });
        Self::prepare(Some(source.clone()), request, input.len(), Some(commit))?
            .issue(channel.as_ref(), input)
    }
    pub(crate) fn directory(channel: &dyn Channel, dir: Directory) -> Result<Arc<Self>> {
        let mut request = Request::new(SYNC_DIR);
        request.args[0] = u64::from(matches!(dir, Directory::Objects));
        Self::metadata(channel, request, &[])
    }
    pub(crate) fn create(source: &Arc<DiskBacking>, channel: &dyn Channel) -> Result<Arc<Self>> {
        let request = Request::key(CREATE_ONCE, Key::Data(source.inode));
        let backing = source.clone();
        // Even if the initiating task vanished, only a successful create_new
        // grants this inode ownership. Never retire a pre-existing object.
        let commit: Commit = Box::new(move |result, _| {
            if result.is_ok() {
                backing.created();
            }
        });
        Self::prepare(None, request, 0, Some(commit))?.issue(channel, &[])
    }
    pub(crate) fn blocks(source: &Arc<DiskBacking>, channel: &dyn Channel) -> Result<Arc<Self>> {
        let request = Request::key(BLOCKS, Key::Data(source.inode));
        Self::prepare(Some(source.clone()), request, 0, None)?.issue(channel, &[])
    }
    pub(crate) fn remove(channel: &dyn Channel, key: Key) -> Result<Arc<Self>> {
        Self::metadata(channel, Request::key(REMOVE, key), &[])
    }
    pub(crate) fn sync_caps(channel: &dyn Channel, inode: u64) -> Result<Arc<Self>> {
        Self::metadata(channel, Request::key(SYNC_FILE, Key::Grant(inode)), &[])
    }
    pub(super) fn append(
        channel: &dyn Channel,
        handle: u64,
        frame: &[u8],
        join: bool,
    ) -> Result<Option<Arc<Self>>> {
        let mut request = Request::new(WRITE);
        request.handle = handle;
        let part = &frame[..frame.len().min(PAYLOAD).min(channel.max_payload())];
        let operation = Self::prepare(None, request, part.len(), None)?;
        // Namespace publication already owns the frame. A full device
        // window delays its submission, never the accepted mutation.
        match operation.try_issue(channel, part) {
            Ok(io) => Ok(Some(io)),
            Err(busy) if join => Err(busy.pending()),
            Err(_) => Ok(None),
        }
    }
    pub(super) fn metadata(
        channel: &dyn Channel,
        request: Request,
        input: &[u8],
    ) -> Result<Arc<Self>> {
        Self::prepare(None, request, input.len(), None)?.issue(channel, input)
    }
    // A short READ of an existing page is an error. A short WRITE is a
    // committed prefix. No operation is issued twice on a bad reply.
    pub fn complete(&self, packet: Packet, bytes: &[u8]) -> bool {
        let Some(mut transfer) = self.state.with(|s| {
            if !matches!(s.phase, State::Issued(..)) {
                return None;
            }
            let State::Issued(transfer) = core::mem::replace(&mut s.phase, State::Completing)
            else {
                unreachable!()
            };
            Some(transfer)
        }) else {
            return false;
        };
        let n = packet.reply[0];
        let write = matches!(self.request.op, WRITE_ONCE | WRITE_AT | WRITE);
        let opening = self.request.op == WRITE_ONCE && self.request.args[1] == RETAIN_WRITER;
        // The original manifest/record cursor consumes the structured
        // reply, including rename outcome, acknowledged prefix and handle.
        let control = matches!(
            self.request.op,
            REPLACE_MANIFEST | SET_LEN | RECORD | BLOCKS
        );
        let malformed = packet.request != self.request
            || packet.length != self.len as u64
            || packet.error > u32::MAX as u64
            || if packet.error != 0 {
                packet.reply != [0; 3]
            } else if self.request.op == BLOCKS {
                packet.reply[1..] != [0, 0]
            } else if control {
                false
            } else if (packet.reply[1] != 0) != opening || packet.reply[2] != 0 {
                true
            } else {
                n > self.len as u64 || (!write && (n > bytes.len() as u64 || n != self.len as u64))
            };
        let result = if malformed {
            Err(Errno(5))
        } else if packet.error != 0 {
            Err(Errno(packet.error as u32))
        } else {
            if write {
                transfer.bytes.truncate(n as usize);
            } else if !control {
                transfer.bytes.extend_from_slice(&bytes[..n as usize]);
            }
            Ok(())
        };
        self.state.with(|s| {
            s.malformed = malformed;
            s.reply = packet.reply;
            s.phase = State::Received(transfer, result);
        });
        true
    }
    /// A write may publish an inode or close an abandoned journal handle.
    /// Both belong to the existing deferred device turn.
    pub fn deferred(&self) -> bool {
        matches!(
            self.request.op,
            WRITE_ONCE
                | WRITE_AT
                | WRITE
                | SYNC
                | REPLACE_MANIFEST
                | SET_LEN
                | RECORD
                | CREATE_ONCE
                | BLOCKS
        )
    }
    /// Transfer an abandoned OFD reservation to this physical completion.
    /// The task can disappear before, during, or after device publication.
    pub(crate) fn abandon(&self, finish: Abandon) {
        let mut finish = Some(finish);
        let result = self.state.with(|s| match &s.phase {
            State::Done(result) => Some((
                result.as_ref().map_or(0, Vec::len),
                result.as_ref().map(|_| s.reply).map_err(|e| *e),
            )),
            State::Consumed => unreachable!("completed request already collected"),
            _ => {
                debug_assert!(s.abandon.is_none());
                s.abandon = finish.take();
                None
            }
        });
        if let Some((count, reply)) = result {
            finish.unwrap()(count, reply);
        }
    }
    /// No device memory or callback is held by the metadata parser.
    pub(crate) fn reply(&self) -> Result<[u64; 3]> {
        self.take().expect("one metadata consumer")?;
        Ok(self.state.with(|s| s.reply))
    }
    pub(crate) fn confirmed(&self) -> usize {
        self.state.with(|s| match &s.phase {
            State::Done(Ok(bytes)) => bytes.len(),
            _ => 0,
        })
    }
    /// No gate or borrowed device window crosses publication or notification.
    pub fn settle(&self, release_lane: impl FnOnce()) {
        let Some((transfer, result, reply)) = self.state.with(|s| {
            if !matches!(s.phase, State::Received(..)) {
                return None;
            }
            let State::Received(t, r) = core::mem::replace(&mut s.phase, State::Completing) else {
                unreachable!()
            };
            Some((t, r, s.reply))
        }) else {
            return;
        };
        if let Some(permit) = transfer.permit {
            permit.complete(if result.is_ok() {
                transfer.bytes.len() as u64
            } else {
                0
            });
        }
        if let Some(commit) = transfer.commit {
            commit(result.map(|()| transfer.bytes.as_slice()), reply);
        }
        let result = result.map(|()| transfer.bytes);
        let count = result.as_ref().map_or(0, Vec::len);
        let (abandon, reply) = self.state.with(|s| {
            let reply = result.as_ref().map(|_| s.reply).map_err(|e| *e);
            s.phase = State::Done(result);
            (s.abandon.take(), reply)
        });
        if let Some(finish) = abandon {
            finish(count, reply)
        }
        release_lane();
        self.signal.notify_atomic();
    }
    #[cfg(test)]
    pub(super) fn wake(&self) {
        self.settle(|| ());
    }
    // Only a durability boundary can consume an earlier asynchronous
    // writeback error. Subsequent appends must leave that result intact.
    pub(crate) fn failed(&self) -> bool {
        self.state.with(|s| matches!(s.phase, State::Done(Err(_))))
    }
    pub(crate) fn take(&self) -> Option<Result<Vec<u8>>> {
        self.state.with(|s| {
            if !matches!(s.phase, State::Done(_)) {
                return None;
            }
            let State::Done(result) = core::mem::replace(&mut s.phase, State::Consumed) else {
                unreachable!()
            };
            Some(result)
        })
    }
    pub(crate) fn malformed(&self) -> bool {
        self.state.with(|s| s.malformed)
    }
    // An ordinary request returns its original wait to the scheduler.
    // Synchronous mount teardown must join work issued before admissions
    // closed, even if the last submitting task no longer exists.
    pub(crate) fn wait_ready(self: &Arc<Self>) -> Result<()> {
        if self.ready() {
            return Ok(());
        }
        if resource_io::can_suspend() {
            return Err(self.pending());
        }
        trames_shared::EmbeddingWait::new()
            .and_then(|mut wait| wait.resource(self.as_ref()))
            .map_err(resource_io::host_errno)
    }
    pub(crate) fn pending(self: &Arc<Self>) -> Errno {
        resource_io::blocked(self.clone())
    }
    #[cfg(test)]
    fn new(source: Arc<DiskBacking>, len: usize) -> Result<Arc<Self>> {
        Self::prepare(
            Some(source),
            Request::new(if len == 0 { SYNC_ONCE } else { READ_ONCE }),
            len,
            None,
        )
    }
    #[cfg(test)]
    pub fn finish(&self, mut packet: Packet, bytes: &[u8]) {
        packet.request = self.request;
        packet.length = self.len as u64;
        if self.complete(packet, bytes) {
            self.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_cache::Cache;
    #[test]
    fn last_closes_on_a_full_grant_inherit_the_lane_without_waiting_or_reordering() {
        for slots in [1, 9] {
            let queue = LaneQueue::new(slots).unwrap();
            let write = Submission::prepare(
                None,
                Request::new(WRITE_AT),
                queue.max_write_payload(),
                None,
            )
            .unwrap();
            assert_eq!(queue.reserve(0, &[write]).ok(), Some((0, 1)));
            for id in 1..=128 {
                assert!(queue.retire(0, id).is_none());
            }
            for id in 1..=128 {
                let next = queue.release(0).unwrap();
                assert_eq!((next.op, next.handle), (CLOSE, id));
                let active = queue.get(0).unwrap();
                assert!(active.request() == next);
                assert!(!active.ready());
                active.finish(Packet::default(), &[]);
                assert!(active.ready());
            }
            assert!(queue.release(0).is_none());
            assert!(queue.get(0).is_none());
            let (index, request) = queue.retire(slots - 1, 129).unwrap();
            assert_eq!((index, request.op, request.handle), (slots - 1, CLOSE, 129));
            assert!(queue.release(index).is_none());
        }
    }
    #[test]
    fn ranges_own_all_lanes_until_release_and_share_words_with_read_prefixes() {
        let queue = LaneQueue::new(73).unwrap();
        let write = || Submission::prepare(None, Request::new(WRITE_AT), MAX_WRITE, None).unwrap();
        let first = write();
        let other = write();
        let reads: Vec<_> = (0..64)
            .map(|_| Submission::new(source(), PAYLOAD).unwrap())
            .collect();
        assert_eq!(
            queue.reserve(55, core::slice::from_ref(&first)).ok(),
            Some((55, 1))
        );
        assert_eq!(
            queue.reserve(64, core::slice::from_ref(&other)).ok(),
            Some((64, 1))
        );
        assert_eq!(queue.reserve(0, &reads).ok(), Some((0, 55)));
        assert!(Arc::ptr_eq(&queue.get(55).unwrap(), &first));
        assert!(Arc::ptr_eq(&queue.get(64).unwrap(), &other));
        for index in (56..64).chain(65..73) {
            assert!(queue.get(index).is_none());
        }
        let blocked = queue.reserve(64, &reads[..1]).unwrap_err();
        assert!(Arc::ptr_eq(&blocked, &other));
        queue.release(64);
        assert_eq!(queue.reserve(64, &reads).ok(), Some((64, 9)));
        for (index, read) in reads.iter().take(55).enumerate() {
            assert!(Arc::ptr_eq(&queue.get(index).unwrap(), read));
            queue.release(index);
        }
        queue.release(55);
        assert_eq!(queue.reserve(0, &reads).ok(), Some((0, 64)));
        for index in 0..73 {
            queue.release(index);
        }
    }
    #[test]
    fn small_grants_fragmentation_and_cpu_hints_cannot_strand_a_range() {
        for slots in [1, 2, 8, 9, 15, 63, 64, 65, 70, 129] {
            let queue = LaneQueue::new(slots).unwrap();
            let limit = queue.max_write_payload();
            assert_eq!(
                limit,
                ((slots * PAGE_LANE - 128) / PAYLOAD * PAYLOAD).min(MAX_WRITE)
            );
            let op = Submission::prepare(None, Request::new(WRITE_ONCE), limit, None).unwrap();
            let read = Submission::new(source(), PAYLOAD).unwrap();
            for index in (0..slots).step_by(2) {
                assert_eq!(
                    queue.reserve(index, core::slice::from_ref(&read)).ok(),
                    Some((index, 1))
                );
            }
            let request = core::slice::from_ref(&op);
            assert!(Arc::ptr_eq(
                &queue.reserve(slots - 1, request).unwrap_err(),
                &read
            ));
            for index in (0..slots).step_by(2) {
                queue.release(index);
            }
            let (index, count) = queue.reserve(slots - 1, request).ok().unwrap();
            assert_eq!(count, 1);
            let width = (limit + 128).div_ceil(PAGE_LANE);
            assert!(index + width <= slots && index % 64 + width <= 64);
            queue.release(index);
        }
    }
    fn source() -> Arc<DiskBacking> {
        Arc::new(DiskBacking {
            length: Default::default(),
            remove_on_drop: Default::default(),
            _store: None,
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host: None,
            inode: 7,
            files: Default::default(),
            charge: Default::default(),
            preallocated_on_load: 0,
            dirty: Default::default(),
        })
    }
    #[test]
    fn outstanding_disk_request_keeps_an_offline_session_alive() {
        struct Wake;
        impl trames_shared::IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let target: Arc<dyn trames_shared::IoWake> = Arc::new(Wake);
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let request = Submission::new(source(), 0).unwrap();
        let subscriptions = request.subscribe(&signal);
        assert!(subscriptions.iter().any(IoSubscription::external));
        assert!(subscriptions
            .iter()
            .any(IoSubscription::notification_external));
        assert!(!signal.ready());
        request.finish(reply(0), &[]);
        assert!(signal.ready());
    }
    #[test]
    fn barrier_is_published_once_and_has_no_byte_payload() {
        let barrier = Submission::new(source(), 0).unwrap();
        assert!(!barrier.ready());
        barrier.finish(reply(0), &[]);
        barrier.finish(reply(1), &[]);
        assert!(barrier.ready());
        assert!(barrier.take().unwrap().unwrap().is_empty());
        assert!(barrier.take().is_none());
        let invalid = Submission::new(source(), 0).unwrap();
        invalid.finish(reply(1), &[1]);
        assert!(matches!(invalid.take(), Some(Err(Errno(5)))));
    }
    fn reply(n: u64) -> Packet {
        Packet {
            reply: [n, 0, 0],
            ..Packet::default()
        }
    }
    struct Reader {
        capacity: usize,
        issued: Slot<Vec<Arc<Submission>>>,
    }
    impl Channel for Reader {
        fn submit(
            &self,
            _: Request,
            _: &[u8],
            op: Arc<Submission>,
        ) -> core::result::Result<(), Arc<Submission>> {
            self.issued.with(|v| v.push(op));
            Ok(())
        }
        fn submit_reads(
            &self,
            reads: &[Arc<Submission>],
        ) -> core::result::Result<usize, Arc<Submission>> {
            let n = reads.len().min(self.capacity);
            self.issued.with(|v| v.extend_from_slice(&reads[..n]));
            Ok(n)
        }
        fn max_payload(&self) -> usize {
            PAYLOAD
        }
        fn exchange(&self, _: Request, _: Payload<'_>) -> Result<[u64; 3]> {
            unreachable!()
        }
    }
    fn issue(
        cache: &Arc<Cache>,
        offset: u64,
        end: u64,
        length: u64,
        capacity: usize,
    ) -> Vec<Arc<Submission>> {
        let file = source();
        let reader = Reader {
            capacity,
            issued: Default::default(),
        };
        let scope = resource_io::Scope::enter();
        let result = cache.fault(offset, || {
            cache.submit_read(&file, &reader, offset, end, length)
        });
        assert_eq!(result.err(), Some(Errno(11)));
        drop(scope.finish().unwrap());
        reader.issued.replace(Vec::new())
    }
    #[test]
    fn adjacent_faults_share_only_the_accepted_prefix_and_stop_at_eof() {
        let cache = Arc::new(Cache::default());
        let length = 5 * 4096 + 3;
        let cold = issue(&cache, 0, 0, length, 16);
        assert_eq!(cold.len(), 1);
        cold[0].finish(reply(4096), &[1; 4096]);
        cache.fault(0, || panic!()).unwrap();
        let batch = issue(&cache, 4096, 4096, length, 2);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[1].request().args[0], 8192);
        assert!(issue(&cache, 8192, 8192, length, 16).is_empty());
        let next = issue(&cache, 12288, length, length, 16);
        assert_eq!(next.len(), 3);
        assert_eq!(next[2].length(), 3);
        next[2].finish(reply(3), b"end");
        let tail = cache.fault(20480, || panic!()).unwrap();
        assert_eq!(tail.valid, 3);
        let mut data = [1; 4];
        tail.bytes.copy_read(0, &mut data);
        assert_eq!(&data, b"end\0");
        batch[1].finish(reply(4096), &[2; 4096]);
        batch[0].finish(reply(4096), &[1; 4096]);
        cache
            .fault(8192, || panic!())
            .unwrap()
            .bytes
            .copy_read(0, &mut data);
        assert_eq!(data, [2; 4]);
        assert!(cache.fault(4096, || panic!()).is_ok());
    }
    #[test]
    fn speculation_never_overwrites_a_mutation_or_reports_unrequested_errors() {
        for change in 0..4 {
            let cache = Arc::new(Cache::default());
            let batch = issue(&cache, 0, 4097, 16384, 16);
            assert_eq!(batch.len(), 2);
            match change {
                0 => cache.written(4096, b"new"),
                1 => cache.truncated(4096),
                2 => cache.truncated(4100),
                _ => batch[1].finish(reply(1), b"x"),
            }
            let fresh = issue(&cache, 4096, 4096, 8192, 16);
            assert_eq!(fresh.len(), 1);
            batch[1].finish(reply(4096), &[1; 4096]);
            fresh[0].finish(reply(4096), &[3; 4096]);
            let mut data = [0; 3];
            cache
                .fault(4096, || panic!())
                .unwrap()
                .bytes
                .copy_read(0, &mut data);
            assert_eq!(data, [3; 3]);
        }
    }
    #[test]
    fn page_completion_before_wait_and_after_cancel() {
        let file = source();
        let cache = Arc::new(Cache::default());
        let read = Submission::new(file.clone(), 3).unwrap();
        let wait = || {
            let scope = resource_io::Scope::enter();
            assert!(matches!(
                cache.fault(0, || Ok(read.clone())),
                Err(Errno(11))
            ));
            scope.finish().unwrap().wait
        };
        drop(wait());
        let other = wait();
        assert!(!other.ready());
        read.finish(reply(3), b"abc");
        read.finish(reply(3), b"xyz");
        let loaded = cache.fault(0, || panic!("resubmitted")).unwrap();
        assert!(other.ready());
        let mut got = [1; 4];
        loaded.bytes.copy_read(0, &mut got);
        assert_eq!(&got, b"abc\0");
        let early = Submission::new(file, 1).unwrap();
        early.finish(reply(1), b"d");
        assert_eq!(cache.fault(4096, || Ok(early)).unwrap().valid, 1);
    }
    #[test]
    fn writer_and_truncate_retire_outstanding_reads() {
        let file = source();
        for op in 0..4 {
            let cache = Arc::new(Cache::default());
            let old = Submission::new(file.clone(), 3).unwrap();
            let scope = resource_io::Scope::enter();
            assert!(cache.fault(0, || Ok(old.clone())).is_err());
            let pending = scope.finish().unwrap();
            match op {
                0 => cache.written(0, b"new"),
                1 => cache.truncated(0),
                2 => cache.truncated(2),
                _ => cache.extended(3, 4),
            }
            let fresh = Submission::new(file.clone(), 3).unwrap();
            fresh.finish(reply(3), b"new");
            let page = cache.fault(0, || Ok(fresh)).unwrap();
            old.finish(reply(3), b"old");
            assert!(pending.wait.ready());
            let mut got = [0; 3];
            page.bytes.copy_read(0, &mut got);
            assert_eq!(&got, b"new");
        }
    }
    #[test]
    fn late_device_error_or_short_read_cannot_publish() {
        let cache = Arc::new(Cache::default());
        for (packet, expected) in [
            (reply(2), 5),
            (reply(4), 5),
            (
                Packet {
                    error: 28,
                    ..reply(0)
                },
                28,
            ),
        ] {
            let read = Submission::new(source(), 3).unwrap();
            read.finish(packet, b"abc");
            assert_eq!(cache.fault(0, || Ok(read)).err(), Some(Errno(expected)));
            assert!(!cache.resident(0));
        }
    }
}
