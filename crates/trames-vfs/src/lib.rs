// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared virtual namespace; host IO is confined to an explicitly selected store.
#![recursion_limit = "1024"]
#![no_std]
extern crate alloc;
// Hosted adapters still depend on std explicitly. No implicit std prelude.
#[cfg(not(target_os = "none"))]
extern crate std;
use trames_shared::prelude::*;
pub mod binder;
mod bpf;
pub mod dxg;
mod task_name;
pub use task_name::TaskName;
mod console;
#[cfg(unix)]
pub use console::NativeConsole;
pub use console::{CapturedBytes, CapturedConsole, ConsoleCallbacks, ConsoleIo, ConsoleStream};
pub use task_credentials::capabilities;
pub use trames_kernel_files::credentials as task_credentials;
mod cgroup;
pub use cgroup::{
    CgroupBirth, CgroupDestination, CgroupInit, CgroupResourceContext, CgroupResourceScope,
    CgroupTask, CpuShare, DeviceGrant,
};
mod deferred_inode;
mod fs_context;
mod path_cache;
pub use deferred_inode::NamespaceResidency;
mod path_position;
mod path_queries;
pub use trames_kernel_files::poll_mask;
pub mod posix_mq;
mod sysv_ipc;
pub mod sysv_message;
pub mod sysv_semaphore;
pub mod sysv_shm;
pub use path_queries::PathQueries;
mod fs_data;
#[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
#[cfg_attr(target_os = "none", path = "hostfs_guest.rs")]
mod hostfs;
#[cfg(all(feature = "hostfs", target_os = "none"))]
pub use hostfs::grant_reply_capacity;
#[cfg(all(feature = "hostfs", target_os = "linux"))]
pub use hostfs::{export as export_host_grant, export_as as export_host_grant_as};
#[cfg(all(feature = "hostfs", any(target_os = "linux", target_os = "none")))]
#[path = "hostfs/wire.rs"]
mod grant_wire;
mod tmpfile;
mod tmpfs;
use fs_context::FsContext;
pub use fs_context::{FsOwner, Umask};
use fs_data::{FsBorrow, FsHandle};
mod async_io;
mod user_namespace;
pub use user_namespace::{UserNamespace, CLONE_NEWUSER};
mod account;
pub use account::{account, Account};
mod keyrings;
pub mod landlock;
pub use keyrings::{KeyLease, KeyOperation, KeyRegistry, KeyResult, SessionKeys};
mod credentials;
mod fd_status;
pub use async_io::{AsyncOwner, AsyncOwners, TaskSignal, TemporaryMask};
use fd_status::{CloseOnExec, DescriptorFlags, StatusFlags};
pub use fd_status::{DescriptorControl, StatusControl};
mod pipe;
mod stream_transfer;
mod transfer_io;
pub use fd_table::FifoOpen;
pub use pipe::PipeEndpoint;
use pipe::{Pipe, PipeEnd};
pub use stream_transfer::{StreamTransfer, TransferWait};
mod descriptor_factory;
mod pidfd;
pub use pidfd::{PendingPidFd, PidFd, PIDFD_THREAD};
mod fd_table;
pub mod perf;
mod resource_limits;
pub use descriptor_factory::{DescriptorFactory, PreparedDescriptor, PreparedPair};
pub use resource_limits::{
    AioLimits, AioReservation, DescriptorCeiling, DescriptorLimit, FileSizeLimit, FixedLimits,
    MemoryResourceLimits, MutableLimits, TaskLimit,
};
mod open_handle;
pub use open_handle::OfdIdentity;
use open_handle::{OpenHandle, OpenMount, OpenWeak};
mod shared_cell;
mod simple_device;
use shared_cell::{MetadataCell, SharedCell};
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub mod directory_export;
mod flock;
pub mod fuse;
use fd_table::{Descriptor, DescriptorTable};
pub use fd_table::{FileTableOwner, FileTableRetirement};
pub use fd_table::{SharedFd, SharedFiles};
pub use flock::FlockRequest;
mod directory;
mod disk_io;
pub use disk_io::{DiskRead, DiskReadCache, DiskReadJob, DiskSync, DiskSyncJob};
mod direct_io;
mod native_images;
pub use direct_io::{NativeEvent, NativeEvents};
#[cfg(all(target_os = "none", feature = "kernel-link"))]
mod cache_probe;
mod file_access;
mod file_accounting;
mod file_cache;
#[cfg(all(target_os = "none", feature = "kernel-link"))]
pub use cache_probe::check_file_cache;
// The link probe exercises shared_account with an instrumented mapping
// observer. Share the real shmem dirty word and residency accounting.
#[cfg(all(target_os = "none", feature = "kernel-link"))]
#[doc(hidden)]
pub mod probe_page {
    pub use crate::file_cache::{Dirty, PageState};
}
#[cfg(all(target_os = "none", feature = "kernel-link"))]
pub use storage::link_probe::check_private_store;
mod file_data;
use file_access::{DataAccess, DataResources};
mod file_work;
mod output_resources;
mod shared_account;
pub use output_resources::FileResources;
mod namespace_work;
pub use file_work::{
    FileCommand, FileCopy, FileOutcome, FileReply, FileTarget, FileValue, FileWork,
};
mod read_reply;
pub use namespace_work::{NamespaceAttempt, NamespaceCall};
pub use read_reply::{ReadBuffer, ReadPosition, ReadReply};
mod file_io;
use direct_io::PipeResource;
pub use file_io::{DirectFile, DirectFiles, FileAccess, FileEpoch, PreparedFile};
mod readiness;
mod timer_io;
pub use direct_io::{DirectFd, DirectFds, DirectPoll, PollBinding};
pub use readiness::{IoSignal, IoSubscription, IoWake};
#[cfg(not(target_os = "none"))]
pub use timer_io::BootTimer;
mod signal_reader;
#[cfg(test)]
mod uring_context_tests;
pub use signal_reader::SignalReader;
pub use timer_io::TimerFd;
#[cfg(not(target_os = "none"))]
pub use trames_shared::{HostEvents, HostFd, HostSubscription};
pub use trames_shared::{Readiness, ReadinessDriver};
mod epoll;
mod operation;
pub use epoll::{EpollBlocked, EpollControl, EpollDelivery, EpollObservations, EpollPrepareError};
mod epoll_graph;
mod events;
pub mod sync_file;
mod uring;
pub use uring::{
    DescriptorRing, RetainedFd, Uring, UringExecutionLease, UringFile, UringFileView, UringLayout,
    UringObject, UringPin, UringPreparation, UringProvidedBuffer, UringRequest, UringResource,
    UringRetirement, UringRunning, UringSelection, UringSource, UringSqe, UringState,
    URING_MAX_ENTRIES, URING_OPS, URING_SQ_ARRAY,
};
mod executable;
pub use executable::{script_interpreter, ScriptInterpreter};
pub use executable::{ExecutableFile, ExecutableRead, ExecutingFile};
mod inotify;
pub use inotify::{FileClose, InotifyInstance};
mod ipc;
mod kernel_log;
pub use kernel_log::KernelLogAccess;
mod locks;
mod mapped;
pub use mapped::MappingFile;
mod memfd;
pub use memfd::MemfdParameters;
mod mounts;
pub use mounts::admin::{MountCopy, MountCopySource};
pub use mounts::fd::{MountAttributes, MountFdCall};
pub use mounts::idmap::MountIdmap;
pub use mounts::query::{MountQuery, MountQueryKind, UNIQUE_MOUNT_ID_BASE};
use mounts::{Mount, PathArg};
pub use mounts::{MountNamespace, ResolvedPath, CLONE_NEWNS};
mod syscall_names;
#[cfg(target_os = "none")]
pub use ipc::{DisplayDevice, DisplayPort, DisplayRight};
pub use ipc::{
    DisplayService, DisplaySession, LocalConnection, LocalDatagram, LocalOperation, LocalReceived,
    LocalResource, LocalRights, LocalSocket, SharedRights, WaylandAuth, WaylandGrant,
};
pub use locks::{
    ProcessRecordLocks, RecordFile, RecordLock, RecordLockContext, RecordLockRequest, RecordWait,
    OFD_LOCK_OWNER,
};
mod host_files;
mod import_work;
pub use import_work::{HostImport, ImportedFile};
mod linux_namespace;
mod task_namespace;
pub use host_files::{HostEdit, HostEditWork, HostExport, HostExportWork};
pub use task_namespace::{
    TaskNamespaceAttempt, TaskNamespaceOwnerAttempt, TaskNamespaceResources, TaskNamespaceWatch,
    TaskNamespaceWork, TaskNamespaces,
};
mod pid_namespace;
pub use pid_namespace::{PidNamespace, PidReference, CLONE_NEWPID};
mod acl;
use trames_kernel_files::permission as dac;
mod file_caps;
mod namespace;
mod xattr;
pub use linux_namespace::{
    NamespaceSnapshot, UtsAccess, UtsNamespace, CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET,
    CLONE_NEWUTS,
};
mod network;
mod network_io;
mod sysctl;
pub use network_io::{DirectNetwork, DirectTcpFd, NetworkEpoch};
mod oom;
mod overlay;
mod pressure;
mod proc_file;
mod proc_image;
mod proc_inet;
pub use proc_image::ProcImage;
mod cpu_topology;
mod proc_source;
mod proc_time;
mod pseudo;
mod quota;
pub use oom::OomTask;
pub use proc_source::{
    proc_task_id, ProcCounters, ProcDirectory, ProcQuery, ProcResources, ProcSource, ProcTask,
    ProcessView, SeccompView,
};
mod pty;
pub use pty::{
    ControllingTerminal, Pty, PtyEnd, PtyIo, PtySlaveEndpoint, TerminalAccess, TerminalIo,
    TerminalSignals, TerminalTask,
};
pub use trames_kernel_files::terminal;
pub use trames_kernel_files::timerfd;
pub mod rootfs;
mod storage;
pub use storage::provider as disk_provider;
#[cfg(test)]
mod storage_tests;
pub use credentials::{CredentialState, Credentials, Dumpable, ExecCredentials};
mod file_actor;
mod host_sync;
mod resource_io;
use alloc::{collections::BTreeMap, collections::VecDeque, rc::Rc, sync::Arc};
use core::{
    cell::Cell, cell::OnceCell, cell::RefCell, sync::atomic::AtomicU64, sync::atomic::Ordering,
};
pub use file_actor::{FileActorScope, FileActorSnapshot};
pub use linux_namespace::{NamespaceProjection, PidfdNamespaces, SharedNamespaceSnapshot};
pub use pseudo::{FdInfo, ProcessInfo, RuntimeInfo};
pub use resource_io::{byte_attempt, resource_attempt};
// Resource lifetime changes invalidate cached epoll/direct capabilities.
// Mutable OFD status is shared separately and needs no cache invalidation.
static FD_FLAGS_REVISION: AtomicU64 = AtomicU64::new(0);
#[derive(Clone, Default)]
pub struct FdFlags(Arc<[Option<DescriptorFlags>]>, Option<SharedFiles>);
pub enum EpochIo {
    Stream,
    File,
}
const OPEN_ONLY_FLAGS: u32 = O_CREAT | 0x80 | 0x100 | O_TRUNC; // O_EXCL and O_NOCTTY
pub fn query_fd_flags(flags: u32, command: u64) -> Result<u64> {
    match command {
        1 => Ok(u64::from(flags & O_CLOEXEC != 0)),
        // File creation bits are stripped when opening a pathname. O_EXCL
        // shares its value with the persistent status bit PIDFD_THREAD.
        3 => Ok((flags & !O_CLOEXEC) as u64),
        _ => Err(Errno(22)),
    }
}
pub use network::{SocketControlOperation, SocketOperation, TunOperation};
pub use storage::{DiskOptions, StorageCapacity, StorageLimits, VolumeSpace, DEFAULT_DISK_BYTES};
pub use trames_net::{NetworkMode, Socket as NetSocket};
pub fn kernel_log_capacity() -> usize {
    kernel_log::LOG_CAPACITY
}
/// Bound one owned regular-file write without imposing the stream chunk size
/// on writev callers such as localedef. Storage is allocated only on demand.
pub const MAX_FILE_WRITE: usize = 8 * 1024 * 1024;
use trames_kernel_files::open::{self, Resolve};
pub use trames_kernel_files::open::{OpenHow, MAX_PATH};
/// Representation limits for memory stores without a platform RAM size.
pub const MAX_FILE_BYTES: usize = isize::MAX as usize;
pub const MAX_NODES: usize = MAX_FILE_BYTES / core::mem::size_of::<LiveInode>();
/// Initial RLIMIT_NOFILE soft limit (Linux INR_OPEN_CUR). Applications can
/// raise it to their hard limit without changing the system-wide ceiling.
pub const DEFAULT_NOFILE_SOFT: u32 = 1024;
/// Linux's default nr_open ceiling. Tables allocate only occupied slots.
pub const DEFAULT_MAX_FDS: u32 = trames_kernel_files::DEFAULT_NR_OPEN;
/// Linux nr_open_max, rounded for a 64-bit fd bitmap. Tables remain sparse.
pub use trames_kernel_files::MAX_FDS;
/// Cold descriptor classification, shared by epochs and sized to live numbers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FdMask(Arc<[u64]>);
impl FdMask {
    pub fn iter(&self) -> core::slice::Iter<'_, u64> {
        self.0.iter()
    }
}
impl core::ops::Index<usize> for FdMask {
    type Output = u64;
    fn index(&self, word: usize) -> &u64 {
        self.0.get(word).unwrap_or(&0)
    }
}
/// Default environment task admission ceiling. This is a counter, not a
/// preallocated table, thread pool, PID range or memory reservation. A browser
/// can exceed 256 live threads during ordinary multi-process page loading.
pub use trames_kernel_files::pid::MAX_TASKS;
pub use trames_kernel_files::pipe::PIPE_CAPACITY;
pub const AT_FDCWD: i32 = -100;
pub use trames_kernel_files::open::{O_CLOEXEC, O_DIRECTORY, O_LARGEFILE, O_NOFOLLOW, O_TMPFILE};
use trames_kernel_files::open::{O_CREAT, O_TRUNC};
pub use trames_kernel_files::status::{
    fd_can_read, fd_can_write, O_DIRECT, O_NOATIME, O_NONBLOCK, O_PATH,
};
pub use trames_kernel_files::times::{UTIME_NOW, UTIME_OMIT};
pub use trames_kernel_files::Errno;
type Result<T> = core::result::Result<T, Errno>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FdKind {
    Stdin,
    Stdout,
    Stderr,
    Node(Vec<u8>),
    PipeRead,
    PipeWrite,
    Terminal,
    Socket,
    Anonymous,
}
struct OpenDescription {
    shared: Arc<SharedOpenDescription>,
    anonymous: Option<events::Anonymous>,
    namespace: Option<linux_namespace::NamespaceHandle>,
    mount: Option<OpenMount>,
}
// The actual file, pipe and lock/notification lifetimes share one allocation.
// Legacy ancillary, task and mount control projections retain owner ownership.
struct SharedOpenDescription {
    _write_access: Option<executable::WriteAccess>,
    console: trames_shared::Published<console::ConsoleEndpoint>,
    oom: Option<alloc::sync::Weak<OomTask>>,
    sysctl_control: Option<sysctl::Control>,
    mount_file: Option<Arc<mounts::watch::MountFile>>,
    runtime_file: Option<Arc<proc_file::ProcFile>>,
    socket: Option<Arc<NetSocket>>,
    // An exclusive volume can return the lease with the first write.
    _disk_file: Option<trames_shared::Published<storage::DiskLease>>,
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    host_file: Option<Arc<hostfs::OpenFile>>,
    native_image: Option<Arc<native_images::ImageFile>>,
    mount_resource: trames_shared::Published<Arc<mounts::MountData>>,
    mount_use: trames_shared::Published<mounts::MountUse>,
    directory_mount: trames_shared::Published<mounts::DirectoryPin>,
    namespace_resource: Option<linux_namespace::SharedNamespace>,
    link_credentials: Option<(u64, UserNamespace)>,
    landlock_denied: u64,
    file_authority: trames_shared::Published<file_io::PublishedFile>,
    epoll_parents: epoll::Reverse,
    socket_namespace: Option<UserNamespace>,
    control: Option<events::SharedControl>,
    id: u64,
    owner: (u32, u32),
    kind: FdKind,
    flags: StatusFlags,
    file_position: Arc<file_data::FilePosition>,
    flock: trames_shared::Published<Arc<flock::Owner>>,
    ofd_records: locks::OfdRecords,
    node: Option<NodeRef>,
    // Overlay read descriptions retain the real lower file selected at open.
    read_node: Option<NodeRef>,
    pipe: Option<Arc<PipeEnd>>,
    pty: Option<Arc<PtyEnd>>,
    local: Option<Arc<ipc::LocalResource>>,
    bridge: Option<alloc::sync::Arc<dyn trames_bridge::Endpoint>>,
    kernel_log: Option<Arc<kernel_log::Kmsg>>,
    notification: Option<Arc<FileClose>>,
}
impl SharedOpenDescription {
    fn is_regular_file(&self) -> bool {
        self.node.as_ref().is_some_and(|node| node.regular_file)
    }
    fn notify_file_io(&self, node: &NodeRef, mask: u32) {
        if let Some(lease) = &self.notification {
            lease.path_event(mask);
        } else {
            inotify::notify(node, mask, None);
        }
    }
    fn notify_read(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            if let Some(lease) = &self.notification {
                lease.path_event(inotify::ACCESS);
            }
        }
    }
    fn metadata_node(&self) -> Option<NodeRef> {
        self.node
            .clone()
            .or_else(|| self.pipe.as_ref()?.metadata.clone())
            .or_else(|| {
                self.pty
                    .as_ref()
                    .filter(|end| !end.master)
                    .map(|end| end.pair.slave.clone())
            })
    }
    fn proc_watch(&self) -> Option<&Arc<readiness::ProcWatch>> {
        if let Some(file) = &self.mount_file {
            return Some(&file.watch);
        }
        match &self.sysctl_control {
            Some(sysctl::Control::UtsName(_, watch)) if self.flags.get() & O_PATH == 0 => {
                Some(watch)
            }
            _ => None,
        }
    }
    fn proc_control(&self) -> bool {
        self.oom.is_some()
            || self.sysctl_control.is_some()
            || self.mount_file.is_some()
            || self.runtime_file.is_some()
            || matches!(self.control, Some(events::SharedControl::Pressure(_)))
    }
}
impl core::ops::Deref for OpenDescription {
    type Target = SharedOpenDescription;
    fn deref(&self) -> &Self::Target {
        &self.shared
    }
}
impl Drop for OpenDescription {
    fn drop(&mut self) {
        // Epoll snapshots in another forked FD table may retain this resource
        // without retaining the open description. Last-close must invalidate
        // those tables too, so their next snapshot removes the dead watch.
        if self.control.is_none()
            && matches!(
                self.anonymous,
                Some(
                    events::Anonymous::Event(_)
                        | events::Anonymous::Timer(_)
                        | events::Anonymous::Inotify(_)
                )
            )
        {
            FD_FLAGS_REVISION.fetch_add(1, Ordering::Relaxed);
        }
    }
}
impl Drop for SharedOpenDescription {
    fn drop(&mut self) {
        self.epoll_parents.close(self as *const _ as u64);
        if let Some(events::SharedControl::Epoll(live)) = &self.control {
            live.close();
        }
        if self.pipe.is_some()
            || self.pty.is_some()
            || self.local.is_some()
            || self.kernel_log.is_some()
            || self.control.is_some()
            || self.native_image.is_some()
        {
            FD_FLAGS_REVISION.fetch_add(1, Ordering::Relaxed);
        }
        drop(self.notification.take());
    }
}
impl OpenDescription {
    fn current_position(&self) -> u64 {
        if let Some(log) = &self.kernel_log {
            return log.position();
        }
        self.file_position.snapshot()
    }
    fn data_node(&self) -> Option<NodeRef> {
        self.read_node.clone().or_else(|| self.node.clone())
    }
}
enum Content {
    MessageQueue(Arc<posix_mq::Queue>),
    Directory,
    File(storage::FileData),
    // Bytes are owned by the daemon; this inode is never a local FileData.
    Fuse,
    Symlink(Vec<u8>),
    Null,
    Terminal,
    Device(pseudo::Device),
    Fifo(Pipe),
    Socket(ipc::PathBinding),
}
type NodeRef = Arc<Inode>;
struct Inode {
    live: trames_shared::Published<Box<LiveInode>>,
    cold: MetadataCell<ColdInode>,
}
#[derive(Default)]
struct ColdInode {
    file: Option<Box<deferred_inode::File>>,
    // One weak token per registration. Overlay and upper can share an
    // inode. Only those aliases need storage beyond the first token.
    primary: alloc::sync::Weak<()>,
    #[expect(
        clippy::box_collection,
        reason = "Most inodes have no aliases. Keep the optional field one word."
    )]
    aliases: Option<Box<Vec<alloc::sync::Weak<()>>>>,
}
impl ColdInode {
    fn register(&mut self, counter: &Arc<()>) {
        if self.primary.strong_count() == 0 {
            self.primary = Arc::downgrade(counter);
        } else {
            let aliases = self.aliases.get_or_insert_with(Default::default);
            aliases.retain(|w| w.strong_count() != 0);
            aliases.push(Arc::downgrade(counter));
        }
    }
    fn unregister(&mut self, counter: &Arc<()>) {
        if self.primary.as_ptr() == Arc::as_ptr(counter) {
            self.primary = alloc::sync::Weak::new();
        } else {
            let aliases = self.aliases.as_mut().expect("overlay registration");
            let i = aliases
                .iter()
                .position(|w| w.as_ptr() == Arc::as_ptr(counter))
                .expect("registered inode");
            aliases.swap_remove(i);
        }
    }
}
struct LiveInode {
    text_users: core::sync::atomic::AtomicIsize,
    tmpfile: core::sync::atomic::AtomicU8,
    proc_node: trames_shared::Published<proc_source::ProcNode>,
    removed_directory_parent: trames_shared::Published<NodeRef>,
    fuse_abort: trames_shared::Published<fuse::Abort>,
    fuse_directory: trames_shared::Published<Arc<fuse::Directory>>,
    fuse_leaf: trames_shared::Published<Arc<fuse::Leaf>>,
    seq_file: bool,
    regular_file: bool,
    directory: bool,
    active_file_work: core::sync::atomic::AtomicUsize,
    layout: trames_shared::Published<Arc<trames_memory::layout::Layout>>,
    metadata: operation::Exclusive,
    // Immutable device behavior belongs to inode identity, not its pathname.
    simple_device: Option<simple_device::Kind>,
    mount_target: core::sync::atomic::AtomicBool,
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    host: trames_shared::Published<Arc<hostfs::HostFile>>,
    identity: u64,
    state: MetadataCell<Node>,
    length: trames_shared::Published<trames_shared::LogicalSize>,
    quota: trames_shared::Published<Arc<file_accounting::FileQuota>>,
    symlink_page: trames_shared::Published<Arc<file_accounting::FileCharge>>,
}
impl LiveInode {
    fn new(mut node: Node) -> Self {
        if node.seals.is_none() {
            if let Content::File(data) = &node.content {
                data.register_storage();
            }
        }
        if let Content::File(data) = &node.content {
            data.activate_metadata(node.file_metadata_snapshot());
        }
        node.identity = trames_memory::new_backing_identity();
        Self {
            text_users: Default::default(),
            tmpfile: 0.into(),
            seq_file: false,
            regular_file: !node.volatile && matches!(node.content, Content::File(_)),
            directory: matches!(node.content, Content::Directory),
            proc_node: Default::default(),
            removed_directory_parent: Default::default(),
            fuse_abort: Default::default(),
            fuse_directory: Default::default(),
            fuse_leaf: Default::default(),
            active_file_work: core::sync::atomic::AtomicUsize::new(0),
            layout: Default::default(),
            metadata: Default::default(),
            simple_device: simple_device::Kind::content(&node.content),
            mount_target: core::sync::atomic::AtomicBool::new(false),
            #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
            host: trames_shared::Published::new(),
            identity: node.identity,
            state: MetadataCell::new(node),
            length: trames_shared::Published::new(),
            quota: trames_shared::Published::new(),
            symlink_page: Default::default(),
        }
    }
}
impl Inode {
    fn new(node: Node) -> Self {
        Self {
            live: Box::new(LiveInode::new(node)).into(),
            cold: MetadataCell::default(),
        }
    }
    fn bind_quota(&self, quota: &Arc<file_accounting::FileQuota>) -> Result<()> {
        if self.bind_deferred(quota) {
            return Ok(());
        }
        let quota = self.quota.get_or_publish(|| quota.clone());
        let node = self.borrow();
        if node.seals.is_none() && !node.volatile {
            if let Content::File(data) = &node.content {
                data.bind_quota(quota)?;
            }
        }
        Ok(())
    }
    fn borrow(&self) -> trames_shared::sync::RwLockReadGuard<'_, Node> {
        self.state.borrow()
    }
    fn try_borrow(&self) -> Option<trames_shared::sync::RwLockReadGuard<'_, Node>> {
        self.state.try_borrow()
    }
    fn borrow_mut(&self) -> InodeWrite<'_> {
        self.begin_edit(self.state.borrow_mut())
    }
    fn begin_edit<'a>(
        &'a self,
        mut state_guard: trames_shared::sync::RwLockWriteGuard<'a, Node>,
    ) -> InodeWrite<'a> {
        let canonical = state_guard.file_metadata();
        state_guard.mode = canonical.mode;
        state_guard.times = canonical.times;
        let before = state_guard.file_metadata_snapshot();
        InodeWrite {
            owner_cell: self,
            state_guard,
            before,
        }
    }
    fn length_for(&self, node: &Node) -> trames_shared::LogicalSize {
        self.length
            .get_or_publish(|| {
                let size = trames_shared::LogicalSize::new(0);
                if let Content::File(data) = &node.content {
                    size.follow(&data.logical_size())
                        .expect("acyclic lower inode sizes");
                }
                size.on_change(trames_memory::backing_changed);
                size
            })
            .clone()
    }
    fn logical_size(&self) -> trames_shared::LogicalSize {
        if let Some(size) = self.length.get() {
            return size.clone();
        }
        self.length_for(&self.borrow())
    }
}
struct InodeWrite<'a> {
    before: file_data::FileMeta,
    owner_cell: &'a Inode,
    state_guard: trames_shared::sync::RwLockWriteGuard<'a, Node>,
}
impl core::ops::Deref for InodeWrite<'_> {
    type Target = Node;
    fn deref(&self) -> &Node {
        &self.state_guard
    }
}
impl core::ops::DerefMut for InodeWrite<'_> {
    fn deref_mut(&mut self) -> &mut Node {
        &mut self.state_guard
    }
}
impl Drop for InodeWrite<'_> {
    fn drop(&mut self) {
        if let Content::File(data) = &self.state_guard.content {
            let after = self.state_guard.file_metadata_snapshot();
            data.activate_metadata(after);
            data.patch_metadata(self.before, after);
        }
        if self.state_guard.seals.is_none() {
            if let Content::File(data) = &self.state_guard.content {
                data.register_storage();
                if !self.state_guard.volatile {
                    if let Some(quota) = self.owner_cell.quota.get() {
                        // Already-published storage either retains its original charge or
                        // was admitted by filesystem_empty_data before replacement.
                        data.bind_quota(quota).expect("admitted inode storage");
                    }
                }
            }
        }
        if let Some(size) = self.owner_cell.length.get() {
            if let Content::File(data) = &self.state_guard.content {
                size.follow(&data.logical_size())
                    .expect("acyclic lower inode sizes");
            } else {
                size.store(0, Ordering::Relaxed);
            }
        }
    }
}
struct Node {
    identity: u64,
    record_locks: trames_shared::Published<Arc<locks::Records>>,
    whole_locks: trames_shared::Published<Arc<flock::Whole>>,
    notifications: inotify::Marks,
    // A validated name hint, not an authorization or lifetime cache. It follows
    // the inode and is not serialized; rename/unlink/bind-root changes miss.
    path_hint: trames_shared::state::Slot<Option<Arc<[u8]>>>,
    device: u64,
    content: Content,
    mode: u32,
    uid: u32,
    gid: u32,
    volatile: bool,
    inode: u64,
    links: u32,
    times: [storage::Timestamp; 3],
    seals: Option<u32>,
    xattrs: BTreeMap<Vec<u8>, Vec<u8>>,
}
#[cfg(test)]
trames_shared::thread_local! {static PATH_SEARCHES: Cell<usize> = const { Cell::new(0) };}
impl Node {
    fn stat_device(&self, mount: Option<&OpenMount>) -> u64 {
        mount
            .filter(|m| m.kind == mounts::Kind::Overlay)
            .map_or(self.device, |m| m.device())
    }
    fn file_metadata(&self) -> file_data::FileMeta {
        if let Content::File(data) = &self.content {
            if let Some(meta) = data.metadata() {
                return meta;
            }
        }
        self.file_metadata_snapshot()
    }
    fn file_metadata_snapshot(&self) -> file_data::FileMeta {
        file_data::FileMeta {
            gid: self.gid,
            mode: self.mode,
            times: self.times,
        }
    }
    fn path_in(&self, paths: &BTreeMap<Vec<u8>, NodeRef>, root: &[u8]) -> Option<Vec<u8>> {
        // Unnamed/open-unlinked objects have no namespace entry. Their inode
        // lifetime is independent of the directory tree, including memfd IPC.
        if self.links == 0 {
            return None;
        }
        let matches = |node: &NodeRef| {
            node.live
                .get()
                .is_some_and(|live| live.identity == self.identity)
        };
        if let Some(path) = self.path_hint.load().as_deref() {
            if mounts::below(path, root) && paths.get(path).is_some_and(matches) {
                return Some(path.to_vec());
            }
        }
        #[cfg(test)]
        PATH_SEARCHES.with(|count| count.set(count.get() + 1));
        let path = paths
            .iter()
            .find(|(path, node)| mounts::below(path, root) && matches(node))
            .map(|(path, _)| path.clone());
        drop(self.path_hint.replace(path.as_deref().map(Arc::from)));
        path
    }
}
#[derive(Clone)]
struct ResolvedInode {
    node: NodeRef,
    label: Vec<u8>,
    mount: Option<Arc<Mount>>,
    // Acceptance retains the original resource until its operation finishes.
    // Neither the inode cache nor a long-lived query view owns these leases.
    file: Option<Arc<SharedOpenDescription>>,
    #[cfg(all(feature = "hostfs", any(unix, target_os = "none")))]
    host_file: Option<Arc<hostfs::OpenFile>>,
    _image: Option<Arc<ExecutableFile>>,
    _directory: Option<Arc<mounts::MountUse>>,
}
impl ResolvedInode {
    fn fuse_entry(&self) -> Option<Arc<fuse::Entry>> {
        self.file
            .as_ref()
            .and_then(|file| match &file.control {
                Some(events::SharedControl::FuseFile(file)) => file.named_entry(),
                _ => None,
            })
            .or_else(|| fuse::Entry::directory(&self.node))
            .or_else(|| {
                self.mount
                    .as_ref()
                    .filter(|mount| Arc::ptr_eq(&mount.root, &self.node))?
                    .root_entry
                    .clone()
            })
    }
}
#[derive(Clone)]
struct MetadataTarget {
    path: ResolvedPath,
    node: NodeRef,
    _magic: Option<ResolvedInode>,
}
/// Keep the already accepted target only if this metadata attempt suspends on
/// an actual resource. Ordinary calls neither clone a path nor allocate a map.
struct MetadataRetry<'a> {
    target: Option<MetadataTarget>,
    slot: Option<&'a RefCell<Option<Box<MetadataTarget>>>>,
}
impl MetadataRetry<'_> {
    fn target(&self) -> &MetadataTarget {
        self.target.as_ref().expect("accepted metadata target")
    }
}
impl Drop for MetadataRetry<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.filter(|_| self.target.is_some()) {
            if resource_io::waiting() {
                *slot.borrow_mut() = self.target.take().map(Box::new);
            }
        }
    }
}
/// Mount information belonging to the same resolved path or open description as stat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatMount {
    pub id: u64,
    pub is_root: bool,
    mounted: bool,
}
impl StatMount {
    fn mounted(id: u64, is_root: bool) -> Self {
        Self {
            id,
            is_root,
            mounted: true,
        }
    }
    pub fn unique_id(self) -> Option<u64> {
        self.mounted.then_some(UNIQUE_MOUNT_ID_BASE + self.id)
    }
    fn for_open(open: &OpenDescription) -> Self {
        Self {
            id: Vfs::open_mount_id(open),
            mounted: open.mount.is_some(),
            is_root: open.mount.as_ref().is_some_and(|m| {
                open.node.as_ref().is_some_and(|n| Arc::ptr_eq(n, &m.root))
                    || m.kind == mounts::Kind::Nsfs && open.namespace_resource.is_some()
            }),
        }
    }
}

