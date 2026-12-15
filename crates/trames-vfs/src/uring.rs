// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux io_uring shared queues and retained open descriptions. Execution lives
//! in trames-linux; no guest FD or guest-selected path becomes a host FD/path.
use super::*;
use std::time::Instant;
use trames_kernel_files::uring::{
    resources::{Account, Charge, Table, Tag},
    RingMemory,
};
pub use trames_kernel_files::uring::{
    Layout as UringLayout, UringSqe, URING_MAX_ENTRIES, URING_OPS, URING_SQ_ARRAY,
};
use trames_memory::PAGE_SIZE;
#[derive(Clone)]
pub struct RetainedFd(pub(super) Descriptor);
impl RetainedFd {
    pub fn ofd_identity(&self) -> OfdIdentity {
        OfdIdentity::new(&self.0.open.borrow().shared)
    }
    pub fn local_socket(&self, vfs: &Vfs) -> Option<Rc<LocalSocket>> {
        self.0
            .open
            .borrow()
            .local
            .clone()
            .map(|core| vfs.local_view(core))
    }
    /// Actual close-notification lease, independent of owner inode/path anchors.
    /// Capture only for accepted operations, never every capability snapshot.
    pub fn close_notification(&self) -> Option<Arc<FileClose>> {
        self.0.open.borrow().notification.clone()
    }
    /// Retain the actual inotify instance, independently of its queue snapshot.
    pub fn inotify_instance(&self) -> Option<Arc<InotifyInstance>> {
        match &self.0.open.borrow().anonymous {
            Some(events::Anonymous::Inotify(i)) => Some(i.clone()),
            _ => None,
        }
    }
    /// Opaque owner-side OFD key; never exposed as a guest address.
    pub fn identity(&self) -> usize {
        self.0.open.identity()
    }
    /// An accepted request can hold the real pipe end on its executing worker.
    /// Poll/byte snapshots by themselves remain non-owning endpoint capabilities.
    pub fn pipe_endpoint(&self) -> Option<Arc<PipeEndpoint>> {
        self.0
            .open
            .borrow()
            .pipe
            .as_ref()
            .map(|end| end.endpoint.clone())
    }
    pub fn shared_file(&self) -> Option<SharedFd> {
        match &self.0.open {
            OpenHandle::Shared(open) => Some(SharedFd::new(open.clone())),
            OpenHandle::Owner(_) => None,
        }
    }
    pub fn direct_byte(&self) -> Option<DirectFd> {
        if let Some(file) = self.shared_file() {
            return file.direct_byte();
        }
        DirectFd::snapshot_uring(&self.0.open.borrow()).filter(|fd| !fd.is_epoll() && !fd.is_pty())
    }
    /// Real connected native transport lease; never capture for all FD snapshots.
    pub fn tcp_lease(&self) -> Option<trames_net::TcpLease> {
        self.direct_tcp()?.tcp.retain().ok()
    }
    pub fn direct_tcp(&self) -> Option<DirectTcpFd> {
        let open = self.0.open.borrow();
        Some(DirectTcpFd {
            lease: None,
            tcp: open.socket.as_ref()?.direct_tcp()?,
            flags: open.flags.get(),
            status: open.flags.clone(),
            timeouts: [false, true]
                .map(|receive| open.socket.as_ref().unwrap().io_timeout(receive)),
        })
    }
    pub fn kind(&self) -> FdKind {
        self.0.open.borrow().kind.clone()
    }
    pub fn same_file(&self, other: &Self) -> bool {
        OpenHandle::ptr_eq(&self.0.open, &other.0.open)
    }
    pub fn stream(&self) -> bool {
        let o = self.0.open.borrow();
        o.pipe.is_some()
            || o.socket.is_some()
            || o.local.is_some()
            || o.bridge.is_some()
            || o.kernel_log.is_some()
            || o.anonymous.is_some()
    }
    pub fn poll(&self, events: u16) -> u16 {
        Vfs::poll_open(&self.0.open.borrow(), events, 0, None)
    }
    pub fn datagram(&self) -> bool {
        let open = self.0.open.borrow();
        open.local.as_ref().is_some_and(|s| s.kind() == 2)
            || open
                .socket
                .as_ref()
                .and_then(|s| s.info())
                .is_some_and(|s| matches!(s.kind, 2 | 3))
    }
    pub fn readiness(&self, events: u16) -> (u16, [u64; 2]) {
        let open = self.0.open.borrow();
        (
            Vfs::poll_open(&open, events, 0, None),
            Vfs::poll_epoch(&open),
        )
    }
    pub fn socket(&self) -> Option<Arc<NetSocket>> {
        self.0.open.borrow().socket.clone()
    }
}
/// A complete accepted shared OFD, independent of its numeric descriptor.
/// No owner-local descriptor projection is stored in a shared ring.
#[derive(Clone)]
pub struct UringFile {
    lease: Option<Arc<ipc::ownership::Link>>,
    file: SharedFd,
    original: Option<RetainedFd>,
}
impl UringFile {
    pub fn socket_control(&self) -> Option<Result<SocketControlOperation>> {
        let file = self.shared_file()?;
        Some(if file.open.local.is_some() {
            LocalOperation::from_shared(file).map(SocketControlOperation::Unix)
        } else {
            SocketOperation::from_shared(file).map(SocketControlOperation::Network)
        })
    }
    pub fn shared_file(&self) -> Option<SharedFd> {
        self.original.is_none().then(|| self.file.clone())
    }
    /// The accepted full OFD retains its actual byte/backing resources even
    /// when its namespace/anonymous control is opaque. This grants FileWork
    /// its existing data capability, not a reconstructed shared descriptor.
    pub fn file_target(&self) -> Option<FileTarget> {
        self.file.file_target()
    }
    pub fn is_eventfd(&self) -> bool {
        matches!(
            self.file.open.control,
            Some(events::SharedControl::Event(_))
        )
    }
    pub fn is_signalfd(&self) -> bool {
        self.original.is_none()
            && matches!(
                self.file.open.control,
                Some(events::SharedControl::Signal(_))
            )
    }
    pub fn identity(&self) -> usize {
        self.file.identity()
    }
    pub fn ofd_identity(&self) -> OfdIdentity {
        self.file.ofd_identity()
    }
    pub fn retained(&self) -> RetainedFd {
        self.original
            .clone()
            .unwrap_or_else(|| self.file.clone().retained())
    }
    fn retained_in(&self, _vfs: &Vfs) -> RetainedFd {
        self.retained()
    }
    pub fn same_file(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
    pub fn local_socket(&self, vfs: &Vfs) -> Option<Rc<LocalSocket>> {
        self.retained_in(vfs).local_socket(vfs)
    }
    pub fn close_notification(&self) -> Option<Arc<FileClose>> {
        self.retained().close_notification()
    }
    pub fn inotify_instance(&self) -> Option<Arc<InotifyInstance>> {
        self.retained().inotify_instance()
    }
    pub fn pipe_endpoint(&self) -> Option<Arc<PipeEndpoint>> {
        self.retained().pipe_endpoint()
    }
    pub fn direct_byte(&self) -> Option<DirectFd> {
        self.retained().direct_byte()
    }
    pub fn tcp_lease(&self) -> Option<trames_net::TcpLease> {
        self.retained().tcp_lease()
    }
    pub fn socket(&self) -> Option<Arc<NetSocket>> {
        self.file.open.socket.clone()
    }
    pub fn direct_tcp(&self) -> Option<DirectTcpFd> {
        self.retained().direct_tcp()
    }
    pub fn kind(&self) -> FdKind {
        self.file.open.kind.clone()
    }
    pub fn stream(&self) -> bool {
        self.retained().stream()
    }
    pub fn poll(&self, events: u16) -> u16 {
        self.retained().poll(events)
    }
    pub fn datagram(&self) -> bool {
        self.retained().datagram()
    }
    pub fn readiness(&self, events: u16) -> (u16, [u64; 2]) {
        self.retained().readiness(events)
    }
    pub fn native_wait_fds(&self) -> Vec<HostFd> {
        self.retained().native_wait_fds()
    }
}
impl RetainedFd {
    fn uring_supported(open: &OpenDescription) -> Result<()> {
        // Retaining another ring could form an uncollectable RC cycle. Epoll's
        // original index uses weak OFD watches (including rings), so retaining
        // that original interest graph does not create a return ownership edge.
        // Terminal descriptions still need their additional task authority.
        if open
            .anonymous
            .as_ref()
            .is_some_and(|a| matches!(a, events::Anonymous::Uring(_)))
        {
            return Err(Errno(9));
        }
        if matches!(
            open.kind,
            FdKind::Stdin | FdKind::Stdout | FdKind::Stderr | FdKind::Terminal
        ) {
            return Err(Errno(95));
        }
        Ok(())
    }
    pub fn uring_file(&self) -> Result<UringFile> {
        Self::uring_supported(&self.0.open.borrow())?;
        Ok(match self.shared_file() {
            Some(file) => UringFile {
                lease: None,
                file,
                original: None,
            },
            None => UringFile {
                lease: None,
                file: SharedFd::new(self.0.open.borrow().shared.clone()),
                original: Some(self.clone()),
            },
        })
    }
}
pub trait UringFileView {
    fn with_retained<T>(&self, vfs: &Vfs, operation: impl FnOnce(&RetainedFd) -> T) -> T;
}
impl UringFileView for RetainedFd {
    fn with_retained<T>(&self, _vfs: &Vfs, operation: impl FnOnce(&RetainedFd) -> T) -> T {
        operation(self)
    }
}
impl UringFileView for UringFile {
    fn with_retained<T>(&self, vfs: &Vfs, operation: impl FnOnce(&RetainedFd) -> T) -> T {
        operation(&self.retained_in(vfs))
    }
}
#[derive(Clone)]
pub enum UringObject {
    Byte(DirectFd),
    Tcp(DirectTcpFd),
    File(DirectFile),
}
#[derive(Clone)]
pub struct UringResource {
    pub object: UringObject,
    pub identity: usize,
}

/// Lifetime hook for source-task execution state. The ring never owns the task,
/// Files root, path island or factory; only this weak cleanup token crosses it.
pub trait UringExecutionLease: Send + Sync {}
pub trait UringSource: std::any::Any + Send + Sync {}
impl Vfs {
    /// One compatibility source per original task. Production workers bind
    /// their existing Linux task source and leave this slot uninitialized.
    /// This root is never copied into a resolver, Files table or ring.
    pub fn uring_source(
        &self,
        create: impl FnOnce() -> Arc<dyn UringSource>,
    ) -> Arc<dyn UringSource> {
        self.compat_uring_source.get_or_init(create).clone()
    }
}
#[derive(Clone)]
pub struct UringRequest {
    /// A predecessor can install or replace this fixed file. Acquire its
    /// OFD and tag at first issue, then retain both through every retry.
    pub deferred_file: bool,
    pub file_tag: Tag,
    pub buffer_tag: Tag,
    pub owner: u64,
    pub task: u32,
    /// Original acceptance origin also covers stateless fast requests which
    /// have no execution actor until a later resource/admission boundary.
    pub resources: crate::CgroupResourceContext,
    pub sequence: u64,
    pub sqe: UringSqe,
    pub resource: Option<UringResource>,
    pub execution: Option<Arc<dyn UringExecutionLease>>,
    pub source: Option<std::sync::Weak<dyn UringSource>>,
    pub file: Option<UringFile>,
    pub buffer: Option<Arc<UringPin>>,
    pub selection: Option<UringSelection>,
    pub selected_identity: Option<u64>,
    pub error: Option<Errno>,
    pub dependency: Option<(u64, bool)>,
    pub deadline: Option<Instant>,
    pub parts: Option<Vec<(u64, usize)>>,
    pub requested: u64,
    pub path: Option<Vec<u8>>,
    pub how: Option<OpenHow>,
    pub started: bool,
    /// An accepted operation is finishing a user copy, independently of the
    /// SQE's nonblocking transport/file policy.
    pub copy_pending: bool,
    /// Pure SQE metadata import is waiting on its original user pages. It has
    /// already accepted its file/buffer capabilities but has issued no I/O.
    pub import_pending: bool,
    pub timeout_count: Option<u64>,
    pub timeout_target: Option<u64>,
    pub timeout_duration: Option<std::time::Duration>,
    pub shots: u64,
    pub poll_ready: u16,
    pub poll_epoch: [u64; 2],
}
#[derive(Clone)]
pub struct UringSelection {
    pub buffer: UringProvidedBuffer,
    pub group: u16,
    pub identity: u64,
    pub lease: Arc<dyn UringExecutionLease>,
}
mod provided;
mod registered;
pub use provided::DescriptorRing;
pub use trames_kernel_files::uring::buffers::Buffer as UringProvidedBuffer;
pub use trames_kernel_files::uring::UringRunning;
impl UringRequest {
    pub fn entry(&self) -> trames_kernel_files::uring::Entry<'_> {
        trames_kernel_files::uring::Entry {
            sqe: &self.sqe,
            sequence: self.sequence,
            dependency: self.dependency,
            timeout_target: self.timeout_target,
            started: self.started,
        }
    }
}
#[derive(Default)]
pub struct UringState {
    pub queue: trames_kernel_files::uring::Queue,
    pub inflight: usize,
    pub inflight_metadata: usize,
    pub waits: BTreeMap<u32, (u32, Option<Instant>)>,
    pub scratch: Vec<u8>,
    pub cache: DiskReadCache,
    pub running: BTreeMap<u64, UringRunning>,
    pub pending: VecDeque<UringRequest>,
    pub provided: trames_kernel_files::uring::buffers::Pools<DescriptorRing>,
    pub files: Option<Table<UringFile>>,
    pub buffers: Option<Table<Arc<UringPin>>>,
    pub eventfd: Option<UringFile>,
}
/// Opaque traversal lifetimes, retired after the caller releases ring metadata.
pub struct UringRetirement(ipc::ownership::Retirement);
impl UringRetirement {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
/// Unpublished original ring and FD reservation retained through page admission.
pub struct UringPreparation {
    pub address_space: u64,
    account: Option<Arc<Account>>,
    limits: MemoryResourceLimits,
    layout: UringLayout,
    open: Option<OpenDescription>,
    reservation: Option<fd_table::ReservedFd>,
    pages: mapped::UringPages,
    resources: CgroupResourceContext,
    ownership: std::sync::Weak<ipc::ownership::Ownership>,
}
impl UringPreparation {
    pub fn wait(&self) -> Option<&Arc<trames_memory::PageWait>> {
        self.pages.wait.as_ref()
    }
    pub fn progress(&mut self) -> Result<Option<(PreparedDescriptor, Arc<Uring>)>> {
        let _resources = self.resources.enter();
        if !self.pages.progress()? {
            return Ok(None);
        }
        let pages = self.pages.bytes.clone();
        let ring = Arc::new(Uring {
            address_space: self.address_space,
            account: self.account.clone(),
            limits: self.limits.clone(),
            layout: self.layout,
            entries: self.layout.entries(),
            cq_entries: self.layout.cq_entries(),
            ring_bytes: self.layout.ring_bytes(),
            sqe_bytes: self.layout.sqe_bytes(),
            pages,
            file_pages: self.pages.pages.clone(),
            regions: Default::default(),
            state: Default::default(),
            readiness: Arc::default(),
            ownership: self.ownership.clone(),
        });
        self.layout.initialize(ring.as_ref());
        let mut open = self.open.take().expect("unpublished ring");
        let shared = Arc::get_mut(&mut open.shared).unwrap();
        shared.kind = FdKind::Anonymous;
        shared.control = Some(events::SharedControl::Uring(ring.clone()));
        open.anonymous = Some(events::Anonymous::Uring(ring.clone()));
        let descriptor = Descriptor {
            open: OpenHandle::new(open),
            cloexec: true.into(),
        };
        Ok(Some((
            PreparedDescriptor {
                reservation: self.reservation.take().unwrap(),
                descriptor,
            },
            ring,
        )))
    }
}
pub struct UringPin {
    pin: trames_memory::PinnedBuffer,
    _charge: Option<Charge>,
}
impl std::ops::Deref for UringPin {
    type Target = trames_memory::PinnedBuffer;
    fn deref(&self) -> &Self::Target {
        &self.pin
    }
}
pub struct Uring {
    address_space: u64,
    account: Option<Arc<Account>>,
    limits: MemoryResourceLimits,
    pub layout: UringLayout,
    pub entries: u32,
    pub cq_entries: u32,
    pub ring_bytes: u64,
    pub sqe_bytes: u64,
    pages: Vec<Arc<trames_memory::SharedPage>>,
    file_pages: Vec<Arc<mapped::FilePage>>,
    regions: [std::sync::OnceLock<Arc<provided::Region>>; 2],
    pub state: std::sync::Mutex<UringState>,
    pub readiness: Arc<Readiness>,
    pub(crate) ownership: std::sync::Weak<ipc::ownership::Ownership>,
}
impl RingMemory for Uring {
    fn load_word(&self, offset: usize) -> u32 {
        self.load_queue(offset)
    }
    fn store_word(&self, offset: usize, value: u32) {
        self.store_queue(offset, value);
    }
    fn read_submission(&self, offset: usize) -> [u8; 64] {
        self.read_queue(offset)
    }
    fn write_completion(&self, offset: usize, bytes: &[u8]) {
        self.write_queue(offset, bytes);
    }
}
impl Uring {
    pub fn pin_limit(&self) -> u64 {
        self.limits.locked()
    }
    pub fn pin(
        &self,
        base: u64,
        len: u64,
        limit: u64,
        acquire: impl FnOnce() -> Result<trames_memory::PinnedBuffer>,
    ) -> Result<Arc<UringPin>> {
        let charge = self
            .account
            .as_ref()
            .map(|a| a.charge(base, len, limit))
            .transpose()?;
        Ok(Arc::new(UringPin {
            pin: acquire()?,
            _charge: charge,
        }))
    }
    pub fn bind_file(self: &Arc<Self>, file: &UringFile) -> Result<UringFile> {
        self.bind_file_deferred(file).0
    }
    pub fn bind_file_deferred(
        self: &Arc<Self>,
        file: &UringFile,
    ) -> (Result<UringFile>, UringRetirement) {
        if file
            .lease
            .as_ref()
            .is_some_and(|link| link.belongs_to_ring(self))
        {
            return (Ok(file.clone()), UringRetirement(Default::default()));
        }
        let (lease, retired) = ipc::ownership::Ownership::ring(self, &file.file.open);
        (
            lease.map(|lease| UringFile {
                lease,
                file: file.file.clone(),
                original: file.original.clone(),
            }),
            UringRetirement(retired),
        )
    }

