// SPDX-License-Identifier: GPL-3.0-or-later
use super::{errno, io_errno, OutputFd, SyscallOutcome, MAX_WRITE};
use crate::LinuxMemoryAbi;
use trames_execution::memory::mapping::{self, AnonymousEdit};
use trames_execution::{Aarch64Abi, Registers};
use trames_memory::{
    Access, CpuMemory, MappingProgress, Memory, MemoryError, Permissions, UserMemoryAccess,
    ADDRESS_LIMIT, PAGE_SIZE,
};
use trames_shared::prelude::*;
use trames_vfs::{Errno, FdKind, Vfs, MAX_PATH};

type Result<T> = core::result::Result<T, Errno>;
use trames_kernel::files::iovec::{self, Vector as VectorImport};

// Keep anonymous PROT_NONE cages/stacks away from the ordinary mmap cursor.
// Otherwise a large virtual-only reservation scatters subsequent small heap
// regions, making allocators such as Scudo scan vast empty spans on release.
// Memory's sparse reservation table finds/reuses holes without committing RAM.
const RESERVATION_BASE: u64 = 0x4000_0000_0000;

/// ABI preflight and the original file selected for one mmap. A source worker
/// retains this while its byte scope is paused; resuming never looks up the FD
/// again. Address-space custody must cover prepare through final application.
pub struct MmapPlan {
    address: u64,
    length: u64,
    offset: u64,
    flags: u64,
    permissions: Permissions,
    write_only: bool,
    reservation: bool,
    advance_cursor: bool,
    file: Option<trames_vfs::MappingFile>,
    layout: Option<alloc::sync::Arc<trames_memory::layout::Layout>>,
    lease: Option<trames_memory::layout::LayoutRead>,
}
struct PendingMmap {
    args: [u64; 6],
    plan: Result<MmapPlan>,
    waited: bool,
    wake: Option<(
        alloc::sync::Arc<trames_shared::IoSignal>,
        Vec<trames_shared::IoSubscription>,
    )>,
}
impl MmapPlan {
    fn anonymous_edit(&self) -> AnonymousEdit {
        let replace = self.flags & 0x10 != 0;
        if self.reservation {
            AnonymousEdit::Reserve { replace }
        } else {
            AnonymousEdit::Map {
                permissions: self.permissions,
                replace,
            }
        }
    }
    pub fn layout(&self) -> Option<&alloc::sync::Arc<trames_memory::layout::Layout>> {
        self.layout.as_ref()
    }
    pub fn try_admit(&mut self, owner: trames_memory::MemoryReport) -> bool {
        let Some(layout) = &self.layout else {
            return true;
        };
        if self.lease.is_none() {
            self.lease = layout.try_read(owner);
        }
        self.lease.is_some()
    }
}

pub struct Linux {
    pub vdso_clock: Option<alloc::sync::Arc<crate::vdso::Clock>>,
    pub aio: crate::Aio,
    pub(crate) batch_pipe_signal: bool,
    pub(crate) file_executor: Option<alloc::sync::Arc<dyn crate::FileExecutor>>,
    pub(crate) file_layouts: Option<alloc::sync::Arc<crate::FileLayouts>>,
    mmap_pending: Option<PendingMmap>,
    pub(crate) uring_clock: trames_shared::time::Instant,
    pub(crate) boot_clock: trames_shared::boottime::Boottime,
    pub(crate) uring_actor:
        alloc::sync::Arc<trames_shared::Published<alloc::sync::Arc<crate::UringActor>>>,
    pub(crate) uring_enters: alloc::collections::BTreeMap<u32, crate::uring::SoloEnter>,
    task_copies: alloc::collections::BTreeMap<u32, crate::TaskCopyCall>,
    pub(crate) ioctl_calls: alloc::collections::BTreeMap<u32, crate::direct::ioctl_control::Solo>,
    pub vfs: Vfs,
    pub trace: bool,
    /// Initial session capacity for guest processes and threads. Jobs and
    /// stacks remain demand allocated; this does not create host CPU workers.
    pub task_limit: usize,
    pub arguments: Vec<Vec<u8>>,
    pub environment: Vec<Vec<u8>>,
    pub executable_path: Vec<u8>,
    pub executing_file: Option<alloc::sync::Arc<trames_vfs::ExecutingFile>>,
    pub executable_file: Option<alloc::sync::Arc<trames_vfs::ExecutableFile>>,
    pub memory_policy: alloc::sync::Arc<crate::TaskMemoryPolicy>,
    pub session_keys: trames_vfs::SessionKeys,
    pub personality: crate::TaskPersonality,
    pub command_name: trames_vfs::TaskName,
    pub argument_pointers: Vec<u64>,
    pub auxiliary: alloc::sync::Arc<Vec<u8>>,
    heap: crate::heap::Heap,
    thread_addresses: alloc::sync::Arc<trames_execution::ThreadAddresses>,
}
impl Clone for Linux {
    fn clone(&self) -> Self {
        self.clone_with_files(false)
    }
}
impl Linux {
    /// Clone task context while choosing Files, FS and VM allocation domains.
    /// CLONE_FILES never allocates a temporary private FD map or flag cells.
    pub fn clone_with_files(&self, shared: bool) -> Self {
        self.clone_with_resources(shared, false, false)
    }
    pub fn clone_with_resources(
        &self,
        shared_files: bool,
        shared_fs: bool,
        shared_vm: bool,
    ) -> Self {
        Self {
            aio: if shared_vm {
                self.aio.clone()
            } else {
                self.aio.fork()
            },
            batch_pipe_signal: false,
            uring_clock: self.uring_clock,
            boot_clock: self.boot_clock,
            vdso_clock: self.vdso_clock.clone(),
            file_executor: self.file_executor.clone(),
            file_layouts: self.file_layouts.clone(),
            mmap_pending: None,
            uring_actor: Default::default(),
            uring_enters: Default::default(),
            task_copies: Default::default(),
            ioctl_calls: Default::default(),
            vfs: self.vfs.clone_with_resources(shared_files, shared_fs),
            trace: self.trace,
            task_limit: self.task_limit,
            arguments: self.arguments.clone(),
            environment: self.environment.clone(),
            executable_path: self.executable_path.clone(),
            executing_file: self.executing_file.clone(),
            executable_file: self.executable_file.clone(),
            memory_policy: alloc::sync::Arc::new(self.memory_policy.fork()),
            session_keys: self.session_keys.fork(),
            personality: self.personality.fork(),
            command_name: self.command_name.fork(),
            argument_pointers: self.argument_pointers.clone(),
            auxiliary: self.auxiliary.clone(),
            heap: if shared_vm {
                self.heap.shared()
            } else {
                self.heap.clone()
            },
            thread_addresses: alloc::sync::Arc::new(trames_execution::ThreadAddresses::new(
                self.clear_tid_address(),
            )),
        }
    }
}

impl Linux {
    /// Diagnostic snapshot only; normal syscalls do not compare or propagate it.
    pub fn heap_context(&self) -> (u64, u64, u64) {
        (self.heap.base(), self.heap.current(), self.heap.cursor())
    }
    pub fn program_break(&self) -> crate::ProgramBreak {
        self.heap.break_capability()
    }
    pub fn clear_tid_address(&self) -> u64 {
        self.thread_addresses.clear_tid()
    }
    pub fn thread_addresses(&self) -> &alloc::sync::Arc<trames_execution::ThreadAddresses> {
        &self.thread_addresses
    }
    pub fn inherit_exec_addresses(&mut self, old: &Self) {
        self.thread_addresses = old.thread_addresses.clone();
        self.thread_addresses.set_clear_tid(0);
        self.thread_addresses.set_robust(0);
    }
    pub fn fork_tid(&mut self, address: u64) {
        self.thread_addresses.set_clear_tid(address);
    }
    pub fn exit_tid(&mut self, memory: &mut impl CpuMemory) {
        let address = self.thread_addresses.take_clear_tid();
        if address != 0 {
            let _ = memory.write(address, &[0; 4]);
        }
    }
    pub fn new(brk_base: u64) -> Self {
        Self {
            aio: Default::default(),
            batch_pipe_signal: false,
            uring_clock: trames_shared::time::Instant::now(),
            boot_clock: Default::default(),
            vdso_clock: None,
            file_executor: None,
            file_layouts: None,
            mmap_pending: None,
            uring_actor: Default::default(),
            uring_enters: Default::default(),
            task_copies: Default::default(),
            ioctl_calls: Default::default(),
            vfs: Vfs::default(),
            trace: false,
            task_limit: trames_vfs::MAX_TASKS,
            arguments: Vec::new(),
            environment: Vec::new(),
            executable_path: Vec::new(),
            executing_file: None,
            executable_file: None,
            memory_policy: Default::default(),
            session_keys: Default::default(),
            personality: Default::default(),
            command_name: Default::default(),
            argument_pointers: Vec::new(),
            auxiliary: Default::default(),
            heap: crate::heap::Heap::new(brk_base),
            thread_addresses: Default::default(),
        }
    }
    pub fn path(memory: &impl CpuMemory, address: u64) -> Result<Vec<u8>> {
        memory.read_c_string(address, MAX_PATH).map_err(|e| {
            if e == MemoryError::Limit {
                Errno(36)
            } else {
                Errno(14)
            }
        })
    }
    pub fn prepare_record_lock(
        &self,
        memory: &mut impl CpuMemory,
        a: [u64; 6],
    ) -> Result<trames_vfs::RecordLockRequest> {
        crate::record_locks::prepare(&self.vfs.record_file(a[0] as u32)?, a[1], a[2], memory)
    }