#[derive(Clone)]
enum ResolvedTarget {
    Inode(ResolvedInode),
    Descriptor(OpenHandle),
}
type ResolvedEntry = (ResolvedPath, Option<ResolvedTarget>);
#[derive(Clone, Copy)]
enum ResolveOperation<'a> {
    Fuse(fuse::PathOperation),
    ResumeFuse(fuse::PathOperation, bool),
    CaptureFuse(&'a RefCell<Option<fuse::PathPlan>>),
}
// One pathname walk, retained unchanged across a daemon wait. Ordinary paths
// construct this on the stack; credentials are captured only on suspension.
struct PathWalk {
    retry: Option<Box<fuse::PathRetry>>,
    root: ResolvedPath,
    current: ResolvedPath,
    boundary: Option<ResolvedPath>,
    parts: VecDeque<Vec<u8>>,
    trailing: bool,
    follow_final: bool,
    retain_magic: bool,
    policy: Resolve,
    stop_magic: bool,
    sequence: Option<u64>,
    climbed: bool,
    links: usize,
    credentials: Option<Box<Credentials>>,
    follow_start: bool,
}
struct Filesystem {
    shared_budget: trames_shared::SharedBudget,
    paths: path_cache::Index,
    live_inodes: Arc<()>,
    inodes: Vec<alloc::sync::Weak<Inode>>,
    next_inode: u64,
    limits: StorageLimits,
    disk: Option<Arc<storage::DiskStore>>,
    volume: Option<(VolumeSpace, u64)>,
}
impl Filesystem {
    // Only inode registrations hold weak references to this sentinel.
    // Last close drops the token even if the namespace weak entry remains.
    fn live_count(&self) -> usize {
        Arc::weak_count(&self.live_inodes)
    }
    fn register_inode(&mut self, node: &NodeRef) {
        self.inodes.push(Arc::downgrade(node));
        node.cold.borrow_mut().register(&self.live_inodes);
    }
    fn rollback_inodes(&mut self, keep: usize) {
        for node in self.inodes.drain(keep..).filter_map(|w| w.upgrade()) {
            node.cold.borrow_mut().unregister(&self.live_inodes);
        }
    }
    fn admit_inode(&mut self) -> Result<()> {
        let live = self.live_count();
        if live >= self.limits.nodes {
            return Err(Errno(28));
        }
        if self.inodes.len() >= self.limits.nodes || self.inodes.len() == self.inodes.capacity() {
            self.inodes.retain(|node| node.strong_count() != 0);
            let spare = live.min(self.limits.nodes - live).max(1);
            self.inodes.try_reserve(spare).map_err(|_| Errno(12))?;
        }
        Ok(())
    }
}
/// Process snapshot fields actually consumed by a proc lookup. Unknown paths
/// stay conservative; independent kernel endpoints never enumerate tasks/RSS.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct ProcRefresh(u16);
#[allow(non_upper_case_globals)]
impl ProcRefresh {
    pub const Independent: Self = Self(0);
    pub const Metadata: Self = Self(1);
    pub const Mappings: Self = Self(1 | 1 << 1);
    pub const Environment: Self = Self(1 | 1 << 2);
    pub const Auxiliary: Self = Self(1 | 1 << 3);
    pub const Arguments: Self = Self(1 | 1 << 4);
    pub const Descriptors: Self = Self(1 | 1 << 5);
    pub const Residency: Self = Self(1 | 1 << 6);
    /// Global host/quota accounting, distinct from an original task's RSS.
    pub const HostMemory: Self = Self(1 | 1 << 6 | 1 << 11);
    pub const Paths: Self = Self(1 | 1 << 7);
    pub const Namespaces: Self = Self(1 | 1 << 8);
    pub const Directories: Self = Self(1 | 1 << 10);
    const Content: Self = Self(1 << 9);
    pub const TerminalStat: Self = Self(1 | 1 << 6 | 1 << 12);
    pub const Full: Self = Self((1 << 13) - 1);