    pub fn queue_pages(&self) -> Vec<Arc<trames_memory::SharedPage>> {
        self.pages.clone()
    }
    pub fn read_queue<const N: usize>(&self, offset: usize) -> [u8; N] {
        let mut bytes = [0; N];
        self.pages[offset / PAGE_SIZE as usize].copy_read(offset % PAGE_SIZE as usize, &mut bytes);
        bytes
    }
    pub fn write_queue(&self, offset: usize, bytes: &[u8]) {
        self.pages[offset / PAGE_SIZE as usize].copy_write(offset % PAGE_SIZE as usize, bytes);
    }
    pub fn load_queue(&self, offset: usize) -> u32 {
        if matches!(offset, 4 | 64) {
            // SAFETY: fixed aligned publication cells in the original queue.
            unsafe { self.pages[0].load_acquire_u32(offset) }
        } else {
            u32::from_le_bytes(self.read_queue(offset))
        }
    }
    pub fn store_queue(&self, offset: usize, value: u32) {
        if matches!(offset, 0 | 68) {
            // SAFETY: the same fixed publication cells, under the ring lock.
            unsafe {
                self.pages[0].store_release_u32(offset, value);
            }
        } else {
            self.write_queue(offset, &value.to_le_bytes());
        }
    }
    pub fn completion_event(&self, state: &UringState, count: u64) -> Option<(UringFile, u64)> {
        if count == 0 || !self.eventfd_enabled() {
            return None;
        }
        state.eventfd.clone().map(|file| (file, count))
    }
    pub fn notify_completion(&self, event: Option<(UringFile, u64)>) {
        if let Some((file, count)) = event {
            if let Some(fd) = file.direct_byte() {
                let _ = fd.write(&count.to_le_bytes());
            }
        }
        self.readiness.notify_locked();
    }
    pub fn outstanding_limit(&self) -> usize {
        // Keep room for a full CQ and at least one complete new SQ,
        // even when CQSIZE exceeds the default completion ratio.
        (self.entries as usize * 8).max(self.cq_entries as usize + self.entries as usize)
    }
    pub fn sq_tail(&self) -> u32 {
        self.load_queue(4)
    }
    pub(super) fn poll_epoch(&self) -> [u64; 2] {
        self.state.lock().unwrap().queue.epochs()
    }
    pub(super) fn ring_poll(&self, events: u16) -> (u16, [u64; 2]) {
        self.state
            .lock()
            .unwrap()
            .queue
            .poll(self.layout, self, events)
    }
    pub fn eventfd_enabled(&self) -> bool {
        self.load_queue(84) & 1 == 0
    }
    pub fn cq_ready(&self) -> u32 {
        self.layout
            .ready(self, self.state.lock().unwrap().queue.tail)
    }
    pub fn cq_head(&self, state: &UringState) -> Result<u32> {
        self.layout.cq_head(self, state.queue.tail)
    }
    pub fn sqe(&self, head: u32) -> Option<UringSqe> {
        self.layout.sqe(self, head)
    }
    pub fn publish_head(&self, state: &UringState) {
        self.layout
            .publish(self, state.queue.head, state.queue.dropped);
    }
    pub fn flush(&self, state: &mut UringState) -> Result<u64> {
        state.queue.flush(self.layout, self)
    }
    pub fn mapping_offset(&self, offset: u64, len: u64, shared: bool) -> Result<u64> {
        self.layout.mapping_offset(offset, len, shared)
    }
    fn backpressured(&self, state: &UringState) -> bool {
        self.cq_head(state).map_or(true, |head| {
            state.pending.len()
                + state.queue.overflow.len()
                + state.queue.tail.wrapping_sub(head) as usize
                >= self.outstanding_limit()
        })
    }
    pub fn next_deadline(&self) -> Option<Instant> {
        let state = self.state.lock().unwrap();
        let blocked = self.backpressured(&state);
        state
            .pending
            .iter()
            .filter(|r| {
                matches!(r.sqe.opcode(), 11 | 15) && r.started && !(blocked && r.sqe.multishot())
            })
            .filter_map(|r| r.deadline)
            .min()
    }
    pub fn native_wait_fds(&self) -> Vec<HostFd> {
        let state = self.state.lock().unwrap();
        let blocked = self.backpressured(&state);
        state
            .pending
            .iter()
            .filter(|r| {
                r.started
                    && !(blocked && r.sqe.multishot())
                    && !(r.sqe.opcode() == 6 && r.sqe.multishot() && r.poll_ready != 0)
            })
            .filter_map(|r| r.file.as_ref())
            .flat_map(|file| file.native_wait_fds())
            .collect()
    }
    pub fn sockets(&self) -> Vec<(Arc<NetSocket>, u16)> {
        let state = self.state.lock().unwrap();
        let blocked = self.backpressured(&state);
        state
            .pending
            .iter()
            .filter(|r| {
                r.started && !(blocked && r.sqe.multishot())
                // A reported edge that remains level-ready would wake host
                // poll continuously. Existing joined checkpoints sample its
                // epoch again; no new polling thread or busy wait is added.
                && !(r.sqe.opcode()==6 && r.sqe.multishot() && r.poll_ready!=0)
            })
            .filter_map(|r| {
                Some((
                    r.file.as_ref()?.socket()?,
                    if matches!(r.sqe.opcode(), 2 | 5 | 16 | 23 | 26) {
                        4
                    } else if r.sqe.opcode() == 6 {
                        r.sqe.op_flags() as u16
                    } else {
                        1
                    },
                ))
            })
            .collect()
    }
}
impl Vfs {
    /// Read-only admission hint for a CQ observer. Actual capabilities are
    /// rebuilt at dispatch; no owner state is moved during scheduler queries.
    pub fn uring_poll_rings(&self, fd: u32) -> Option<Vec<Arc<Uring>>> {
        fn visit(open: &OpenDescription, rings: &mut Vec<Arc<Uring>>) -> Option<()> {
            match &open.anonymous {
                Some(events::Anonymous::Uring(r)) => rings.push(r.clone()),
                Some(events::Anonymous::Epoll(live)) => {
                    let Some(_traversal) = epoll::Traversal::enter(live) else {
                        return Some(());
                    };
                    for (_, state, target) in live.snapshot().iter() {
                        if state.lock().unwrap().armed {
                            if let Some(target) = target.original_open() {
                                visit(&target.borrow(), rings)?;
                            }
                        }
                    }
                }
                _ => {
                    DirectFd::snapshot(open)?;
                }
            }
            Some(())
        }
        let mut rings = Vec::new();
        visit(&self.descriptor(fd).ok()?.open.borrow(), &mut rings)?;
        Some(rings)
    }
    /// Retain the exact CPU byte domain of both ring mappings for one frozen
    /// cohort. Providers retain original OFDs; queue access shares their canonical
    /// SharedPage allocation. Even malformed concurrent guest writes remain under
    /// the interpreter's existing region guards, never bare Mapping copies.
    pub fn uring_queue_pages(&self, fd: u32) -> Result<Vec<Arc<dyn trames_memory::PageBacking>>> {
        let ring = self.uring(fd)?;
        let mut pages = self.mapping_pages(fd, 0, ring.ring_bytes, true, true)?;
        pages.extend(self.mapping_pages(fd, 0x1000_0000, ring.sqe_bytes, true, true)?);
        Ok(pages)
    }
    pub fn uring_descriptors(&self) -> Vec<(u32, Arc<Uring>)> {
        // Reuse the lazy ring index to avoid scanning unrelated FD tables.
        if self.urings().is_empty() {
            return Vec::new();
        }
        self.fds
            .entries()
            .iter()
            .filter_map(|(&fd, d)| match &d.open.borrow().anonymous {
                Some(events::Anonymous::Uring(r)) => Some((fd, r.clone())),
                _ => None,
            })
            .collect()
    }
    pub fn uring_create(&mut self, entries: u32, cq_entries: u32) -> Result<(u32, Arc<Uring>)> {
        self.uring_create_with_output(UringLayout::new(entries, cq_entries)?, || Ok(()))
    }
    pub fn uring_create_with_output(
        &mut self,
        layout: UringLayout,
        output: impl FnOnce() -> Result<()>,
    ) -> Result<(u32, Arc<Uring>)> {
        self.uring_create_in(layout, 0, output)
    }
    pub fn uring_create_in(
        &mut self,
        layout: UringLayout,
        address_space: u64,
        output: impl FnOnce() -> Result<()>,
    ) -> Result<(u32, Arc<Uring>)> {
        let (prepared, ring) = self.prepare_uring_layout(layout, address_space)?;
        output()?;
        let PreparedDescriptor {
            reservation,
            descriptor,
        } = prepared;
        let fd = reservation.publish(descriptor, self.query.is_none().then_some(&self.fds))?;
        Ok((fd, ring))
    }
    pub fn begin_uring(&mut self, entries: u32, cq_entries: u32) -> Result<UringPreparation> {
        self.begin_uring_layout(UringLayout::new(entries, cq_entries)?)
    }
    pub fn begin_uring_layout(&mut self, layout: UringLayout) -> Result<UringPreparation> {
        let ring_bytes = layout.ring_bytes();
        let sqe_bytes = layout.sqe_bytes();
        let files = self
            .query
            .as_ref()
            .map_or_else(|| self.shared_files(), |q| q.files.clone());
        let reservation = files.reserve()?;
        let open = self.memfd_open(b"io_uring", 1)?;
        let file = Self::shared_file_open(&open)?;
        if ring_bytes + sqe_bytes > self.file_size_limit.get() {
            return Err(Errno(27));
        }
        file.set_len((ring_bytes + sqe_bytes) as usize)
            .map_err(storage::host_errno)?;
        let pages = mapped::uring_pages(open.node.as_ref().unwrap(), ring_bytes + sqe_bytes)?;
        // Only ring creation consults the per-environment user index.
        // Pin and final unpin use the original user's atomic page counter.
        let account = if self.credentials.has_cap(capabilities::IPC_LOCK) {
            None
        } else {
            let mut users = self.next_open.uring_users.lock().unwrap();
            let uid = self.credentials.uid;
            Some(
                users
                    .get(&uid)
                    .and_then(std::sync::Weak::upgrade)
                    .unwrap_or_else(|| {
                        users.retain(|_, account| account.strong_count() != 0);
                        let account = Arc::new(Account::default());
                        users.insert(uid, Arc::downgrade(&account));
                        account
                    }),
            )
        };
        Ok(UringPreparation {
            address_space: 0,
            account,
            limits: self.memory_resource_limits.clone(),
            layout,
            open: Some(open),
            resources: CgroupResourceContext::capture(),
            reservation: Some(reservation),
            pages,
            ownership: Arc::downgrade(&files.0.local_ownership),
        })
    }
    pub fn prepare_uring(
        &mut self,
        entries: u32,
        cq_entries: u32,
    ) -> Result<(PreparedDescriptor, Arc<Uring>)> {
        self.prepare_uring_layout(UringLayout::new(entries, cq_entries)?, 0)
    }
    fn prepare_uring_layout(
        &mut self,
        layout: UringLayout,
        address_space: u64,
    ) -> Result<(PreparedDescriptor, Arc<Uring>)> {
        let mut work = self.begin_uring_layout(layout)?;
        work.address_space = address_space;
        // Synchronous embedding callers wait outside VFS/node/layout custody.
        let mut wait = host_sync::Wait::default();
        loop {
            match work.progress()? {
                Some(prepared) => return Ok(prepared),
                None => wait.page(work.wait().expect("original ring page admission"))?,
            }
        }
    }
    pub fn uring(&self, fd: u32) -> Result<Arc<Uring>> {
        match &self.descriptor(fd)?.open.borrow().anonymous {
            Some(events::Anonymous::Uring(ring)) => Ok(ring.clone()),
            _ => Err(Errno(9)),
        }
    }
    pub fn urings(&self) -> Vec<Arc<Uring>> {
        self.fds
            .cache()
            .urings
            .get_or_init(|| {
                let mut rings = Vec::new();
                for d in self.fds.entries().values() {
                    if let Some(events::Anonymous::Uring(ring)) = &d.open.borrow().anonymous {
                        if !rings
                            .iter()
                            .any(|r: &std::sync::Weak<Uring>| r.ptr_eq(&Arc::downgrade(ring)))
                        {
                            rings.push(Arc::downgrade(ring));
                        }
                    }
                }
                rings.into()
            })
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect()
    }
    pub fn retain_uring_file(&self, fd: u32) -> Result<UringFile> {
        self.retain_uring_fd(fd)?.uring_file()
    }
    pub fn retain_uring_fd(&self, fd: u32) -> Result<RetainedFd> {
        let descriptor = self.descriptor(fd)?;
        let open = descriptor.open.borrow();
        RetainedFd::uring_supported(&open)?;
        Ok(RetainedFd(descriptor.clone()))
    }
    /// A private descriptor view lets existing VFS operations act on the exact
    /// retained OFD after close/dup/reuse, without installing a guest-visible FD.
    /// The original table/identity is restored even if a host operation panics.
    /// Only accepted resource operations run here; no guest code/callback runs.
    pub fn with_uring_fd<T>(
        &mut self,
        file: &impl UringFileView,
        f: impl FnOnce(&mut Self, u32) -> T,
    ) -> T {
        {
            let retained = file.with_retained(self, Clone::clone);
            self.with_uring_view(&retained, false, f)
        }
    }
    /// Path resolution must still see the original /proc/self/fd namespace.
    /// Only metadata/path operations pay for cloning that private table.
    pub fn with_uring_path_fd<T>(
        &mut self,
        file: &impl UringFileView,
        f: impl FnOnce(&mut Self, u32) -> T,
    ) -> T {
        {
            let retained = file.with_retained(self, Clone::clone);
            self.with_uring_view(&retained, true, f)
        }
    }
    fn with_uring_view<T>(
        &mut self,
        file: &RetainedFd,
        paths: bool,
        f: impl FnOnce(&mut Self, u32) -> T,
    ) -> T {
        struct Restore<'a> {
            vfs: &'a mut Vfs,
            saved: DescriptorTable,
            retained: Option<(u32, RetainedFd)>,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.vfs.fds = std::mem::take(&mut self.saved);
                if let Some(query) = &mut self.vfs.query {
                    query.retained = self.retained.take();
                }
            }
        }
        let saved = std::mem::take(&mut self.fds);
        let alias = if paths {
            self.fds = saved.clone();
            MAX_FDS
        } else {
            0
        };
        self.fds.insert(alias, file.0.clone());
        let retained = if let Some(query) = &mut self.query {
            let old = query.retained.take();
            query.retained = Some((alias, file.clone()));
            old
        } else {
            None
        };
        let guard = Restore {
            vfs: self,
            saved,
            retained,
        };
        f(guard.vfs, alias)
    }
    /// Install a descriptor produced by an operation on a retained OFD into
    /// the original guest table, rather than losing it with the private view.
    pub fn with_uring_install(
        &mut self,
        file: &impl UringFileView,
        f: impl FnOnce(&mut Self, u32) -> Result<u32>,
    ) -> Result<u32> {
        self.with_uring_install_into(file, None, f)
    }
    pub fn with_uring_install_into(
        &mut self,
        file: &impl UringFileView,
        output: Option<&SharedFiles>,
        f: impl FnOnce(&mut Self, u32) -> Result<u32>,
    ) -> Result<u32> {
        let retained = file.with_retained(self, Clone::clone);
        let file = &retained;
        {
            let target = output.unwrap_or_else(|| self.fds.membership()).reserve()?;
            let operation = |v: &mut Self, fd| {
                let created = f(v, fd)?;
                v.descriptor(created)
            };
            let descriptor = if matches!(file.kind(), FdKind::Node(_)) {
                self.with_uring_path_fd(file, operation)
            } else {
                self.with_uring_fd(file, operation)
            }?;
            target.publish(descriptor, Some(&self.fds))
        }
    }
    pub fn uring_eventfd(&self, fd: u32) -> Result<RetainedFd> {
        let file = self.retain_uring_fd(fd)?;
        if !matches!(
            file.0.open.borrow().anonymous,
            Some(events::Anonymous::Event(_))
        ) {
            return Err(Errno(22));
        }
        Ok(file)
    }
}