    pub fn record_lock_holder(&self, memory: &Memory, a: [u64; 6]) -> Result<Option<u32>> {
        Self::check(memory, a[2], 32, Access::Read)?;
        let mut bytes = [0; 32];
        memory.read(a[2], &mut bytes).map_err(|_| Errno(14))?;
        let requested = self.vfs.normalize_lock(
            a[0] as u32,
            u16::from_le_bytes(bytes[..2].try_into().expect("lock type")),
            u16::from_le_bytes(bytes[2..4].try_into().expect("lock whence")),
            i64::from_le_bytes(bytes[8..16].try_into().expect("lock start")),
            i64::from_le_bytes(bytes[16..24].try_into().expect("lock length")),
        )?;
        Ok(self
            .vfs
            .record_lock_conflict(a[0] as u32, requested)?
            .and_then(|lock| u32::try_from(lock.owner).ok()))
    }
    pub fn check(
        memory: &impl CpuMemory,
        address: u64,
        count: usize,
        access: Access,
    ) -> Result<()> {
        Self::check_with_fault(memory, address, count, access, |_| {})
    }
    /// Revalidating an accepted destination can encounter a new page wait.
    /// Preserve it in the operation's continuation before translating errno.
    #[inline]
    pub(crate) fn check_with_fault(
        memory: &impl CpuMemory,
        address: u64,
        count: usize,
        access: Access,
        on_wait: impl FnOnce(trames_memory::PageFault),
    ) -> Result<()> {
        if address >= ADDRESS_LIMIT {
            return Err(Errno(14));
        }
        memory.check(address, count, access).map_err(|error| {
            if let trames_memory::MemoryError::Pending(fault) = error {
                on_wait(fault);
            }
            Errno(14)
        })
    }
    /// Import an I/O buffer's address range without touching a lazy backing
    /// before the operation reaches its actual copy. Metadata uses read/write
    /// normally, retaining the first completed fragment at a page wait.
    pub(crate) fn check_io_buffer(
        memory: &impl CpuMemory,
        address: u64,
        count: usize,
        access: Access,
    ) -> Result<()> {
        if address >= ADDRESS_LIMIT || count as u64 > ADDRESS_LIMIT - address {
            return Err(Errno(14));
        }
        memory
            .check_user_range(address, count)
            .map_err(|_| Errno(14))?;
        if memory.async_faults_possible() {
            Ok(())
        } else {
            Self::check(memory, address, count, access)
        }
    }
    /// Regular files can transfer the mapped prefix. check() already walked the
    /// pages in order, so a precise memory fault needs no second page walk.
    pub(crate) fn file_buffer_prefix(
        memory: &impl CpuMemory,
        address: u64,
        count: usize,
        access: Access,
    ) -> Result<usize> {
        if address >= ADDRESS_LIMIT || count as u64 > ADDRESS_LIMIT - address {
            return Err(Errno(14));
        }
        match memory.check(address, count, access) {
            Ok(()) => Ok(count),
            Err(
                MemoryError::Unmapped(at)
                | MemoryError::Bus(at)
                | MemoryError::Permission { address: at, .. },
            ) if at >= address && at - address < count as u64 => Ok((at - address) as usize),
            Err(_) => Err(Errno(14)),
        }
    }
    pub(crate) fn file_scalar_count(
        memory: &impl CpuMemory,
        a: [u64; 6],
        access: Access,
        regular: bool,
    ) -> Result<usize> {
        // A regular read returns the available file bytes up to MAX_RW_COUNT.
        // Writes and stream operations still use their own bounded staging.
        let limit = if regular && access == Access::Write {
            Vfs::MAX_RW_COUNT
        } else if regular {
            trames_vfs::MAX_FILE_WRITE as u64
        } else {
            MAX_WRITE as u64
        };
        let count = a[2].min(limit) as usize;
        if !regular {
            Self::check(memory, a[1], count, access)?;
            return Ok(count);
        }
        let prefix = Self::file_buffer_prefix(memory, a[1], count, access)?;
        if prefix == 0 && count != 0 {
            return Err(Errno(14));
        }
        Ok(prefix)
    }
    pub(super) fn write_bytes(
        &mut self,
        fd: u32,
        bytes: &[u8],
        io: &mut impl crate::execution_io::Output,
    ) -> Result<u64> {
        match self.vfs.fd_kind(fd)? {
            FdKind::Stdout | FdKind::Stderr => {
                let stream = if self.vfs.fd_kind(fd)? == FdKind::Stdout {
                    OutputFd::Stdout
                } else {
                    OutputFd::Stderr
                };
                if bytes.is_empty() {
                    return Ok(0);
                }
                let count = io
                    .write(stream, bytes)
                    .map_err(|e| Errno(io_errno(e) as u32))?;
                if count > bytes.len() {
                    return Err(Errno(5));
                }
                Ok(count as u64)
            }
            FdKind::Stdin => Err(Errno(9)),
            FdKind::Node(_)
            | FdKind::PipeRead
            | FdKind::PipeWrite
            | FdKind::Socket
            | FdKind::Anonymous => Ok(self.vfs.write(fd, bytes)? as u64),
            FdKind::Terminal => Err(Errno(25)),
        }
    }
    pub fn read(
        &mut self,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        io: &mut impl crate::execution_io::Output,
    ) -> Result<u64> {
        let fd = a[0] as u32;
        if self.vfs.regular_file_fd(fd)? {
            let count = Self::file_scalar_count(memory, a, Access::Write, true)?;
            let bytes = self.vfs.read(fd, count)?;
            memory.write(a[1], &bytes).map_err(|_| Errno(14))?;
            return Ok(bytes.len() as u64);
        }
        if let Some(result) = self.vfs.read_zero_device(fd, |signals| {
            Self::copy_device_zeroes(63, a, memory, signals)
        }) {
            return result;
        }
        if self.vfs.fd_kind(fd)? == FdKind::Socket {
            if let Some(socket) = self.vfs.local_socket(fd)?.filter(|s| s.kind() != 1) {
                return Self::local_network_vfs(&mut self.vfs, &socket, 63, a, memory);
            }
        }
        Self::read_transport(a, memory, |count| self.read_bytes(fd, count, io))
    }
    /// Zero-producing character devices have no payload to stage in a host Vec.
    /// Import all vector descriptors before any write (the table may alias output).
    /// Guest page writes preserve COW, backing-file effects and partial faults.
    pub(crate) fn copy_device_zeroes(
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        signals: Option<&dyn trames_vfs::SignalReader>,
    ) -> Result<u64> {
        if matches!(number, 67 | 69) && a[3] > i64::MAX as u64 {
            if number == 67 {
                Self::read_parameters(a, memory)?;
            }
            return Err(Errno(22));
        }
        let scalar;
        let mut vectors;
        let parts = if matches!(number, 63 | 67) {
            let n = a[2].min(Vfs::MAX_RW_COUNT);
            if a[1] > ADDRESS_LIMIT || n > ADDRESS_LIMIT - a[1] {
                return Err(Errno(14));
            }
            memory
                .check_user_range(a[1], n as usize)
                .map_err(|_| Errno(14))?;
            scalar = [(a[1], n)];
            &scalar[..]
        } else {
            if a[2] > 1024 {
                return Err(Errno(22));
            }
            Self::check(memory, a[1], a[2] as usize * 16, Access::Read)?;
            vectors = Self::io_parts(a[2] as usize)?;
            let mut remaining = Vfs::MAX_RW_COUNT;
            for i in 0..a[2] {
                let (base, len) = Self::iovec_at(memory, a[1] + 16 * i)?;
                if len > i64::MAX as u64 {
                    return Err(Errno(22));
                }
                if base > ADDRESS_LIMIT || len > ADDRESS_LIMIT - base {
                    return Err(Errno(14));
                }
                memory
                    .check_user_range(base, len as usize)
                    .map_err(|_| Errno(14))?;
                let take = remaining.min(len);
                remaining -= take;
                vectors.push((base, take));
            }
            &vectors[..]
        };
        const ZERO: [u8; PAGE_SIZE as usize] = [0; PAGE_SIZE as usize];
        let mut total = 0;
        let mut next_signal_check = 65536;
        for &(mut address, mut remaining) in parts {
            while remaining != 0 {
                let take = remaining.min(PAGE_SIZE - address % PAGE_SIZE);
                if memory.write(address, &ZERO[..take as usize]).is_err() {
                    return if total == 0 {
                        Err(Errno(14))
                    } else {
                        Ok(total)
                    };
                }
                total += take;
                address += take;
                remaining -= take;
                if total >= next_signal_check {
                    if signals.is_some_and(|s| s.interrupted()) {
                        return Ok(total);
                    }
                    next_signal_check = total + 65536;
                }
            }
        }
        Ok(total)
    }
    pub(crate) fn iovec_at(memory: &impl CpuMemory, at: u64) -> Result<(u64, u64)> {
        let v = memory.read_array::<16>(at).map_err(|_| Errno(14))?;
        Ok((
            u64::from_le_bytes(v[..8].try_into().unwrap()),
            u64::from_le_bytes(v[8..].try_into().unwrap()),
        ))
    }
    pub(crate) fn read_transport(
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        read: impl FnOnce(usize) -> Result<Vec<u8>>,
    ) -> Result<u64> {
        let count = Self::read_parameters(a, memory)?;
        let bytes = read(count)?;
        memory.write(a[1], &bytes).map_err(|_| Errno(14))?;
        Ok(bytes.len() as u64)
    }
    pub(crate) fn read_parameters(a: [u64; 6], memory: &impl CpuMemory) -> Result<usize> {
        let count = a[2].min(MAX_WRITE as u64) as usize;
        Self::check_io_buffer(memory, a[1], count, Access::Write)?;
        Ok(count)
    }
    fn read_bytes(
        &mut self,
        fd: u32,
        count: usize,
        io: &mut impl crate::execution_io::Output,
    ) -> Result<Vec<u8>> {
        let kind = self.vfs.fd_kind(fd)?.clone();
        if matches!(kind, FdKind::Stdout | FdKind::Stderr) {
            return Err(Errno(9));
        }
        let bytes = if kind == FdKind::Stdin {
            let mut bytes = Vec::new();
            Self::io_scratch(&mut bytes, count)?;
            if count != 0 {
                let n = io
                    .poll_stdin(&mut bytes)
                    .map_err(|e| Errno(io_errno(e) as u32))?;
                if n > count {
                    return Err(Errno(5));
                }
                bytes.truncate(n);
            }
            bytes
        } else {
            self.vfs.read(fd, count)?
        };
        Ok(bytes)
    }
    pub fn readv_parts(memory: &impl CpuMemory, a: [u64; 6]) -> Result<(Vec<(u64, usize)>, usize)> {
        if a[2] > 1024 {
            return Err(Errno(22));
        }
        Self::check_io_buffer(memory, a[1], a[2] as usize * 16, Access::Read)?;
        let mut parts = Self::io_parts(a[2] as usize)?;
        let mut total = 0usize;
        let mut requested = 0u64;
        for i in 0..a[2] {
            let pointer = memory.read_u64(a[1] + i * 16).map_err(|_| Errno(14))?;
            let length = memory.read_u64(a[1] + i * 16 + 8).map_err(|_| Errno(14))?;
            requested = requested
                .checked_add(length)
                .filter(|n| *n <= i64::MAX as u64)
                .ok_or(Errno(22))?;
            let take = length.min((MAX_WRITE - total) as u64) as usize;
            if take != 0 {
                Self::check_io_buffer(memory, pointer, take, Access::Write)?;
            }
            parts.push((pointer, take));
            total += take;
        }
        Ok((parts, total))
    }
    pub fn scatter(
        memory: &mut impl CpuMemory,
        parts: &[(u64, usize)],
        bytes: &[u8],
    ) -> Result<()> {
        let mut offset = 0;
        for &(pointer, length) in parts {
            let take = length.min(bytes.len() - offset);
            if take != 0 {
                memory
                    .write(pointer, &bytes[offset..offset + take])
                    .map_err(|_| Errno(14))?;
            }
            offset += take;
            if offset == bytes.len() {
                break;
            }
        }
        Ok(())
    }
    pub fn readv(
        &mut self,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        io: &mut impl crate::execution_io::Output,
    ) -> Result<u64> {
        if self.vfs.regular_file_fd(a[0] as u32)? {
            let vectors = Self::file_vector_import::<true>(memory, a, false)?;
            let bytes = self.vfs.read(a[0] as u32, vectors.total)?;
            Self::scatter(memory, &vectors.parts, &bytes)?;
            return Ok(bytes.len() as u64);
        }
        if let Some(socket) = self
            .vfs
            .local_socket(a[0] as u32)?
            .filter(|s| s.kind() != 1)
        {
            return Self::local_network_vfs(&mut self.vfs, &socket, 65, a, memory);
        }
        if let Some(result) = self.vfs.read_zero_device(a[0] as u32, |signals| {
            Self::copy_device_zeroes(65, a, memory, signals)
        }) {
            return result;
        }
        let records = self.vfs.readv_records(a[0] as u32)?;
        Self::readv_transport_mode(a, memory, records, |count| {
            self.read_bytes(a[0] as u32, count, io)
        })
    }
    pub(crate) fn readv_transport_mode(
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        records: bool,
        mut read: impl FnMut(usize) -> Result<Vec<u8>>,
    ) -> Result<u64> {
        let (parts, count) = Self::readv_parts(memory, a)?;
        if !records {
            let bytes = read(count)?;
            Self::scatter(memory, &parts, &bytes)?;
            return Ok(bytes.len() as u64);
        }
        let mut total = 0;
        for (pointer, count) in parts {
            if count == 0 {
                continue;
            }
            let bytes = match read(count) {
                Ok(bytes) => bytes,
                Err(error) if total == 0 => return Err(error),
                Err(_) => break,
            };
            memory.write(pointer, &bytes).map_err(|_| Errno(14))?;
            total += bytes.len() as u64;
            if bytes.len() < count {
                break;
            }
        }
        Ok(total)
    }
    /// Reserve before reading user bytes or publishing a file operation.
    /// Request only the missing capacity: a physically backed heap can have
    /// space for the transfer without room for a geometrically grown buffer.
    pub(crate) fn io_scratch(bytes: &mut Vec<u8>, size: usize) -> Result<()> {
        if size > bytes.capacity() {
            bytes
                .try_reserve_exact(size - bytes.len())
                .map_err(|_| Errno(12))?;
        }
        bytes.resize(size, 0);
        Ok(())
    }

    pub(crate) fn io_parts<T>(count: usize) -> Result<Vec<T>> {
        let mut parts = Vec::new();
        parts.try_reserve_exact(count).map_err(|_| Errno(12))?;
        Ok(parts)
    }