    fn includes(self, fields: Self) -> bool {
        self.0 & fields.0 == fields.0
    }
    pub fn for_path(path: &[u8]) -> Self {
        if [b"/cwd".as_slice(), b"/root"]
            .iter()
            .any(|tail| path.ends_with(tail))
        {
            return Self::Directories;
        }
        if path.ends_with(b"/exe") {
            return Self::Paths;
        }
        if path.split(|&c| c == b'/').any(|part| part == b"ns")
            || path.ends_with(b"/mounts")
            || path.ends_with(b"/mountinfo")
        {
            return Self::Namespaces;
        }
        if path == b"/proc/sys/fs/file-nr" {
            return Self::Descriptors;
        }
        if path == b"/proc/sys"
            || path.starts_with(b"/proc/sys/")
            || matches!(
                path,
                b"/proc/cpuinfo"
                    | b"/proc/cmdline"
                    | b"/proc/bootconfig"
                    | b"/proc/version"
                    | b"/proc/swaps"
                    | b"/proc/partitions"
                    | b"/proc/devices"
                    | b"/proc/diskstats"
                    | b"/proc/filesystems"
            )
        {
            return Self::Independent;
        }
        if path
            .split(|&c| c == b'/')
            .any(|part| matches!(part, b"fd" | b"fdinfo"))
        {
            return Self::Descriptors;
        }
        if path.split(|&c| c == b'/').any(|part| part == b"net") {
            // Network tables consult the target's original namespace directly.
            return Self::Metadata;
        }
        if path.ends_with(b"/cmdline") {
            return Self::Arguments;
        }
        if path.ends_with(b"/maps") {
            return Self::Mappings;
        }
        if path.ends_with(b"/environ") {
            return Self::Environment;
        }
        if path.ends_with(b"/auxv") {
            return Self::Auxiliary;
        }
        if matches!(path, b"/proc/stat" | b"/proc/uptime" | b"/proc/loadavg")
            || [b"/comm".as_slice(), b"/limits", b"/mounts", b"/mountinfo"]
                .iter()
                .any(|tail| path.ends_with(tail))
        {
            return Self::Metadata;
        }
        if path == b"/proc/meminfo" || path.ends_with(b"/oom_score") {
            return Self::HostMemory;
        }
        if path.ends_with(b"/stat") {
            return Self::TerminalStat;
        }
        if [
            b"/statm".as_slice(),
            b"/status",
            b"/smaps",
            b"/smaps_rollup",
        ]
        .iter()
        .any(|tail| path.ends_with(tail))
        {
            return Self::Residency;
        }
        // Directory traversal publishes identities first. The caller re-probes
        // a newly visible path before selecting its live data payload.
        Self::Metadata
    }
    /// A syscall can traverse a proc FD link into a different live payload.
    /// Keep exactly the union of dependencies. A descriptor-link traversal into
    /// maps/status must not also read unrelated argv/environment/auxiliary data.
    pub fn merge(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub fn arguments(self) -> bool {
        self.includes(Self::Arguments)
    }
    pub fn mappings(self) -> bool {
        self.includes(Self::Mappings)
    }
    pub fn environment(self) -> bool {
        self.includes(Self::Environment)
    }
    pub fn auxiliary(self) -> bool {
        self.includes(Self::Auxiliary)
    }
    pub fn descriptors(self) -> bool {
        self.includes(Self::Descriptors)
    }
    pub fn residency(self) -> bool {
        self.includes(Self::Residency)
    }
    pub fn terminal_stat(self) -> bool {
        self.includes(Self::TerminalStat)
    }
    pub fn host_memory(self) -> bool {
        self.includes(Self::HostMemory)
    }
    pub fn paths(self) -> bool {
        self.includes(Self::Paths)
    }
    pub fn namespaces(self) -> bool {
        self.includes(Self::Namespaces)
    }
    pub fn directories(self) -> bool {
        self.includes(Self::Directories)
    }
    pub fn content(self) -> bool {
        self.includes(Self::Content)
    }
    pub fn with_content(self) -> Self {
        self.merge(Self::Content)
    }
    pub fn lookup(self) -> Self {
        Self(self.0 & (1 | 1 << 5 | 1 << 7 | 1 << 8 | 1 << 10))
    }
}

// Path rendering is a read of the accepted mount graph and fs_struct.
// Observing a process through procfs never creates a task, namespace or fd table.
struct PathDisplay<'a> {
    task: Option<&'a Vfs>,
    fs: &'a FsHandle,
    paths: &'a fs_context::PathStore,
    mounts: &'a Option<MountNamespace>,
    mount_registry: &'a mounts::Registry,
    nodes: Option<Arc<MetadataCell<pseudo::PseudoNodes>>>,
}
impl Vfs {
    fn display(&self) -> PathDisplay<'_> {
        PathDisplay {
            task: Some(self),
            fs: &self.fs,
            paths: &self.context.paths,
            mounts: &self.mounts,
            mount_registry: &self.mount_registry,
            nodes: None,
        }
    }
}

