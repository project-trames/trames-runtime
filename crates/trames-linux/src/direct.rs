// SPDX-License-Identifier: GPL-3.0-or-later
//! Worker-local syscalls on retained shared resources. All byte ABI helpers are
//! the original Linux implementations; only resource ownership differs.
use crate::state::Linux;
use alloc::{sync::Arc, sync::Weak};
use core::cell::{Cell, RefCell};
use core::time::Duration;
use trames_memory::{Access, CpuMemory};
use trames_shared::prelude::*;
use trames_shared::time::Instant;
use trames_vfs::{DirectFds, Errno};
use trames_vfs::{IoSignal, IoSubscription, IoWake};
mod accepted;
mod suspension;
use suspension::WaitSlot;
pub use suspension::{DetachedIo, PendingIo};
mod aio;
mod binder;
#[cfg(test)]
mod binder_copy_tests;
mod byte_read;
pub use accepted::{IoCall, IoRequest, IoResources};
mod event_input;
pub(crate) mod file;
pub(crate) mod file_input;
pub(crate) mod ioctl_control;
mod metadata;
mod timer_control;
pub use aio::{Aio, RetainedAio};
pub use binder::RetainedBinder;
pub use event_input::WaitInput;
pub use uring::Registration;
#[cfg(all(test, feature = "guest-amd64"))]
mod amd64_epoll_tests;
#[cfg(all(test, feature = "guest-amd64"))]
mod amd64_mmsg_tests;
#[cfg(test)]
mod console_tests;
#[cfg(test)]
mod event_copy_tests;
#[cfg(test)]
mod event_tests;
mod ip_message;
mod local_message;
mod locks;
mod memory_sync;
pub(crate) mod message;
mod mm_control;
mod posix_queue;
mod process_vm;
mod semaphore;
#[cfg(test)]
mod test_memory;
pub(crate) mod userfault;
pub use message::RetainedMessage;
pub(crate) mod namespace;
#[cfg(test)]
mod netlink;
pub(crate) mod signal_read;
mod socket_wait;
mod stream_write;
pub use file::{FileBoundary, FileCheckpoint, FileExecutor, FileOutput, FilePending, FileResult};
use stream_write::StreamWrite;
pub(crate) mod uring;
pub use socket_wait::RetainedSocket;
pub use uring::{EnterControl, UringActor, UringBackground, UringEnter, UringEpoch, UringSnapshot};

#[cfg(not(target_os = "none"))]
fn tcp_wait_fd(tcp: &trames_net::DirectTcp) -> trames_shared::io::Result<trames_vfs::HostFd> {
    let (fd, lease) = tcp.readiness_fd()?;
    Ok(trames_vfs::HostFd::retained(fd, lease.into_keepalive()))
}

#[cfg(not(target_os = "none"))]
type TcpInterest = trames_vfs::HostSubscription;

#[cfg(target_os = "none")]
struct TcpInterest {
    ready: IoSubscription,
    _lease: trames_net::TcpLease,
}

fn subscribe_tcp(
    signal: &Arc<IoSignal>,
    tcp: &trames_net::DirectTcp,
    write: bool,
) -> trames_shared::io::Result<Option<TcpInterest>> {
    #[cfg(not(target_os = "none"))]
    {
        signal.subscribe_host(|| tcp_wait_fd(tcp), write)
    }
    #[cfg(target_os = "none")]
    {
        // The endpoint publishes both edges. The deciding transfer checks
        // the requested direction after registration and on each wake.
        let _ = write;
        let lease = tcp
            .retain()
            .map_err(|e| trames_shared::io::Error::from_raw_os_error(e.0 as i32))?;
        Ok(Some(TcpInterest {
            ready: lease.subscribe(signal),
            _lease: lease,
        }))
    }
}

/// A stopped syscall, not a re-executed SVC. Subscriptions do not retain guest
/// FD table entries or count as additional pipe endpoints.
pub struct Parked {
    pub call: IoCall,
    pub signal: Arc<IoSignal>,
    process_vm: Option<Box<process_vm::Copy>>,
    resource_deadline: Option<Instant>,
    epoll_revision: Option<u64>,
    terminal_job: bool,
    _subscriptions: Vec<IoSubscription>,
    tcp_interest: Option<TcpInterest>,
    #[cfg(not(target_os = "none"))]
    socket_subscriptions: Vec<trames_vfs::HostSubscription>,
    uring: Option<Box<uring::Wait>>,
    poll_uring: Option<Box<uring::PollWait>>,
}
impl Parked {
    fn new(call: IoCall, signal: Arc<IoSignal>, subscriptions: Vec<IoSubscription>) -> Self {
        Self {
            call,
            signal,
            process_vm: None,
            resource_deadline: None,
            epoll_revision: None,
            terminal_job: false,
            _subscriptions: subscriptions,
            tcp_interest: None,
            #[cfg(not(target_os = "none"))]
            socket_subscriptions: Vec::new(),
            uring: None,
            poll_uring: None,
        }
    }
}
impl core::ops::Deref for Parked {
    type Target = IoCall;
    fn deref(&self) -> &IoCall {
        &self.call
    }
}
impl core::ops::DerefMut for Parked {
    fn deref_mut(&mut self) -> &mut IoCall {
        &mut self.call
    }
}
/// Authority accepted for one byte syscall. The complete OFD lease, rather
/// than its numeric table slot or a copied pipe counter, owns the endpoint.
#[derive(Clone)]
pub struct RetainedByte {
    fd: trames_vfs::DirectFd,
    operation: ByteOperation,
}
#[derive(Clone)]
enum ByteOperation {
    Preparing(Arc<local_message::Preparing>),
    Read(Arc<trames_shared::sync::Mutex<byte_read::Read>>),
    Input(Arc<trames_shared::sync::Mutex<file_input::ByteInput>>),
    Plain,
    Stream(Arc<StreamWrite>),
    Pipe(Arc<trames_shared::sync::Mutex<PipeWrite>>),
    Message(Arc<local_message::AcceptedMessage>),
    Signal(Arc<signal_read::SignalRead>),
    Tcp(Arc<trames_vfs::DirectTcpFd>),
    TcpStream(Arc<trames_vfs::DirectTcpFd>, Arc<StreamWrite>),
}
struct PipeWrite {
    bytes: Vec<u8>,
    written: usize,
}
impl RetainedByte {
    fn try_data(
        &self,
        run: impl FnOnce() -> Option<Result<u64, Errno>>,
    ) -> Result<Option<Result<u64, Errno>>, Arc<trames_memory::PageWait>> {
        if self.fd.is_pipe() || self.fd.is_pty() || self.fd.is_unix() {
            trames_vfs::byte_attempt(run)
        } else {
            Ok(run())
        }
    }

    fn cancel_read_copy(&self) {
        match &self.operation {
            ByteOperation::Read(read) => {
                let copy = read.lock().unwrap().cancel();
                // Commit the already copied prefix and release the original
                // pipe/position outside the accepted read-state mutex.
                drop(copy);
            }
            ByteOperation::Input(input) => {
                let original = input.lock().unwrap().original.clone();
                original.cancel_read_copy();
            }
            ByteOperation::Preparing(preparing) => {
                if let Some(original) = preparing.ready.get() {
                    original.cancel_read_copy();
                }
            }
            _ => {}
        }
    }
    fn socket_deadline(&self, number: u32) -> Option<Instant> {
        let receive = matches!(number, 63 | 65 | 207 | 212 | 243 | 286);
        self.fd
            .local_operation()
            .and_then(|socket| socket.io_timeout(receive))
            .or_else(|| {
                self.tcp()
                    .and_then(|tcp| tcp.timeouts[usize::from(receive)])
            })
            .and_then(|timeout| Instant::now().checked_add(timeout))
    }
    fn accepted_deadline(&self) -> Option<Option<Instant>> {
        match &self.operation {
            ByteOperation::Preparing(preparing) => Some(preparing.deadline),
            ByteOperation::Read(read) => Some(read.lock().unwrap().deadline),
            ByteOperation::Input(input) => Some(input.lock().unwrap().deadline),
            _ => None,
        }
    }
    fn tcp(&self) -> Option<Arc<trames_vfs::DirectTcpFd>> {
        match &self.operation {
            ByteOperation::Tcp(tcp) | ByteOperation::TcpStream(tcp, _) => Some(tcp.clone()),
            ByteOperation::Read(read) => read.lock().unwrap().original.tcp(),
            ByteOperation::Input(input) => input.lock().unwrap().original.tcp(),
            _ => None,
        }
    }
    fn take_input_fault(&self) -> Option<trames_memory::PageFault> {
        if let ByteOperation::Preparing(preparing) = &self.operation {
            return preparing
                .fault
                .take()
                .or_else(|| preparing.ready.get()?.take_input_fault());
        }
        if let Some(message) = self.message() {
            return message.take_fault();
        }
        if let ByteOperation::Read(read) = &self.operation {
            return read.lock().unwrap().fault.take();
        }
        if let ByteOperation::Input(input) = &self.operation {
            input.lock().unwrap().fault.take()
        } else {
            None
        }
    }
    pub fn interrupted(&self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        if let Some(message) = self.message() {
            return message.interrupted(memory);
        }
        self.partial_write().map(Ok)
    }
    pub fn partial_write(&self) -> Option<u64> {
        if let ByteOperation::Preparing(preparing) = &self.operation {
            return preparing.ready.get()?.partial_write();
        }
        if let ByteOperation::Input(input) = &self.operation {
            return input.lock().unwrap().original.partial_write();
        }
        if let ByteOperation::Stream(write) | ByteOperation::TcpStream(_, write) = &self.operation {
            let n = write.written();
            return (n != 0).then_some(n as u64);
        }
        if let ByteOperation::Pipe(write) = &self.operation {
            let n = write.lock().unwrap().written;
            (n != 0).then_some(n as u64)
        } else {
            None
        }
    }
    fn message(&self) -> Option<&Arc<local_message::AcceptedMessage>> {
        if let ByteOperation::Preparing(preparing) = &self.operation {
            return preparing.ready.get()?.message();
        }
        if let ByteOperation::Message(m) = &self.operation {
            Some(m)
        } else {
            None
        }
    }
    pub fn is_unix(&self) -> bool {
        self.fd.is_unix()
    }
    pub fn is_pty(&self) -> bool {
        self.fd.is_pty()
    }
    pub fn pty_endpoint(&self) -> Option<(Arc<trames_vfs::PtyEnd>, u32)> {
        self.fd.retained_pty()
    }
    pub fn packet_unix(&self) -> bool {
        matches!(self.fd.local_kind(), 2 | 5)
    }
    pub fn ofd_identity(&self) -> trames_vfs::OfdIdentity {
        self.fd.ofd_identity()
    }
    pub fn shares_resources(&self, fds: &DirectFds) -> bool {
        fds.shares_with(core::iter::once(&self.fd))
            || self
                .datagram_target()
                .is_some_and(|target| target.shares_resources(fds))
            || self.batch_shares_resources(fds)
    }
}
impl Parked {
    pub fn is_binder(&self) -> bool {
        self.call.held.binder().is_some()
    }
    #[cfg(not(target_os = "none"))]
    pub fn native_wait_fds(&self) -> Vec<trames_vfs::HostFd> {
        let mut fds = self
            .held
            .byte()
            .map_or_else(Vec::new, |file| file.fd.native_wait_fds());
        if let Some(file) = self.call.held.file() {
            fds.extend(file.native_wait_fds());
        }
        fds
    }
    /// Original interests for caller-driven native waiting, including direction.
    /// Hub-backed subscriptions need no duplicate. Descriptor errors propagate.
    #[cfg(not(target_os = "none"))]
    pub fn native_wait_interests(
        &self,
    ) -> trames_shared::io::Result<Vec<(trames_vfs::HostFd, bool)>> {
        let mut interests: Vec<_> = self
            .native_wait_fds()
            .into_iter()
            .map(|fd| (fd, false))
            .collect();
        if let Some(wait) = &self.uring {
            interests.extend(wait.direct_wait_interests()?);
        }
        if let Some(wait) = &self.poll_uring {
            interests.extend(wait.direct_wait_interests()?);
        }
        for subscription in &self._subscriptions {
            interests.extend(subscription.direct_wait_interest()?);
        }
        Ok(interests)
    }
    fn process_page(&self) -> bool {
        self.process_vm
            .as_ref()
            .is_some_and(|copy| copy.page().is_some())
    }
    pub fn notification_external(&self) -> bool {
        if self.held.copy_wait() || self.process_page() {
            return true;
        }
        // Native file jobs notify the existing source target directly. Joined
        // execution must park on that notification, rather than sleep/poll.
        self.call
            .held
            .binder()
            .is_some_and(|binder| binder.copy_fault().is_some())
            || !self.terminal_job && self.call.held.file().is_some_and(|p| !p.interruptible())
            || self
                ._subscriptions
                .iter()
                .any(|s| s.notification_external())
    }
    pub fn file_pending_ref(&self) -> Option<&FilePending> {
        self.call.held.file()
    }
    pub fn file_pending(&self) -> Option<FilePending> {
        self.call.held.file().cloned()
    }
    /// A FIFO rendezvous remains interruptible before descriptor publication,
    /// independently of submitted native file work and its copyout lifetime.
    pub fn interruptible_file_wait(&self) -> Option<bool> {
        // A remote request still owns the transfer while the peer runs.
        // Dropping it to enter a handler could replay an accepted write.
        if self.held.interlock == accepted::Interlock::Terminal {
            return Some(true);
        }
        if self.held.interlock != accepted::Interlock::None || self.process_vm.is_some() {
            return Some(false);
        }
        if let Some(binder) = self.call.held.binder() {
            Some(binder.interruptible())
        } else if let Some(aio) = self.call.held.aio() {
            Some(aio.interruptible())
        } else if self.call.held.fifo_open().is_some() || self.terminal_job {
            Some(true)
        } else {
            self.call.held.file().map(FilePending::interruptible)
        }
    }
    pub fn external_wait(&self) -> bool {
        if self.held.copy_wait() || self.process_page() {
            return true;
        }
        if self
            .call
            .held
            .binder()
            .is_some_and(|binder| binder.copy_fault().is_some())
        {
            return true;
        }
        if !self.terminal_job && self.call.held.file().is_some_and(|p| !p.interruptible())
            || DirectSyscalls::aio_call(self.number)
        {
            return true;
        }
        #[cfg(not(target_os = "none"))]
        let external = self.tcp_interest.is_some()
            || !self.socket_subscriptions.is_empty()
            || self
                .call
                .held
                .file()
                .is_some_and(|file| !file.native_wait_fds().is_empty());
        #[cfg(target_os = "none")]
        let external = self
            .tcp_interest
            .as_ref()
            .is_some_and(|tcp| tcp.ready.external());
        external
            || self
                .call
                .held
                .socket()
                .is_some_and(RetainedSocket::external_wait)
            || self._subscriptions.iter().any(|s| s.external())
            || self.uring.as_ref().is_some_and(|w| w.external())
            || self.poll_uring.as_ref().is_some_and(|w| w.external())
    }
    pub fn wake_deadline(&self) -> Option<Instant> {
        if self.held.interlock != accepted::Interlock::None {
            return self
                ._subscriptions
                .iter()
                .filter_map(IoSubscription::deadline)
                .min();
        }
        [
            // An accepted wait can be parked on a copy fault or resource
            // lock. Only its active timeout may wake the scheduler.
            self.deadline.and_then(|deadline| {
                self.call
                    .held
                    .poll()
                    .map_or(Some(deadline), |w| w.host_deadline())
            }),
            self.resource_deadline,
        ]
        .into_iter()
        .flatten()
        .chain(
            self._subscriptions
                .iter()
                .filter_map(IoSubscription::deadline),
        )
        .min()
    }
}
/// Synchronous completion has no dependency on the size of any registration.
/// Only an actual stop transfers ownership of the original operation.
pub enum IoAttempt {
    /// Native event infrastructure failed; this is neither a guest errno nor
    /// a request to replay the syscall on an owner.
    HostError(trames_shared::io::Error),
    WaitCheckpoint(Arc<crate::RetainedWait>),
    Complete(Result<u64, Errno>),
    Blocked(PendingIo),
    Checkpoint,
    SocketCheckpoint(Box<RetainedSocket>),
    ByteCheckpoint(Box<RetainedByte>),
    FileCheckpoint(FileCheckpoint),
}
/// Shared epoll ABI for both joined and worker-local implementations.
pub fn epoll_parameters(
    memory: &impl CpuMemory,
    number: u32,
    a: [u64; 6],
) -> Result<Option<Duration>, Errno> {
    let timeout = epoll_timeout(memory, number, a)?;
    epoll_buffer(memory, a)?;
    Ok(timeout)
}
pub(crate) fn epoll_timeout(
    memory: &impl CpuMemory,
    number: u32,
    a: [u64; 6],
) -> Result<Option<Duration>, Errno> {
    if number == 441 {
        if a[3] == 0 {
            return Ok(None);
        }
        let bytes = memory.read_array::<16>(a[3]).map_err(|_| Errno(14))?;
        let sec = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let ns = u64::from_le_bytes(bytes[8..].try_into().unwrap());
        if sec > i64::MAX as u64 || ns >= 1_000_000_000 {
            return Err(Errno(22));
        }
        Ok(Some(Duration::new(sec, ns as u32)))
    } else {
        let ms = a[3] as i32;
        Ok((ms >= 0).then(|| Duration::from_millis(ms as u64)))
    }
}
pub(crate) fn epoll_count(a: [u64; 6]) -> Result<usize, Errno> {
    let count = a[2] as u32 as i32;
    if count <= 0 || count > i32::MAX / crate::epoll_abi::SIZE as i32 {
        return Err(Errno(22));
    }
    Ok(count as usize)
}
pub(crate) fn epoll_buffer(memory: &impl CpuMemory, a: [u64; 6]) -> Result<(), Errno> {
    let count = epoll_count(a)? as u64 * crate::epoll_abi::SIZE;
    memory
        .check_user_range(a[1], count as usize)
        .map_err(|_| Errno(14))?;
    let address = memory.user_pointer(a[1]);
    if address >= trames_memory::ADDRESS_LIMIT || count > trames_memory::ADDRESS_LIMIT - address {
        return Err(Errno(14));
    }
    Ok(())
}
pub fn epoll_scatter(
    memory: &mut impl CpuMemory,
    address: u64,
    events: &[(u32, u64)],
) -> Result<u64, Errno> {
    // Apply the selected memory view's pointer rule, as at admission.
    // A valid events slice is bounded by isize::MAX / size_of::<(u32,u64)>(),
    // so these stride additions cannot wrap u64 even for a public caller.
    let address = memory.user_pointer(address);
    for (i, (events, data)) in events.iter().enumerate() {
        memory
            .write_array(
                address + i as u64 * crate::epoll_abi::SIZE,
                events.to_le_bytes(),
            )
            .map_err(|_| Errno(14))?;
        memory
            .write_array(
                address + i as u64 * crate::epoll_abi::SIZE + crate::epoll_abi::DATA,
                data.to_le_bytes(),
            )
            .map_err(|_| Errno(14))?;
    }
    Ok(events.len() as u64)
}