impl DirectPoll for Uring {
    fn into_uring(self: Arc<Self>) -> Option<Arc<Uring>> {
        Some(self)
    }
    fn identity(&self) -> usize {
        self as *const Self as usize
    }
    fn poll(&self, events: u16) -> (u16, [u64; 2]) {
        self.ring_poll(events)
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.readiness.subscribe(signal)
    }
}

impl Drop for Uring {
    fn drop(&mut self) {
        self.readiness.notify_locked();
    }
}

impl SharedFiles {
    pub fn uring(&self, fd: u32) -> Result<Arc<Uring>> {
        if let Some(file) = self.lookup(fd) {
            return file?.uring().ok_or(Errno(9));
        }
        let descriptor = self.observation_descriptor(fd)?;
        let open = descriptor.open.borrow();
        match &open.anonymous {
            Some(events::Anonymous::Uring(ring)) => Ok(ring.clone()),
            _ => Err(Errno(9)),
        }
    }
    /// Capture the original complete OFD outside the membership lock. This
    /// does not grant byte/path admission to its metadata-only projection.
    pub fn uring_file(&self, fd: u32) -> Result<UringFile> {
        if let Some(file) = self.lookup(fd) {
            return file?.retained().uring_file();
        }
        RetainedFd(self.observation_descriptor(fd)?).uring_file()
    }
}