pub struct Vfs {
    pub monotonic: trames_shared::monotonic::Monotonic,
    // Compatibility embedders retain their source at the original task root.
    // Resolver/control projections and forks get a fresh empty slot: copying
    // this into a resolver would close an actor -> Files -> VFS lifetime cycle.
    compat_uring_source: trames_shared::Published<Arc<dyn UringSource>>,
    signal_reader: RefCell<Option<Arc<dyn SignalReader>>>,
    task_namespace_publication: OnceCell<Arc<task_namespace::Publication>>,
    query: Option<path_queries::Authority>,
    network: trames_net::Network,
    native_services: Arc<trames_shared::Published<Arc<dyn DisplayService>>>,
    fs: FsHandle,
    fds: DescriptorTable,
    context: FsContext,
    uts: UtsNamespace,
    root_network: Arc<linux_namespace::RootNetwork>,
    path_bindings: ipc::PathBindings,
    ipc_namespace: Arc<linux_namespace::IpcNamespace>,
    pub sem_undo: sysv_semaphore::UndoMember,
    cgroup_namespace: Arc<linux_namespace::CgroupNamespace>,
    pid_ns: PidNamespace,
    pid_identity: Option<PidReference>,
    pid_children: PidNamespace,
    mounts: Option<MountNamespace>,
    mount_registry: mounts::Registry,
    detached_mounts: Arc<mounts::Retired>,
    pub credentials: Credentials,
    namei_policy: Arc<sysctl::NameiPolicy>,
    task_limit: TaskLimit,
    pseudo: Arc<MetadataCell<pseudo::PseudoFs>>,
    kernel_log: Arc<kernel_log::KernelLog>,
    binder: Arc<binder::Contexts>,
    cgroups: Arc<cgroup::Membership>,
    dumpable: Dumpable,
    pid: u32,
    lock_owner: u32,
    record_locks: Arc<locks::Registry>,
    file_size_limit: FileSizeLimit,
    memory_resource_limits: MemoryResourceLimits,
    file_size_signal: Cell<bool>,
    next_open: Arc<descriptor_factory::OpenIds>,
    proc_accessed: Cell<bool>,
    proc_refresh: Cell<ProcRefresh>,
    source_observed: Cell<Option<proc_source::Observation>>,
    ptys: Arc<pty::registry::Registry<Pty>>,
    embedding_terminal: Arc<trames_shared::Published<Arc<Pty>>>,
    controlling: trames_shared::Published<Arc<pty::ControllingTerminal>>,
    terminal_task: trames_shared::Published<Arc<dyn pty::TerminalTask>>,
    bridge: Option<Arc<dyn trames_bridge::Device>>,
}
impl Clone for Vfs {
    fn clone(&self) -> Self {
        self.clone_with_files(false)
    }
}
impl Vfs {
    /// Environment-owned host controls retain the original namespace/network,
    /// without holding guest task custody or extending any guest OFD lifetime.
    pub fn host_control_view(&self) -> Self {
        let mut view = self.clone();
        view.fds = DescriptorTable::default();
        view.controlling = Default::default();
        view.embedding_terminal = Default::default();
        view.pid_identity = None;
        view
    }
    pub fn task_signal(&self) -> Option<Arc<dyn TaskSignal>> {
        self.signal_reader.borrow().as_ref()?.task_signal()
    }
    pub fn signal_reader(&self) -> Option<Arc<dyn SignalReader>> {
        self.signal_reader.borrow().clone()
    }
    pub fn bind_signal_reader(&self, reader: Arc<dyn SignalReader>) {
        let mut current = self.signal_reader.borrow_mut();
        if current.as_ref().is_none_or(|r| !Arc::ptr_eq(r, &reader)) {
            *current = Some(reader);
        }
    }
    pub fn descriptor_limit(&self) -> u32 {
        self.fds.limit()
    }
    pub fn set_descriptor_limit(&self, limit: u32) {
        self.fds.set_limit(limit.min(MAX_FDS));
    }
    pub fn share_descriptor_limit(&mut self, other: &Self) {
        self.fds.share_limit(&other.fds);
    }
    pub fn shared_files(&self) -> SharedFiles {
        self.query
            .as_ref()
            .map_or_else(|| self.fds.worker_membership(), |q| q.files.clone())
    }
    /// Clone task context while choosing the Linux FD ownership domain.
    /// CLONE_FILES never allocates a temporary private FD map or flag cells.
    pub fn clone_with_files(&self, shared: bool) -> Self {
        self.clone_with_resources(shared, false)
    }
    pub fn clone_with_resources(&self, shared_files: bool, shared_fs: bool) -> Self {
        self.project_resources(shared_files, shared_fs, None)
    }
    // A resolver observes the original Files, fs and limits. Only a task fork
    // owns another membership, signal target or pid reference.
    fn project_resources(
        &self,
        shared_files: bool,
        shared_fs: bool,
        resolver: Option<path_queries::Authority>,
    ) -> Self {
        let observing = resolver.is_some();
        Self {
            compat_uring_source: Default::default(),
            signal_reader: if observing {
                Default::default()
            } else {
                self.signal_reader.clone()
            },
            task_namespace_publication: OnceCell::new(),
            query: resolver.or_else(|| self.query.clone()),
            network: self.network.clone(),
            native_services: self.native_services.clone(),
            fs: self.fs.clone(),
            fds: if observing {
                DescriptorTable::default()
            } else if shared_files {
                self.fds.shared()
            } else {
                self.fds.clone()
            },
            context: if observing {
                self.context.observer()
            } else if shared_fs {
                self.context.shared()
            } else {
                self.context.clone()
            },
            uts: self.uts.clone(),
            root_network: self.root_network.clone(),
            path_bindings: self.path_bindings.clone(),
            ipc_namespace: self.ipc_namespace.clone(),
            sem_undo: self.sem_undo.clone(),
            cgroup_namespace: self.cgroup_namespace.clone(),
            pid_ns: self.pid_ns.clone(),
            pid_identity: if observing {
                None
            } else {
                self.pid_identity.clone()
            },
            pid_children: self.pid_children.clone(),
            mounts: self.mounts.clone(),
            mount_registry: self.mount_registry.clone(),
            detached_mounts: self.detached_mounts.clone(),
            credentials: self.credentials.clone(),
            namei_policy: self.namei_policy.clone(),
            task_limit: self.task_limit.clone(),
            // A live source fills runtime for one reader and one lookup.
            // Keep it in the same ownership domain as source_observed, even
            // on fork, CLONE_FILES and the deferred exec path. The resolver
            // projection shares the inode cache, source and global controls.
            // Static embedders still publish one shared runtime snapshot.
            pseudo: if observing || self.pseudo.borrow().source.is_some() {
                self.resolver_pseudo()
            } else {
                self.pseudo.clone()
            },
            kernel_log: self.kernel_log.clone(),
            binder: self.binder.clone(),
            cgroups: self.cgroups.clone(),
            dumpable: self.dumpable.clone(),
            pid: self.pid,
            lock_owner: self.lock_owner,
            record_locks: self.record_locks.clone(),
            file_size_limit: if observing {
                self.file_size_limit.clone()
            } else {
                self.file_size_limit.fork()
            },
            memory_resource_limits: if observing {
                self.memory_resource_limits.clone()
            } else {
                self.memory_resource_limits.fork()
            },
            file_size_signal: Cell::new(!observing && self.file_size_signal.get()),
            monotonic: self.monotonic.clone(),
            next_open: self.next_open.clone(),
            proc_accessed: Cell::new(!observing && self.proc_accessed.get()),
            proc_refresh: if observing {
                Cell::new(ProcRefresh::Independent)
            } else {
                self.proc_refresh.clone()
            },
            source_observed: Cell::new(None),
            ptys: self.ptys.clone(),
            embedding_terminal: self.embedding_terminal.clone(),
            controlling: if observing {
                trames_shared::Published::from(self.controlling_state())
            } else {
                self.controlling.get().map_or_else(Default::default, |s| {
                    trames_shared::Published::from(Arc::new(s.fork()))
                })
            },
            terminal_task: if observing {
                self.terminal_task.clone()
            } else {
                Default::default()
            },
            bridge: self.bridge.clone(),
        }
    }
}