#[derive(Default)]
pub struct DirectSyscalls {
    suspension: WaitSlot,
    shutdown: Option<Arc<dyn Fn() + Send + Sync>>,
    statistics: Option<Arc<dyn crate::SystemStatistics>>,
    signal_reader: Option<Arc<dyn trames_vfs::SignalReader>>,
    task_signal: Option<Arc<dyn trames_vfs::TaskSignal>>,
    aio: Option<(Aio, trames_vfs::NativeEvents)>,
    paths: Option<trames_vfs::PathQueries>,
    file_prepared: RefCell<Option<file::PreparedFileCall>>,
    resources: Option<trames_vfs::DescriptorFactory>,
    protocol_bound: Cell<bool>,
    urings: UringSnapshot,
    file_executor: Option<Arc<dyn FileExecutor>>,
    file_layouts: Option<Arc<crate::FileLayouts>>,
    descriptors: DirectFds,
    network: trames_vfs::DirectNetwork,
    terminal: Option<trames_vfs::TerminalAccess>,
    terminal_task: Option<Arc<dyn trames_vfs::TerminalTask>>,
    // Private outcome of this executor-local transfer. Never a guest errno.
    terminal_stop: Cell<bool>,
    kernel_log: Option<trames_vfs::KernelLogAccess>,
    files: trames_vfs::DirectFiles,
    membership: Option<trames_vfs::SharedFiles>,
    lock_context: Option<trames_vfs::RecordLockContext>,
    local_identity: Option<[u32; 3]>,
    disk_cache: RefCell<trames_vfs::DiskReadCache>,
    file_completed: Cell<u64>,
    socket_completed: Cell<u64>,
    timer_completed: Cell<u64>,
    poll_completed: Cell<u64>,
    fd_control_completed: Cell<u64>,
    started: Option<Instant>,
    boot_clock: Option<trames_shared::boottime::Boottime>,
    vdso_clock: Option<alloc::sync::Arc<crate::vdso::Clock>>,
    scratch: RefCell<Vec<u8>>,
    completed: Cell<u64>,
}
impl DirectSyscalls {
    fn park(&self, state: Parked) -> IoAttempt {
        self.suspension.park(state)
    }
    /// Retain the original guest root group, never a numeric PID/host callback.
    pub fn with_guest_shutdown(mut self, shutdown: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        self.shutdown = shutdown;
        self
    }
    pub fn request_guest_shutdown(&self) -> Option<()> {
        self.shutdown.as_ref()?();
        Some(())
    }
    /// Change only future syscall/SQE acceptance. Accepted async work owns its
    /// old paths, descriptors and execution context until it completes.
    pub fn refresh_namespaces(&mut self, resources: trames_vfs::TaskNamespaceResources) {
        if let Some(identity) = &mut self.local_identity {
            identity[1] = resources.credentials.uid;
            identity[2] = resources.credentials.gid;
        }
        self.kernel_log = Some(resources.kernel_log);
        self.descriptors = resources
            .descriptors
            .with_signal_reader(self.signal_reader.clone());
        self.network = resources.network;
        self.membership = Some(resources.files.clone());
        self.files = resources.direct_files;
        self.paths = Some(resources.paths);
        let mut factory = resources.factory;
        if let Some(identity) = self.local_identity {
            factory = factory.with_local_identity(identity);
        }
        self.resources = Some(factory);
        self.protocol_bound.set(false);
        if let Some((_, events)) = &mut self.aio {
            *events = events.with_files(resources.files.clone());
        }
        self.urings.refresh_namespaces(
            resources.files,
            &self.files,
            self.descriptors.clone(),
            resources.uring_files,
        );
    }
    /// The original task's ring roots remain usable after FD close/reuse.
    pub fn cancel_task_uring(&self, owner: u64, task: u32) {
        self.urings.cancel_task(owner, task);
    }
    pub fn release_process_locks(&self) {
        if let Some(context) = &self.lock_context {
            context.release();
        }
    }
    pub fn with_statistics(mut self, statistics: Option<Arc<dyn crate::SystemStatistics>>) -> Self {
        self.statistics = statistics;
        self
    }
    pub fn invoke_system(
        &self,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if number != 179 {
            return None;
        }
        if !memory.async_faults_possible() {
            return crate::sysinfo(memory, args[0], |_| self.statistics.as_ref()?.observe());
        }
        if self.file_prepared(number, args) {
            return None;
        }
        let info = self.statistics.as_ref()?.observe()?;
        self.finish_metadata_output(
            number,
            args,
            args[0],
            crate::system_info::encode(info).to_vec(),
            false,
            memory,
        )
    }
    pub fn with_signal_reader(mut self, reader: Arc<dyn trames_vfs::SignalReader>) -> Self {
        self.urings.refresh_context();
        self.signal_reader = Some(reader.clone());
        self.descriptors = self.descriptors.with_signal_reader(Some(reader.clone()));
        if let Some(descriptors) = self.urings.descriptors.take() {
            self.urings.descriptors = Some(descriptors.with_signal_reader(Some(reader)));
        }
        self
    }
    pub fn with_task_signal(mut self, task: Arc<dyn trames_vfs::TaskSignal>) -> Self {
        self.urings.refresh_context();
        self.task_signal = Some(task);
        self
    }
    pub fn descriptors(&self) -> DirectFds {
        self.descriptors.clone()
    }
    pub fn new(descriptors: DirectFds) -> Self {
        let membership = descriptors.shared_files();
        Self {
            suspension: Default::default(),
            shutdown: None,
            statistics: None,
            signal_reader: None,
            task_signal: None,
            aio: None,
            paths: None,
            file_prepared: Default::default(),
            resources: None,
            protocol_bound: Cell::new(false),
            urings: Default::default(),
            file_executor: None,
            file_layouts: None,
            descriptors,
            network: Default::default(),
            terminal: None,
            terminal_task: None,
            terminal_stop: Cell::new(false),
            kernel_log: None,
            files: Default::default(),
            membership,
            lock_context: None,
            local_identity: None,
            disk_cache: Default::default(),
            file_completed: Cell::new(0),
            socket_completed: Cell::new(0),
            timer_completed: Cell::new(0),
            poll_completed: Cell::new(0),
            fd_control_completed: Cell::new(0),
            started: None,
            boot_clock: None,
            vdso_clock: None,
            scratch: RefCell::new(Vec::new()),
            completed: Cell::new(0),
        }
    }
    pub fn bind_host_protocol(&self, target: &Weak<dyn IoWake>) -> trames_shared::io::Result<()> {
        if self.protocol_bound.get() {
            return Ok(());
        }
        if let (Some(resources), Some(target)) = (&self.resources, target.upgrade()) {
            target.register_protocol(resources.network_protocol())?;
            self.protocol_bound.set(true);
        }
        Ok(())
    }
    pub fn with_resources(mut self, mut resources: trames_vfs::DescriptorFactory) -> Self {
        self.urings.refresh_context();
        if let Some(identity) = self.local_identity {
            resources = resources.with_local_identity(identity);
        }
        self.resources = Some(resources);
        self.protocol_bound.set(false);
        self
    }
    pub fn descriptor_factory(&self) -> Option<&trames_vfs::DescriptorFactory> {
        self.resources.as_ref()
    }
    /// Freeze an actual runtime TID, including explicit native/root absence.
    /// Callers without a factory retain their explicitly installed scope.
    pub(crate) fn resource_context(&self, pid: u32) -> trames_vfs::CgroupResourceContext {
        self.resources
            .as_ref()
            .map_or_else(trames_vfs::CgroupResourceContext::capture, |factory| {
                factory.task_resource_context(pid).unwrap_or_default()
            })
    }
    pub fn supports_creation(&self, number: u32) -> bool {
        if number == 425 {
            self.paths.is_some()
        } else {
            matches!(number, 19 | 20 | 26 | 59 | 74 | 85 | 198 | 199 | 280)
                && self.resources.is_some()
        }
    }
    /// Production creation accepts the actual task before touching io_uring's
    /// parameter/output pages. Other descriptor creation keeps its old path.
    pub fn invoke_creation_for(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
    ) -> Option<Result<u64, Errno>> {
        let _resources = (number == 425).then(|| self.resource_context(pid).enter());
        self.invoke_creation(number, a, memory)
    }
    pub fn invoke_creation(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if self.file_prepared(number, a) {
            return None;
        }
        if memory.async_faults_possible() && matches!(number, 59 | 199) {
            let result = self.invoke_pair_creation(number, a, memory);
            self.record_fd_control();
            return result;
        }
        if number == 425 {
            if memory.async_faults_possible() || trames_memory::CgroupMemoryTarget::active() {
                return self.invoke_uring_setup(a, memory);
            }
            let paths = self.paths.as_ref()?;
            let result = (|| {
                let (layout, output) = crate::uring::setup_parameters(a, memory)?;
                paths
                    .uring_create_in(layout, memory.instruction_identity().0, || {
                        memory.write(a[1], &output).map_err(|_| Errno(14))
                    })
                    .map(u64::from)
            })();
            self.urings.setup_completed(&result);
            return Some(result);
        }
        let result = crate::descriptor_create::call(self.resources.as_ref()?, number, a, memory)?;
        self.record_fd_control();
        Some(result)
    }
    fn retained_ioctl(&self, args: [u64; 6]) -> bool {
        let retained = |control: trames_vfs::DescriptorControl| {
            let file = control.shared_file();
            file.userfault_file().is_some() || file.dxg_file().is_some()
        };
        self.resources
            .as_ref()
            .and_then(|factory| factory.descriptor_control(args[0] as u32).ok())
            .is_some_and(retained)
            || self.paths.as_ref().is_some_and(|paths| {
                paths
                    .control_factory()
                    .descriptor_control(args[0] as u32)
                    .is_ok_and(retained)
            })
    }
    pub fn supports_ioctl(&self, number: u32, args: [u64; 6]) -> bool {
        number == 29
            && (self.paths.is_some() || self.supports_binder(number, args))
            && !trames_vfs::DescriptorControl::status_ioctl_request(args[1] as u32)
    }
    pub fn supports_binder(&self, number: u32, args: [u64; 6]) -> bool {
        if number != 29 {
            return false;
        }
        if let Some(factory) = &self.resources {
            return factory.binder_file(args[0] as u32).is_some();
        }
        self.paths.as_ref().is_some_and(|paths| {
            paths
                .control_factory()
                .binder_file(args[0] as u32)
                .is_some()
        })
    }
    fn invoke_other_ioctl(
        &self,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        // Binder controls and transactions own their input and output cursors.
        // Leave their admission to start_binder, including control copy faults.
        if args[1] as u32 == trames_vfs::fuse::CLONE {
            return Some(
                self.paths
                    .as_ref()?
                    .fuse_clone(args[0] as u32, args[2], memory),
            );
        }
        if self.supports_binder(29, args) {
            return None;
        }
        // Task-sensitive PTY controls and shared flag/async changes keep their
        // existing accepted endpoint and signal-routing implementations.
        if trames_vfs::DescriptorControl::status_ioctl_request(args[1] as u32)
            || self
                .descriptors
                .get(args[0] as u32)
                .is_some_and(|fd| fd.is_pty())
        {
            return None;
        }
        let result = self
            .paths
            .as_ref()?
            .fd_control(args[0] as u32, |view, fd| {
                crate::ioctl::call(
                    view,
                    [fd as u64, args[1], args[2], args[3], args[4], args[5]],
                    memory,
                )
            })?;
        self.record_fd_control();
        self.completed.set(self.completed.get() + 1);
        Some(result)
    }
    pub fn supports_epoll_control(&self, number: u32) -> bool {
        number == 21 && self.membership.is_some()
    }
    pub fn invoke_epoll_control(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if !self.supports_epoll_control(number) {
            return None;
        }
        if self.file_prepared(number, a) {
            return None;
        }
        if memory.async_faults_possible() {
            let bytes = file_input::Bytes::default();
            let (result, fault) = self.import_epoll_control(&bytes, a, memory);
            if let Some(fault) = fault {
                self.prepare_input(file_input::Accepted::EpollControl(bytes), fault, number, a);
                return None;
            }
            return self.finish_or_prepare_epoll_control(a, result);
        }
        self.finish_or_prepare_epoll_control(a, Linux::epoll_control_parameters(a, memory))
    }
    fn epoll_control_checkpoint(args: [u64; 6], parameters: (u32, u64)) -> FileCheckpoint {
        FileCheckpoint::new(FileBoundary::EpollControl {
            fd: args[0] as u32,
            op: args[1] as u32,
            target: args[2] as u32,
            events: parameters.0,
            data: parameters.1,
        })
    }
    fn finish_or_prepare_epoll_control(
        &self,
        args: [u64; 6],
        parameters: Result<(u32, u64), Errno>,
    ) -> Option<Result<u64, Errno>> {
        let result = self.finish_epoll_control(args, parameters);
        if result.is_none() && !self.file_prepared(21, args) {
            self.prepare_checkpoint(
                Self::epoll_control_checkpoint(args, parameters.expect("only missing provider")),
                21,
                args,
            );
        }
        result
    }
    fn import_epoll_control(
        &self,
        bytes: &file_input::Bytes,
        a: [u64; 6],
        memory: &impl CpuMemory,
    ) -> (Result<(u32, u64), Errno>, Option<trames_memory::PageFault>) {
        let reader = file_input::Reader::new(memory, bytes);
        let result = Linux::epoll_control_parameters(a, &reader);
        (result, reader.fault())
    }
    fn finish_epoll_control(
        &self,
        a: [u64; 6],
        parameters: Result<(u32, u64), Errno>,
    ) -> Option<Result<u64, Errno>> {
        let (events, data) = match parameters {
            Ok(value) => value,
            Err(error) => return Some(Err(error)),
        };
        let call = match self.descriptors.prepare_epoll_control(
            a[0] as u32,
            a[1] as u32,
            a[2] as u32,
            events,
            data,
        )? {
            Ok(call) => call,
            Err(error) => {
                self.record_fd_control();
                return Some(Err(error));
            }
        };
        match call.attempt() {
            Ok(false) => {
                self.prepare_epoll_control_call(Box::new(call), a);
                None
            }
            result => {
                self.record_fd_control();
                Some(result.map(|_| 0))
            }
        }
    }
    pub fn start_retained_epoll_control(
        &self,
        call: Box<trames_vfs::EpollControl>,
        args: [u64; 6],
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let signal = IoSignal::new(pid, target.clone());
        match call.attempt_wait() {
            Ok(Some(blocked)) => {
                let subscriptions = vec![blocked.subscribe(&signal)];
                self.park_resource_input(
                    file_input::Accepted::EpollControlWait(call),
                    21,
                    args,
                    signal,
                    subscriptions,
                    accepted::Interlock::Admission,
                )
            }
            result => {
                self.record_fd_control();
                IoAttempt::Complete(result.map(|_| 0))
            }
        }
    }
    fn resume_epoll_control(
        &self,
        bytes: file_input::Bytes,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let (result, fault) = self.import_epoll_control(&bytes, args, memory);
        if let Some(fault) = fault {
            return self.park_input(
                file_input::Accepted::EpollControl(bytes),
                fault,
                21,
                args,
                pid,
                target,
            );
        }
        match self.finish_epoll_control(args, result) {
            Some(result) => IoAttempt::Complete(result),
            None => self
                .start_prepared_file(21, args, memory, pid, target)
                .unwrap_or_else(|| {
                    IoAttempt::FileCheckpoint(Self::epoll_control_checkpoint(
                        args,
                        result.expect("only missing provider"),
                    ))
                }),
        }
    }
    pub fn user_identity(&self, number: u32) -> Option<u64> {
        let c = self.resources.as_ref()?.local_credentials();
        let id = [c.uid, c.euid, c.gid, c.egid][(number - 174) as usize];
        Some(c.local_id(number >= 176, id) as u64)
    }
    /// A synchronous worker has no place to retain an admission waiter.
    /// Resident endpoints therefore use the retained path for every control
    /// operation, including listen and shutdown without user buffers.
    pub fn retained_socket_control(number: u32) -> bool {
        if cfg!(target_os = "none") {
            crate::network::control_number(number)
        } else {
            matches!(number, 200 | 202 | 203 | 242)
        }
    }
    pub fn supports_socket_control(&self, number: u32) -> bool {
        (crate::network::control_number(number) || ip_message::number(number))
            && self.resources.is_some()
    }
    pub fn supports_local_message(&self, number: u32, fd: u32) -> bool {
        self.resources.is_some()
            && (matches!(number, 211 | 212 | 243 | 269)
                || matches!(number, 63..=66 | 206 | 207)
                    && self.descriptors.get(fd).is_some_and(|fd| {
                        fd.is_unix() && (matches!(number, 206 | 207) || fd.local_kind() != 1)
                    }))
    }
    pub fn invoke_socket_control(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if self.resources.is_some()
            && (cfg!(target_os = "none") && Self::retained_socket_control(number)
                || memory.async_faults_possible()
                    && matches!(number, 200 | 202..=205 | 208 | 209 | 242))
        {
            return None;
        }
        if self.resources.is_none() {
            // Retain compatibility for explicitly native-only captures. Product
            // workers carry DescriptorFactory and use the full socket ABI below.
            if !matches!(number, 204 | 205 | 208..=210) {
                return None;
            }
            let result = self.network.with_control(a[0] as u32, |control| {
                control
                    .supports_operation(number, a[1] as u32, a[2] as u32)
                    .then(|| crate::network::direct_control(control, number, a, memory))
            })??;
            self.completed.set(self.completed.get() + 1);
            self.socket_completed.set(self.socket_completed.get() + 1);
            return Some(result);
        }
        if !crate::network::control_number(number) {
            return None;
        }
        let factory = self.resources.as_ref()?;
        let socket = match factory.socket_control_operation(a[0] as u32)? {
            Ok(trames_vfs::SocketControlOperation::Network(socket)) => socket,
            Err(error) => return Some(Err(error)),
            Ok(trames_vfs::SocketControlOperation::Unix(socket)) => {
                let result = crate::network::unix::control(factory, &socket, number, a, memory)?;
                self.completed.set(self.completed.get() + 1);
                self.socket_completed.set(self.socket_completed.get() + 1);
                return Some(result);
            }
        };
        // Blocking connect/accept will use the retained event-wait entry.
        if socket.flags() & trames_vfs::O_NONBLOCK == 0
            && (matches!(number, 202 | 242)
                || number == 203 && socket.info().is_some_and(|info| info.kind == 1))
        {
            return None;
        }
        let result = if crate::network::control_changes_source(number, a) {
            socket.with_socket_changes(|| {
                crate::network::control(factory, &socket, number, a, memory)
                    .expect("socket control ABI")
            })
        } else {
            crate::network::control(factory, &socket, number, a, memory)?
        };
        self.completed.set(self.completed.get() + 1);
        self.socket_completed.set(self.socket_completed.get() + 1);
        Some(result)
    }
    pub fn with_paths(mut self, paths: trames_vfs::PathQueries) -> Self {
        self.urings.refresh_context();
        self.paths = Some(paths);
        self
    }
    pub fn supports_path_query(&self, number: u32) -> bool {
        (namespace::supported(number)
            || matches!(number, 27 | 48 | 56 | 61 | 62 | 78..=80 | 291 | 437 | 439))
            && self.paths.is_some()
    }
    pub fn invoke_path(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if memory.async_faults_possible()
            && matches!(number, 27 | 45 | 48 | 56 | 78..=80 | 291 | 437 | 439)
        {
            if self.file_prepared(number, a) {
                return None;
            }
            return self.invoke_path_input(number, a, memory);
        }
        if namespace::supported(number) {
            return self.invoke_namespace(number, a, memory);
        }
        let paths = self.paths.as_ref()?;
        if self.file_prepared(number, a) {
            return None;
        }
        if matches!(number, 61 | 62) {
            let command = if number == 61 {
                trames_vfs::FileCommand::ReadDirectory {
                    count: crate::path_queries::dirent_count(a[2]),
                }
            } else {
                trames_vfs::FileCommand::Seek {
                    offset: a[1] as i64,
                    whence: a[2] as u32,
                }
            };
            if let Some(work) = paths.fuse_file_work(a[0] as u32, command) {
                return match work {
                    Ok(work) => self.prepare_filesystem_work(
                        number,
                        a,
                        work,
                        if number == 61 {
                            FileOutput::Directory(
                                a[1],
                                crate::path_queries::DirentLayout::from_args(a),
                            )
                        } else {
                            FileOutput::None
                        },
                        memory,
                    ),
                    Err(error) => Some(Err(error)),
                };
            }
        }
        if let Some(output) = crate::path_queries::file_output(number, a) {
            return match crate::path_queries::prepare_output(paths, number, a, memory) {
                Some(reply) => self.finish_file_reply(number, a, reply, output, memory),
                None => {
                    self.prepare_filesystem_work(number, a, paths.take_fuse_stat()?, output, memory)
                }
            };
        }
        let result = if matches!(number, 56 | 437) {
            match Linux::import_open(memory, a, number == 437) {
                Ok((path, how)) => match paths.open_with(a[0] as i32, &path, how, &self.files) {
                    Some(Ok(fd)) => {
                        if let Some(open) = paths.pending_fifo_open(fd) {
                            self.prepare_fifo_open(number, a, open);
                            return None;
                        }
                        Ok(u64::from(fd))
                    }
                    Some(Err(error)) => Err(error),
                    None => {
                        return self.prepare_open_work(number, a, paths.take_open_work()?, memory);
                    }
                },
                Err(e) => Err(e),
            }
        } else {
            match crate::path_queries::call(paths, number, a, memory) {
                Some(result) => result,
                None if matches!(number, 48 | 78 | 79 | 80 | 291 | 439) => {
                    return self.prepare_filesystem_work(
                        number,
                        a,
                        paths.take_fuse_stat()?,
                        if matches!(number, 48 | 439) {
                            FileOutput::None
                        } else if number == 78 {
                            FileOutput::Readlink(a[2], a[3] as u32 as u64)
                        } else {
                            FileOutput::FuseStat(number, a)
                        },
                        memory,
                    );
                }
                None => return None,
            }
        };
        self.completed.set(self.completed.get() + 1);
        self.file_completed.set(self.file_completed.get() + 1);
        Some(result)
    }
    pub fn with_lock_context(mut self, context: trames_vfs::RecordLockContext) -> Self {
        self.lock_context = Some(context);
        self
    }
    pub fn with_local_identity(mut self, identity: [u32; 3]) -> Self {
        self.urings.refresh_context();
        self.local_identity = Some(identity);
        if let Some(resources) = self.resources.take() {
            self.resources = Some(resources.with_local_identity(identity));
        }
        self
    }
    pub fn published_file(&self, fd: u32) -> bool {
        self.files.published(fd)
    }
    pub fn with_files(mut self, files: trames_vfs::DirectFiles) -> Self {
        self.urings.refresh_context();
        self.files = files;
        self
    }
    pub fn with_membership(mut self, files: trames_vfs::SharedFiles) -> Self {
        self.membership = Some(files);
        self
    }
    /// Shared operations use actual membership. Retained calls/mappings own
    /// their original OFDs; excluded owner controls checkpoint before effects.
    pub fn invoke_membership(&self, number: u32, args: [u64; 6]) -> Option<Result<u64, Errno>> {
        let files = self.membership.as_ref()?;
        let result = match number {
            436 if args[2] as u32 & 2 == 0 => Some(
                files
                    .close_range(
                        args[0] as u32,
                        args[1] as u32,
                        args[2] as u32,
                        self.lock_context.as_ref()?.owner,
                    )
                    .map(|()| 0),
            ),
            23 => files.duplicate(args[0] as u32, 0, false),
            24 => files.duplicate_to(
                args[0] as u32,
                args[1] as u32,
                args[2] as u32,
                self.lock_context.as_ref()?.owner,
            ),
            57 => self.close_membership(args).map(|r| r.map(|_| 0)),
            25 if matches!(args[1], 0 | 1030) => {
                if args[2] >= files.descriptor_limit() as u64 {
                    return files.lookup(args[0] as u32).map(|r| r.and(Err(Errno(22))));
                }
                files.duplicate(args[0] as u32, args[2] as u32, args[1] == 1030)
            }
            _ => return None,
        }?;
        self.record_fd_control();
        Some(result.map(u64::from))
    }
    pub fn with_terminal_task(mut self, task: Option<Arc<dyn trames_vfs::TerminalTask>>) -> Self {
        self.terminal_task = task;
        self
    }
    pub fn with_terminal(mut self, access: trames_vfs::TerminalAccess) -> Self {
        self.terminal = Some(access);
        self
    }
    pub fn with_kernel_log(mut self, log: trames_vfs::KernelLogAccess) -> Self {
        self.kernel_log = Some(log);
        self
    }
    pub fn socket_descriptor(&self, fd: u32) -> bool {
        self.network.is_socket(fd)
    }
    pub fn with_network(mut self, network: trames_vfs::DirectNetwork) -> Self {
        self.network = network;
        self
    }
    pub fn with_file_executor(mut self, disk: Arc<dyn FileExecutor>) -> Self {
        self.urings.refresh_context();
        self.file_executor = Some(disk);
        self
    }
    pub fn with_file_layouts(mut self, layouts: Arc<crate::FileLayouts>) -> Self {
        self.urings.refresh_context();
        self.file_layouts = Some(layouts);
        self
    }
    pub fn sync_executor(&self) -> Option<Arc<dyn trames_memory::SyncExecutor>> {
        self.file_layouts
            .as_ref()
            .map(crate::FileLayouts::sync_executor)
    }
    pub fn with_urings(mut self, mut snapshot: UringSnapshot) -> Self {
        // Builder services and task readers belong to future acceptance, not
        // the compatibility capture's service-less initial execution context.
        snapshot.refresh_context();
        if let Some(reader) = &self.signal_reader {
            if let Some(descriptors) = snapshot.descriptors.take() {
                snapshot.descriptors = Some(descriptors.with_signal_reader(Some(reader.clone())));
            }
            snapshot.refresh_context();
        }
        if let Some(descriptors) = &snapshot.descriptors {
            self.descriptors = descriptors.clone();
        }
        self.urings = snapshot;
        self
    }
    pub fn uring_completed(&self) -> u64 {
        self.urings.completed()
    }
    pub fn file_completed(&self) -> u64 {
        self.file_completed.get()
    }
    pub fn socket_completed(&self) -> u64 {
        self.socket_completed.get()
    }
    pub fn timer_completed(&self) -> u64 {
        self.timer_completed.get()
    }
    pub fn poll_completed(&self) -> u64 {
        self.poll_completed.get()
    }
    pub fn fd_control_completed(&self) -> u64 {
        self.fd_control_completed.get()
    }
    pub fn record_fd_control(&self) {
        self.fd_control_completed
            .set(self.fd_control_completed.get() + 1);
    }
    pub fn invoke_fcntl(&self, args: [u64; 6]) -> Option<Result<u64, Errno>> {
        let value = crate::fcntl::short(self.resources.as_ref()?, args)?;
        self.record_fd_control();
        Some(value)
    }
    pub fn with_vdso_clock(mut self, clock: Option<alloc::sync::Arc<crate::vdso::Clock>>) -> Self {
        self.vdso_clock = clock;
        self
    }
    pub fn monotonic(&self) -> &trames_shared::monotonic::Monotonic {
        self.descriptors.monotonic()
    }
    pub fn with_boot_clock(mut self, clock: trames_shared::boottime::Boottime) -> Self {
        self.boot_clock = Some(clock);
        self
    }
    pub fn boot_clock(&self) -> Option<trames_shared::boottime::Boottime> {
        self.boot_clock
    }
    pub fn with_clock(mut self, started: Instant) -> Self {
        self.started = Some(started);
        self.urings.clock = Some(started);
        self
    }
    /// File operations use their original resource authority. Blocking native
    /// work and genuine mapping-layout changes retain the accepted operation.
    pub fn invoke_file(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if number == 21 {
            return self.invoke_epoll_control(number, a, memory);
        }
        // Legacy dispatch defers blocking flock before effects. In particular,
        // a failed conversion may already have released the old lock: it must
        // not be attempted speculatively and then replayed on fallback.
        if number == 32 && (a[1] as u32 & 4 != 0 || a[1] as u32 == 8) {
            let result = self
                .flock_request(a[0] as u32, a[1] as u32)?
                .and_then(|r| r.try_lock())
                .map(|()| 0);
            self.record_fd_control();
            return Some(result);
        }
        if number == 25 && matches!(a[1], 5 | 6 | 36 | 37) {
            return self.invoke_record_lock(a, memory);
        }
        self.invoke_file_io(number, a, memory)
    }
    pub fn supports(&self, number: u32, fd: u32) -> bool {
        // Classify the ABI before resolving an FD. Creation, pathname, clock
        // and other non-I/O calls must not look up argument zero as a number.
        if !matches!(number,22|28|29|62..=70|86|87|206|207|210..=212|243|269|441) {
            return false;
        }
        if self.network.get(fd).is_some() {
            return matches!(number, 63..=66);
        }
        if let Some(fd) = self.descriptors.get(fd) {
            if Self::supports_fd(number, &fd) || matches!(number, 63..=66) && fd.is_netlink() {
                return true;
            }
        }
        matches!(number, 63..=66) && self.raw_ip_socket(fd).is_some()
    }
    fn supports_fd(number: u32, fd: &trames_vfs::DirectFd) -> bool {
        if matches!(number, 63..=70) && fd.host_console() {
            return false;
        }
        if number == 62 {
            fd.is_kmsg() || fd.positioned_bytes()
        } else if matches!(number, 67..=70) {
            fd.positioned_bytes() || fd.is_inotify() || fd.is_pty()
        } else if matches!(number, 22 | 441) {
            fd.is_epoll()
        } else if matches!(number, 86 | 87) {
            fd.timer().is_some()
        } else if number == 28 {
            fd.is_inotify()
        } else if matches!(number, 206 | 207 | 210..=212 | 243 | 269) {
            fd.is_unix()
        } else if number == 29 {
            fd.has_readable_bytes() || fd.is_entropy_device()
        } else {
            matches!(number, 63..=66) && !fd.is_epoll() && !fd.is_poll_only()
        }
    }
    fn supports_fd_call(number: u32, args: [u64; 6], fd: &trames_vfs::DirectFd) -> bool {
        if number == 29
            && args[1] as u32 == trames_vfs::timerfd::TFD_IOC_SET_TICKS
            && fd.timer().is_some()
        {
            return true;
        }
        if number == 29 && Self::terminal_probe(args, fd).is_some() {
            return true;
        }
        Self::supports_fd(number, fd)
            && (number != 29
                || fd.is_entropy_device()
                    && !trames_vfs::DescriptorControl::status_ioctl_request(args[1] as u32)
                || (args[1] as u32 == 0x541b || args[1] as u32 == 0x5411 && fd.is_unix())
                || fd.is_pty()
                    && !trames_vfs::DescriptorControl::status_ioctl_request(args[1] as u32)
                || fd.pty_endpoint().is_some()
                    && (crate::pty_control_request(args[1] as u32) || args[1] as u32 == 0x5441))
    }
    fn invoke_control(
        &self,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if matches!(number, 86 | 87) {
            return self.invoke_timer_control(number, args, memory);
        }
        if let Some(paths) = self.paths.as_ref().filter(|_| number == 28) {
            let result = paths.fd_control(args[0] as u32, |vfs, alias| {
                vfs.inotify_remove(alias, args[1] as i32).map(|()| 0)
            })?;
            self.completed.set(self.completed.get() + 1);
            self.record_fd_control();
            return Some(result);
        }
        // Acceptance, type validation, execution and accounting use one OFD.
        // Another CLONE_FILES task may close or replace its numeric slot.
        let fd = self.descriptors.get(args[0] as u32)?;
        let result = if number == 28 && !fd.is_inotify() {
            Err(Errno(22))
        } else {
            self.transfer_fd(&fd, number, args, memory)?
        };
        self.completed.set(self.completed.get() + 1);
        if number == 28 {
            self.record_fd_control();
        }
        if fd.timer().is_some() {
            self.timer_completed.set(self.timer_completed.get() + 1);
        }
        Some(result)
    }
    pub fn swap_disk_cache(&self, cache: &mut trames_vfs::DiskReadCache) {
        core::mem::swap(&mut *self.disk_cache.borrow_mut(), cache);
    }
    pub fn retire_sem_undo(&self, pid: u32) {
        if let Some(resources) = &self.resources {
            resources.retire_sem_undo(pid);
        }
    }
    pub fn completed(&self) -> u64 {
        self.completed.get() + self.urings.completed()
    }
    /// Move the persistent worker's bounded byte buffer into/out of a dispatch.
    /// No borrow or partially executed operation survives this ownership swap.
    pub fn swap_scratch(&self, buffer: &mut Vec<u8>) {
        core::mem::swap(&mut *self.scratch.borrow_mut(), buffer);
    }
    pub fn supports_call(&self, number: u32, args: [u64; 6]) -> bool {
        if number == 29
            && args[1] as u32 == trames_vfs::timerfd::TFD_IOC_SET_TICKS
            && self
                .descriptors
                .get(args[0] as u32)
                .is_some_and(|fd| fd.timer().is_some())
        {
            return true;
        }
        if self.supports_binder(number, args) {
            return true;
        }
        if matches!(number, 182 | 183 | 185..=195) {
            return self.resources.is_some();
        }
        if matches!(number, 28 | 86 | 87) && self.paths.is_some() {
            return true;
        }
        if matches!(number, 22 | 441) && self.descriptors.has_membership() {
            return true;
        }
        if crate::file_advice::entry(number) {
            return self.paths.is_some();
        }
        if number == 227 {
            return self.file_layouts.is_some();
        }
        if number == 29
            && self
                .descriptors
                .get(args[0] as u32)
                .is_some_and(|fd| Self::terminal_probe(args, &fd).is_some())
        {
            return true;
        }
        if Self::aio_call(number) {
            return self.aio.is_some();
        }
        if self.file_prepared(number, args) {
            return true;
        }
        if number == 116 {
            return self.kernel_log.is_some();
        }
        if number == 32 {
            return self.resources.is_some() || self.files.get(args[0] as u32).is_some();
        }
        if number == 25 && matches!(args[1], 5..=7 | 36..=38) {
            return self
                .lock_context
                .as_ref()
                .is_some_and(trames_vfs::RecordLockContext::supports_waits)
                && (self.resources.is_some() || self.files.get(args[0] as u32).is_some());
        }
        if number == 426 {
            return self.urings.available();
        }
        if number == 427 {
            return self.urings.supports_register(args);
        }
        if matches!(number, 72 | 73) {
            return true;
        }
        self.supports(number, args[0] as u32)
            && (number != 29
                || self.descriptors.get(args[0] as u32).is_some_and(|fd| {
                    fd.is_entropy_device()
                        && !trames_vfs::DescriptorControl::status_ioctl_request(args[1] as u32)
                })
                || args[1] as u32 == 0x541b
                || args[1] as u32 == 0x5411
                    && self
                        .descriptors
                        .get(args[0] as u32)
                        .is_some_and(|fd| fd.is_unix())
                || self
                    .descriptors
                    .get(args[0] as u32)
                    .is_some_and(|fd| fd.is_pty())
                    && (self.terminal_task.is_some()
                        && !trames_vfs::DescriptorControl::status_ioctl_request(args[1] as u32)
                        || matches!(args[1] as u32, 0x5401 | 0x5413 | 0x802c542a)
                        || crate::pty_control_request(args[1] as u32)
                        || args[1] as u32 == 0x5441 && self.resources.is_some()))
    }
    fn terminal_probe(args: [u64; 6], fd: &trames_vfs::DirectFd) -> Option<Errno> {
        (args[1] as u32 != 0x541b && crate::terminal_query_request(args[1] as u32))
            .then(|| fd.terminal_query_error())
            .flatten()
    }
    fn transfer(
        &self,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if number == 116 {
            return Some(crate::syslog(self.kernel_log.as_ref()?, args, memory));
        }
        let fd = self.descriptors.get(args[0] as u32)?;
        self.transfer_fd(&fd, number, args, memory)
    }
    fn transfer_tcp(
        &self,
        fd: &trames_vfs::DirectTcpFd,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64, Errno> {
        let read = |count| {
            if !trames_vfs::fd_can_read(fd.flags) {
                return Err(Errno(9));
            }
            fd.tcp.recv(count, 0).map_err(|e| Errno(e.0))
        };
        let write = |bytes: &[u8]| {
            if !trames_vfs::fd_can_write(fd.flags) {
                return Err(Errno(9));
            }
            fd.tcp
                .send(bytes, 0)
                .map(|n| n as u64)
                .map_err(|e| Errno(e.0))
        };
        match number {
            63 => Linux::read_transport(args, memory, read),
            64 => Linux::write_transport(args, memory, &mut self.scratch.borrow_mut(), write),
            65 => Linux::readv_transport_mode(args, memory, false, read),
            66 => Linux::writev_transport_mode(
                args,
                memory,
                &mut self.scratch.borrow_mut(),
                false,
                write,
            ),
            _ => unreachable!("native TCP byte call"),
        }
    }
    /// The original task owns signal routing. A resource error is final and
    /// never replays through a joined syscall merely to publish SIGPIPE.
    fn pipe_signal(
        &self,
        number: u32,
        args: [u64; 6],
        result: Result<u64, Errno>,
    ) -> Result<u64, Errno> {
        self.signal_pipe_for(number, args, result, || false)
    }
    fn signal_pipe_for(
        &self,
        number: u32,
        args: [u64; 6],
        result: Result<u64, Errno>,
        packet_unix: impl FnOnce() -> bool,
    ) -> Result<u64, Errno> {
        if result == Err(Errno(32))
            && trames_net::SocketCall::new(number, &args).signals_pipe_for(packet_unix())
        {
            if let Some(task) = &self.task_signal {
                task.raise(13);
            }
        }
        result
    }
    fn byte_pipe_signal(
        &self,
        fd: &trames_vfs::DirectFd,
        number: u32,
        args: [u64; 6],
        result: Result<u64, Errno>,
    ) -> Result<u64, Errno> {
        self.signal_pipe_for(number, args, result, || matches!(fd.local_kind(), 2 | 5))
    }
    fn complete_tcp(&self, result: Result<u64, Errno>) -> IoAttempt {
        self.completed.set(self.completed.get() + 1);
        self.socket_completed.set(self.socket_completed.get() + 1);
        IoAttempt::Complete(result)
    }
    #[allow(clippy::too_many_arguments)]
    fn start_tcp(
        &self,
        original: &mut Option<trames_vfs::DirectTcpFd>,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
        saved_deadline: Option<Instant>,
    ) -> IoAttempt {
        let fd = original.as_ref().expect("accepted TCP file");
        match self.transfer_tcp(fd, number, args, memory) {
            Err(Errno(11)) if !fd.nonblocking() => {}
            result => return self.complete_tcp(self.pipe_signal(number, args, result)),
        }
        let deadline = saved_deadline.or_else(|| {
            fd.timeouts[usize::from(matches!(number, 63 | 65))]
                .and_then(|d| Instant::now().checked_add(d))
        });
        let signal = IoSignal::new(pid, target.clone());
        let subscription = match subscribe_tcp(&signal, &fd.tcp, matches!(number, 64 | 66)) {
            Ok(Some(subscription)) => subscription,
            Ok(None) => return IoAttempt::Checkpoint,
            Err(error) => {
                return match self.transfer_tcp(fd, number, args, memory) {
                    Err(Errno(11)) => IoAttempt::HostError(error),
                    result => self.complete_tcp(self.pipe_signal(number, args, result)),
                };
            }
        };
        self.try_armed(
            Parked {
                tcp_interest: Some(subscription),
                ..Parked::new(
                    IoCall::new(
                        number,
                        args,
                        deadline,
                        original
                            .take()
                            .map_or(IoRequest::None, IoRequest::NativeTcp),
                    ),
                    signal,
                    Vec::new(),
                )
            },
            memory,
        )
    }
    fn transfer_fd(
        &self,
        fd: &trames_vfs::DirectFd,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        self.terminal_stop.set(false);
        if !Self::supports_fd_call(number, args, fd) {
            return None;
        }
        if matches!(number, 63 | 65 | 67 | 69) {
            if let Some(position) = fd.read_zero_device(self.signal_reader.as_ref()) {
                let copy = file::FileCopyout::zeroes(number, args, position, memory);
                return self.finish_file_copyout(number, args, copy, memory);
            }
        }
        if matches!(number, 67..=70) && fd.is_pty() {
            return Some(Err(
                fd.positioned_terminal_error(number == 68 || number == 70, args[3])
            ));
        }
        if number == 86 {
            if let Some(timer) = fd.timer() {
                if matches!(timer.clock, 8 | 9) {
                    let credentials = self.resources.as_ref()?.local_credentials();
                    if let Err(error) = trames_vfs::TimerFd::check_alarm(timer.clock, credentials) {
                        return Some(Err(error));
                    }
                }
            }
        }
        if number == 29 {
            if let Err(error) = fd.check_device_ioctl(args[1] as u32) {
                return Some(Err(error));
            }
            if let Some(error) = Self::terminal_probe(args, fd) {
                return Some(Err(error));
            }
        }
        if let (Some(task), Some(end)) = (&self.terminal_task, fd.pty_endpoint()) {
            if !end.pair.has_signal_route() {
                end.pair.bind_signal_route(task.clone());
            }
        }
        if number == 29 && args[1] as u32 == trames_vfs::timerfd::TFD_IOC_SET_TICKS {
            if let Some(timer) = fd.timer() {
                return Some(crate::timer::restore_ticks(timer, args[2], memory));
            }
        }
        if number == 29 && fd.is_entropy_device() {
            // This kernel has no guest entropy pool/credit/reseed controls.
            // Preserve the existing ENOTTY without reading the unused pointer
            // or loaning this original OFD to the coordinator. FIONBIO/FIOASYNC
            // remain with their shared flag/subscription implementations.
            return fd.entropy_control();
        }
        // Addressed packet calls bind their target/input once at the retained
        // entry, before any queue effect, rather than probing then re-resolving.
        if fd.is_unix()
            && (fd.local_kind() != 1 && matches!(number, 63..=66)
                || matches!(number, 206 | 207) && self.resources.is_some())
            || fd.is_addressed_datagram() && matches!(number, 211 | 212)
            || matches!(number, 243 | 269)
        {
            return None;
        }
        if matches!(number, 211 | 212) && self.resources.is_some() {
            return self.local_message(fd, number, args, memory);
        }
        if number == 29 && args[1] as u32 == 0x5441 {
            let factory = self.resources.as_ref()?;
            let end = fd.pty_endpoint()?;
            let flags = args[2] as u32;
            return Some(
                match &self.paths {
                    Some(paths) => paths.open_pty_peer(end, flags),
                    None => factory.open_pty_peer(end, flags),
                }
                .map(u64::from),
            );
        }
        let deferred = Cell::new(false);
        let flags = socket_flags(number, args);
        let read = |count| {
            let result = if fd.is_pty() {
                if let Some(task) = &self.terminal_task {
                    Some(match fd.terminal_read_live(count, task.as_ref()) {
                        trames_vfs::TerminalIo::Complete(result) => result,
                        trames_vfs::TerminalIo::Stopped => {
                            self.terminal_stop.set(true);
                            Err(Errno(11))
                        }
                    })
                } else {
                    fd.terminal_read(count, self.terminal)
                }
            } else if matches!(number, 207 | 212) {
                fd.recv(count, flags | if fd.nonblocking() { 0x40 } else { 0 })
            } else {
                fd.read_attempt(count)
            };
            result.unwrap_or_else(|| {
                deferred.set(true);
                Err(Errno(11))
            })
        };
        let write = |bytes: &[u8]| {
            let result = if fd.is_pty() {
                if let Some(task) = &self.terminal_task {
                    Some(match fd.terminal_write_live(bytes, task.as_ref()) {
                        trames_vfs::TerminalIo::Complete(result) => result,
                        trames_vfs::TerminalIo::Stopped => {
                            self.terminal_stop.set(true);
                            Err(Errno(11))
                        }
                    })
                } else {
                    fd.terminal_write(bytes, self.terminal)
                }
            } else if fd.is_unix() {
                Some(fd.send_credentials(
                    bytes,
                    if matches!(number, 206 | 211) {
                        flags
                    } else {
                        0
                    },
                    self.local_identity,
                ))
            } else {
                Some(fd.write(bytes))
            };
            result
                .unwrap_or_else(|| {
                    deferred.set(true);
                    Err(Errno(11))
                })
                .map(|n| n as u64)
        };
        let result = match number {
            62 => fd.byte_seek(args[1] as i64, args[2] as u32),
            28 => fd.inotify_remove(args[1] as i32),
            86 | 87 => crate::timer::timerfd_control_with_boot(
                fd.timer().expect("timerfd resource"),
                number,
                args,
                memory,
                self.started.unwrap_or_else(Instant::now),
                self.boot_clock,
            ),
            29 => (|| {
                if crate::pty_control_request(args[1] as u32) {
                    return crate::pty_control(
                        fd.pty_endpoint().expect("accepted PTY endpoint"),
                        args[1] as u32,
                        args[2],
                        memory,
                    );
                }
                if let (Some(task), Some(end)) = (&self.terminal_task, fd.pty_endpoint()) {
                    return match crate::pty::terminal_control(
                        end,
                        args[1] as u32,
                        args[2],
                        u32::from(fd.check_read_access().is_err()),
                        task.as_ref(),
                        memory,
                    ) {
                        trames_vfs::TerminalIo::Complete(result) => result,
                        trames_vfs::TerminalIo::Stopped => {
                            self.terminal_stop.set(true);
                            Err(Errno(11))
                        }
                    };
                }
                if args[1] as u32 == 0x5411 && fd.is_unix() {
                    Linux::check(memory, args[2], 4, Access::Write)?;
                    memory
                        .write_array(
                            args[2],
                            (fd.local_outgoing_bytes().expect("Unix OFD") as u32).to_le_bytes(),
                        )
                        .map_err(|_| Errno(14))?;
                    return Ok(0);
                }
                if args[1] as u32 != 0x541b {
                    let Some(snapshot) = fd.terminal_snapshot(args[1] as u32) else {
                        deferred.set(true);
                        return Err(Errno(11));
                    };
                    let bytes = snapshot.bytes();
                    Linux::check(memory, args[2], bytes.len(), Access::Write)?;
                    memory.write(args[2], bytes).map_err(|_| Errno(14))?;
                    return Ok(0);
                }
                Linux::check(memory, args[2], 4, Access::Write)?;
                memory
                    .write_array(
                        args[2],
                        (fd.readable_bytes().min(i32::MAX as usize) as i32).to_le_bytes(),
                    )
                    .map_err(|_| Errno(14))?;
                Ok(0)
            })(),
            67 => Linux::read_transport(args, memory, |count| fd.device_pread(count, args[3])),
            68 => Linux::write_transport(args, memory, &mut self.scratch.borrow_mut(), |bytes| {
                fd.device_pwrite(bytes, args[3]).map(|n| n as u64)
            }),
            69 | 70 => (|| {
                let (parts, total) = Linux::positioned_vector_parts(memory, args, number == 70)?;
                if number == 70 {
                    let mut scratch = self.scratch.borrow_mut();
                    Linux::gather_parts(memory, &parts, total, &mut scratch)?;
                    fd.device_pwrite(&scratch, args[3]).map(|n| n as u64)
                } else {
                    let bytes = fd.device_pread(total, args[3])?;
                    Linux::scatter(memory, &parts, &bytes)?;
                    Ok(bytes.len() as u64)
                }
            })(),
            63 => Linux::read_transport(args, memory, read),
            64 => Linux::write_transport(args, memory, &mut self.scratch.borrow_mut(), |bytes| {
                write(bytes)
            }),
            65 => Linux::readv_transport_mode(args, memory, fd.readv_records(), read),
            66 => Linux::writev_transport_mode(
                args,
                memory,
                &mut self.scratch.borrow_mut(),
                fd.is_eventfd(),
                write,
            ),
            206 if args[4] != 0 => Err(Errno(
                if fd
                    .local_operation()
                    .is_some_and(|socket| socket.connected())
                {
                    106
                } else {
                    95
                },
            )),
            206 => crate::network::local::send(args, memory, &mut self.scratch.borrow_mut(), write),
            207 => crate::network::local::recv(
                args,
                memory,
                || {
                    fd.local_operation()
                        .map_or_else(Vec::new, |socket| socket.peer_address())
                },
                read,
            ),
            210 => fd.shutdown(args[1] as u32).map(|()| 0),
            211 | 212 => crate::network::local::message(
                number,
                args,
                memory,
                &mut self.scratch.borrow_mut(),
                || {
                    fd.local_operation()
                        .map_or_else(Vec::new, |socket| socket.peer_address())
                },
                read,
                write,
            )?,
            _ => unreachable!(),
        };
        if deferred.get() {
            None
        } else {
            Some(result)
        }
    }
    fn nonblocking(&self, number: u32, args: [u64; 6]) -> bool {
        if number == 116 {
            return false;
        }
        if let Some(fd) = self.network.get(args[0] as u32) {
            return fd.nonblocking();
        }
        self.descriptors.get(args[0] as u32).unwrap().nonblocking()
            || socket_flags(number, args) & 0x40 != 0
    }
    fn complete(&self, number: u32, args: [u64; 6], result: Result<u64, Errno>) -> IoAttempt {
        self.completed.set(self.completed.get() + 1);
        if matches!(number, 25 | 28 | 32) {
            self.record_fd_control();
        }
        if matches!(number, 25 | 32 | 116 | 182 | 183 | 185..=195) {
            return IoAttempt::Complete(result);
        }
        if crate::event_wait(number) {
            self.poll_completed.set(self.poll_completed.get() + 1);
            return IoAttempt::Complete(result);
        }
        let fd = self.descriptors.get(args[0] as u32);
        if fd.as_ref().is_some_and(|fd| fd.timer().is_some()) {
            self.timer_completed.set(self.timer_completed.get() + 1);
        }
        if fd.as_ref().is_some_and(|fd| fd.is_unix()) || self.network.get(args[0] as u32).is_some()
        {
            self.socket_completed.set(self.socket_completed.get() + 1);
        }
        IoAttempt::Complete(result)
    }
    fn complete_byte(&self, file: &RetainedByte, result: Result<u64, Errno>) -> IoAttempt {
        // Accepted shared byte calls already own their complete authority.
        // Accounting must not re-resolve the numeric FD after close/reuse.
        self.completed.set(self.completed.get() + 1);
        if file.fd.is_unix() {
            self.socket_completed.set(self.socket_completed.get() + 1);
        }
        if file.fd.timer().is_some() {
            self.timer_completed.set(self.timer_completed.get() + 1);
        }
        IoAttempt::Complete(result)
    }
    fn complete_pending(
        &self,
        pending: &Parked,
        result: Result<u64, Errno>,
        memory: &mut impl CpuMemory,
    ) -> IoAttempt {
        let result = if result == Err(Errno(11)) {
            pending
                .held
                .byte()
                .and_then(|file| file.interrupted(memory))
                .unwrap_or(result)
        } else {
            result
        };
        let result = if let Some(wait) = pending.call.held.poll() {
            wait.finish(memory, result)
        } else {
            result
        };
        if let Some((wait, fault)) = pending
            .call
            .held
            .poll()
            .and_then(|wait| Some((wait, wait.take_fault()?)))
        {
            return self.park_event_page(
                wait.clone(),
                fault,
                pending.signal.pid,
                pending.signal.wake_target(),
            );
        }
        if let Some(file) = pending.held.byte() {
            if let Some(fault) = file.take_input_fault() {
                return self.park_byte_page(
                    file.clone(),
                    fault,
                    pending.number,
                    pending.args,
                    pending.signal.pid,
                    pending.signal.wake_target(),
                );
            }
        }
        if pending.call.held.native_tcp().is_some() {
            self.complete_tcp(result)
        } else if let Some(file) = pending.held.byte() {
            self.complete_byte(file, result)
        } else {
            self.complete(pending.number, pending.args, result)
        }
    }
    /// Subscribe before the deciding resource check. No notification can be lost
    /// between an EAGAIN result and publishing the parked task to its run queue.
    pub fn start(
        &self,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
        saved_deadline: Option<Instant>,
    ) -> Option<IoAttempt> {
        if number == 21 {
            return self.start_file_call(number, args, memory, pid, target);
        }
        if matches!(number, 194 | 195) {
            let result = crate::shm::control(self.resources.as_ref()?, number, args, memory, pid);
            return Some(self.complete(number, args, result));
        }
        if matches!(number, 182 | 183 | 185..=193) {
            return self.start_message(number, args, memory, pid, target);
        }
        if let Err(e) = self.bind_host_protocol(target) {
            return Some(IoAttempt::HostError(e));
        }
        if crate::file_advice::entry(number) {
            return self
                .invoke_file_io(number, args, memory)
                .map(IoAttempt::Complete);
        }
        if number == 227 {
            return self.start_memory_sync(args, memory, pid, target);
        }
        if self.file_prepared(number, args) {
            return self.start_prepared_file(number, args, memory, pid, target);
        }
        if number == 29 && (memory.async_faults_possible() || self.retained_ioctl(args)) {
            if let Some(attempt) = self.start_ioctl_control(args, memory, pid, target) {
                return Some(attempt);
            }
        }
        if number == 29 {
            if let Some(attempt) = self.start_binder(args, memory, pid, target) {
                return Some(attempt);
            }
        }
        if number == 29 {
            if !crate::pty::terminal_job_request(args[1] as u32) {
                if let Some(result) = self.invoke_control(number, args, memory) {
                    return Some(IoAttempt::Complete(result));
                }
            }
            if let Some(result) = self.invoke_other_ioctl(args, memory) {
                return Some(IoAttempt::Complete(result));
            }
        }
        if Self::aio_call(number) {
            return self.start_aio(number, args, memory, pid, target, saved_deadline);
        }
        if matches!(number, 206 | 207 | 211 | 212 | 243 | 269) && self.resources.is_some() {
            if let Some(attempt) = self.start_local_message(number, args, memory, pid, target) {
                return Some(attempt);
            }
        }
        if matches!(number, 63..=66) && !memory.async_faults_possible() {
            if let Some(fd) = self.network.get(args[0] as u32) {
                return Some(self.start_tcp(
                    &mut Some(fd),
                    number,
                    args,
                    memory,
                    pid,
                    target,
                    saved_deadline,
                ));
            }
        }
        if let Some(file) = self.retain_byte(number, args) {
            return Some(match file {
                Ok(file) => self.start_retained_byte(file, number, args, memory, pid, target),
                Err(error) => self.complete(number, args, Err(error)),
            });
        }
        if let Some(attempt) = self.start_raw_ip(number, args, memory, pid, target) {
            return Some(attempt);
        }
        if matches!(number, 28 | 86 | 87) {
            let value = self.invoke_control(number, args, memory);
            return value
                .map(IoAttempt::Complete)
                .or_else(|| self.start_prepared_file(number, args, memory, pid, target));
        }
        if number == 32 {
            let request = match self.flock_request(args[0] as u32, args[1] as u32)? {
                Ok(request) => request,
                Err(error) => return Some(self.complete(number, args, Err(error))),
            };
            return Some(self.start_flock(request, args, memory, pid, target));
        }
        if number == 25 && matches!(args[1], 5..=7 | 36..=38) {
            return self.start_record_lock(args, memory, pid, target);
        }
        if number == 427 {
            return self.urings.register(args, memory, pid, self, target);
        }
        if number == 426 {
            self.urings.ensure_context(
                self.paths.as_ref(),
                self.resources.as_ref(),
                &self.files,
                self.file_executor.as_ref(),
                self.file_layouts.as_ref(),
                self.task_signal.as_ref(),
            );
            let attempt = self
                .urings
                .start_with_source(args, memory, pid, self, target)?;
            return Some(attempt);
        }
        if !self.supports_call(number, args) {
            return None;
        }
        if crate::event_wait(number) {
            if number == 73 && args[3] == 0 && args[1] as u32 <= crate::poll::SHORT_FDS as u32 {
                if let Some(result) = self.short_poll(args, saved_deadline, memory, pid, target) {
                    return Some(result);
                }
            }
            if memory.async_faults_possible() || WaitInput::masked(number, args) {
                return Some(
                    Box::new(WaitInput::new(number, args, saved_deadline))
                        .resume(self, memory, pid, target),
                );
            }
            return Some(
                match crate::RetainedWait::prepare_worker(
                    &self.descriptors,
                    memory,
                    number,
                    args,
                    saved_deadline,
                ) {
                    Some(Ok(wait)) => self.start_event_wait(wait, memory, pid, target),
                    Some(Err(error)) => self.complete(number, args, Err(error)),
                    None => IoAttempt::Checkpoint,
                },
            );
        }
        let deadline = {
            let Some(result) = self.transfer(number, args, memory) else {
                return Some(IoAttempt::Checkpoint);
            };
            match result {
                Err(Errno(11)) if !self.nonblocking(number, args) => {}
                result => {
                    return Some(self.complete(
                        number,
                        args,
                        self.pipe_signal(number, args, result),
                    ));
                }
            }
            if number == 116 {
                None
            } else {
                saved_deadline.or_else(|| {
                    self.network
                        .get(args[0] as u32)
                        .and_then(|fd| fd.timeouts[usize::from(matches!(number, 63 | 65))])
                        .and_then(|d| Instant::now().checked_add(d))
                })
            }
        };
        let signal = IoSignal::new(pid, target.clone());
        let mut tcp_interest = None;
        let mut native_tcp = None;
        let subscriptions = if number == 116 {
            vec![self.kernel_log.as_ref().unwrap().subscribe(&signal)]
        } else if let Some(fd) = self
            .network
            .get(args[0] as u32)
            .filter(|_| matches!(number, 63..=66))
        {
            let subscription = match subscribe_tcp(&signal, &fd.tcp, matches!(number, 64 | 66)) {
                Ok(Some(subscription)) => subscription,
                Ok(None) => return Some(IoAttempt::Checkpoint),
                Err(error) => {
                    return Some(match self.transfer_tcp(&fd, number, args, memory) {
                        Err(Errno(11)) => IoAttempt::HostError(error),
                        result => self.complete_tcp(self.pipe_signal(number, args, result)),
                    });
                }
            };
            tcp_interest = Some(subscription);
            native_tcp = Some(fd);
            Vec::new()
        } else {
            self.descriptors
                .get(args[0] as u32)
                .unwrap()
                .subscribe(&signal)
        };
        Some(self.try_armed(
            Parked {
                tcp_interest,
                ..Parked::new(
                    IoCall::new(
                        number,
                        args,
                        deadline,
                        native_tcp.map_or(IoRequest::None, IoRequest::NativeTcp),
                    ),
                    signal,
                    subscriptions,
                )
            },
            memory,
        ))
    }
    fn retain_byte(&self, number: u32, args: [u64; 6]) -> Option<Result<RetainedByte, Errno>> {
        if !matches!(number, 29 | 63..=70 | 206 | 207 | 286 | 287) {
            return None;
        }
        if number == 29
            && (self.terminal_task.is_none() || !crate::pty::terminal_job_request(args[1] as u32))
        {
            return None;
        }
        if matches!(number, 286 | 287) {
            if let Err(error) = crate::file_calls::vector_flags(args[5]) {
                return Some(Err(error));
            }
            if args[3] != u64::MAX || number == 287 && args[5] & 6 != 0 && self.paths.is_none() {
                return None;
            }
        }
        let file = match self.membership.as_ref()?.lookup(args[0] as u32)? {
            Ok(file) => file,
            Err(error) => return Some(Err(error)),
        };
        self.retain_byte_file(number, args, file)
    }
    fn retain_byte_file(
        &self,
        number: u32,
        args: [u64; 6],
        file: trames_vfs::SharedFd,
    ) -> Option<Result<RetainedByte, Errno>> {
        if matches!(number, 63..=70 | 286 | 287) && file.file_target().is_some() {
            return None;
        }
        if matches!(number, 286 | 287) {
            if file.file_target().is_some() {
                return None;
            }
            if let Some((fd, tcp)) = self.descriptors.tcp_file(file.clone()) {
                return Some(Ok(RetainedByte {
                    fd,
                    operation: ByteOperation::Tcp(Arc::new(tcp)),
                }));
            }
        }
        let fd = self.descriptors.byte_file(file)?;
        if number == 29 && (!fd.is_pty() || !Self::supports_fd_call(number, args, &fd)) {
            return None;
        }
        if fd.host_console() || matches!(number, 206 | 207) && !fd.is_unix() {
            return None;
        }
        if matches!(number, 67..=70) && !Self::supports_fd(number, &fd) {
            return None;
        }
        Some(Ok(RetainedByte {
            fd,
            operation: ByteOperation::Plain,
        }))
    }
    pub fn start_retained_poll(
        &self,
        poll: Arc<crate::RetainedWait>,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
        deadline: Option<Instant>,
    ) -> IoAttempt {
        let _ = (args, deadline); // Original accepted ABI/deadline belongs to poll.
        let Some(poll) = poll.rearm(&self.descriptors) else {
            return IoAttempt::WaitCheckpoint(poll);
        };
        self.start_event_wait(poll, memory, pid, target)
    }
    fn start_event_wait<
        W: core::borrow::Borrow<crate::RetainedWait> + Into<Arc<crate::RetainedWait>>,
    >(
        &self,
        accepted: W,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let wait = accepted.borrow();
        if !wait.output_started()
            && (!wait.fully_bound() || wait.epoll_revision() != wait.epoll_accepted_revision())
        {
            let original = accepted.into();
            let Some(bound) = original.rearm(&self.descriptors) else {
                return IoAttempt::WaitCheckpoint(original);
            };
            return self.start_bound_event_wait(bound, memory, pid, target);
        }
        self.start_bound_event_wait(accepted, memory, pid, target)
    }
    fn start_bound_event_wait<
        W: core::borrow::Borrow<crate::RetainedWait> + Into<Arc<crate::RetainedWait>>,
    >(
        &self,
        accepted: W,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let wait = accepted.borrow();
        if !wait.output_started() && !self.urings.poll_pump(&wait.poll_resources(), memory) {
            return IoAttempt::WaitCheckpoint(accepted.into());
        }
        let result = wait.check(memory);
        if wait.needs_owner() {
            return IoAttempt::WaitCheckpoint(accepted.into());
        }
        if let Some(fault) = wait.take_fault() {
            return self.park_event_page(accepted.into(), fault, pid, target);
        }
        if let Some(blocked) = wait.blocker() {
            return self.park_event_resource(accepted.into(), blocked, pid, target);
        }
        match result {
            Err(Errno(11)) => {}
            result => {
                let result = wait.finish(memory, result);
                if let Some(fault) = wait.take_fault() {
                    return self.park_event_page(accepted.into(), fault, pid, target);
                }
                return self.complete(wait.number, wait.args, result);
            }
        }
        let pending = self.event_pending(accepted.into(), pid, target);
        self.try_armed(pending, memory)
    }
    fn event_pending(
        &self,
        wait: Arc<crate::RetainedWait>,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> Parked {
        let revision = wait.epoll_accepted_revision();
        let signal = IoSignal::new(pid, target.clone());
        let subscriptions = wait.subscribe(&signal);
        Parked {
            epoll_revision: revision,
            ..Parked::new(IoCall::from_wait(wait), signal, subscriptions)
        }
    }
    /// Full original ring bodies and caller-context graph binding use the same
    /// accepted wait. Imported arrays, OFDs, masks and deadlines are not reread.
    pub fn start_original_poll(
        &self,
        wait: Arc<crate::RetainedWait>,
        linux: &mut Linux,
        memory: &mut impl trames_memory::UserMemoryAccess,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        linux.progress_uring(memory, pid);
        let wait = wait.rearm(&linux.vfs.direct_descriptors()).unwrap_or(wait);
        let pending = self.event_pending(wait.clone(), pid, target);
        #[cfg(not(target_os = "none"))]
        let host_error = pending
            ._subscriptions
            .iter()
            .find_map(|s| s.rearm_host().err());
        #[cfg(target_os = "none")]
        let host_error = None;
        linux.progress_uring(memory, pid);
        let result = wait.check_owned(memory, &linux.vfs, 0, |_, _| Ok(None));
        if wait.needs_owner() {
            return IoAttempt::WaitCheckpoint(wait);
        }
        if let Some(fault) = wait.take_fault() {
            return self.park_event_page(wait, fault, pid, target);
        }
        if let Some(blocked) = wait.blocker() {
            return self.park_event_resource(wait, blocked, pid, target);
        }
        match result {
            Err(Errno(11)) => host_error.map_or_else(|| self.park(pending), IoAttempt::HostError),
            result => {
                let result = wait.finish(memory, result);
                if let Some(fault) = wait.take_fault() {
                    return self.park_event_page(wait, fault, pid, target);
                }
                self.complete(wait.number, wait.args, result)
            }
        }
    }
    /// Bind the actual original resources missing from a standalone fast-path
    /// capture. Already prepared messages and accepted OFDs stay intact.
    #[allow(clippy::too_many_arguments)]
    pub fn start_original_byte(
        &self,
        file: RetainedByte,
        number: u32,
        args: [u64; 6],
        linux: &mut Linux,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let mut direct = Self::new(self.descriptors.clone())
            .with_resources(linux.vfs.descriptor_factory())
            .with_paths(linux.vfs.path_queries())
            .with_terminal_task(
                self.terminal_task
                    .clone()
                    .or_else(|| linux.vfs.terminal_task()),
            );
        direct.terminal = self.terminal;
        direct.task_signal = self.task_signal.clone();
        let file = if file.fd.is_unix() && matches!(file.operation, ByteOperation::Plain) {
            match direct.prepare_packet_byte(&file, number, args, memory) {
                Some(Ok(file)) => file,
                Some(Err(error)) => return self.complete(number, args, Err(error)),
                None => return IoAttempt::ByteCheckpoint(Box::new(file)),
            }
        } else {
            file
        };
        direct.start_byte_in(
            file,
            number,
            args,
            memory,
            pid,
            target,
            false,
            Some(&linux.vfs),
        )
    }
    /// Joined execution uses the same ABI and resource wait, but owns SIGPIPE
    /// delivery itself. Only complete shared byte OFDs enter.
    pub fn start_owned_byte(
        &self,
        retained: Option<RetainedByte>,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> Option<IoAttempt> {
        if number == 29 && retained.is_none() {
            return self.start(number, args, memory, pid, target, None);
        }
        let retained = retained
            .map(Ok)
            .or_else(|| self.retain_byte(number, args))?;
        Some(match retained {
            Ok(file) => self.start_byte(file, number, args, memory, pid, target, false),
            Err(error) => self.complete(number, args, Err(error)),
        })
    }
    pub fn start_retained_byte(
        &self,
        file: RetainedByte,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        self.start_byte(file, number, args, memory, pid, target, true)
    }
    #[allow(clippy::too_many_arguments)]
    fn start_byte(
        &self,
        file: RetainedByte,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
        checkpoint_pipe: bool,
    ) -> IoAttempt {
        // A retained stream recvfrom has the same destination, flags and
        // replay rules as a packet receive. Import before touching the queue.
        let file = if matches!(file.operation, ByteOperation::Plain)
            && file.fd.is_unix()
            && (file.fd.local_kind() != 1
                || matches!(number, 206 | 207) && self.resources.is_some())
        {
            match self.prepare_packet_byte(&file, number, args, memory) {
                Some(Ok(prepared)) => prepared,
                Some(Err(error)) => return self.complete_byte(&file, Err(error)),
                None => return IoAttempt::ByteCheckpoint(Box::new(file)),
            }
        } else {
            file
        };
        self.start_byte_in(
            file,
            number,
            args,
            memory,
            pid,
            target,
            checkpoint_pipe,
            None,
        )
    }
    fn try_data(
        &self,
        file: &RetainedByte,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        original_paths: Option<&trames_vfs::Vfs>,
    ) -> Result<Option<Result<u64, Errno>>, Arc<trames_memory::PageWait>> {
        file.try_data(|| self.transfer_retained(file, number, args, memory, original_paths))
    }
    #[allow(clippy::too_many_arguments)]
    fn start_byte_in(
        &self,
        file: RetainedByte,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
        checkpoint_pipe: bool,
        original_paths: Option<&trames_vfs::Vfs>,
    ) -> IoAttempt {
        let mut file = file;
        if matches!(number, 63 | 65 | 67 | 69 | 286) {
            if let Some(position) = file.fd.read_zero_device(self.signal_reader.as_ref()) {
                let copy = file::FileCopyout::zeroes(number, args, position, memory);
                self.completed.set(self.completed.get() + 1);
                return self.deliver_copyout(copy, number, args, memory, pid, target);
            }
        }
        if memory.async_faults_possible()
            && matches!(number, 63 | 65 | 286)
            && matches!(
                file.operation,
                ByteOperation::Plain | ByteOperation::Signal(_) | ByteOperation::Tcp(_)
            )
            && (!file.fd.is_unix() || file.fd.local_kind() == 1)
        {
            let original = file.clone();
            file.operation = ByteOperation::Read(Arc::new(trames_shared::sync::Mutex::new(
                byte_read::Read::new(original, number),
            )));
        }
        if memory.async_faults_possible()
            && matches!(number, 64 | 66 | 287)
            && matches!(
                file.operation,
                ByteOperation::Plain
                    | ByteOperation::Stream(_)
                    | ByteOperation::Pipe(_)
                    | ByteOperation::Tcp(_)
                    | ByteOperation::TcpStream(_, _)
            )
        {
            let original = file.clone();
            file.operation = ByteOperation::Input(Arc::new(trames_shared::sync::Mutex::new(
                file_input::ByteInput::new(original, number),
            )));
        }
        if file.fd.is_pipe()
            && !file.fd.nonblocking()
            && matches!(number, 64 | 66)
            && matches!(file.operation, ByteOperation::Plain)
        {
            let bytes = if number == 64 && args[2] > 4096 {
                let count = args[2].min(crate::MAX_WRITE as u64) as usize;
                let mut bytes = vec![0; count];
                if memory.read(args[1], &mut bytes).is_err() {
                    return self.complete_byte(&file, Err(Errno(14)));
                }
                Some(bytes)
            } else if number == 66 {
                // writev has no offset argument; x3 is unspecified by its ABI.
                let mut vector_args = args;
                vector_args[3] = 0;
                match Linux::positioned_vector_parts(memory, vector_args, true) {
                    Ok((parts, count)) if count > 4096 => {
                        let mut bytes = Vec::new();
                        if let Err(error) = Linux::gather_parts(memory, &parts, count, &mut bytes) {
                            return self.complete_byte(&file, Err(error));
                        }
                        Some(bytes)
                    }
                    Ok(_) => None,
                    Err(error) => return self.complete_byte(&file, Err(error)),
                }
            } else {
                None
            };
            if let Some(bytes) = bytes {
                file.operation =
                    ByteOperation::Pipe(Arc::new(trames_shared::sync::Mutex::new(PipeWrite {
                        bytes,
                        written: 0,
                    })));
            }
        }
        let result = if matches!(file.operation, ByteOperation::Plain)
            && StreamWrite::accepts(&file.fd, number, args)
        {
            let write = match StreamWrite::new(number, args, memory, self.local_identity) {
                Ok(write) => write,
                Err(error) => return self.complete_byte(&file, Err(error)),
            };
            let result = trames_vfs::byte_attempt(|| {
                Some(write.progress(&file.fd, memory, &mut self.scratch.borrow_mut()))
            });
            if matches!(result, Err(_) | Ok(Some(Err(Errno(11))))) {
                file.operation = ByteOperation::Stream(Arc::new(write));
            }
            match result {
                Ok(value) => value,
                Err(wait) => {
                    return self.park_original(
                        IoCall::new(number, args, None, IoRequest::Byte(file)),
                        &wait,
                        accepted::Interlock::Admission,
                        pid,
                        target,
                    )
                }
            }
        } else if let Some(tcp) = match &file.operation {
            ByteOperation::Tcp(tcp) if StreamWrite::accepts_tcp(tcp, number) => Some(tcp.clone()),
            _ => None,
        } {
            let write = match StreamWrite::new(byte_number(number), args, memory, None) {
                Ok(write) => write,
                Err(error) => return self.complete_byte(&file, Err(error)),
            };
            let result = write.progress_tcp(&tcp, memory, &mut self.scratch.borrow_mut());
            if result == Err(Errno(11)) {
                file.operation = ByteOperation::TcpStream(tcp, Arc::new(write));
            }
            Some(result)
        } else if matches!(number, 63 | 65 | 286)
            && file.fd.is_signalfd()
            && matches!(file.operation, ByteOperation::Plain)
        {
            if let Err(e) = file.fd.check_read_access() {
                return self.complete_byte(&file, Err(e));
            }
            let read = match signal_read::SignalRead::prepare(byte_number(number), args, memory) {
                Ok(r) => r,
                Err(e) => return self.complete_byte(&file, Err(e)),
            };
            let result = read.check(&file.fd, memory);
            if result == Err(Errno(11)) && !file.fd.nonblocking() {
                file.operation = ByteOperation::Signal(Arc::new(read));
            }
            Some(result)
        } else {
            match self.try_data(&file, number, args, memory, original_paths) {
                Ok(result) => result,
                Err(wait) => {
                    return self.park_original(
                        IoCall::new(number, args, None, IoRequest::Byte(file)),
                        &wait,
                        accepted::Interlock::Admission,
                        pid,
                        target,
                    )
                }
            }
        };
        if let Some(fault) = file.take_input_fault() {
            return self.park_byte_page(file, fault, number, args, pid, target);
        }
        match result {
            Some(Err(Errno(11))) if file.datagram_path_failed() => {
                return self.complete_byte(&file, Err(Errno(11)));
            }
            Some(Err(Errno(11)))
                if self.terminal_stop.get()
                    || !file.fd.nonblocking() && socket_flags(number, args) & 0x40 == 0 => {}
            Some(Err(Errno(11))) => {
                // F_SETFL may have enabled O_NONBLOCK while a blocking call was making progress.
                let result = file.interrupted(memory).unwrap_or(Err(Errno(11)));
                if let Some(fault) = file.take_input_fault() {
                    return self.park_byte_page(file, fault, number, args, pid, target);
                }
                return self.complete_byte(&file, result);
            }
            Some(result) => {
                let result = if checkpoint_pipe {
                    self.byte_pipe_signal(&file.fd, number, args, result)
                } else {
                    result
                };
                return self.complete_byte(&file, result);
            }
            None => {
                if let Some(work) = file.take_datagram_work() {
                    return self.submit_file_work(
                        work,
                        FileOutput::LocalMessage(Box::new(file)),
                        number,
                        args,
                        memory,
                        pid,
                        target,
                    );
                }
                return IoAttempt::ByteCheckpoint(Box::new(file));
            }
        }
        let signal = IoSignal::new(pid, target.clone());
        let subscriptions = file.subscribe(&signal);
        let deadline = file
            .accepted_deadline()
            .unwrap_or_else(|| file.socket_deadline(number));
        self.resume_inner_in(
            Parked::new(
                IoCall::new(number, args, deadline, IoRequest::Byte(file)),
                signal,
                subscriptions,
            ),
            memory,
            checkpoint_pipe,
            original_paths,
        )
    }
    /// Retry the retained request, never the numeric FD. Subscribe only after
    /// contention, then recheck so unlock-before-park cannot be lost.
    pub fn start_flock(
        &self,
        request: trames_vfs::FlockRequest,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        match request.try_lock() {
            Err(Errno(11)) if !request.nonblocking() => {}
            result => return self.complete(32, args, result.map(|()| 0)),
        }
        let signal = IoSignal::new(pid, target.clone());
        let subscriptions = vec![request.subscribe(&signal)];
        self.try_armed(
            Parked::new(
                IoCall::new(32, args, None, IoRequest::Flock(request)),
                signal,
                subscriptions,
            ),
            memory,
        )
    }
    fn epoll_once(
        &self,
        args: [u64; 6],
        deadline: Option<Instant>,
        memory: &mut impl CpuMemory,
    ) -> Result<u64, Errno> {
        let events = self
            .descriptors
            .get(args[0] as u32)
            .unwrap()
            .epoll_wait(args[2] as usize)?;
        if events.is_empty() && !deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Errno(11));
        }
        epoll_scatter(memory, args[1], &events)
    }
    pub fn resume(&self, pending: PendingIo, memory: &mut impl CpuMemory) -> IoAttempt {
        if pending.held.interlock != accepted::Interlock::None {
            let pending = self.suspension.resume(pending);
            drop(pending._subscriptions);
            return self
                .rearm(
                    pending.call,
                    memory,
                    pending.signal.pid,
                    pending.signal.wake_target(),
                )
                .expect("accepted resource wait");
        }
        if pending.uring.is_some() {
            return self.urings.resume(pending, memory);
        }
        self.try_armed(self.suspension.resume(pending), memory)
    }
    fn try_armed(&self, pending: Parked, memory: &mut impl CpuMemory) -> IoAttempt {
        self.resume_inner_in(pending, memory, true, None)
    }
    pub fn resume_owned_byte(&self, pending: PendingIo, memory: &mut impl CpuMemory) -> IoAttempt {
        if pending.held.interlock != accepted::Interlock::None {
            return self.resume(pending, memory);
        }
        assert!(pending.held.byte().is_some());
        self.resume_inner_in(self.suspension.resume(pending), memory, false, None)
    }
    fn resume_inner_in(
        &self,
        mut pending: Parked,
        memory: &mut impl CpuMemory,
        checkpoint_pipe: bool,
        original_paths: Option<&trames_vfs::Vfs>,
    ) -> IoAttempt {
        self.terminal_stop.set(false);
        match pending.call.held.request {
            IoRequest::Message(message) => {
                return self.start_retained_message(
                    message,
                    memory,
                    pending.signal.pid,
                    pending.signal.wake_target(),
                )
            }
            IoRequest::Binder(_) => return self.resume_binder(pending, memory),
            IoRequest::FifoOpen(_) => return self.resume_fifo_open(pending),
            IoRequest::Aio(aio) => {
                return self.start_retained_aio(
                    aio,
                    memory,
                    pending.signal.pid,
                    pending.signal.wake_target(),
                )
            }
            IoRequest::Socket(_) => return self.resume_socket(pending, memory),
            IoRequest::File(file) => {
                let target = pending.signal.wake_target().clone();
                return self.resume_file(
                    file,
                    pending.call.number,
                    pending.call.args,
                    pending.signal,
                    pending._subscriptions,
                    memory,
                    &target,
                );
            }
            IoRequest::None if pending.process_vm.is_some() => {
                return self.resume_process_vm(pending, memory)
            }
            IoRequest::None if pending.uring.is_some() => {
                return self.urings.try_armed(pending, memory)
            }
            IoRequest::Copy(_) | IoRequest::FileCheckpoint(_) | IoRequest::Uring(_) => {
                unreachable!("detached operation in a live subscription")
            }
            IoRequest::Flock(_)
            | IoRequest::Record(_)
            | IoRequest::Byte(_)
            | IoRequest::NativeTcp(_)
            | IoRequest::Poll(_)
            | IoRequest::None => {}
        }
        pending.signal.reset();
        if let Some(wait) = pending.call.held.poll() {
            let revision = wait.epoll_revision();
            if pending.epoll_revision != revision {
                let Some(refreshed) = wait.rearm(&self.descriptors) else {
                    return IoAttempt::WaitCheckpoint(wait.clone());
                };
                pending._subscriptions = refreshed.subscribe(&pending.signal);
                pending.call.held.request = IoRequest::Poll(refreshed);
                pending.poll_uring = None;
                pending.epoll_revision = revision;
            } else if wait.dynamic_sources() {
                // Only generic socket waits have a changing original native
                // set. Connected TCP/flat event waits keep their subscriptions.
                pending._subscriptions = wait.subscribe(&pending.signal);
            }
        }
        let mut host_error = None;
        #[cfg(not(target_os = "none"))]
        for subscription in &pending._subscriptions {
            if let Err(error) = subscription.rearm_host() {
                host_error.get_or_insert(error);
            }
        }

        let lock = match &pending.held.request {
            IoRequest::Flock(request) => Some(request.try_lock()),
            IoRequest::Record(request) => Some(request.try_lock()),
            _ => None,
        };
        if let Some(lock) = lock {
            return match lock {
                Err(Errno(11)) => self.park(pending),
                result => self.complete(pending.number, pending.args, result.map(|()| 0)),
            };
        }
        if pending.poll_uring.is_none() {
            let ids = if let Some(poll) = pending.call.held.poll() {
                poll.poll_resources()
            } else if matches!(pending.number, 22 | 441) {
                self.descriptors
                    .get(pending.args[0] as u32)
                    .unwrap()
                    .poll_resources()
            } else {
                Vec::new()
            };
            pending.poll_uring = self.urings.poll_wait(ids).map(Box::new);
        }
        if let Some(wait) = &mut pending.poll_uring {
            match wait.refresh(&pending.signal, memory) {
                Ok(true) => {}
                Ok(false) => {
                    return pending
                        .held
                        .poll()
                        .cloned()
                        .map_or(IoAttempt::Checkpoint, IoAttempt::WaitCheckpoint);
                }
                Err(error) => {
                    host_error.get_or_insert(error);
                }
            }
        }
        #[cfg(not(target_os = "none"))]
        if let Some(subscription) = &pending.tcp_interest {
            if let Err(error) = subscription.rearm() {
                host_error.get_or_insert(error);
            }
        }
        // Preserve the original resource deadline before the final level check.
        // A lazy source can become due between that check and parking, then
        // omit past deadlines. Metadata changes during the attempt notify the
        // already-subscribed signal, so no second resource scan is necessary.
        let resource_deadline = if pending.call.held.native_tcp().is_some() {
            None
        } else if let Some(file) = pending.held.byte() {
            file.fd.next_deadline()
        } else if pending.number == 116 {
            None
        } else if let Some(poll) = pending.call.held.poll() {
            poll.next_deadline()
        } else {
            self.descriptors
                .get(pending.args[0] as u32)
                .and_then(|fd| fd.next_deadline())
        };
        if matches!(pending.number, 207 | 212 | 243)
            && pending.deadline.is_some_and(|d| Instant::now() >= d)
        {
            let slot = if pending.number == 212 { 2 } else { 3 };
            pending.args[slot] |= 0x40;
        }
        let result = if let Some(fd) = pending.call.held.native_tcp() {
            self.transfer_tcp(fd, pending.number, pending.args, memory)
        } else if let Some(file) = pending.held.byte() {
            if file.fd.local_kind() == 1
                && matches!(pending.number, 63 | 65)
                && pending.deadline.is_some_and(|d| Instant::now() >= d)
            {
                // SO_RCVLOWAT can leave a stream prefix queued. Expiration
                // returns that prefix, using the original OFD and guest ABI.
                let read = |count| {
                    file.fd
                        .recv_local_message(count, 0x40)
                        .expect("Unix stream")
                        .map(|received| received.data)
                };
                let result = if pending.number == 63 {
                    Linux::read_transport(pending.args, memory, read)
                } else {
                    Linux::readv_transport_mode(pending.args, memory, false, read)
                };
                return self.complete_pending(&pending, result, memory);
            }
            let result =
                match self.try_data(file, pending.number, pending.args, memory, original_paths) {
                    Ok(result) => result,
                    Err(wait) => {
                        return self.park_original(
                            pending.call,
                            &wait,
                            accepted::Interlock::Admission,
                            pending.signal.pid,
                            pending.signal.wake_target(),
                        )
                    }
                };
            let Some(result) = result else {
                if let Some(work) = file.take_datagram_work() {
                    let file = pending.held.take_byte().unwrap();
                    return self.submit_file_work(
                        work,
                        FileOutput::LocalMessage(Box::new(file)),
                        pending.number,
                        pending.args,
                        memory,
                        pending.signal.pid,
                        pending.signal.wake_target(),
                    );
                }
                return IoAttempt::ByteCheckpoint(Box::new(pending.held.take_byte().unwrap()));
            };
            result
        } else if let Some(poll) = pending.call.held.poll() {
            poll.check(memory)
        } else if matches!(pending.number, 22 | 441) {
            epoll_buffer(memory, pending.args)
                .and_then(|()| self.epoll_once(pending.args, pending.deadline, memory))
        } else {
            let Some(result) = self.transfer(pending.number, pending.args, memory) else {
                return IoAttempt::Checkpoint;
            };
            result
        };
        if let Some(wait) = pending.call.held.poll().filter(|wait| wait.needs_owner()) {
            return IoAttempt::WaitCheckpoint(wait.clone());
        }
        if let Some(fault) = pending.held.byte().and_then(RetainedByte::take_input_fault) {
            return self.park_byte_page(
                pending.held.take_byte().unwrap(),
                fault,
                pending.number,
                pending.args,
                pending.signal.pid,
                pending.signal.wake_target(),
            );
        }
        if let Some((wait, fault)) = pending
            .call
            .held
            .poll()
            .and_then(|wait| Some((wait, wait.take_fault()?)))
        {
            return self.park_event_page(
                wait.clone(),
                fault,
                pending.signal.pid,
                pending.signal.wake_target(),
            );
        }
        if let Some((wait, blocked)) = pending
            .call
            .held
            .poll()
            .and_then(|wait| Some((wait, wait.blocker()?)))
        {
            return self.park_event_resource(
                wait.clone(),
                blocked,
                pending.signal.pid,
                pending.signal.wake_target(),
            );
        }
        if self.terminal_stop.get() && !pending.terminal_job {
            if let Some(subscription) = self
                .terminal_task
                .as_ref()
                .and_then(|task| task.subscribe_job(&pending.signal))
            {
                pending.terminal_job = true;
                pending._subscriptions.push(subscription);
                // Subscribe, then recheck the actual tty/job state: a CONT
                // between the first stop and registration must not be lost.
                return self.resume_inner_in(pending, memory, checkpoint_pipe, original_paths);
            }
        }
        match result {
            Err(Errno(11)) => {
                if !self.terminal_stop.get()
                    && ((matches!(pending.number, 63..=66 | 206 | 207 | 210..=212 | 243 | 269 | 286 | 287)
                        && pending.held.byte().map_or_else(
                            || {
                                pending.call.held.native_tcp().map_or_else(
                                    || self.nonblocking(pending.number, pending.args),
                                    |fd| fd.nonblocking(),
                                )
                            },
                            |file| file.fd.nonblocking(),
                        ))
                        // A poll timeout completes with a final readiness sample and
                        // copyout. If time advanced since check(), its expired wait
                        // rearms immediately. EAGAIN is only final for data I/O.
                        || pending.call.held.poll().is_none()
                            && !matches!(pending.number, 22 | 441)
                            && pending.deadline.is_some_and(|d| Instant::now() >= d))
                {
                    return self.complete_pending(&pending, Err(Errno(11)), memory);
                }
                if let Some(error) = host_error {
                    return IoAttempt::HostError(error);
                }
                pending.resource_deadline = [
                    resource_deadline,
                    pending.poll_uring.as_ref().and_then(|w| w.deadline),
                ]
                .into_iter()
                .flatten()
                .min();
                self.park(pending)
            }
            result => {
                let result = if checkpoint_pipe {
                    if let Some(file) = pending.held.byte() {
                        self.byte_pipe_signal(&file.fd, pending.number, pending.args, result)
                    } else {
                        self.pipe_signal(pending.number, pending.args, result)
                    }
                } else {
                    result
                };
                self.complete_pending(&pending, result, memory)
            }
        }
    }
    /// Legacy single-assignment entry. None means no effects and the caller must
    /// use its scheduling/signal path; completed transfers are never replayed.
    pub fn invoke(
        &self,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if number == 29 && (memory.async_faults_possible() || self.retained_ioctl(args)) {
            if let Some(value) = self.invoke_ioctl_control(args, memory) {
                return value;
            }
        }
        if matches!(number, 28 | 86 | 87) {
            return self.invoke_control(number, args, memory);
        }
        if let Some(file) = self.retain_byte(number, args) {
            let file = match file {
                Ok(file) => file,
                Err(error) => {
                    self.complete(number, args, Err(error));
                    return Some(Err(error));
                }
            };
            if memory.async_faults_possible() && matches!(number, 63..=66 | 286 | 287) {
                self.prepare_retained_byte(number, args, file);
                return None;
            }
            // This synchronous probe can be abandoned. Only start_byte_in
            // owns an outstanding request when the endpoint isn't ready.
            let result = file
                .try_data(|| {
                    if StreamWrite::accepts(&file.fd, number, args) {
                        match StreamWrite::new(number, args, memory, self.local_identity) {
                            Ok(write) => {
                                write.try_whole(&file.fd, memory, &mut self.scratch.borrow_mut())
                            }
                            Err(error) => Some(Err(error)),
                        }
                    } else {
                        self.transfer_fd(&file.fd, number, args, memory)
                    }
                })
                .ok()??;
            return match result {
                Err(Errno(11))
                    if self.terminal_stop.get()
                        || !file.fd.nonblocking() && socket_flags(number, args) & 0x40 == 0 =>
                {
                    None
                }
                result => {
                    let result = self.byte_pipe_signal(&file.fd, number, args, result);
                    self.complete_byte(&file, result);
                    Some(result)
                }
            };
        }
        if matches!(number, 63..=66) {
            if let Some(fd) = self.network.get(args[0] as u32) {
                if memory.async_faults_possible() {
                    return None;
                }
                if StreamWrite::accepts_tcp(&fd, number) {
                    match StreamWrite::new(number, args, memory, None) {
                        Ok(write) if write.length() > 4096 => return None,
                        Ok(_) => {}
                        Err(error) => {
                            self.complete(number, args, Err(error));
                            return Some(Err(error));
                        }
                    }
                }
                return match self.transfer_tcp(&fd, number, args, memory) {
                    Err(Errno(11)) if !fd.nonblocking() => None,
                    result => {
                        let result = self.pipe_signal(number, args, result);
                        self.complete_tcp(result);
                        Some(result)
                    }
                };
            }
        }
        if matches!(number, 22 | 32 | 441) || !self.supports_call(number, args) {
            return if number == 29 {
                self.invoke_other_ioctl(args, memory)
            } else {
                None
            };
        }
        if number == 73 {
            let result = match poll_deadline(memory, args, None) {
                Ok(deadline) => {
                    let poll = crate::poll::Poll::prepare(&self.descriptors, memory, args)?;
                    if poll.as_ref().is_ok_and(|p| !p.poll_resources().is_empty()) {
                        return None;
                    }
                    poll.and_then(|p| p.check(memory, deadline))
                }
                Err(error) => Err(error),
            };
            if result == Err(Errno(11)) {
                return None;
            }
            self.complete(number, args, result);
            return Some(result);
        }
        match self.transfer(number, args, memory)? {
            Err(Errno(11)) if !self.nonblocking(number, args) => None,
            result => {
                let result = self.pipe_signal(number, args, result);
                self.complete(number, args, result);
                Some(result)
            }
        }
    }
}

fn poll_deadline(
    memory: &impl CpuMemory,
    args: [u64; 6],
    saved: Option<Instant>,
) -> Result<Option<Instant>, Errno> {
    #[cfg(feature = "guest-amd64")]
    if let Some(duration) = crate::event_wait::poll_milliseconds(args) {
        if saved.is_some() {
            return Ok(saved);
        }
        return duration
            .map(|d| Instant::now().checked_add(d).ok_or(Errno(22)))
            .transpose();
    }
    let address = args[2];
    if address == 0 {
        return Ok(saved);
    }
    let timeout = crate::timer::duration(memory, address)?;
    if saved.is_some() {
        Ok(saved)
    } else {
        Instant::now()
            .checked_add(timeout)
            .map(Some)
            .ok_or(Errno(22))
    }
}

fn socket_flags(number: u32, args: [u64; 6]) -> u32 {
    trames_net::SocketCall::new(number, &args).flags
}
fn byte_number(number: u32) -> u32 {
    match number {
        286 => 65,
        287 => 66,
        number => number,
    }
}

fn signals_pipe(number: u32, args: [u64; 6]) -> bool {
    trames_net::SocketCall::new(number, &args).signals_pipe()
}

#[cfg(test)]
#[path = "direct/tests.rs"]
mod tests;

#[cfg(test)]
mod socket_control_tests;

#[cfg(test)]
mod ioctl_tests;