#[cfg(test)]
mod original_tests {
    use super::*;

    #[test]
    fn opaque_registration_capture_and_source_query_retain_full_original_after_close_reuse() {
        for regular in [false, true] {
            let mut v = Vfs::default();
            let fd = if regular {
                let fd = v.open_at(AT_FDCWD, b"/original", 0x42, 0o600).unwrap();
                v.write(fd, b"original").unwrap();
                v.seek(fd, 0, 0).unwrap();
                fd
            } else {
                v.eventfd(7, 0).unwrap()
            };
            // Exercise an intentionally opaque original rather than granting
            // body authority by reconstructing it from shared metadata.
            let descriptor = v.descriptor(fd).unwrap();
            let open = OpenHandle::Owner(Arc::new(SharedCell::new(
                OpenDescription::shared_projection(descriptor.open.borrow().shared.clone()),
            )));
            let weak = open.downgrade();
            v.fds.insert(
                fd,
                Descriptor {
                    open,
                    cloexec: descriptor.cloexec,
                },
            );
            let files = v.shared_files();
            assert!(files.lookup(fd).is_none());
            let accepted = files.uring_file(fd).unwrap();
            assert!(accepted.shared_file().is_none());
            assert_eq!(accepted.file_target().is_some(), regular);
            let (ring_fd, ring) = v.uring_create(4, 8).unwrap();
            ring.state.lock().unwrap().files =
                Some(Table::single(ring.bind_file(&accepted).unwrap()));
            drop(accepted);
            assert_eq!(files.close(fd, 1), Some(Ok(())));
            assert_eq!(v.eventfd(99, 0).unwrap(), fd);
            assert!(weak.upgrade().is_some());
            let paths = v.path_queries();
            std::thread::spawn(move || {
                let accepted = ring
                    .state
                    .lock()
                    .unwrap()
                    .files
                    .take()
                    .unwrap()
                    .get(0)
                    .unwrap()
                    .clone();
                let bytes = paths
                    .uring_query(|v| v.with_uring_fd(&accepted, |v, alias| v.read(alias, 8)))
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    bytes,
                    if regular {
                        b"original".to_vec()
                    } else {
                        7u64.to_le_bytes().to_vec()
                    }
                );
                // The temporary alias must not replace the live Files table.
                assert_eq!(
                    paths.uring_query(|v| v.read(fd, 8)).unwrap().unwrap(),
                    99u64.to_le_bytes()
                );
                drop(accepted);
            })
            .join()
            .unwrap();
            assert!(weak.upgrade().is_none());
            v.close(ring_fd).unwrap();
        }
    }
}