impl Vfs {
    fn empty(fs: FsHandle) -> Self {
        let pid_ns = PidNamespace::default();
        let root_network = Arc::new(linux_namespace::RootNetwork::default());
        let network = root_network.stack();
        let mount_registry = mounts::Registry::default();
        let mut context = FsContext::default();
        context.paths.registry = mount_registry.clone();
        Self {
            signal_reader: RefCell::new(None),
            compat_uring_source: Default::default(),
            task_namespace_publication: OnceCell::new(),
            query: None,
            network,
            native_services: Arc::default(),
            fs,
            fds: DescriptorTable::default(),
            context,
            uts: UtsNamespace::default(),
            root_network,
            path_bindings: ipc::PathBindings::default(),
            ipc_namespace: Arc::default(),
            sem_undo: Default::default(),
            cgroup_namespace: Arc::default(),
            pid_ns: pid_ns.clone(),
            pid_identity: None,
            pid_children: pid_ns,
            mounts: None,
            mount_registry,
            detached_mounts: Arc::default(),
            credentials: Credentials::default(),
            namei_policy: Arc::default(),
            task_limit: TaskLimit::default(),
            pseudo: Arc::new(MetadataCell::new(pseudo::PseudoFs::default())),
            kernel_log: Arc::default(),
            binder: Arc::default(),
            cgroups: Arc::default(),
            dumpable: Dumpable::default(),
            pid: 1,
            ptys: Arc::default(),
            embedding_terminal: Arc::default(),
            controlling: Default::default(),
            terminal_task: Default::default(),
            lock_owner: 1,
            record_locks: Arc::default(),
            file_size_limit: FileSizeLimit::default(),
            memory_resource_limits: MemoryResourceLimits::default(),
            file_size_signal: Cell::new(false),
            monotonic: Default::default(),
            next_open: Arc::new(descriptor_factory::OpenIds::default()),
            proc_accessed: Cell::new(false),
            proc_refresh: Cell::new(ProcRefresh::Independent),
            source_observed: Cell::new(None),
            bridge: None,
        }
    }
}