    pub fn write(
        &mut self,
        a: [u64; 6],
        memory: &impl CpuMemory,
        io: &mut impl crate::execution_io::Output,
    ) -> Result<u64> {
        self.write_scratch(a, memory, io, &mut Vec::new())
    }
    pub fn write_scratch(
        &mut self,
        a: [u64; 6],
        memory: &impl CpuMemory,
        io: &mut impl crate::execution_io::Output,
        bytes: &mut Vec<u8>,
    ) -> Result<u64> {
        if self.vfs.regular_file_fd(a[0] as u32)? {
            let count = Self::file_scalar_count(memory, a, Access::Read, true)?;
            Self::io_scratch(bytes, count)?;
            memory.read(a[1], bytes).map_err(|_| Errno(14))?;
            return Ok(self.vfs.write(a[0] as u32, bytes)? as u64);
        }
        if self.vfs.fd_kind(a[0] as u32)? == FdKind::Socket {
            if a[2] > u16::MAX as u64
                && self
                    .vfs
                    .socket_fd(a[0] as u32)
                    .ok()
                    .and_then(|socket| socket.datagram_limit())
                    .is_some_and(|limit| a[2] > limit as u64)
            {
                return Err(Errno(90));
            }
            if let Some(socket) = self
                .vfs
                .local_socket(a[0] as u32)?
                .filter(|s| s.kind() != 1)
            {
                return crate::network::unix::write_packet_vfs(
                    &mut self.vfs,
                    &socket,
                    64,
                    a,
                    memory,
                );
            }
        }
        Self::write_transport(a, memory, bytes, |bytes| {
            self.write_bytes(a[0] as u32, bytes, io)
        })
    }
    pub(crate) fn write_transport(
        a: [u64; 6],
        memory: &impl CpuMemory,
        bytes: &mut Vec<u8>,
        write: impl FnOnce(&[u8]) -> Result<u64>,
    ) -> Result<u64> {
        let count = a[2].min(MAX_WRITE as u64) as usize;
        Self::check(memory, a[1], count, Access::Read)?;
        Self::io_scratch(bytes, count)?;
        memory.read(a[1], bytes).map_err(|_| Errno(14))?;
        write(bytes)
    }
    /// ARM64 positioned scalar I/O, shared by joined and in-epoch dispatch.
    pub fn positioned(
        &mut self,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        write: bool,
    ) -> Result<u64> {
        self.positioned_scratch(a, memory, write, &mut Vec::new())
    }
    pub fn positioned_scratch(
        &mut self,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        write: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<u64> {
        let regular = self.vfs.regular_file_fd(a[0] as u32)?;
        if !write && !regular {
            if let Some(result) = self.vfs.read_zero_device(a[0] as u32, |signals| {
                Self::copy_device_zeroes(67, a, memory, signals)
            }) {
                return result;
            }
        }
        let access = if write { Access::Read } else { Access::Write };
        let count = Self::file_scalar_count(memory, a, access, regular)?;
        if write {
            Self::io_scratch(bytes, count)?;
            memory.read(a[1], bytes).map_err(|_| Errno(14))?;
            Ok(self.vfs.pwrite(a[0] as u32, bytes, a[3])? as u64)
        } else {
            let bytes = self.vfs.pread(a[0] as u32, count, a[3])?;
            memory.write(a[1], &bytes).map_err(|_| Errno(14))?;
            Ok(bytes.len() as u64)
        }
    }
    /// Resolve/stat once while recording whether proc publication is needed.
    /// No guest output is written until the owner has handled that dependency.
    pub fn prepare_stat(
        &self,
        a: [u64; 6],
        memory: &impl CpuMemory,
    ) -> (Result<[u8; 128]>, Option<trames_vfs::ProcRefresh>) {
        let path = match Self::stat_parameters(a, memory) {
            Ok(path) => path,
            Err(error) => return (Err(error), None),
        };
        self.vfs.observe_proc(|vfs| {
            if path.is_empty() && a[3] & 0x1000 != 0 {
                if a[0] as i32 == trames_vfs::AT_FDCWD {
                    vfs.stat_at(trames_vfs::AT_FDCWD, b".")
                } else {
                    vfs.stat_fd(a[0] as u32)
                }
            } else {
                vfs.stat_at_flags(a[0] as i32, &path, a[3] & 0x100 != 0)
            }
        })
    }
    pub(crate) fn stat_parameters(a: [u64; 6], memory: &impl CpuMemory) -> Result<Vec<u8>> {
        if a[3] & !0x1900 != 0 {
            return Err(Errno(22));
        }
        let path = if a[1] == 0 && a[3] & 0x1000 != 0 {
            Vec::new()
        } else {
            Self::path(memory, a[1])?
        };
        Ok(path)
    }
    pub fn finish_stat(
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        stat: Result<[u8; 128]>,
    ) -> Result<u64> {
        memory.write(a[2], &stat?).map_err(|_| Errno(14))?;
        Ok(0)
    }
    /// Metadata/offset queries do not change mappings or file contents. The
    /// coordinator and in-epoch service use the same ABI and memory validation.
    pub fn fd_query(
        &mut self,
        number: u32,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        match number {
            25 => trames_vfs::query_fd_flags(self.vfs.flags(a[0] as u32)?, a[1]),
            62 => self.vfs.seek(a[0] as u32, a[1] as i64, a[2] as u32),
            80 => {
                let stat = self.vfs.stat_fd(a[0] as u32)?;
                Self::check(memory, a[1], 128, Access::Write)?;
                memory.write(a[1], &stat).map_err(|_| Errno(14))?;
                Ok(0)
            }
            _ => Err(Errno(38)),
        }
    }
    pub fn writev(
        &mut self,
        a: [u64; 6],
        memory: &impl CpuMemory,
        io: &mut impl crate::execution_io::Output,
    ) -> Result<u64> {
        self.writev_scratch(a, memory, io, &mut Vec::new())
    }
    pub fn writev_scratch(
        &mut self,
        a: [u64; 6],
        memory: &impl CpuMemory,
        io: &mut impl crate::execution_io::Output,
        bytes: &mut Vec<u8>,
    ) -> Result<u64> {
        if self.vfs.regular_file_fd(a[0] as u32)? {
            let vectors = Self::file_vector_import::<true>(memory, a, true)?;
            Self::gather_parts(memory, &vectors.parts, vectors.total, bytes)?;
            return Ok(self.vfs.write(a[0] as u32, bytes)? as u64);
        }
        if let Some(socket) = self
            .vfs
            .local_socket(a[0] as u32)?
            .filter(|s| s.kind() != 1)
        {
            return crate::network::unix::write_packet_vfs(&mut self.vfs, &socket, 66, a, memory);
        }
        let records = self.vfs.is_eventfd(a[0] as u32)?;
        Self::writev_transport_mode(a, memory, bytes, records, |bytes| {
            self.write_bytes(a[0] as u32, bytes, io)
        })
    }
    pub(crate) fn writev_transport_mode(
        a: [u64; 6],
        memory: &impl CpuMemory,
        bytes: &mut Vec<u8>,
        records: bool,
        mut write: impl FnMut(&[u8]) -> Result<u64>,
    ) -> Result<u64> {
        let vectors = Self::writev_parameters(a, memory, bytes)?;
        if !records {
            return write(bytes);
        }
        let mut position = 0;
        let mut total = 0;
        for (_, count) in vectors {
            if count == 0 {
                continue;
            }
            let written = match write(&bytes[position..position + count]) {
                Ok(written) => written,
                Err(error) if total == 0 => return Err(error),
                Err(_) => break,
            };
            total += written;
            if written < count as u64 {
                break;
            }
            position += count;
        }
        Ok(total)
    }
    pub(crate) fn writev_parameters(
        a: [u64; 6],
        memory: &impl CpuMemory,
        bytes: &mut Vec<u8>,
    ) -> Result<Vec<(u64, usize)>> {
        if a[2] > 1024 {
            return Err(Errno(22));
        }
        Self::check(memory, a[1], a[2] as usize * 16, Access::Read)?;
        let mut vectors = Self::io_parts(a[2] as usize)?;
        let mut total = 0usize;
        for index in 0..a[2] {
            let address = memory.read_u64(a[1] + index * 16).map_err(|_| Errno(14))?;
            let len = memory
                .read_u64(a[1] + index * 16 + 8)
                .map_err(|_| Errno(14))?;
            if len > i64::MAX as u64 {
                return Err(Errno(22));
            }
            let take = len.min((MAX_WRITE - total) as u64) as usize;
            Self::check(memory, address, take, Access::Read)?;
            vectors.push((address, take));
            total += take;
        }
        Self::gather_parts(memory, &vectors, total, bytes)?;
        Ok(vectors)
    }
    pub fn positioned_vector(
        &mut self,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        write: bool,
    ) -> Result<u64> {
        self.positioned_vector_scratch(a, memory, write, &mut Vec::new())
    }
    pub(crate) fn positioned_vector_parts(
        memory: &impl CpuMemory,
        a: [u64; 6],
        write: bool,
    ) -> Result<(Vec<(u64, usize)>, usize)> {
        Self::positioned_vector_import(memory, a, write).map(|v| (v.parts, v.total))
    }
    /// Import each iovec once. Keep the uncapped length for io_uring link
    /// short-transfer rules without re-reading a mutable guest vector table.
    pub(crate) fn positioned_vector_import(
        memory: &impl CpuMemory,
        a: [u64; 6],
        write: bool,
    ) -> Result<VectorImport> {
        if a[3] > i64::MAX as u64 {
            return Err(Errno(22));
        }
        Self::file_vector_import::<false>(memory, a, write)
    }
    pub(crate) fn file_vector_import<const PARTIAL: bool>(
        memory: &impl CpuMemory,
        a: [u64; 6],
        write: bool,
    ) -> Result<VectorImport> {
        if a[2] > iovec::MAX_IOV {
            return Err(Errno(22));
        }
        Self::check_io_buffer(memory, a[1], a[2] as usize * 16, Access::Read)?;
        let mut faulted = false;
        let access = if write { Access::Read } else { Access::Write };
        let limit = if PARTIAL && write {
            trames_vfs::MAX_FILE_WRITE
        } else {
            MAX_WRITE
        };
        let vector = iovec::Import::default().read(
            a[1],
            a[2],
            limit,
            |at, b| memory.read(at, b).map_err(|_| Errno(14)),
            |pointer, length, take| {
                if !PARTIAL {
                    if take != 0 {
                        Self::check_io_buffer(memory, pointer, take, access)?;
                    }
                    return Ok::<_, Errno>(take);
                }
                if pointer >= ADDRESS_LIMIT || length > ADDRESS_LIMIT - pointer {
                    return Err(Errno(14));
                }
                memory
                    .check_user_range(pointer, length as usize)
                    .map_err(|_| Errno(14))?;
                if faulted || take == 0 {
                    return Ok(0);
                }
                let prefix = Self::file_buffer_prefix(memory, pointer, take, access)?;
                faulted = prefix < take;
                Ok(prefix)
            },
        )?;
        if faulted && vector.total == 0 {
            return Err(Errno(14));
        }
        Ok(vector)
    }
    pub(crate) fn gather_parts(
        memory: &impl CpuMemory,
        parts: &[(u64, usize)],
        total: usize,
        bytes: &mut Vec<u8>,
    ) -> Result<()> {
        Self::io_scratch(bytes, total)?;
        let mut cursor = 0;
        for &(pointer, take) in parts {
            if take != 0 {
                memory
                    .read(pointer, &mut bytes[cursor..cursor + take])
                    .map_err(|_| Errno(14))?;
            }
            cursor += take;
        }
        Ok(())
    }
    pub fn positioned_vector_scratch(
        &mut self,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        write: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<u64> {
        let regular = self.vfs.regular_file_fd(a[0] as u32)?;
        let offset = a[3];
        if offset > i64::MAX as u64 {
            return Err(Errno(22));
        }
        if !write && !regular {
            if let Some(result) = self.vfs.read_zero_device(a[0] as u32, |signals| {
                Self::copy_device_zeroes(69, a, memory, signals)
            }) {
                return result;
            }
        }
        let (parts, total) = if regular {
            let vectors = Self::file_vector_import::<true>(memory, a, write)?;
            (vectors.parts, vectors.total)
        } else {
            Self::positioned_vector_parts(memory, a, write)?
        };
        if write {
            Self::gather_parts(memory, &parts, total, bytes)?;
            Ok(self.vfs.pwrite(a[0] as u32, bytes, offset)? as u64)
        } else {
            let bytes = self.vfs.pread(a[0] as u32, total, offset)?;
            Self::scatter(memory, &parts, &bytes)?;
            Ok(bytes.len() as u64)
        }
    }
    fn statx(&self, a: [u64; 6], memory: &mut impl CpuMemory) -> Result<u64> {
        let flags = a[2] as u32;
        if !trames_kernel::files::statx::valid(flags, a[3] as u32) {
            return Err(Errno(22));
        }
        Self::check(memory, a[4], 256, Access::Write)?;
        let path = if a[1] == 0 && flags & 0x1000 != 0 {
            Vec::new()
        } else {
            Self::path(memory, a[1])?
        };
        Self::statx_path(&self.vfs, a, &path, memory)
    }
    pub(crate) fn statx_path(
        vfs: &Vfs,
        a: [u64; 6],
        path: &[u8],
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        let flags = a[2] as u32;
        if !trames_kernel::files::statx::valid(flags, a[3] as u32) {
            return Err(Errno(22));
        }
        Self::check(memory, a[4], 256, Access::Write)?;
        let (stat, mount) = if path.is_empty() && flags & 0x1000 != 0 {
            if a[0] as i32 == -100 {
                vfs.statx_at(-100, b".", false)?
            } else if flags & 0x4000 != 0 {
                vfs.statx_fd_cached(a[0] as u32)?
            } else {
                vfs.statx_fd(a[0] as u32)?
            }
        } else {
            vfs.statx_at(a[0] as i32, path, flags & 0x100 != 0)?
        };
        Self::finish_statx(a, memory, stat, mount)
    }
    pub(crate) fn finish_statx(
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        stat: [u8; 128],
        mount: trames_vfs::StatMount,
    ) -> Result<u64> {
        let out = Self::statx_bytes(a, stat, mount);
        memory.write(a[4], &out).map_err(|_| Errno(14))?;
        Ok(0)
    }
    pub(crate) fn statx_bytes(
        a: [u64; 6],
        stat: [u8; 128],
        mount: trames_vfs::StatMount,
    ) -> [u8; 256] {
        trames_kernel::files::statx::encode(
            &stat,
            a[3] as u32,
            mount.id,
            mount.unique_id(),
            mount.is_root,
        )
    }
    pub(crate) fn page_length(len: u64) -> Result<u64> {
        mapping::page_length(len).map_err(Errno)
    }
    #[cfg(test)]
    fn brk(&mut self, address: u64, memory: &mut Memory) -> u64 {
        self.brk_for::<Aarch64Abi>(address, memory)
    }
    pub(crate) fn brk_for<A: LinuxMemoryAbi>(&mut self, address: u64, memory: &mut Memory) -> u64 {
        match self.change_brk::<A>(address, memory, false) {
            Some(MappingProgress::Committed {
                value,
                completion: None,
            }) => value,
            _ => unreachable!("joined program break has exclusive custody"),
        }
    }
    pub(crate) fn change_brk<A: LinuxMemoryAbi>(
        &mut self,
        address: u64,
        memory: &mut Memory,
        live: bool,
    ) -> Option<MappingProgress<u64>> {
        let current = self.heap.current();
        let unchanged = || Some(MappingProgress::ready(current));
        if address == 0 || address < self.heap.base() || address >= A::ADDRESS_LIMIT {
            return unchanged();
        }
        let Some(new_end) = address
            .checked_add(PAGE_SIZE - 1)
            .map(|n| n & !(PAGE_SIZE - 1))
        else {
            return unchanged();
        };
        if address > current
            && address.saturating_sub(self.heap.base()) > self.vfs.memory_resource_limits().data()
        {
            return unchanged();
        }
        let old_end = (current + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        if old_end == new_end {
            self.heap.set_current(address);
            return Some(MappingProgress::ready(address));
        }
        let (start, len, edit, lock) = if new_end > old_end {
            let len = new_end - old_end;
            if !memory.admits_growth(self.vfs.memory_resource_limits().address_space(), len, None) {
                return unchanged();
            }
            let Ok(lock) = self.admit_locked_mapping(memory, old_end, len, false) else {
                return unchanged();
            };
            (
                old_end,
                len,
                AnonymousEdit::Map {
                    permissions: Permissions::RW,
                    replace: false,
                },
                lock,
            )
        } else {
            (new_end, old_end - new_end, AnonymousEdit::Unmap, None)
        };
        let progress = if live {
            if lock.is_some() && !memory.hardware_mappings() {
                return None;
            }
            memory.edit_anonymous_live(start, len, edit)?
        } else {
            memory
                .apply_anonymous_edit(start, len, edit)
                .map(MappingProgress::ready)
        };
        match progress {
            Err(_) => unchanged(),
            Ok(progress) => Some(progress.map(|()| {
                if let Some(on_fault) = lock {
                    let _ = memory.set_range_lock(start, len, Some(on_fault));
                }
                self.heap.set_current(address);
                address
            })),
        }
    }
    pub(crate) fn memory_errno(e: MemoryError) -> Errno {
        Errno(match e {
            MemoryError::UnalignedMapping
            | MemoryError::InvalidRange
            | MemoryError::AddressRange(_) => 22,
            MemoryError::Permission { .. } => 13,
            MemoryError::BackingIo(e) => e,
            _ => 12,
        })
    }
    pub fn mmap_is_additive(a: [u64; 6]) -> bool {
        a[2] == 3 && a[3] & 0x23 == 0x22 && a[3] & (0x10 | 0x2000 | 0x100000) == 0
    }
    pub fn mprotect_is_additive(a: [u64; 6]) -> bool {
        matches!(a[2], 1 | 3) && a[1] != 0
    }
    pub fn mprotect_additive_for<A: LinuxMemoryAbi>(
        &mut self,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Option<Result<u64>> {
        if !Self::mprotect_is_additive(a) {
            return None;
        }
        let start = A::mapping_address(a[0]);
        if !start.is_multiple_of(PAGE_SIZE) {
            return Some(Err(Errno(22)));
        }
        let len = match Self::page_length(a[1]) {
            Ok(len) if A::mapping_fits(start, len) => len,
            _ => return Some(Err(Errno(12))),
        };
        match memory.protect_additive(start, len, A::permissions(a[2])) {
            Ok(true) => {
                memory.report_write_only(start, len, A::report_no_read(a[2]));
                Some(Ok(0))
            }
            Ok(false) => None,
            Err(error) => Some(Err(Self::memory_errno(error))),
        }
    }
    /// Reuse mmap validation, selection, accounting and the final cursor
    /// update. A retained file plan must stay with its admitted caller.
    pub(crate) fn mmap_live_for<A: LinuxMemoryAbi>(
        &mut self,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Result<Option<MappingProgress<Result<u64>>>> {
        let mut plan = self.take_mmap_plan::<A>(a, memory)?;
        let (address, length) = (plan.address, plan.length);
        if memory.hardware_mappings() {
            if !plan.try_admit(memory.memory_report()) {
                let wait = plan
                    .layout()
                    .expect("conflicting original source")
                    .wait_for_reader();
                self.keep_mmap_plan(a, plan);
                return Ok(Some(MappingProgress::Retry(wait)));
            }
            let mut accepted = Some(plan);
            // The Linux plan owns population, lock policy, source and cursor.
            // Only replacing an actual mapping can need withdrawal.
            if memory.is_free(address, length) {
                if let Some(value) = memory.insert_sparse_live(address, length, |mm| {
                    let mut plan = accepted.take().unwrap();
                    plan.flags &= !0x10;
                    self.apply_mmap(plan, mm)
                }) {
                    return Ok(Some(MappingProgress::ready(value)));
                }
            } else if let Some(result) = memory.replace_sparse_live(address, length, |mm| {
                self.apply_mmap(accepted.take().unwrap(), mm)
            }) {
                let progress = result.map_err(Self::memory_errno)?;
                if let Some(plan) = accepted {
                    debug_assert!(matches!(&progress, MappingProgress::Retry(_)));
                    self.keep_mmap_plan(a, plan);
                }
                return Ok(Some(progress));
            }
            plan = accepted.unwrap();
            plan.lease = None;
        }

        // Software execution can still add private anonymous storage when
        // all retained translations admit it. Preserve other accepted files
        // for their original joined consumer, even across an epoch change.
        if plan.flags & (0x2000 | 0x23) != 0x22
            || plan.permissions.execute
            || plan.flags & (0x8000 | 0x10000) == 0x8000
            || memory.future_lock().is_some()
        {
            if plan.file.is_some() {
                self.keep_mmap_plan(a, plan);
            }
            return Ok(None);
        }
        let progress = if Self::mmap_is_additive(a) {
            if !memory
                .map_anonymous_live(address, length)
                .map_err(Self::memory_errno)?
            {
                return Ok(None);
            }
            MappingProgress::ready(())
        } else {
            let Some(progress) = memory.edit_anonymous_live(address, length, plan.anonymous_edit())
            else {
                return Ok(None);
            };
            progress.map_err(Self::memory_errno)?
        };
        Ok(Some(
            progress.map(|()| Ok(self.finish_mmap(plan, memory, None))),
        ))
    }

    fn keep_mmap_plan(&mut self, args: [u64; 6], mut plan: MmapPlan) {
        plan.lease = None;
        self.mmap_pending = Some(PendingMmap {
            args,
            plan: Ok(plan),
            waited: true,
            wake: None,
        });
    }

    #[cfg(test)]
    fn mmap(&mut self, a: [u64; 6], memory: &mut Memory) -> Result<u64> {
        self.mmap_impl_for::<Aarch64Abi>(a, memory)
    }
    pub(crate) fn shm_progress<A: crate::LinuxMemoryAbi>(
        &mut self,
        number: u32,
        a: [u64; 6],
        memory: &mut Memory,
        live: bool,
    ) -> Result<Option<MappingProgress<Result<u64>>>> {
        if live && !memory.hardware_mappings() {
            return Ok(None);
        }
        if number == 197 {
            let group = self.vfs.local_sender_credentials()[0];
            let pid = if group == 0 {
                self.vfs.process_context()
            } else {
                group
            };
            let address = A::mapping_address(a[0]);
            if !A::mapping_fits(address, PAGE_SIZE) {
                return Err(Errno(22));
            }
            return memory
                .detach_segment_progress(address, pid, live)
                .map_err(Self::memory_errno)
                .map(|p| {
                    p.map(|progress| progress.map(|v| v.map(|()| 0).map_err(Self::memory_errno)))
                });
        }
        let flags = a[2] as u32;
        let fixed = flags & 0o40000 != 0;
        let mut address = A::mapping_address(a[1]);
        if flags & 0o20000 != 0 {
            address &= !(PAGE_SIZE - 1);
        }
        if !address.is_multiple_of(PAGE_SIZE)
            || (fixed && address == 0)
            || (a[1] != 0 && address == 0)
        {
            return Err(Errno(22));
        }
        let write = flags & 0o10000 == 0;
        let execute = flags & 0o100000 != 0;
        let factory = self.vfs.descriptor_factory();
        let pid = crate::shm::actor(&factory, self.vfs.process_context());
        let segment = factory.shm_attach(
            a[0] as u32,
            4 | (u32::from(write) << 1) | u32::from(execute),
            pid,
        )?;
        let len = Self::page_length(segment.size()).map_err(|_| Errno(12))?;
        if !A::mapping_fits(address, len) {
            return Err(Errno(22));
        }
        if address != 0 && !fixed && !memory.is_free(address, len) {
            return Err(Errno(22));
        }
        let prot = 1 | (u64::from(write) << 1) | (u64::from(execute) << 2);
        let plan = self.prepare_mmap_for::<A>(
            [
                address,
                len,
                prot,
                0x21 | if address != 0 { 0x10 } else { 0 },
                0,
                0,
            ],
            memory,
        )?;
        let address = plan.address;
        let lock = self.admit_locked_mapping(memory, address, len, false)?;
        let gap = memory.is_free(address, len);
        let install = |memory: &mut Memory| {
            let replace = fixed && !gap;
            memory
                .map_linear(
                    address,
                    len,
                    segment.first_page(),
                    true,
                    plan.permissions,
                    replace,
                )
                .map_err(Self::memory_errno)?;
            let segment = segment.commit();
            memory.track_attachment(
                address,
                len,
                Permissions {
                    read: true,
                    write,
                    execute: true,
                },
                segment,
            );
            if let Some(on_fault) = lock {
                let _ = memory.set_range_lock(address, len, Some(on_fault));
            }
            if plan.advance_cursor {
                self.heap.set_cursor(address + len)
            }
            Ok(address)
        };
        if !live {
            return Ok(Some(MappingProgress::ready(install(memory))));
        }
        if gap {
            return Ok(memory
                .insert_sparse_live(address, len, install)
                .map(MappingProgress::ready));
        }
        memory
            .replace_sparse_live(address, len, install)
            .transpose()
            .map_err(Self::memory_errno)
    }
    pub(crate) fn mmap_impl_for<A: LinuxMemoryAbi>(
        &mut self,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Result<u64> {
        let plan = self.take_mmap_plan::<A>(a, memory)?;
        self.apply_mmap(plan, memory)
    }
    fn take_mmap_plan<A: LinuxMemoryAbi>(
        &mut self,
        a: [u64; 6],
        memory: &Memory,
    ) -> Result<MmapPlan> {
        if let Some(pending) = self.mmap_pending.take() {
            assert_eq!(pending.args, a, "original accepted mmap");
            let mut plan = pending.plan?;
            // Epoch cancellation can let another thread edit this mm before
            // the original call resumes. Keep its file capability but select
            // an available address again, with ordinary MAP_FIXED semantics.
            if pending.waited {
                self.revalidate_mmap_for::<A>(a, &mut plan, memory)?;
            }
            Ok(plan)
        } else {
            self.prepare_mmap_for::<A>(a, memory)
        }
    }
    /// Retain the accepted file and validation result before yielding a source
    /// slot. The eventual dispatch consumes them exactly once, also after an
    /// epoch cancellation returns this task to the joined driver.
    #[inline(always)]
    pub fn admit_mmap(
        &mut self,
        a: [u64; 6],
        memory: &Memory,
    ) -> core::result::Result<(), alloc::sync::Arc<trames_memory::layout::Layout>> {
        self.admit_mmap_for::<Aarch64Abi>(a, memory)
    }
    pub fn admit_mmap_for<A: LinuxMemoryAbi>(
        &mut self,
        a: [u64; 6],
        memory: &Memory,
    ) -> core::result::Result<(), alloc::sync::Arc<trames_memory::layout::Layout>> {
        if self.mmap_pending.is_none() {
            self.mmap_pending = Some(PendingMmap {
                args: a,
                plan: self.prepare_mmap_for::<A>(a, memory),
                waited: false,
                wake: None,
            });
        }
        let pending = self.mmap_pending.as_mut().unwrap();
        assert_eq!(pending.args, a, "original accepted mmap");
        let Ok(plan) = &mut pending.plan else {
            return Ok(());
        };
        if plan.layout().is_none() || plan.try_admit(memory.memory_report()) {
            pending.wake = None;
            Ok(())
        } else {
            pending.waited = true;
            Err(plan.layout().expect("pending original layout").clone())
        }
    }
    pub fn retain_mmap_wait(
        &mut self,
        signal: alloc::sync::Arc<trames_shared::IoSignal>,
        subscriptions: Vec<trames_shared::IoSubscription>,
    ) {
        self.mmap_pending.as_mut().expect("accepted mmap").wake = Some((signal, subscriptions));
    }
    pub fn has_pending_mmap(&self) -> bool {
        self.mmap_pending.is_some()
    }
    pub fn cancel_pending_mmap(&mut self) {
        self.mmap_pending = None;
    }
    // A finite RLIMIT_AS covers address ownership, including PROT_NONE.
    // Inspect only the replaced span, never allocate a complete /proc map.
    fn admit_virtual_growth(&self, memory: &Memory, len: u64, replace: Option<u64>) -> Result<()> {
        let limit = self.vfs.memory_resource_limits().address_space();
        memory
            .admits_growth(limit, len, replace)
            .then_some(())
            .ok_or(Errno(12))
    }
    fn revalidate_mmap_for<A: LinuxMemoryAbi>(
        &self,
        a: [u64; 6],
        plan: &mut MmapPlan,
        memory: &Memory,
    ) -> Result<()> {
        let fixed = plan.flags & (0x10 | 0x100000) != 0;
        self.admit_virtual_growth(memory, plan.length, fixed.then_some(plan.address))?;
        if !fixed && !memory.is_free(plan.address, plan.length) {
            plan.address = A::find_mapping(
                memory,
                if plan.reservation {
                    RESERVATION_BASE
                } else {
                    self.heap.cursor()
                },
                plan.length,
                a[3],
            )
            .ok_or(Errno(12))?;
            plan.advance_cursor = !plan.reservation;
        }
        if plan.flags & 0x100000 != 0 && !memory.is_free(plan.address, plan.length) {
            return Err(Errno(17));
        }
        Ok(())
    }
    #[inline(always)]
    pub fn prepare_mmap(&self, a: [u64; 6], memory: &Memory) -> Result<MmapPlan> {
        self.prepare_mmap_for::<Aarch64Abi>(a, memory)
    }
    pub fn prepare_mmap_for<A: LinuxMemoryAbi>(
        &self,
        a: [u64; 6],
        memory: &Memory,
    ) -> Result<MmapPlan> {
        let request = mapping::Request::parse::<A>(a).map_err(Errno)?;
        let mapping::Request {
            len,
            flags,
            fixed,
            reservation,
            ..
        } = request;
        self.admit_virtual_growth(memory, len, fixed.then_some(a[0]))?;
        request.validate_fixed::<A>(a[0]).map_err(Errno)?;
        let hint = A::hint_address(a[0], flags);
        let hinted = !fixed
            && a[0] != 0
            && hint.is_some_and(|hint| A::hint_available(memory, hint, len, flags));
        let address = if fixed {
            a[0]
        } else if hinted {
            hint.expect("validated mmap hint")
        } else {
            let start = if reservation {
                RESERVATION_BASE
            } else {
                self.heap.cursor()
            };
            A::find_mapping(memory, start, len, flags).ok_or(Errno(12))?
        };
        if flags & 0x100000 != 0 && !memory.is_free(address, len) {
            return Err(Errno(17));
        }
        let permissions = A::permissions(a[2]);
        let file = if flags & 0x20 == 0 {
            a[5].checked_add(len)
                .filter(|n| *n <= i64::MAX as u64)
                .ok_or(Errno(75))?;
            let file = self.vfs.mapping_file(a[4] as u32)?;
            if a[0] != 0 && !file.accepts_hint() {
                return Err(Errno(22));
            }
            if permissions.execute && !file.executable() {
                return Err(Errno(1));
            }
            Some(file)
        } else {
            None
        };
        let layout = file.as_ref().and_then(trames_vfs::MappingFile::layout);
        Ok(MmapPlan {
            address,
            length: len,
            offset: a[5],
            write_only: A::report_no_read(a[2]),
            flags,
            permissions,
            reservation,
            advance_cursor: !fixed && !hinted && !reservation,
            file,
            layout,
            lease: None,
        })
    }
    /// Source callers first admit the retained plan. The joined serial caller
    /// already owns file-layout exclusion and uses this same implementation.
    pub fn apply_mmap(&mut self, mut plan: MmapPlan, memory: &mut Memory) -> Result<u64> {
        let file = plan.file.take();
        let MmapPlan {
            address,
            length: len,
            offset,
            flags,
            permissions,
            ..
        } = plan;
        let lock = self.admit_locked_mapping(memory, address, len, flags & 0x2000 != 0)?;
        let shared = flags & 3 != 2;
        let zero_access = match &file {
            Some(file) => file.zero_mapping_may_write(shared, permissions.write)?,
            None => None,
        };
        if let Some(file) = file.filter(|_| zero_access.is_none()) {
            let fixed = flags & 0x10 != 0;
            let (source, shared) = match file.binder_source(address, offset, len, permissions.write)
            {
                // Binder maps kernel-owned pages even with MAP_PRIVATE.
                Some(source) => (source?, true),
                None => (
                    file.source_for_memory(offset, len, shared, permissions.write, memory)?,
                    shared,
                ),
            };
            memory
                .map_linear(address, len, source, shared, permissions, fixed)
                .map_err(Self::memory_errno)?;
        } else if shared {
            memory
                .map_shared_anonymous_with_access(
                    address,
                    len,
                    permissions,
                    flags & 0x10 != 0,
                    zero_access.unwrap_or(true),
                )
                .map_err(Self::memory_errno)?;
        } else {
            memory
                .apply_anonymous_edit(address, len, plan.anonymous_edit())
                .map_err(Self::memory_errno)?;
        }
        Ok(self.finish_mmap(plan, memory, lock))
    }
    fn finish_mmap(&mut self, plan: MmapPlan, memory: &mut Memory, lock: Option<bool>) -> u64 {
        let MmapPlan {
            address,
            length: len,
            write_only,
            flags,
            reservation,
            advance_cursor,
            ..
        } = plan;
        if write_only {
            memory.report_write_only(address, len, true);
        }
        if let Some(on_fault) = lock {
            let _ = memory.set_range_lock(address, len, Some(on_fault));
        }
        if flags & (0x8000 | 0x10000) == 0x8000 && lock != Some(false) && !reservation {
            // MAP_POPULATE is best effort, including short file mappings.
            let _ = memory.populate_range(address, len);
        }
        // A successful caller-chosen hint must not move the ordinary search
        // cursor. Scudo deliberately probes randomized high addresses; moving
        // every later allocation there creates enormous sparse region spans.
        if advance_cursor {
            self.heap.set_cursor(address + len);
        }
        address
    }
    pub(crate) fn create_userfaultfd(&mut self, memory: &mut Memory, raw: u64) -> Result<u64> {
        let flags = raw as u32;
        if flags & 1 == 0
            && !self
                .vfs
                .credentials
                .has_cap(trames_vfs::capabilities::SYS_PTRACE)
        {
            return Err(Errno(1));
        }
        if flags & !(1 | trames_vfs::O_NONBLOCK | trames_vfs::O_CLOEXEC) != 0 {
            return Err(Errno(22));
        }
        self.vfs
            .descriptor_factory()
            .userfaultfd(memory.userfaultfd(flags & 1 != 0), flags)
            .map(u64::from)
    }
    pub(crate) fn prepare_vma_name(
        memory: &impl CpuMemory,
        a: [u64; 6],
    ) -> Result<Option<alloc::sync::Arc<[u8]>>> {
        if a[1] != 0 {
            return Err(Errno(22));
        }
        let name = if a[4] == 0 {
            None
        } else {
            let bytes = memory.read_c_string(a[4], 80).map_err(|e| {
                if matches!(e, MemoryError::Limit | MemoryError::InvalidRange) {
                    Errno(22)
                } else {
                    Errno(14)
                }
            })?;
            if bytes
                .iter()
                .any(|&ch| !(0x20..=0x7e).contains(&ch) || b"\\`$[]".contains(&ch))
            {
                return Err(Errno(22));
            }
            Some(bytes.into())
        };
        Ok(name)
    }
    pub(crate) fn apply_vma_name(
        memory: &mut Memory,
        a: [u64; 6],
        name: Option<alloc::sync::Arc<[u8]>>,
    ) -> Result<u64> {
        if !a[2].is_multiple_of(PAGE_SIZE) {
            return Err(Errno(22));
        }
        if a[3] != 0 {
            let len = Self::page_length(a[3])?;
            memory
                .name_anonymous(a[2], len, name)
                .map_err(Self::memory_errno)?;
        }
        Ok(0)
    }
    #[cfg(test)]
    #[inline(always)]
    fn mremap(&mut self, a: [u64; 6], memory: &mut Memory) -> Result<u64> {
        self.mremap_for::<Aarch64Abi>(a, memory)
    }
    pub(crate) fn mremap_for<A: LinuxMemoryAbi>(
        &mut self,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Result<u64> {
        match self.remap_progress::<A>(a, memory, false)? {
            Some(MappingProgress::Committed {
                value,
                completion: None,
            }) => value,
            _ => unreachable!("joined remap has exclusive custody"),
        }
    }
    // Failure after MREMAP_FIXED teardown has a return value *and* a
    // withdrawal obligation. Keep both until the last CPU has acknowledged.
    pub(crate) fn remap_progress<A: LinuxMemoryAbi>(
        &mut self,
        a: [u64; 6],
        memory: &mut Memory,
        live: bool,
    ) -> Result<Option<MappingProgress<Result<u64>>>> {
        let old = A::mapping_address(a[0]);
        let old_len = if a[1] == 0 {
            0
        } else {
            Self::page_length(a[1])?
        };
        let new_len = Self::page_length(a[2])?;
        let fixed = a[3] & 2 != 0;
        let may_move = a[3] & 1 != 0;
        let old_end = old.checked_add(old_len).ok_or(Errno(22))?;
        if a[3] & !3 != 0
            || fixed && !may_move
            || !old.is_multiple_of(PAGE_SIZE)
            || old_end > A::ADDRESS_LIMIT
        {
            return Err(Errno(22));
        }
        if old >= A::ADDRESS_LIMIT || memory.is_free(old, PAGE_SIZE) {
            return Err(Errno(14));
        }
        if fixed {
            let dest = a[4];
            let end = dest.checked_add(new_len).ok_or(Errno(22))?;
            if !dest.is_multiple_of(PAGE_SIZE)
                || end > A::ADDRESS_LIMIT
                || dest < old_end && old < end
            {
                return Err(Errno(22));
            }
        }
        if !fixed && old_len == new_len {
            return Ok(Some(MappingProgress::ready(Ok(old))));
        }
        let remap_error = |error| match error {
            MemoryError::Unmapped(_) => Errno(14),
            other => Self::memory_errno(other),
        };
        let check_growth = |linux: &Self, memory: &Memory| {
            if old_len == 0 {
                memory.validate_alias_source(old).map_err(remap_error)?;
            }
            if new_len > old_len && !memory.mapping_expandable(old) {
                return Err(Errno(14));
            }
            linux.admit_virtual_growth(memory, new_len.saturating_sub(old_len), None)
        };
        // Non-fixed growth has no prior effects. Select the destination
        // under the same mm custody, before admitting either range.
        if !fixed && new_len > old_len {
            check_growth(self, memory)?;
        }
        let reservation = !fixed && new_len > old_len && memory.is_reserved(old, old_len);
        let address = if fixed {
            a[4]
        } else if old_len >= new_len
            || (old_len != 0
                && A::mapping_fits(old, new_len)
                && memory.is_free(old_end, new_len - old_len))
        {
            old
        } else if may_move {
            let start = if reservation {
                RESERVATION_BASE
            } else {
                self.heap.cursor()
            };
            A::find_mapping(memory, start, new_len, 0).ok_or(Errno(12))?
        } else if old_len == 0 {
            // A duplicate needs a distinct destination.
            old
        } else {
            return Err(Errno(12));
        };
        let end = address.checked_add(new_len).ok_or(Errno(22))?;
        memory
            .with_remap(old..old_end, address..end, live, |mut operation| {
                if fixed {
                    // Linux 6.12 removes the destination before validating the
                    // surviving VMA. Shrinking also discards the tail on error.
                    operation.remove_target().map_err(Self::memory_errno)?;
                }
                if old_len > new_len {
                    operation.shrink_source().map_err(Self::memory_errno)?;
                    if !fixed {
                        return Ok(old);
                    }
                }
                if fixed {
                    check_growth(self, operation.memory())?;
                }
                let tail_lock = if new_len > old_len {
                    operation
                        .memory()
                        .lock_mode_at(if old_len == 0 { old } else { old_end - 1 })
                } else {
                    None
                };
                if tail_lock.is_some() {
                    self.admit_lock_growth(operation.memory(), new_len - old_len)?;
                }
                operation.commit(tail_lock).map_err(remap_error)?;
                if address != old && !fixed && !reservation {
                    self.heap.set_cursor(end);
                }
                Ok(address)
            })
            .transpose()
            .map_err(Self::memory_errno)
    }
    pub fn dispatch(
        &mut self,
        cpu: &mut impl Registers,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
    ) -> SyscallOutcome {
        self.dispatch_with_trace(cpu, memory, io, self.trace, 0)
    }
    /// A session's accepted-call diagnostic state owns its completion record.
    pub fn dispatch_untraced(
        &mut self,
        cpu: &mut impl Registers,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
    ) -> SyscallOutcome {
        self.dispatch_with_trace(cpu, memory, io, false, 0)
    }
    pub fn take_task_copy(&mut self, task: u32) -> Option<crate::TaskCopyCall> {
        self.task_copies.remove(&task)
    }
    pub fn task_copy_fault(&self, task: u32) -> Option<trames_memory::PageFault> {
        self.task_copies.get(&task)?.fault()
    }
    pub fn dispatch_task_untraced(
        &mut self,
        task: u32,
        cpu: &mut impl Registers,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
    ) -> SyscallOutcome {
        self.dispatch_with_trace(cpu, memory, io, false, task)
    }
    #[inline(always)]
    fn dispatch_with_trace(
        &mut self,
        cpu: &mut impl Registers,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
        trace: bool,
        task: u32,
    ) -> SyscallOutcome {
        match <crate::Aarch64Abi as crate::LinuxSyscallAbi>::dispatch(
            self,
            task,
            crate::SyscallEntry::aarch64(cpu),
            memory,
            io,
            trace,
        ) {
            crate::SyscallReturn::Return(value) => {
                cpu.set_x(0, value);
                SyscallOutcome::Continue
            }
            crate::SyscallReturn::Exit(status) => SyscallOutcome::Exit(status),
            crate::SyscallReturn::Deferred => SyscallOutcome::Deferred,
        }
    }
    /// Dispatch an already accepted guest entry without manufacturing ARM
    /// registers. The caller owns policy checks, task scheduling and committing
    /// a Return to its architecture's result register. This solo entry is not
    /// the session's worker/direct dispatch or a complete amd64 process kernel.
    #[inline]
    pub fn dispatch_entry<A: crate::LinuxSyscallAbi>(
        &mut self,
        task: u32,
        entry: crate::SyscallEntry<A>,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
    ) -> crate::SyscallReturn {
        A::dispatch(self, task, entry, memory, io, self.trace)
    }
    #[inline]
    pub fn dispatch_session_entry_untraced<A: crate::SessionSyscallAbi>(
        &mut self,
        task: u32,
        entry: crate::SyscallEntry<A>,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
    ) -> crate::SyscallReturn {
        A::dispatch_session(self, task, entry, memory, io)
    }
    // Scalarize the typed entry/handler adapter into each caller. In particular
    // the old ARM register entry need not copy a packet or shuttle a return enum.
    #[inline(always)]
    pub(crate) fn dispatch_shared_entry<A: crate::LinuxSyscallAbi>(
        &mut self,
        task: u32,
        entry: crate::SyscallEntry<A>,
        call: crate::abi::SharedCall,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
        trace: bool,
    ) -> crate::SyscallReturn {
        A::with_owner(memory, |memory| {
            self.dispatch_user_entry::<A>(task, entry, call, memory, io, trace)
        })
    }
    #[inline(always)]
    pub(crate) fn dispatch_user_entry<A: crate::LinuxSyscallAbi>(
        &mut self,
        task: u32,
        entry: crate::SyscallEntry<A>,
        call: crate::abi::SharedCall,
        memory: &mut A::Owner<'_>,
        io: &mut impl crate::execution_io::Output,
        trace: bool,
    ) -> crate::SyscallReturn {
        use crate::SyscallReturn;
        let crate::abi::SharedCall { number, args: a } = call;
        if number == 93 || number == 94 {
            if number == 94 {
                self.task_copies.clear();
                for call in self.ioctl_calls.values() {
                    call.cancel();
                }
                self.ioctl_calls.clear();
            } else {
                self.task_copies.remove(&task);
                if let Some(call) = self.ioctl_calls.remove(&task) {
                    call.cancel();
                }
            }
            self.exit_tid(memory);
            if trace {
                trames_shared::eprintln!(
                    "trames {} syscall {}: exit {}",
                    A::NAME,
                    entry.number,
                    a[0] as u8
                );
            }
            return SyscallReturn::Exit(a[0] as u8);
        }
        let old_ids = matches!(number, 143..=147 | 149 | 151 | 152).then(|| self.vfs.fs_identity());
        let result = if number == 219 && a[0] as u32 == 32 {
            self.vfs.watch_key(&self.session_keys, a)
        } else if self.task_copies.contains_key(&task)
            || memory.async_faults_possible()
                && (matches!(number, 217..=219) || number == 167 && matches!(a[0], 15 | 16))
        {
            let mut call = self.task_copies.remove(&task).unwrap_or_else(|| {
                if matches!(number, 217..=219) {
                    crate::TaskCopyCall::key_syscall(
                        number as u32,
                        self.session_keys.clone(),
                        self.vfs.key_registry(),
                        self.vfs.credentials.clone(),
                        a,
                    )
                } else {
                    crate::TaskCopyCall::name(self.command_name.clone(), a)
                }
            });
            match call.check(memory) {
                Some(result) => result,
                None => {
                    self.task_copies.insert(task, call);
                    return SyscallReturn::Deferred;
                }
            }
        } else if self.ioctl_calls.contains_key(&task)
            || number == 29 && memory.async_faults_possible()
        {
            match self.ioctl_progress(a, memory.owner_mut(), task) {
                Some(result) => result,
                None => return SyscallReturn::Deferred,
            }
        } else if number == 425 {
            self.uring_setup_for(a, memory, task)
        } else if number == 427 {
            self.uring_register_for(a, memory, task)
        } else if number == 426 {
            self.uring_enter(a, memory, self.uring_submitted(task), task)
                .and_then(|(count, ready)| {
                    if ready {
                        Ok(count as u64)
                    } else {
                        Err(Errno(11))
                    }
                })
        } else {
            self.syscall_for::<A>(number, a, memory, io)
        };
        if number == 426 && result == Err(Errno(11)) && self.uring_submitted(task).is_some() {
            return SyscallReturn::Deferred;
        }
        if let Some(old) = old_ids {
            self.vfs.reset_dumpable_after_ids(old);
        }
        self.finish_entry(entry, result, trace)
    }
    #[inline(always)]
    pub(crate) fn finish_entry<A: crate::LinuxSyscallAbi>(
        &self,
        entry: crate::SyscallEntry<A>,
        result: Result<u64>,
        trace: bool,
    ) -> crate::SyscallReturn {
        let raw = match result {
            Ok(value) => value,
            Err(e) => errno(e.0 as u64),
        };
        if raw == errno(38) || raw == errno(95) {
            A::unsupported(self, entry, raw.wrapping_neg() as u32);
        }
        if trace {
            trames_shared::eprintln!(
                "trames {} syscall {}({:x?}) = {}",
                A::NAME,
                entry.number,
                entry.args,
                raw as i64
            );
        }
        crate::SyscallReturn::Return(raw)
    }
    pub(super) fn epoll_control_parameters(
        a: [u64; 6],
        memory: &impl CpuMemory,
    ) -> Result<(u32, u64)> {
        if a[1] as u32 == 2 {
            return Ok((0, 0));
        }
        Self::check(memory, a[3], crate::epoll_abi::SIZE as usize, Access::Read)?;
        let bytes = memory.read_array::<4>(a[3]).map_err(|_| Errno(14))?;
        Ok((
            u32::from_le_bytes(bytes),
            memory
                .read_u64(a[3] + crate::epoll_abi::DATA)
                .map_err(|_| Errno(14))?,
        ))
    }
    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn syscall(
        &mut self,
        number: u64,
        a: [u64; 6],
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
    ) -> Result<u64> {
        self.syscall_for::<Aarch64Abi>(number, a, memory, io)
    }
    // Byte copies retain the ABI-qualified view. Only structural mapping
    // operations receive owner_mut(), with geometry selected through A.
    trames_shared::syscall_dispatch! {
        number number, args a;
        pub(crate) fn syscall_for<A: crate::LinuxMemoryAbi>(
        &mut self,
        number: u64,
        a: [u64; 6],
        memory: &mut A::Owner<'_>,
        io: &mut impl crate::execution_io::Output,
    ) -> Result<u64>;
        pub fn has_syscall;
        {
            5..=17 | 33..=41 | 43 | 44 | 49..=55 | 60 | 443 | 88 | 180 | 181 | 276 | 279 | 428..=433 | 442 | 452 | 457 | 458 => {
                crate::direct::namespace::owner(number as u32, a, memory, &mut self.vfs)
            },
            217..=219 => crate::key_syscall(number as u32, &self.session_keys, &self.vfs.key_registry(), &self.vfs.credentials, a, memory),
            92 => self.personality.call(a[0]),
            425 => self.uring_setup(a, memory),
            426 => self
                .uring_enter(a, memory, self.uring_submitted(0), 0)
                .and_then(|(count, ready)| {
                    if ready {
                        Ok(count as u64)
                    } else {
                        Err(Errno(11))
                    }
                }),
            427 => self.uring_register(a, memory),
            194..=195 => crate::shm::control(
                &self.vfs.descriptor_factory(), number as u32, a, memory, self.vfs.process_context(),
            ),
            196 | 197 => match self.shm_progress::<A>(number as u32, a, memory.owner_mut(), false)? {
                Some(MappingProgress::Committed { value, .. }) => value,
                _ => unreachable!("joined shmat/shmdt"),
            },
            182 | 183 | 185..=193 => crate::direct::message::call(&self.vfs.descriptor_factory(), number as u32, a, memory, self.vfs.process_context()),
            280 => self.bpf_syscall(a, memory),
            number @ 160..=162 => {
                crate::uts_call_for_task(&self.vfs.uts_capability(), &self.personality, number as u32, a, memory)
            },
            71 | 76..=77 | 84 | 213 | 223 | 267 | 285 | 286 | 287 | 437 => {
                self.file_syscall(number, a, memory, io)
            },
            69 | 70 => self.positioned_vector(a, memory, number == 70),
            291 => self.statx(a, memory),
            436 => {
                self.vfs
                    .close_range(a[0] as u32, a[1] as u32, a[2] as u32)?;
                Ok(0)
            },
            116 => crate::syslog(&self.vfs.kernel_log_capability(), a, memory),
            19 | 26 | 59 => crate::descriptor_create::call(
                &self.vfs.descriptor_factory(),
                number as u32,
                a,
                memory,
            )
            .expect("creation ABI"),
            74 => self.signalfd(a, memory),
            20 => Ok(self.vfs.epoll_create(a[0] as u32)? as u64),
            21 => {
                let (events, data) = Self::epoll_control_parameters(a, memory)?;
                self.vfs
                    .epoll_ctl(a[0] as u32, a[1] as u32, a[2] as u32, events, data)?;
                Ok(0)
            },
            27 => {
                let path = Self::path(memory, a[1])?;
                Ok(self.vfs.inotify_add(a[0] as u32, &path, a[2] as u32)? as u64)
            },
            28 => {
                self.vfs.inotify_remove(a[0] as u32, a[1] as i32)?;
                Ok(0)
            },
            32 => {
                self.vfs.flock(a[0] as u32, a[1] as u32)?;
                Ok(0)
            },
            278 => crate::getrandom(a, memory),
            198..=212 | 242 => self.network_syscall(number, a, memory),
            243 => self.receive_messages(a, memory),
            269 => self.send_messages(a, memory),
            65 => self.readv(a, memory, io),
            45 => {
                let path = Self::path(memory, a[0])?;
                self.vfs.truncate_at(&path, a[1])?;
                Ok(0)
            },
            46 => {
                self.vfs.truncate_fd(a[0] as u32, a[1])?;
                Ok(0)
            },
            47 => {
                self.vfs.allocate_fd(a[0] as u32, a[1], a[2], a[3])?;
                Ok(0)
            },
            67 | 68 => self.positioned(a, memory, number == 68),
            82 | 83 => {
                self.vfs.sync_fd(a[0] as u32, number == 83)?;
                Ok(0)
            },
            81 => {
                self.vfs.sync()?;
                Ok(0)
            },
            23 => Ok(self.vfs.dup(a[0] as u32, 0, false)? as u64),
            24 => Ok(self.vfs.dup3(a[0] as u32, a[1] as u32, a[2] as u32)? as u64),
            63 => self.read(a, memory, io),
            64 => self.write(a, memory, io),
            66 => self.writev(a, memory, io),
            56 => {
                let (path,how) = Self::import_open(memory,a,false)?;
                Ok(self.vfs.open_with(a[0] as i32,&path,how)? as u64)
            },
            57 => {
                self.vfs.close(a[0] as u32)?;
                Ok(0)
            },
            62 => self.fd_query(62, a, memory),
            61 => self.vfs.getdents_to(a[0] as u32, crate::path_queries::dirent_count(a[2]), crate::path_queries::copy_dirents(memory, a[1], crate::path_queries::DirentLayout::from_args(a))).map(|bytes| bytes.len() as u64),
            79 => {
                let (stat, _) = self.prepare_stat(a, memory);
                Self::finish_stat(a, memory, stat)
            },
            80 => self.fd_query(80, a, memory),
            25 if matches!(a[1], 1 | 3) => self.fd_query(25, a, memory),
            25 => {
                if let Some(value) = crate::fcntl::short(&self.vfs.descriptor_factory(),a) {
                    return value;
                }
                if matches!(a[1],5..=7|36..=38) {
                    return crate::record_locks::control(&self.vfs.record_file(a[0] as u32)?,a[1],a[2],memory);
                }
                let flags = self.vfs.flags(a[0] as u32)?;
                if flags & trames_vfs::O_PATH != 0 && !matches!(a[1], 0..=3 | 1030) {
                    return Err(Errno(9));
                }
                match a[1] {
                    1033 => Ok(self.vfs.seals(a[0] as u32, Some(a[2] as u32))? as u64),
                    1034 => Ok(self.vfs.seals(a[0] as u32, None)? as u64),
                    0 | 1030 => {
                        if a[2] >= self.vfs.descriptor_limit() as u64 {
                            return Err(Errno(22));
                        }
                        Ok(self.vfs.dup(a[0] as u32, a[2] as u32, a[1] == 1030)? as u64)
                    }
                    2 => {
                        self.vfs.set_cloexec(a[0] as u32, a[2] & 1 != 0)?;
                        Ok(0)
                    }
                    4 => {
                        self.vfs.set_status_flags(a[0] as u32, a[2] as u32)?;
                        Ok(0)
                    }
                    _ => Err(Errno(22)),
                }
            },
            29 => crate::ioctl::call(&mut self.vfs, a, memory),
            48 | 439 => {
                if a[2] & !7 != 0 {
                    return Err(Errno(22));
                }
                let path = Self::path(memory, a[1])?;
                let flags = if number == 439 { a[3] } else { 0 };
                if flags & !0x1300 != 0 {
                    return Err(Errno(22));
                }
                self.vfs.access_at_empty(
                    a[0] as i32,
                    &path,
                    a[2] as u32,
                    flags & 0x200 != 0,
                    flags & 0x100 != 0,
                    flags & 0x1000 != 0,
                )?;
                Ok(0)
            },
            78 => {
                let capacity = crate::path_queries::readlink_capacity(a[3])?;
                let path = Self::path(memory, a[1])?;
                let target = self.vfs.readlink_at(a[0] as i32, &path)?;
                let count = capacity.min(target.len());
                Self::check(memory, a[2], count, Access::Write)?;
                memory
                    .write(a[2], &target[..count])
                    .map_err(|_| Errno(14))?;
                Ok(count as u64)
            },
            96 => {
                // Linux records this address without touching user memory.
                self.thread_addresses.set_clear_tid(a[0]);
                Ok(self.vfs.visible_pid(self.vfs.process_context()) as u64)
            },
            98 => {
                if !a[0].is_multiple_of(4) {
                    return Err(Errno(22));
                }
                Self::check(memory, a[0], 4, Access::Read)?;
                match a[1] & !128 {
                    1 => Ok(0),
                    0 => {
                        let mut bytes = [0; 4];
                        memory.read(a[0], &mut bytes).map_err(|_| Errno(14))?;
                        if u32::from_le_bytes(bytes) != a[2] as u32 {
                            Err(Errno(11))
                        } else {
                            Err(Errno(38))
                        }
                    }
                    _ => Err(Errno(38)),
                }
            },
            125 | 126 => Ok(match a[0] as u32 {
                1 | 2 => {
                    if number == 125 {
                        99
                    } else {
                        1
                    }
                }
                0 | 3 | 5 | 6 => 0,
                _ => return Err(Errno(22)),
            }),
            168 => {
                for pointer in &a[..2] {
                    if *pointer != 0 {
                        Self::check(memory, *pointer, 4, Access::Write)?;
                    }
                }
                for pointer in &a[..2] {
                    if *pointer != 0 {
                        memory.write(*pointer, &[0; 4]).map_err(|_| Errno(14))?;
                    }
                }
                Ok(0)
            },
            172 => Ok(1),
            173 => Ok(0),
            167 if a[0] == crate::PR_SET_VMA => {
                let name = Self::prepare_vma_name(memory, a)?;
                Self::apply_vma_name(memory.owner_mut(), a, name)
            },
            167 if matches!(a[0], 15 | 16) => crate::task_name_call(&self.command_name, a, memory),
            169 => crate::gettimeofday(memory, a[0], a[1]),
            444..=446 => self.vfs.landlock_call(number as u32, a, memory),
            @dynamic number if crate::credential_entry(number as u32, a) => {
                let dumpable = self.vfs.dumpable_state();
                crate::credential_call(
                    &mut self.vfs.credentials,
                    &dumpable,
                    1,
                    number as u32,
                    a,
                    memory,
                    |_| Err(Errno(3)),
                )
                .map(|result| result.value)
            },
            166 => {
                let previous = self.vfs.set_umask(a[0] as u32);
                Ok(previous as u64)
            },
            216 => self.mremap_for::<A>(a, memory.owner_mut()),
            227 => {
                crate::memory_sync::prepare(memory, a)
                    .expect("original writeback capability")?
                    .run().map(|()| 0).map_err(Self::memory_errno)
            },
            235 => crate::mempolicy::bind_for::<A>(memory, a, self.vfs.credentials.has_cap(trames_vfs::capabilities::SYS_NICE)),
            236 => self.memory_policy.get(memory,a),
            237 => self.memory_policy.set(memory,a),
            450 => crate::mempolicy::home_node::<A>(memory.owner(),a),
            232 => crate::memory_query(memory,232,a).expect("original residency capability"),
            233 => {
                if a[2] as u32 != 4 { return crate::memory_query(memory,233,a).expect("original mapping capability"); }
                self.mapping_control::<A>(233, a, memory.owner_mut())
            },
            214 => Ok(self.brk_for::<A>(a[0], memory.owner_mut())),
            282 => self.create_userfaultfd(memory.owner_mut(), a[0]),
            222 => self.mmap_impl_for::<A>(a, memory.owner_mut()),
            215 | 226 => self.mapping_control::<A>(number as u32, a, memory.owner_mut()),
            228..=231 | 284 => self.memory_lock::<A>(number, a, memory.owner_mut()),
            @fallback => Err(Errno(38)),

        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_vfs::O_NONBLOCK;
    #[test]
    fn hardware_file_reads_survive_unrelated_calls_and_revoke_on_truncate() {
        for prot in [1, 5] {
            let mut linux = Linux::new(0);
            let mut memory = Memory::default();
            let fd = linux
                .vfs
                .open_at(trames_vfs::AT_FDCWD, b"/mapped", 0x42, 0o600)
                .unwrap();
            linux
                .vfs
                .write(fd, &vec![65; 17 * PAGE_SIZE as usize])
                .unwrap();
            let task = memory.task_memory().unwrap();
            let peer = task.clone();
            let before = task.mm().hardware_generation();
            let mut install = |fd, pages| {
                let a = [0, pages * PAGE_SIZE, prot, 2, fd, 0];
                let Some(MappingProgress::Committed {
                    value,
                    completion: None,
                }) = linux.mapping_live_for::<Aarch64Abi>(222, a, &mut memory)
                else {
                    panic!("file insertion required a checkpoint")
                };
                value
            };
            let base = install(fd as u64, 17).unwrap();
            for i in (0..17).rev() {
                assert_eq!(peer.read_array::<1>(base + i * PAGE_SIZE), Ok([65]));
            }
            assert_eq!(install(u64::MAX, 1), Err(Errno(9)));
            assert!(install(fd as u64, 1).is_ok());
            assert_eq!(task.mm().hardware_generation(), before);
            drop((peer, task));
            memory.publish_joined().unwrap();
            let task = memory.task_memory().unwrap();
            assert_eq!(task.mm().hardware_generation(), before);
            assert_eq!(task.read_array::<1>(base), Ok([65]));
            drop(task);
            linux.vfs.truncate_fd(fd, 0).unwrap();
            let task = memory.task_memory().unwrap();
            assert_ne!(task.mm().hardware_generation(), before);
            assert_eq!(task.read_array::<1>(base), Err(MemoryError::Bus(base)));
        }
    }

    #[test]
    fn transfer_allocation_failure_preserves_scratch_and_allows_retry() {
        let mut bytes = vec![1, 2, 3, 4];
        let pointer = bytes.as_ptr();
        Linux::io_scratch(&mut bytes, 2).unwrap();
        assert_eq!(
            Linux::gather_parts(&Memory::default(), &[], usize::MAX, &mut bytes),
            Err(Errno(12))
        );
        assert_eq!(bytes, [1, 2]);
        Linux::io_scratch(&mut bytes, 4).unwrap();
        assert_eq!(bytes.as_ptr(), pointer);
        assert_eq!(bytes, [1, 2, 0, 0]);
        assert_eq!(Linux::io_parts::<(u64, usize)>(usize::MAX), Err(Errno(12)));
        Linux::io_scratch(&mut bytes, 0).unwrap();
        assert!(bytes.is_empty());
    }

    #[test]
    fn zero_mapping_retains_write_access_after_close() {
        for (mode, flags, expected) in [(0, 1, Err(Errno(13))), (2, 1, Ok(0)), (0, 2, Ok(0))] {
            let mut linux = Linux::new(0);
            linux.vfs.set_runtime_info(1, Default::default());
            let mut memory = Memory::default();
            let fd = linux.vfs.open_at(-100, b"/dev/zero", mode, 0).unwrap();
            let base = linux
                .mmap([0, PAGE_SIZE, 1, flags, fd as u64, 0], &mut memory)
                .unwrap();
            linux.vfs.close(fd).unwrap();
            for prot in [2, 3] {
                assert_eq!(
                    linux.mapping_control::<Aarch64Abi>(
                        226,
                        [base, PAGE_SIZE, prot, 0, 0, 0],
                        &mut memory
                    ),
                    expected
                );
            }
        }
    }
    #[test]
    fn additive_mprotect_keeps_both_mapping_abis_and_fallback_errors() {
        fn check<A: LinuxMemoryAbi>() {
            let mut linux = Linux::new(0);
            let mut memory = Memory::default();
            memory.reserve(0x200000, 3 * PAGE_SIZE, false).unwrap();
            let args = |address, len, prot| [address, len, prot, 0, 0, 0];
            assert_eq!(
                linux.mprotect_additive_for::<A>(args(0x200001, PAGE_SIZE, 3), &mut memory),
                Some(Err(Errno(22)))
            );
            assert_eq!(
                linux.mprotect_additive_for::<A>(args(0x200000, u64::MAX, 3), &mut memory),
                Some(Err(Errno(12)))
            );
            for prot in [0, 2, 4, 5, 7, 0x1003] {
                assert!(linux
                    .mprotect_additive_for::<A>(args(0x200000, PAGE_SIZE, prot), &mut memory)
                    .is_none());
            }
            assert_eq!(
                linux.mprotect_additive_for::<A>(args(0x200000, PAGE_SIZE - 1, 1), &mut memory),
                Some(Ok(0))
            );
            assert_eq!(
                linux.mprotect_additive_for::<A>(args(0x201000, PAGE_SIZE, 3), &mut memory),
                Some(Ok(0))
            );
            memory.write(0x201000, b"ok").unwrap();
            assert!(linux
                .mprotect_additive_for::<A>(args(0x201000, 3 * PAGE_SIZE, 3), &mut memory)
                .is_none());
            assert_eq!(
                linux.mapping_control::<A>(226, args(0x201000, 3 * PAGE_SIZE, 3), &mut memory),
                Err(Errno(12))
            );
        }
        check::<trames_execution::Aarch64Abi>();
        check::<trames_execution::X86_64Abi>();
    }
    #[test]
    fn thread_exit_registration_accepts_unmapped_addresses_and_keeps_original_task_identity() {
        let mut l = Linux::new(0);
        let mut m = Memory::default();
        let mut output = CapturedOutput::default();
        assert_eq!(
            l.syscall(96, [0x9000, 0, 0, 0, 0, 0], &mut m, &mut output),
            Ok(1)
        );
        assert_eq!(l.clear_tid_address(), 0x9000);
        m.map(0x9000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x9000, 42u32.to_le_bytes()).unwrap();
        let original = l.thread_addresses().clone();
        original.set_robust(0x9100);
        let mut child = l.clone_with_files(true);
        assert_eq!(child.thread_addresses().robust(), 0);
        child.fork_tid(0x9004);
        assert!(!alloc::sync::Arc::ptr_eq(
            l.thread_addresses(),
            child.thread_addresses()
        ));
        l.exit_tid(&mut m);
        assert_eq!(m.read_array::<4>(0x9000).unwrap(), [0; 4]);
        assert_eq!(original.clear_tid(), 0);
        assert_eq!(child.clear_tid_address(), 0x9004);
        l.fork_tid(0xdead0000);
        l.exit_tid(&mut m);
        assert_eq!(original.clear_tid(), 0);
        l.fork_tid(0x9000);
        let mut image = Linux::new(0);
        image.inherit_exec_addresses(&l);
        assert!(alloc::sync::Arc::ptr_eq(
            image.thread_addresses(),
            &original
        ));
        assert_eq!(original.clear_tid(), 0);
        assert_eq!(original.robust(), 0);
    }
    #[test]
    fn first_touch_output_quota_failure_does_not_consume_file_input() {
        let mut l = Linux::new(0);
        let mut m = Memory::new(4 * PAGE_SIZE as usize);
        m.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        m.set_total_limit(PAGE_SIZE as usize).unwrap();
        m.write_array(0x1000, [17u8]).unwrap();
        l.vfs
            .import_file(b"/quota-input", b"retained".to_vec())
            .unwrap();
        let fd = l
            .vfs
            .open_at(trames_vfs::AT_FDCWD, b"/quota-input", 0, 0)
            .unwrap();
        assert_eq!(
            l.syscall(
                63,
                [fd as u64, 0x2000, 8, 0, 0, 0],
                &mut m,
                &mut CapturedOutput::default()
            ),
            Err(Errno(14))
        );
        assert_eq!(m.read_array::<8>(0x2000), Ok([0; 8]));
        assert_eq!(l.vfs.read(fd, 8).unwrap(), b"retained");
    }
    #[test]
    fn reused_write_scratch_shrinks_and_never_emits_stale_or_faulting_bytes() {
        let mut linux = Linux::new(0);
        let mut memory = memory();
        let fd = linux
            .vfs
            .open_at(trames_vfs::AT_FDCWD, b"/scratch", 0x42, 0o600)
            .unwrap();
        let mut buffer = Vec::new();
        let mut io = crate::CapturedOutput::default();
        memory.write(0x1000, b"abcdef").unwrap();
        assert_eq!(
            linux.write_scratch(
                [fd as u64, 0x1000, 6, 0, 0, 0],
                &memory,
                &mut io,
                &mut buffer
            ),
            Ok(6)
        );
        let capacity = buffer.capacity();
        linux.vfs.seek(fd, 0, 0).unwrap();
        memory.write(0x1000, b"x").unwrap();
        assert_eq!(
            linux.write_scratch(
                [fd as u64, 0x1000, 1, 0, 0, 0],
                &memory,
                &mut io,
                &mut buffer
            ),
            Ok(1)
        );
        assert_eq!(buffer.len(), 1);
        assert_eq!(buffer.capacity(), capacity);
        assert_eq!(
            linux.write_scratch(
                [fd as u64, 0x9000, 2, 0, 0, 0],
                &memory,
                &mut io,
                &mut buffer
            ),
            Err(Errno(14))
        );
        assert_eq!(linux.vfs.seek(fd, 0, 1).unwrap(), 1);
        assert_eq!(linux.vfs.pread(fd, 6, 0).unwrap(), b"xbcdef");
    }
    #[test]
    fn mmap_virtual_capacity_is_independent_of_the_resident_budget() {
        let mut linux = Linux::new(0);
        let mut memory = Memory::new(PAGE_SIZE as usize);
        // Length admission must not confuse virtual bytes with resident RAM.
        let args = [0, 513 * 1024 * 1024, 3, 0, 0, 0];
        assert_eq!(linux.mmap(args, &mut memory), Err(Errno(22)));
        assert_eq!(
            linux.mmap([0, ADDRESS_LIMIT, 3, 0x22, u64::MAX, 0], &mut memory),
            Err(Errno(12))
        );
        let base = linux
            .mmap([0, 32 * PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut memory)
            .unwrap();
        assert_eq!(memory.mapped_bytes(), 32 * PAGE_SIZE as usize);
        assert_eq!(memory.resident_bytes(), 0);
        memory.write(base, b"x").unwrap();
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(
            memory.write(base + PAGE_SIZE, b"y"),
            Err(MemoryError::Limit)
        );
    }
    #[test]
    fn finite_address_limit_covers_growth_aliases_replacement_and_revalidation() {
        let mut linux = Linux::new(0x10000);
        let mut m = Memory::default();
        const P: u64 = PAGE_SIZE;
        let a = 0x20000;
        let b = 0x80000;
        m.reserve(a, 2 * P, false).unwrap();
        m.map_shared_anonymous(b, P, Permissions::RW, false)
            .unwrap();
        let args = [0, 2 * P, 3, 0x22, u64::MAX, 0];
        let mut plan = linux.prepare_mmap(args, &m).unwrap();
        linux.vfs.memory_resource_limits().set(9, 3 * P);
        assert_eq!(
            linux.revalidate_mmap_for::<Aarch64Abi>(args, &mut plan, &m),
            Err(Errno(12))
        );
        assert_eq!(
            linux.mremap([a, 2 * P, 3 * P, 0, 0, 0], &mut m),
            Err(Errno(12))
        );
        assert_eq!(linux.mremap([b, 0, P, 1, 0, 0], &mut m), Err(Errno(12)));
        assert_eq!(linux.mremap([a, 0, P, 1, 0, 0], &mut m), Err(Errno(22)));
        assert_eq!(linux.mmap([a, 2 * P, 3, 0x32, u64::MAX, 0], &mut m), Ok(a));
        assert_eq!(
            linux.mmap([a + P, 2 * P, 3, 0x32, u64::MAX, 0], &mut m),
            Err(Errno(12))
        );
        m.write(a, b"Q").unwrap();
        assert_eq!(linux.mremap([a, 2 * P, 3 * P, 3, b, 0], &mut m), Ok(b));
        assert_eq!(m.read_array::<1>(b).unwrap(), *b"Q");
        assert_eq!(m.virtual_bytes(), 3 * P);
        linux.vfs.memory_resource_limits().set(9, P);
        assert_eq!(linux.mremap([b, 3 * P, 2 * P, 0, 0, 0], &mut m), Ok(b));
        assert_eq!(m.virtual_bytes(), 2 * P);
    }
    #[test]
    fn constrained_mmap_cursor_reuses_freed_large_ranges_at_arena_end() {
        let mut linux = Linux::new(0x3000);
        let mut memory = Memory::new(PAGE_SIZE as usize);
        let limit = 1 << 34;
        memory.set_va_limit(limit).unwrap();
        memory
            .map(limit - PAGE_SIZE, PAGE_SIZE, Permissions::NONE)
            .unwrap();
        let len = 0x14004000; // Navigation's repeated 320 MiB + 16 KiB request.
        let mut addresses = trames_shared::collections::HashSet::default();
        let mut reused = false;
        for _ in 0..100 {
            let address = linux
                .mmap([0, len, 3, 0x22, u64::MAX, 0], &mut memory)
                .unwrap();
            assert!(address + len <= limit - PAGE_SIZE);
            reused |= !addresses.insert(address);
            memory.unmap(address, len).unwrap();
        }
        assert!(reused, "bounded allocation must wrap into freed holes");
        assert_eq!(memory.resident_bytes(), 0);
        assert_eq!(memory.mapped_bytes(), PAGE_SIZE as usize);
    }
    #[test]
    fn huge_private_mmap_and_mremap_only_charge_reached_pages() {
        let mut linux = Linux::new(0x3000);
        let mut memory = Memory::new(2 * PAGE_SIZE as usize);
        let len = 32 << 30;
        let base = linux
            .mmap([0, len, 3, 0x22, u64::MAX, 0], &mut memory)
            .unwrap();
        assert_eq!(memory.resident_bytes(), 0);
        memory.write_array(base + len - 8, [42; 8]).unwrap();
        let target = 1 << 40;
        assert_eq!(
            linux.mremap([base, len, 2 * len, 3, target, 0], &mut memory),
            Ok(target)
        );
        assert_eq!(memory.read_array::<8>(target + len - 8).unwrap(), [42; 8]);
        assert_eq!(memory.read_array::<8>(target + len).unwrap(), [0; 8]);
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        let shared = linux
            .mmap([0, len, 3, 0x21, u64::MAX, 0], &mut memory)
            .unwrap();
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        memory.write_array(shared + len - 8, [23; 8]).unwrap();
        assert_eq!(memory.resident_bytes(), 2 * PAGE_SIZE as usize);
        assert_eq!(
            memory.write_array(shared, [1]),
            Err(trames_memory::MemoryError::Limit)
        );
    }

    #[test]
    fn tagged_existing_mappings_and_untagged_placement_have_distinct_roles() {
        let mut linux = Linux::new(0);
        let mut memory = Memory::default();
        let mut output = CapturedOutput::default();
        let base = 0x8000;
        let tagged = base | 0xab00_0000_0000_0000;
        let target = base + 4 * PAGE_SIZE;
        memory.map(base, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(target, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(base, &[42]).unwrap();
        memory.write(target, &[99]).unwrap();
        let mut call = |number, args| linux.syscall(number, args, &mut memory, &mut output);
        assert_eq!(call(226, [tagged, PAGE_SIZE, 2, 0, 0, 0]), Ok(0));
        assert_eq!(call(227, [tagged, PAGE_SIZE, 4, 0, 0, 0]), Ok(0));
        assert_eq!(
            call(
                216,
                [tagged, PAGE_SIZE, PAGE_SIZE, 3, tagged + 4 * PAGE_SIZE, 0]
            ),
            Err(Errno(22))
        );
        assert!(call(222, [tagged, PAGE_SIZE, 3, 0x32, u64::MAX, 0]).is_err());
        assert_eq!(
            call(233, [tagged + PAGE_SIZE, PAGE_SIZE, 4, 0, 0, 0]),
            Ok(0)
        );
        assert_eq!(
            call(215, [tagged + PAGE_SIZE, PAGE_SIZE, 0, 0, 0, 0]),
            Ok(0)
        );
        assert_eq!(memory.read_array::<1>(target).unwrap(), [99]);
        assert!(memory.is_free(base + PAGE_SIZE, PAGE_SIZE));
        assert_eq!(
            linux.mremap([tagged, PAGE_SIZE, PAGE_SIZE, 3, target, 0], &mut memory),
            Ok(target)
        );
        assert!(memory.is_free(base, PAGE_SIZE));
        assert_eq!(memory.read_array::<1>(target).unwrap(), [42]);
    }

    #[test]
    fn munmap_metadata_exhaustion_returns_enomem_and_retains_the_range() {
        let mut linux = Linux::new(0);
        let mut m = Memory::new(0);
        let mut out = CapturedOutput::default();
        linux.vfs.map_count_limit().set(8);
        m.bind_map_count(linux.vfs.map_count_limit());
        for i in 0..8 {
            m.reserve(0x10000 + i * 4 * PAGE_SIZE, 3 * PAGE_SIZE, false)
                .unwrap();
        }
        assert_eq!(
            linux.syscall(215, [0x11000, PAGE_SIZE, 0, 0, 0, 0], &mut m, &mut out),
            Err(Errno(12))
        );
        assert!(m.is_reserved(0x10000, 3 * PAGE_SIZE));
        assert_eq!(m.mapped_bytes(), 0);
        assert_eq!(
            linux.syscall(215, [0x11001, PAGE_SIZE, 0, 0, 0, 0], &mut m, &mut out),
            Err(Errno(22))
        );
        assert_eq!(
            linux.syscall(215, [0x10000, 3 * PAGE_SIZE, 0, 0, 0, 0], &mut m, &mut out),
            Ok(0)
        );
        assert!(m.is_free(0x10000, 3 * PAGE_SIZE));
    }
    use crate::CapturedOutput;
    fn memory() -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        m
    }

    #[test]
    fn positioned_vectors_preserve_offset_and_validate_descriptors() {
        let mut l = Linux::new(0x3000);
        let mut m = memory();
        let mut io = CapturedOutput::default();
        l.vfs.import_file(b"/file", b"abcdef".to_vec()).unwrap();
        let fd = l.vfs.open_at(-100, b"/file", 2, 0).unwrap() as u64;
        l.vfs.seek(fd as u32, 3, 0).unwrap();
        for (i, value) in [0x1100u64, 2, 0x1200, 2].into_iter().enumerate() {
            m.write(0x1000 + i as u64 * 8, &value.to_le_bytes())
                .unwrap();
        }
        assert_eq!(
            l.syscall(69, [fd, 0x1000, 2, 1, 0, 0], &mut m, &mut io),
            Ok(4)
        );
        assert_eq!(m.read_array::<2>(0x1100).unwrap(), *b"bc");
        assert_eq!(m.read_array::<2>(0x1200).unwrap(), *b"de");
        assert_eq!(l.vfs.seek(fd as u32, 0, 1).unwrap(), 3);
        m.write(0x1010, &ADDRESS_LIMIT.to_le_bytes()).unwrap();
        assert_eq!(
            l.syscall(70, [fd, 0x1000, 2, 0, 0, 0], &mut m, &mut io),
            Err(Errno(14))
        );
        assert_eq!(l.vfs.pread(fd as u32, 6, 0).unwrap(), b"abcdef");
        assert_eq!(
            l.syscall(69, [fd, 0x1000, 0, u64::MAX, 0, 0], &mut m, &mut io),
            Err(Errno(22))
        );
        assert_eq!(
            l.syscall(69, [fd, 0x1000, 1025, 0, 0, 0], &mut m, &mut io),
            Err(Errno(22))
        );
    }
    #[test]
    fn large_regular_read_and_pread_stop_at_destination_fault_or_eof() {
        let mut linux = Linux::new(0x3000);
        let mut mem = Memory::default();
        let base = 0x10000u64;
        let mapped = MAX_WRITE + 4096;
        mem.map(base, mapped as u64, Permissions::RW).unwrap();
        let len = mapped + 37;
        let data: Vec<_> = (0..len).map(|i| (i % 239) as u8).collect();
        linux.vfs.import_file(b"/large", data.clone()).unwrap();
        let fd = linux.vfs.open_at(-100, b"/large", 0, 0).unwrap();
        let mut io = CapturedOutput::default();
        for (number, offset, expected) in [(67, 81, len - 81), (63, 0, mapped)] {
            let args = [fd as u64, base, (len + 100) as u64, offset, 0, 0];
            assert_eq!(
                linux.syscall(number, args, &mut mem, &mut io),
                Ok(expected as u64)
            );
            assert_eq!(
                mem.read_array::<17>(base + expected as u64 - 17).unwrap(),
                data[offset as usize + expected - 17..offset as usize + expected]
            );
            assert_eq!(
                linux.vfs.seek(fd, 0, 1),
                Ok(if number == 63 { expected as u64 } else { 0 })
            );
        }
    }
    #[test]
    fn regular_file_writev_crosses_stream_chunk_in_one_call() {
        let mut linux = Linux::new(0x3000);
        let mut mem = Memory::default();
        let size = MAX_WRITE + 8192;
        mem.map(0x1000, (size + 4096) as u64, Permissions::RW)
            .unwrap();
        let mut io = CapturedOutput::default();
        linux.vfs.import_file(b"/large", Vec::new()).unwrap();
        let fd = linux.vfs.open_at(-100, b"/large", 2, 0).unwrap();
        for (i, word) in [0x2000u64, 17, 0x2011, (size - 17) as u64]
            .into_iter()
            .enumerate()
        {
            mem.write_array(0x1000 + 8 * i as u64, word.to_le_bytes())
                .unwrap();
        }
        mem.write(0x2000 + size as u64 - 4, b"tail").unwrap();
        let args = [fd as u64, 0x1000, 2, 0, 0, 0];
        assert_eq!(linux.syscall(66, args, &mut mem, &mut io), Ok(size as u64));
        assert_eq!(linux.vfs.seek(fd, 0, 1), Ok(size as u64));
        assert_eq!(linux.vfs.pread(fd, 4, size as u64 - 4).unwrap(), b"tail");
    }
    #[test]
    fn regular_file_fault_advances_only_the_transferred_prefix() {
        let mut linux = Linux::new(0x3000);
        let mut memory = memory();
        let mut io = CapturedOutput::default();
        linux.vfs.import_file(b"/file", b"abcdef".to_vec()).unwrap();
        let fd = linux.vfs.open_at(-100, b"/file", 2, 0).unwrap();
        let alias = linux.vfs.dup(fd, 0, false).unwrap();
        for (i, value) in [0x2000u64, 1, 0x2fff, 3, 0x2100, 2].into_iter().enumerate() {
            memory
                .write_array(0x1000 + i as u64 * 8, value.to_le_bytes())
                .unwrap();
        }
        let args = [fd as u64, 0x1000, 3, 0, 0, 0];
        assert_eq!(linux.syscall(65, args, &mut memory, &mut io), Ok(2));
        assert_eq!(memory.read_array::<1>(0x2000).unwrap(), *b"a");
        assert_eq!(memory.read_array::<1>(0x2fff).unwrap(), *b"b");
        assert_eq!(memory.read_array::<2>(0x2100).unwrap(), [0; 2]);
        assert_eq!(linux.vfs.seek(alias, 0, 1), Ok(2));
        memory.write(0x2000, b"x").unwrap();
        memory.write(0x2fff, b"y").unwrap();
        let mut positioned = args;
        positioned[3] = 3;
        assert_eq!(linux.syscall(70, positioned, &mut memory, &mut io), Ok(2));
        assert_eq!(linux.vfs.pread(alias, 6, 0).unwrap(), b"abcxyf");
        assert_eq!(linux.vfs.seek(alias, 0, 1), Ok(2));
        memory.write_array(0x1020, u64::MAX.to_le_bytes()).unwrap();
        assert_eq!(
            linux.syscall(65, args, &mut memory, &mut io),
            Err(Errno(14))
        );
        assert_eq!(linux.vfs.seek(alias, 0, 1), Ok(2));
    }
    #[test]
    fn statx_has_real_identity_and_does_not_claim_birth_time() {
        let mut l = Linux::new(0x3000);
        let mut m = memory();
        let mut io = CapturedOutput::default();
        l.vfs.import_file(b"/file", b"abc".to_vec()).unwrap();
        let fd = l.vfs.open_at(-100, b"/file", 0, 0).unwrap() as u64;
        m.write(0x1000, b"/file\0").unwrap();
        assert_eq!(
            l.syscall(
                291,
                [(-100i64) as u64, 0x1000, 0, 0x7ff, 0x1200, 0],
                &mut m,
                &mut io
            ),
            Ok(0)
        );
        assert_eq!(m.read_array::<4>(0x1200).unwrap(), 0x17ffu32.to_le_bytes());
        assert_eq!(m.read_u64(0x1228).unwrap(), 3);
        let inode = m.read_u64(0x1220).unwrap();
        assert_eq!(m.read_u64(0x1290).unwrap(), 1);
        assert_eq!(
            l.syscall(291, [fd, 0, 0x1000, 0, 0x1300, 0], &mut m, &mut io),
            Ok(0)
        );
        assert_eq!(m.read_u64(0x1320).unwrap(), inode);
        assert_eq!(
            l.syscall(291, [fd, 0, 0x7000, 0, 0x1300, 0], &mut m, &mut io),
            Err(Errno(22))
        );
        assert_eq!(
            l.syscall(291, [fd, 0, 0x1000, 0x80000000, 0x1300, 0], &mut m, &mut io),
            Err(Errno(22))
        );
    }
    #[test]
    fn invalid_syslog_buffer_cannot_consume_or_clear_diagnostics() {
        let mut l = Linux::new(0x3000);
        let mut m = memory();
        let mut io = CapturedOutput::default();
        l.vfs.log(4, "retained diagnostic");
        for action in [2, 4] {
            assert_eq!(
                l.syscall(116, [action, ADDRESS_LIMIT, 100, 0, 0, 0], &mut m, &mut io),
                Err(Errno(14))
            );
        }
        assert!(String::from_utf8(l.vfs.syslog(3, 4096).unwrap())
            .unwrap()
            .contains("retained diagnostic"));
        assert!(l.vfs.syslog_size(9).unwrap() > 0);
    }
    #[test]
    fn canonical_sync_persists_open_file_length_and_contents() {
        let directory = std::env::temp_dir().join(format!(
            "trames-linux-sync-{}-{}",
            std::process::id(),
            trames_shared::time::SystemTime::now()
                .duration_since(trames_shared::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut linux = Linux::new(0x3000);
        linux.vfs = Vfs::open_disk(&directory, trames_vfs::DiskOptions::default()).unwrap();
        let fd = linux.vfs.open_at(-100, b"/sync-data", 0x42, 0o600).unwrap();
        linux.vfs.write(fd, b"durable length and data").unwrap();
        let mut memory = memory();
        let mut io = CapturedOutput::default();
        assert_eq!(linux.syscall(162, [0; 6], &mut memory, &mut io), Ok(0));
        assert_eq!(linux.syscall(81, [0; 6], &mut memory, &mut io), Ok(0));
        drop(linux);
        let mut reopened = Vfs::open_disk(&directory, trames_vfs::DiskOptions::default()).unwrap();
        let fd = reopened.open_at(-100, b"/sync-data", 0, 0).unwrap();
        assert_eq!(reopened.read(fd, 64).unwrap(), b"durable length and data");
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn virtual_reservations_do_not_scatter_ordinary_heap_regions() {
        let mut linux = Linux::new(0x3000);
        let mut m = memory();
        let first = linux
            .mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut m)
            .unwrap();
        let large = linux
            .mmap([0, 16 << 30, 0, 0x4022, u64::MAX, 0], &mut m)
            .unwrap();
        assert_eq!(m.resident_bytes(), 0);
        let next = linux
            .mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut m)
            .unwrap();
        assert_eq!(next, first + PAGE_SIZE);
        // The reservation remains exclusive and can be committed in place.
        assert!(!m.is_free(large, 16 << 30));
        let at = large + (8 << 30);
        assert_eq!(
            linux.mmap([at, PAGE_SIZE, 3, 0x32, u64::MAX, 0], &mut m),
            Ok(at)
        );
        m.write(at, b"reserved").unwrap();
        assert_eq!(m.read_array::<8>(at).unwrap(), *b"reserved");
        assert_eq!(
            linux.mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut m),
            Ok(next + PAGE_SIZE)
        );
        assert!(m.is_reserved(at + PAGE_SIZE, PAGE_SIZE));
    }
    #[test]
    fn proc_address_policy_matches_fixed_zero_and_repeatable_mmap_layout() {
        let run = || {
            let mut linux = Linux::new(0x3000);
            linux.vfs.set_runtime_info(1, Default::default());
            let mut m = memory();
            for (path, expected) in [
                (b"/proc/sys/vm/mmap_min_addr".as_slice(), b"0\n"),
                (b"/proc/sys/kernel/randomize_va_space".as_slice(), b"0\n"),
            ] {
                let fd = linux.vfs.open_at(-100, path, 0, 0).unwrap();
                assert_eq!(linux.vfs.pread(fd, 32, 0).unwrap(), expected);
            }
            assert_eq!(
                linux.mmap([0, PAGE_SIZE, 3, 0x32, u64::MAX, 0], &mut m),
                Ok(0)
            );
            linux
                .mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut m)
                .unwrap()
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn accepted_mmap_hints_do_not_relocate_ordinary_allocations() {
        let mut linux = Linux::new(0x3000);
        let mut m = memory();
        let high = 0x4000_0000_0000;
        let args = [high, PAGE_SIZE, 0, 0x22, u64::MAX, 0];
        assert_eq!(linux.mmap(args, &mut m), Ok(high));
        assert_eq!(
            linux.mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut m),
            Ok(0x1000_0000)
        );
        // A conflicting reservation hint searches the virtual-only arena.
        assert_eq!(linux.mmap(args, &mut m), Ok(high + PAGE_SIZE));
        assert_eq!(
            linux.mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut m),
            Ok(0x1000_1000)
        );
        assert_eq!(
            linux.mmap([high + PAGE_SIZE, PAGE_SIZE, 0, 0x32, u64::MAX, 0], &mut m),
            Ok(high + PAGE_SIZE)
        );
        assert_eq!(
            linux.mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut m),
            Ok(0x1000_2000)
        );
    }
    #[test]
    fn reservation_remaps_and_fixed_moves_preserve_ordinary_cursor() {
        let mut linux = Linux::new(0x3000);
        let mut m = memory();
        let args = [0, PAGE_SIZE, 0, 0x22, u64::MAX, 0];
        let first = linux.mmap(args, &mut m).unwrap();
        let second = linux.mmap(args, &mut m).unwrap();
        let moved = linux
            .mremap([first, PAGE_SIZE, PAGE_SIZE * 2, 1, 0, 0], &mut m)
            .unwrap();
        assert_eq!(moved, second + PAGE_SIZE);
        assert!(m.is_reserved(moved, PAGE_SIZE * 2));
        assert!(m.is_free(first, PAGE_SIZE));
        assert_eq!(linux.mmap(args, &mut m), Ok(first));
        let heap = linux
            .mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut m)
            .unwrap();
        m.write(heap, b"remapped").unwrap();
        let fixed = RESERVATION_BASE + (32 << 30);
        assert_eq!(
            linux.mremap([heap, PAGE_SIZE, PAGE_SIZE, 3, fixed, 0], &mut m),
            Ok(fixed)
        );
        assert_eq!(m.read_array::<8>(fixed).unwrap(), *b"remapped");
        assert_eq!(
            linux.mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut m),
            Ok(heap + PAGE_SIZE)
        );
    }
    #[test]
    fn fionread_bad_pointer_preserves_socket_and_pipe_data() {
        for pipe in [false, true] {
            let mut linux = Linux::new(0x3000);
            let [read, write] = if pipe {
                linux.vfs.pipe(O_NONBLOCK).unwrap()
            } else {
                linux.vfs.socketpair(1, 1 | O_NONBLOCK, 0).unwrap()
            };
            linux.vfs.write(write, b"queued").unwrap();
            let alias = linux.vfs.dup(read, 3, true).unwrap();
            let mut m = memory();
            let mut out = CapturedOutput::default();
            assert_eq!(
                linux.syscall(
                    29,
                    [alias as u64, 0x541b, u64::MAX, 0, 0, 0],
                    &mut m,
                    &mut out
                ),
                Err(Errno(14))
            );
            assert_eq!(
                linux.syscall(
                    29,
                    [alias as u64, 0x541b, 0x1000, 0, 0, 0],
                    &mut m,
                    &mut out
                ),
                Ok(0)
            );
            assert_eq!(u32::from_le_bytes(m.read_array(0x1000).unwrap()), 6);
            assert_eq!(linux.vfs.read(read, 6).unwrap(), b"queued");
            linux.vfs.close(write).unwrap();
            assert_eq!(
                linux.syscall(
                    29,
                    [alias as u64, 0x541b, 0x1000, 0, 0, 0],
                    &mut m,
                    &mut out
                ),
                Ok(0)
            );
            assert_eq!(m.read_array::<4>(0x1000).unwrap(), [0; 4]);
        }
    }
    #[test]
    fn stdio_nonblocking_ioctl_preserves_alias_flags_and_fault_atomicity() {
        let mut linux = Linux::new(0x3000);
        let mut m = memory();
        let mut out = CapturedOutput::default();
        let alias = linux.vfs.dup(1, 3, true).unwrap();
        m.write(0x1000, &1u32.to_le_bytes()).unwrap();
        assert_eq!(
            linux.syscall(29, [1, 0x5421, 0x1000, 0, 0, 0], &mut m, &mut out),
            Ok(0)
        );
        assert_ne!(linux.vfs.flags(alias).unwrap() & O_NONBLOCK, 0);
        assert_ne!(linux.vfs.flags(alias).unwrap() & trames_vfs::O_CLOEXEC, 0);
        assert_eq!(
            linux.syscall(
                29,
                [alias as u64, 0x5421, u64::MAX, 0, 0, 0],
                &mut m,
                &mut out
            ),
            Err(Errno(14))
        );
        assert_ne!(linux.vfs.flags(1).unwrap() & O_NONBLOCK, 0);
        m.write(0x1000, &0u32.to_le_bytes()).unwrap();
        assert_eq!(
            linux.syscall(
                29,
                [alias as u64, 0x5421, 0x1000, 0, 0, 0],
                &mut m,
                &mut out
            ),
            Ok(0)
        );
        assert_eq!(linux.vfs.flags(1).unwrap() & O_NONBLOCK, 0);
    }

    #[test]
    fn invalid_read_buffer_does_not_consume_file_or_stdin() {
        let mut linux = Linux::new(0x3000);
        let mut m = memory();
        let mut out = CapturedOutput {
            stdin: b"input".to_vec().into(),
            ..CapturedOutput::default()
        };
        linux.vfs.import_file(b"/file", b"abc".to_vec()).unwrap();
        let fd = linux.vfs.open_at(-100, b"/file", 0, 0).unwrap() as u64;
        assert_eq!(
            linux.syscall(63, [fd, u64::MAX, 3, 0, 0, 0], &mut m, &mut out),
            Err(Errno(14))
        );
        assert_eq!(
            linux.syscall(63, [fd, 0x1000, 3, 0, 0, 0], &mut m, &mut out),
            Ok(3)
        );
        let mut bytes = [0; 3];
        m.read(0x1000, &mut bytes).unwrap();
        assert_eq!(&bytes, b"abc");
        assert_eq!(
            linux.syscall(63, [0, u64::MAX, 5, 0, 0, 0], &mut m, &mut out),
            Err(Errno(14))
        );
        assert_eq!(
            linux.syscall(63, [0, 0x1000, 5, 0, 0, 0], &mut m, &mut out),
            Ok(5)
        );
        let mut bytes = [0; 5];
        m.read(0x1000, &mut bytes).unwrap();
        assert_eq!(&bytes, b"input");
    }

    #[test]
    fn readv_preflights_every_destination_before_consuming_input() {
        let mut linux = Linux::new(0x3000);
        let mut m = memory();
        let mut io = CapturedOutput {
            stdin: b"abcd".to_vec().into(),
            ..CapturedOutput::default()
        };
        for (i, value) in [0x1100u64, 1, ADDRESS_LIMIT, 3].into_iter().enumerate() {
            m.write(0x1000 + i as u64 * 8, &value.to_le_bytes())
                .unwrap();
        }
        assert_eq!(
            linux.syscall(65, [0, 0x1000, 2, 0, 0, 0], &mut m, &mut io),
            Err(Errno(14))
        );
        assert_eq!(io.stdin, b"abcd");
        m.write(0x1010, &0x1200u64.to_le_bytes()).unwrap();
        assert_eq!(
            linux.syscall(65, [0, 0x1000, 2, 0, 0, 0], &mut m, &mut io),
            Ok(4)
        );
        let mut first = [0];
        let mut rest = [0; 3];
        m.read(0x1100, &mut first).unwrap();
        m.read(0x1200, &mut rest).unwrap();
        assert_eq!(first, b"a"[..]);
        assert_eq!(rest, b"bcd"[..]);
    }

    #[test]
    fn writev_validates_all_buffers_before_any_output() {
        let mut linux = Linux::new(0x3000);
        let mut m = memory();
        let mut out = CapturedOutput::default();
        for (i, value) in [0x1100u64, 1, u64::MAX, 1].into_iter().enumerate() {
            m.write(0x1000 + i as u64 * 8, &value.to_le_bytes())
                .unwrap();
        }
        m.write(0x1100, b"a").unwrap();
        assert_eq!(
            linux.syscall(66, [1, 0x1000, 2, 0, 0, 0], &mut m, &mut out),
            Err(Errno(14))
        );
        assert!(out.stdout.is_empty());
        m.write(0x1010, &0x1100u64.to_le_bytes()).unwrap();
        assert_eq!(
            linux.syscall(66, [1, 0x1000, 2, 0, 0, 0], &mut m, &mut out),
            Ok(2)
        );
        assert_eq!(out.stdout, b"aa");
    }

    #[test]
    fn partial_vectored_output_is_returned_without_retry() {
        struct Short(alloc::sync::Arc<core::sync::atomic::AtomicUsize>);
        impl crate::execution_io::Output for Short {
            fn source_console(&mut self) -> alloc::sync::Arc<dyn trames_vfs::ConsoleIo> {
                let calls = self.0.clone();
                alloc::sync::Arc::new(trames_vfs::ConsoleCallbacks::new(
                    |_| Ok(Vec::new()),
                    move |_, _| {
                        calls.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        Ok(1)
                    },
                    |_, events| (events, [0; 2]),
                ))
            }
            fn write(&mut self, _: OutputFd, _: &[u8]) -> trames_shared::io::Result<usize> {
                self.0.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                Ok(1)
            }
        }
        let mut linux = Linux::new(0x3000);
        let mut m = memory();
        let mut out = Short(Default::default());
        m.write(0x1000, &0x1100u64.to_le_bytes()).unwrap();
        m.write(0x1008, &3u64.to_le_bytes()).unwrap();
        assert_eq!(
            linux.syscall(66, [1, 0x1000, 1, 0, 0, 0], &mut m, &mut out),
            Ok(1)
        );
        assert_eq!(out.0.load(core::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn allocation_context_shares_only_with_vm_and_commits_after_mapping_success() {
        let mut parent = Linux::new(0x1000);
        let mut memory = Memory::new(8 * PAGE_SIZE as usize);
        let mut shared = parent.clone_with_resources(false, false, true);
        let independent = parent.clone_with_resources(true, true, false);
        let shared_query = shared.program_break();
        let private_query = independent.program_break();
        assert_eq!(parent.brk(0x2000, &mut memory), 0x2000);
        assert_eq!(shared_query.get(), 0x2000);
        assert_eq!(private_query.get(), 0x1000);
        assert_eq!(shared.brk(ADDRESS_LIMIT, &mut memory), 0x2000);
        assert_eq!(shared_query.get(), 0x2000);

        let first = parent
            .mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut memory)
            .unwrap();
        assert_eq!(parent.heap_context(), shared.heap_context());
        let second = shared
            .mmap([0, PAGE_SIZE, 3, 0x22, u64::MAX, 0], &mut memory)
            .unwrap();
        assert_eq!(second, first + PAGE_SIZE);
        let before = parent.heap_context();
        assert_eq!(
            shared.mmap([0, ADDRESS_LIMIT, 3, 0x22, u64::MAX, 0], &mut memory),
            Err(Errno(12))
        );
        assert_eq!(parent.heap_context(), before);
        assert_eq!(shared.heap_context(), before);
        let moved = shared
            .mremap([first, PAGE_SIZE, 2 * PAGE_SIZE, 1, 0, 0], &mut memory)
            .unwrap();
        assert_eq!(moved, second + PAGE_SIZE);
        assert_eq!(parent.heap_context(), shared.heap_context());
        assert_eq!(parent.heap_context().2, moved + 2 * PAGE_SIZE);
        assert_eq!(independent.heap_context(), (0x1000, 0x1000, 0x1000_0000));
    }

    #[test]
    fn brk_rejection_keeps_the_previous_break_and_mapping() {
        let mut linux = Linux::new(0x1000);
        let mut m = Memory::new(4096);
        assert_eq!(linux.brk(0x1800, &mut m), 0x1800);
        m.write(0x1000, b"x").unwrap();
        assert_eq!(linux.brk(ADDRESS_LIMIT, &mut m), 0x1800);
        assert_eq!(m.mapped_bytes(), 4096);
        assert_eq!(m.read_array::<1>(0x1000), Ok(*b"x"));
        assert_eq!(linux.brk(0x3000, &mut m), 0x3000);
        assert_eq!(m.resident_bytes(), 4096);
        assert_eq!(m.write(0x2000, b"y"), Err(MemoryError::Limit));
        assert_eq!(linux.brk(0x800, &mut m), 0x3000);
        assert_eq!(linux.brk(0x1000, &mut m), 0x1000);
        assert_eq!(m.mapped_bytes(), 0);
    }

    #[test]
    fn mmap_fixed_noreplace_and_protection_are_checked() {
        let mut linux = Linux::new(0x1000);
        let mut m = Memory::new(8192);
        let mut out = CapturedOutput::default();
        let flags = 0x32;
        assert_eq!(
            linux.syscall(222, [0x1000, 4096, 3, flags, u64::MAX, 0], &mut m, &mut out),
            Ok(0x1000)
        );
        m.write(0x1000, b"x").unwrap();
        assert_eq!(
            linux.syscall(
                222,
                [0x1000, 4096, 3, 0x100022, u64::MAX, 0],
                &mut m,
                &mut out
            ),
            Err(Errno(17))
        );
        assert_eq!(
            linux.syscall(226, [0x1000, 8192, 1, 0, 0, 0], &mut m, &mut out),
            Err(Errno(12))
        );
        m.write(0x1000, b"y").unwrap();
        assert_eq!(
            linux.syscall(226, [0x1000, 4096, 1, 0, 0, 0], &mut m, &mut out),
            Ok(0)
        );
        assert!(m.write(0x1000, b"z").is_err());
        assert_eq!(
            linux.syscall(222, [0x1000, 4096, 3, flags, u64::MAX, 0], &mut m, &mut out),
            Ok(0x1000)
        );
        assert_eq!(m.read_u64(0x1000).unwrap(), 0);
    }

    #[test]
    fn futex_wait_does_not_pretend_to_complete_and_fds_are_stateful() {
        let mut linux = Linux::new(0x3000);
        let mut m = memory();
        let mut out = CapturedOutput::default();
        assert_eq!(
            linux.syscall(98, [0x1000, 128, 1, 0, 0, 0], &mut m, &mut out),
            Err(Errno(11))
        );
        assert_eq!(
            linux.syscall(98, [0x1000, 128, 0, 0, 0, 0], &mut m, &mut out),
            Err(Errno(38))
        );
        assert_eq!(
            linux.syscall(25, [1, 2, 1, 0, 0, 0], &mut m, &mut out),
            Ok(0)
        );
        assert_eq!(
            linux.syscall(25, [1, 1, 0, 0, 0, 0], &mut m, &mut out),
            Ok(1)
        );
        assert_eq!(
            linux.syscall(57, [1, 0, 0, 0, 0, 0], &mut m, &mut out),
            Ok(0)
        );
        assert_eq!(
            linux.syscall(64, [1, 0x1000, 0, 0, 0, 0], &mut m, &mut out),
            Err(Errno(9))
        );
    }
}