#[cfg(test)]
mod preparation_resource_tests {
    use super::*;
    use trames_memory::{
        CgroupMemoryKind, CgroupMemoryTarget, CgroupPageCharge, CgroupReclaim, MemoryCgroup,
        PageWait,
    };
    struct Held(Arc<PageWait>);
    impl CgroupReclaim for Held {
        fn reclaim(&self, _: &MemoryCgroup, _: usize) -> usize {
            0
        }
        fn writeback(&self, _: &Arc<MemoryCgroup>, _: usize) -> Option<Arc<PageWait>> {
            Some(self.0.clone())
        }
    }
    #[test]
    fn page_admission_retains_original_ring_fd_prefix_and_group_until_publication_or_cancel() {
        for cancel in [false, true] {
            let mut v = Vfs::default();
            let group = MemoryCgroup::new(None);
            group.set_limit(3 * PAGE_SIZE as usize);
            let other = MemoryCgroup::new(None);
            let target = Arc::new(CgroupMemoryTarget::default());
            target.set(Some(group.clone()));
            let _scope = target.scope();
            let held = Arc::new(Held(Arc::default()));
            let resource: Arc<dyn CgroupReclaim> = held.clone();
            let allocation = CgroupPageCharge::new(CgroupMemoryKind::Anonymous).unwrap();
            allocation.register_reclaimer(&resource);
            // The compact 4-entry ring now fits in two pages total. A
            // 128-entry ring requires two CQ pages and two SQE pages.
            let mut work = v.begin_uring(128, 256).unwrap();
            let slot = work.reservation.as_ref().unwrap().number();
            assert!(work.progress().unwrap().is_none());
            assert_eq!(work.pages.bytes.len(), 2);
            let original = work.pages.bytes[0].clone();
            let next = v.eventfd(0, 0).unwrap();
            assert_ne!(slot, next);
            target.set(Some(other.clone()));
            if cancel {
                drop(original);
                drop(work);
                assert_eq!(v.eventfd(0, 0).unwrap(), slot);
                assert_eq!(group.current(), PAGE_SIZE as usize);
            } else {
                group.set_limit(usize::MAX);
                assert!(work.wait().unwrap().ready());
                assert!(!held.0.ready());
                let (prepared, ring) = work.progress().unwrap().unwrap();
                assert!(Arc::ptr_eq(&original, &ring.pages[0]));
                assert_eq!(prepared.publish().unwrap(), slot);
                assert_eq!(other.current(), 0);
                assert_eq!(ring.entries, 128);
                v.close(slot).unwrap();
                drop((work, ring, original));
            }
            drop(allocation);
            assert_eq!(group.current(), 0);
        }
    }
}