impl Vfs {
    /// Start a separate program in this environment, with only new standard
    /// streams. A normal fork duplicates the table but shares its open file
    /// descriptions, including the first console bound to each stream.
    pub fn with_fresh_stdio(&self) -> Self {
        let mut child = self.host_control_view();
        child.initialize_stdio();
        child
    }

    fn initialize_stdio(&mut self) {
        for (fd, kind, flags) in [
            (0, FdKind::Stdin, 0),
            (1, FdKind::Stdout, 1),
            (2, FdKind::Stderr, 1),
        ] {
            self.fds.insert(
                fd,
                Descriptor {
                    open: OpenHandle::new(OpenDescription {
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
                            namespace_resource: None,
                            landlock_denied: 0,
                            link_credentials: None,
                            file_authority: Default::default(),
                            epoll_parents: Default::default(),
                            socket_namespace: None,
                            control: None,
                            read_node: None,
                            id: self.open_id(),
                            owner: (self.credentials.fsuid, self.credentials.fsgid),
                            kind,
                            flags: flags.into(),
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
                        namespace: None,
                        mount: None,
                    }),
                    cloexec: (false).into(),
                },
            );
        }
    }
}

impl Default for Vfs {
    fn default() -> Self {
        let mut v = Self::empty(FsHandle::new(Filesystem {
            shared_budget: trames_shared::SharedBudget::default(),
            paths: BTreeMap::new().into(),
            live_inodes: Arc::new(()),
            inodes: Vec::new(),
            next_inode: 1,
            limits: StorageLimits::memory(),
            disk: None,
            volume: None,
        }));
        v.insert(b"/".to_vec(), Content::Directory, 0o40755)
            .expect("root");
        let root = v.node(b"/").expect("root inode");
        v.context.paths.edit(fs_context::Update::Cwd, |paths| {
            paths.cwd_node = Some(root.clone())
        });
        v.insert(b"/dev".to_vec(), Content::Directory, 0o40755)
            .expect("dev");
        v.insert(b"/dev/null".to_vec(), Content::Null, 0o20666)
            .expect("null");
        v.initialize_stdio();
        v.initialize_mounts().expect("initial mount namespace");
        v
    }
}
mod descriptor_ops;
mod directory_ops;
mod file_ops;
mod namespace_edit;
mod namespace_lookup;
mod open_ops;
mod stat_ops;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fresh_stdio_shares_filesystem_but_no_console_or_extra_fds() {
        let mut root = Vfs::default();
        root.import_file(b"/data", b"shared".to_vec()).unwrap();
        let other = root.open_at(AT_FDCWD, b"/data", 0, 0).unwrap();
        let mut child = root.with_fresh_stdio();
        let provider: Arc<dyn ConsoleIo> = Arc::new(CapturedConsole::default());
        child.bind_console(provider.clone());
        for fd in 0..=2 {
            assert!(Arc::ptr_eq(&provider, &child.bound_console(fd).unwrap()));
            assert!(root.bound_console(fd).is_none());
        }
        assert!(child.descriptor(other).is_err());
        assert!(root.descriptor(other).is_ok());
        child.unlink_at(AT_FDCWD, b"/data", false).unwrap();
        assert!(root.open_at(AT_FDCWD, b"/data", 0, 0).is_err());
    }

    #[test]
    fn reverse_path_hint_validates_rename_unlink_and_replacement_inode() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/tree", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/tree/dir", 0o755).unwrap();
        v.chdir(b"/tree/dir").unwrap();
        assert_eq!(v.cwd().unwrap(), b"/tree/dir");
        v.rename_at(AT_FDCWD, b"/tree", AT_FDCWD, b"/moved", 0)
            .unwrap();
        assert_eq!(v.cwd().unwrap(), b"/moved/dir");
        v.import_file(b"/moved/file", b"old".to_vec()).unwrap();
        v.link_at(AT_FDCWD, b"/moved/file", AT_FDCWD, b"/alias")
            .unwrap();
        let node = v
            .node(&v.resolve(AT_FDCWD, b"/moved/file").unwrap())
            .unwrap();
        assert!(node
            .borrow()
            .path_in(&v.fs.borrow().paths, b"/moved")
            .is_some());
        v.unlink_at(AT_FDCWD, b"/moved/file", false).unwrap();
        v.import_file(b"/moved/file", b"replacement".to_vec())
            .unwrap();
        assert_eq!(
            node.borrow().path_in(&v.fs.borrow().paths, b"/"),
            Some(b"/alias".to_vec())
        );
        v.unlink_at(AT_FDCWD, b"/alias", false).unwrap();
        assert_eq!(node.borrow().path_in(&v.fs.borrow().paths, b"/"), None);
    }
    #[test]
    fn reverse_path_hint_cannot_escape_a_bind_root_through_a_hardlink() {
        let mut v = Vfs::default();
        v.mkdir_at(AT_FDCWD, b"/inside", 0o755).unwrap();
        v.mkdir_at(AT_FDCWD, b"/view", 0o755).unwrap();
        v.import_file(b"/outside", b"same inode".to_vec()).unwrap();
        v.link_at(AT_FDCWD, b"/outside", AT_FDCWD, b"/inside/file")
            .unwrap();
        let node = v.node(&v.resolve(AT_FDCWD, b"/outside").unwrap()).unwrap();
        // Prime a valid path from outside the later bind mount root.
        assert_eq!(
            node.borrow().path_in(&v.fs.borrow().paths, b"/outside"),
            Some(b"/outside".to_vec())
        );
        v.mount(Some(b"/inside"), b"/view", None, 4096, None)
            .unwrap();
        let mount = v.resolve(AT_FDCWD, b"/view").unwrap().mount.unwrap();
        assert_eq!(mount.key_of(&node), Some(b"/inside/file".to_vec()));
        v.unlink_at(AT_FDCWD, b"/inside/file", false).unwrap();
        assert_eq!(mount.key_of(&node), None);
        assert!(v.stat_at(AT_FDCWD, b"/outside").is_ok());
    }
    #[test]
    fn paths_cannot_escape_root_or_traverse_regular_files() {
        let mut v = Vfs::default();
        v.import_file(b"/data/file", b"data".to_vec()).unwrap();
        assert_eq!(
            v.resolve(AT_FDCWD, b"/../../data/./file").unwrap(),
            b"/data/file"
        );
        assert_eq!(v.resolve(AT_FDCWD, b"/data/file/../file"), Err(Errno(20)));
        assert_eq!(v.resolve(9, b"relative"), Err(Errno(9)));
        assert_eq!(v.resolve(9, b"/data/file").unwrap(), b"/data/file");
    }
    #[test]
    fn open_read_seek_write_and_fd_reuse() {
        let mut v = Vfs::default();
        v.import_file(b"/file", b"abc".to_vec()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
        assert_eq!(fd, 3);
        assert_eq!(v.read(fd, 2).unwrap(), b"ab");
        v.seek(fd, -1, 1).unwrap();
        v.write(fd, b"Z").unwrap();
        v.seek(fd, 0, 0).unwrap();
        assert_eq!(v.read(fd, 9).unwrap(), b"aZc");
        v.close(0).unwrap();
        assert_eq!(v.open_at(AT_FDCWD, b"/file", 0, 0).unwrap(), 0);
        assert_eq!(
            v.open_at(AT_FDCWD, b"/file", O_DIRECTORY, 0),
            Err(Errno(20))
        );
    }
    #[test]
    fn directory_entries_are_aligned_and_continue_after_small_buffers() {
        let mut v = Vfs::default();
        v.import_file(b"/a/z", vec![1]).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/a", O_DIRECTORY, 0).unwrap();
        assert_eq!(v.getdents(fd, 1), Err(Errno(22)));
        let first = v.getdents(fd, 24).unwrap();
        assert_eq!(first.len(), 24);
        assert_eq!(first[19], b'.');
        let rest = v.getdents(fd, 4096).unwrap();
        assert_eq!(rest.len(), 48);
        assert_eq!(rest[43], b'z');
        assert!(v.getdents(fd, 4096).unwrap().is_empty());
    }
    #[test]
    fn append_null_and_storage_limit() {
        let mut v = Vfs::default();
        v.set_storage_limits(StorageLimits {
            file_bytes: 16 << 20,
            ..StorageLimits::memory()
        })
        .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/new", 0x441, 0o644).unwrap();
        v.write(fd, b"a").unwrap();
        v.seek(fd, 0, 0).unwrap();
        v.write(fd, b"b").unwrap();
        let read = v.open_at(AT_FDCWD, b"/new", 0, 0).unwrap();
        assert_eq!(v.read(read, 9).unwrap(), b"ab");
        v.seek(fd, 16 << 20, 0).unwrap(); // append resets position, so test a separate descriptor.
        let plain = v.open_at(AT_FDCWD, b"/new", 1, 0).unwrap();
        v.seek(plain, 16 << 20, 0).unwrap();
        assert_eq!(v.write(plain, b"x"), Err(Errno(28)));
        assert_eq!(v.allocated_bytes(), 2);
        let null = v.open_at(AT_FDCWD, b"/dev/null", 2, 0).unwrap();
        assert_eq!(v.write(null, b"abc").unwrap(), 3);
        assert!(v.read(null, 99).unwrap().is_empty());
    }

    #[test]
    fn imports_do_not_leave_partial_directories_at_the_node_limit() {
        let mut v = Vfs::default();
        v.set_storage_limits(StorageLimits {
            nodes: 1024,
            ..StorageLimits::memory()
        })
        .unwrap();
        for index in 0..1024 - 3 {
            v.import_file(format!("/f{index}").as_bytes(), Vec::new())
                .unwrap();
        }
        assert_eq!(
            v.import_file(b"/new/parent/file", Vec::new()),
            Err(Errno(28))
        );
        assert_eq!(v.stat_at(AT_FDCWD, b"/new"), Err(Errno(2)));
    }

    #[test]
    fn directory_search_permissions_and_zero_length_writes() {
        let mut v = Vfs::default();
        v.chown_at(AT_FDCWD, b"/", 1000, 1000, false).unwrap();
        v.credentials = Credentials::user(1000, 1000);
        v.mkdir_at(AT_FDCWD, b"/hidden", 0o400).unwrap();
        assert_eq!(
            v.open_at(AT_FDCWD, b"/hidden/file", 0x41, 0o600),
            Err(Errno(13))
        );
        let fd = v.open_at(AT_FDCWD, b"/empty", 0x41, 0).unwrap();
        v.seek(fd, 1_000_000, 0).unwrap();
        assert_eq!(v.write(fd, b"").unwrap(), 0);
        assert_eq!(v.allocated_bytes(), 0);
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;
    #[test]
    fn fd_authority_keeps_live_shared_status_and_independent_cloexec_changes() {
        let mut parent = Vfs::default();
        parent.import_file(b"/file", Vec::new()).unwrap();
        let fd = parent
            .open_at(AT_FDCWD, b"/file", 2 | O_CLOEXEC, 0)
            .unwrap();
        let mut child = parent.clone();
        let old = parent.fd_flags_snapshot();
        assert_eq!(query_fd_flags(old.get(fd).unwrap(), 1), Ok(1));
        child.set_status_flags(fd, 2 | O_NONBLOCK).unwrap();
        assert_eq!(
            query_fd_flags(parent.fd_flags_snapshot().get(fd).unwrap(), 3),
            Ok((2 | O_NONBLOCK | O_LARGEFILE) as u64)
        );
        assert_eq!(
            query_fd_flags(old.get(fd).unwrap(), 3),
            Ok((2 | O_NONBLOCK | O_LARGEFILE) as u64)
        );
        child.set_cloexec(fd, false).unwrap();
        assert_eq!(
            query_fd_flags(child.fd_flags_snapshot().get(fd).unwrap(), 1),
            Ok(0)
        );
        assert_eq!(
            query_fd_flags(parent.fd_flags_snapshot().get(fd).unwrap(), 1),
            Ok(1)
        );
        let duplicate = parent.dup(fd, 20, false).unwrap();
        assert_eq!(child.fd_flags_snapshot().get(duplicate), Err(Errno(9)));
        child.share_descriptors_from(&parent);
        assert_eq!(
            child.fd_flags_snapshot().get(duplicate),
            parent.fd_flags_snapshot().get(duplicate)
        );
        parent.close_exec();
        assert_eq!(parent.fd_flags_snapshot().get(fd), Err(Errno(9)));
        assert!(parent.fd_flags_snapshot().get(duplicate).is_ok());
        assert_eq!(parent.fd_flags_snapshot().get(u32::MAX), Err(Errno(9)));
    }
    #[test]
    fn stream_admission_follows_shared_fd_edits_and_independent_forks() {
        let mut parent = Vfs::default();
        let original = parent.stream_descriptors();
        let mut peer = parent.clone();
        let [read, write] = parent.pipe(0).unwrap();
        let streams = parent.stream_descriptors();
        assert_ne!(streams, original);
        assert_eq!(peer.stream_descriptors(), original);
        peer.share_descriptors_from(&parent);
        assert_eq!(peer.stream_descriptors(), streams);
        let duplicate = parent.dup(write, 20, true).unwrap();
        assert_ne!(parent.stream_descriptors(), streams);
        parent.close_exec();
        assert_eq!(parent.stream_descriptors(), streams);
        assert_eq!(parent.fd_kind(duplicate), Err(Errno(9)));
        parent.close(read).unwrap();
        assert_ne!(parent.stream_descriptors(), streams);
        assert_eq!(peer.stream_descriptors(), parent.stream_descriptors());
        parent.detach_file_table();
        assert!(parent.stream_descriptors().iter().all(|word| *word == 0));
    }
    #[test]
    fn shared_file_table_observes_edits_after_repeated_unchanged_syncs() {
        let mut parent = Vfs::default();
        parent.import_file(b"/file", b"abcd".to_vec()).unwrap();
        let fd = parent.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
        let mut peer = parent.clone();
        for _ in 0..8 {
            peer.share_descriptors_from(&parent);
        }
        assert_eq!(peer.read(fd, 1).unwrap(), b"a");
        assert_eq!(parent.read(fd, 1).unwrap(), b"b");
        parent.set_status_flags(fd, 2 | O_NONBLOCK).unwrap();
        assert_ne!(peer.flags(fd).unwrap() & O_NONBLOCK, 0);
        let copy = parent.dup(fd, 20, true).unwrap();
        parent.close(fd).unwrap();
        peer.share_descriptors_from(&parent);
        assert_eq!(peer.fd_kind(fd), Err(Errno(9)));
        assert_eq!(peer.read(copy, 1).unwrap(), b"c");
        peer.set_cloexec(copy, false).unwrap();
        parent.share_descriptors_from(&peer);
        parent.close_exec();
        assert_eq!(parent.read(copy, 1).unwrap(), b"d");
        peer.close_all();
        parent.share_descriptors_from(&peer);
        assert_eq!(parent.fd_kind(copy), Err(Errno(9)));
    }
    #[test]
    fn independent_fork_edits_cannot_share_a_file_table_version() {
        let mut parent = Vfs::default();
        parent.import_file(b"/file", vec![]).unwrap();
        let fd = parent.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
        let mut left = parent.clone();
        let mut right = parent.clone();
        left.set_cloexec(fd, true).unwrap();
        let copy = right.dup(fd, 20, false).unwrap();
        // Equally many edits on independent forks must not look unchanged.
        right.share_descriptors_from(&left);
        assert_eq!(right.fd_kind(copy), Err(Errno(9)));
        assert_ne!(right.flags(fd).unwrap() & O_CLOEXEC, 0);
        assert_eq!(parent.flags(fd).unwrap() & O_CLOEXEC, 0);
        right.detach_file_table();
        left.share_descriptors_from(&right);
        assert_eq!(left.fd_kind(fd), Err(Errno(9)));
        assert!(parent.fd_kind(fd).is_ok());
    }
    #[test]
    fn fork_shares_storage_and_open_position_but_not_descriptor_table() {
        let mut parent = Vfs::default();
        parent.import_file(b"/file", b"abcd".to_vec()).unwrap();
        let fd = parent.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
        let mut child = parent.clone();
        assert_eq!(child.read(fd, 1).unwrap(), b"a");
        assert_eq!(parent.read(fd, 1).unwrap(), b"b");
        child.close(fd).unwrap();
        assert_eq!(parent.read(fd, 1).unwrap(), b"c");
        child.open_at(AT_FDCWD, b"/child", 0x41, 0o600).unwrap();
        assert!(parent.stat_at(AT_FDCWD, b"/child").is_ok());
        child.chdir(b"/dev").unwrap();
        assert_eq!(parent.cwd().unwrap(), b"/");
    }
    #[test]
    fn dup_and_fork_share_status_flags_but_cloexec_is_per_descriptor() {
        let mut parent = Vfs::default();
        parent.import_file(b"/file", vec![]).unwrap();
        let fd = parent.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
        let duplicate = parent.dup(fd, 10, true).unwrap();
        let mut child = parent.clone();
        child.set_status_flags(fd, 2 | 0x400).unwrap();
        assert_ne!(parent.flags(duplicate).unwrap() & 0x400, 0);
        child.set_cloexec(fd, true).unwrap();
        assert_eq!(parent.flags(fd).unwrap() & O_CLOEXEC, 0);
        child.close_exec();
        assert_eq!(child.fd_kind(fd), Err(Errno(9)));
        assert!(parent.fd_kind(fd).is_ok());
        assert_eq!(child.fd_kind(duplicate), Err(Errno(9)));
    }
    #[test]
    fn pipe_eof_waits_for_last_shared_writer_and_broken_pipe_for_last_reader() {
        let mut parent = Vfs::default();
        let [r, w] = parent.pipe(0).unwrap();
        let mut child = parent.clone();
        parent.close(w).unwrap();
        assert_eq!(parent.read(r, 1), Err(Errno(11)));
        child.write(w, b"x").unwrap();
        child.close(w).unwrap();
        assert_eq!(parent.read(r, 1).unwrap(), b"x");
        assert!(parent.read(r, 1).unwrap().is_empty());
        let [r, w] = parent.pipe(0).unwrap();
        let mut child = parent.clone();
        parent.close(r).unwrap();
        assert_eq!(parent.write(w, b"x").unwrap(), 1);
        child.close(r).unwrap();
        assert_eq!(parent.write(w, b"x"), Err(Errno(32)));
    }
    #[test]
    fn pipe_small_writes_are_atomic_under_backpressure() {
        let mut v = Vfs::default();
        let [r, w] = v.pipe(O_NONBLOCK).unwrap();
        assert_eq!(v.write(w, &vec![7; PIPE_CAPACITY]).unwrap(), PIPE_CAPACITY);
        assert_eq!(v.poll(r, 1), 1);
        assert_eq!(v.poll(w, 4), 0);
        assert_eq!(v.read(r, 1).unwrap(), vec![7]);
        assert_eq!(v.write(w, b"ab"), Err(Errno(11)));
        assert_eq!(
            v.read(r, PIPE_CAPACITY).unwrap(),
            vec![7; PIPE_CAPACITY - 1]
        );
        v.close(w).unwrap();
        assert_eq!(v.poll(r, 1), 16); // Linux reports HUP, with no data readiness.
    }
    #[test]
    fn unlink_keeps_open_file_and_quota_until_last_close() {
        let mut v = Vfs::default();
        v.import_file(b"/file", b"abc".to_vec()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/file", 0, 0).unwrap();
        v.unlink_at(AT_FDCWD, b"/file", false).unwrap();
        assert_eq!(v.stat_at(AT_FDCWD, b"/file"), Err(Errno(2)));
        assert_eq!(v.allocated_bytes(), 3);
        assert_eq!(v.read(fd, 3).unwrap(), b"abc");
        v.close(fd).unwrap();
        assert_eq!(v.allocated_bytes(), 0);
    }
    #[test]
    fn failed_dup3_does_not_close_the_target() {
        let mut v = Vfs::default();
        let old = v.fd_kind(1).unwrap();
        assert_eq!(v.dup3(200, 1, 0), Err(Errno(9)));
        assert_eq!(v.fd_kind(1).unwrap(), old);
        assert_eq!(v.dup3(1, 1, 0), Err(Errno(22)));
    }
}

#[cfg(test)]
mod permission_tests {
    use super::*;
    #[test]
    fn retained_inode_state_is_send_and_sync_without_manual_trait_overrides() {
        fn shared<T: Send + Sync>() {}
        shared::<Inode>();
        shared::<mapped::MappedData>();
        shared::<SharedOpenDescription>();
    }
    #[test]
    fn inode_metadata_and_last_lease_survive_owner_drop_on_another_worker() {
        let mut v = Vfs::default();
        let fd = v.open_at(AT_FDCWD, b"/shared-inode", 0x42, 0o600).unwrap();
        let inode = v
            .descriptor(fd)
            .unwrap()
            .open
            .borrow()
            .node
            .clone()
            .unwrap();
        let weak = Arc::downgrade(&inode);
        {
            let mut node = inode.borrow_mut();
            node.uid = 0;
            node.gid = !0;
        }
        drop(v);
        std::thread::scope(|scope| {
            let writer = inode.clone();
            scope.spawn(move || {
                for uid in 1..=2000 {
                    let mut node = writer.borrow_mut();
                    node.uid = uid;
                    node.gid = !uid;
                }
            });
            for _ in 0..2000 {
                let node = inode.borrow();
                assert_eq!(node.gid, !node.uid);
            }
        });
        std::thread::spawn(move || drop(inode)).join().unwrap();
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn directory_mutations_require_parent_write_and_import_uses_canonical_path() {
        let mut v = Vfs::default();
        v.chown_at(AT_FDCWD, b"/", 1000, 1000, false).unwrap();
        v.credentials = Credentials::user(1000, 1000);
        v.mkdir_at(AT_FDCWD, b"/readonly", 0o555).unwrap();
        assert_eq!(
            v.open_at(AT_FDCWD, b"/readonly/new", 0x41, 0o600),
            Err(Errno(13))
        );
        assert_eq!(
            v.mkdir_at(AT_FDCWD, b"/readonly/sub", 0o755),
            Err(Errno(13))
        );
        v.import_executable(b"/readonly//program", vec![1]).unwrap();
        assert_eq!(v.executable(b"/readonly/program").unwrap(), vec![1]);
        assert_eq!(
            v.unlink_at(AT_FDCWD, b"/readonly/program", false),
            Err(Errno(13))
        );
    }
}

#[cfg(test)]
mod shared_control_tests;

#[cfg(test)]
mod file_work_tests;

#[cfg(test)]
mod task_transfer;
