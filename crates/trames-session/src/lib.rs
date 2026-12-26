// SPDX-License-Identifier: GPL-3.0-or-later
//! ELF, initial Linux stack, CPU slices, and syscall dispatch composition.
// Retained OFDs expand the worker graph checked by Rust's auto-trait solver.
#![recursion_limit = "1024"]
#![no_std]
extern crate alloc;
#[cfg(not(target_os = "none"))]
extern crate std;
use crate::profile::LoadedElf;
use crate::profile::{Cpu, CpuFault};
use core::fmt;
use trames_elf::ElfError;
use trames_linux::{GuestOutput, Linux};
use trames_shared::prelude::*;
// Preserve Hosted unwind containment at worker boundaries. Freestanding
// images abort on panic and have no unwinder or catch personality.
#[cfg(not(target_os = "none"))]
use std::panic::catch_unwind;
#[cfg(target_os = "none")]
#[inline(always)]
fn catch_unwind<F: FnOnce() -> R + core::panic::UnwindSafe, R>(
    run: F,
) -> Result<R, core::convert::Infallible> {
    Ok(run())
}

mod barrier;
mod clock;
mod clock_sleep;
#[cfg(target_os = "none")]
pub use devices::Media;
mod devices;
mod entry;
mod executable_input;
mod execution_control;
mod exit_groups;
mod futex;
mod futex_entry;
mod gpu;
#[cfg(all(target_os = "none", feature = "handoff-probe"))]
pub mod handoff;
mod proc_views;
mod process;
mod profile;
mod registers;
/// A task can be suspended inside at most one accepted syscall. The
/// ordinary resident path does not allocate a continuation.
pub(crate) enum PendingEntry {
    Clone(crate::process::birth::Prepared),
    Exec(Option<crate::process::exec::Input>),
    Futex(crate::futex_entry::Call),
    Sleep(trames_kernel::clock::sleep::Sleep),
    #[cfg(feature = "guest-amd64")]
    ArchPrctl(trames_kernel::x86_64::ArchPrctl),
}

mod retired_memory;
mod run_queue;
mod signal_actions;
mod space;
mod structural;
mod syscall_dispatch;
mod syscall_trace;
mod terminal;
mod video;
mod worker_syscalls;
mod workers;
#[cfg(all(test, trames_interpreter_conformance))]
use trames_memory::Permissions;
use trames_memory::{Memory, MemoryError, DEFAULT_MEMORY_LIMIT, PAGE_SIZE};

/// Guest resident-page budgets. Untouched anonymous zeros/reservations have no
/// resident charge. File mappings and fork COW remain conservative; CLONE_VM
/// shares one accounting domain. Mapping metadata has its independent bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLimits {
    pub per_process: usize,
    pub total: usize,
}
impl Default for MemoryLimits {
    fn default() -> Self {
        Self::host_managed()
    }
}
impl MemoryLimits {
    /// No extra resident quota. Physical capacity is reported by the
    /// deployment and each ABI still enforces its own user address range.
    pub const fn host_managed() -> Self {
        Self {
            per_process: DEFAULT_MEMORY_LIMIT,
            total: DEFAULT_MEMORY_LIMIT,
        }
    }

    /// The aggregate budget also caps a single process. Specifying only a
    /// process budget must not introduce a second limit across processes.
    pub fn configured(
        per_process: Option<usize>,
        total: Option<usize>,
    ) -> Result<Self, RuntimeError> {
        let total = total.unwrap_or(DEFAULT_MEMORY_LIMIT);
        let limits = Self {
            per_process: per_process.unwrap_or(total),
            total,
        };
        limits.validate()?;
        Ok(limits)
    }

    pub fn is_host_managed(self) -> bool {
        self.total == DEFAULT_MEMORY_LIMIT
    }

    fn address_space_limit(self) -> u64 {
        if self.per_process == DEFAULT_MEMORY_LIMIT {
            u64::MAX
        } else {
            self.per_process as u64
        }
    }
    fn source(
        self,
        io: &impl trames_linux::execution_io::Output,
    ) -> Result<Option<trames_memory::PressureSource>, RuntimeError> {
        if !self.is_host_managed() {
            return Ok(None);
        }
        let source = io.host_memory_source();
        #[cfg(not(target_os = "none"))]
        let source = source.or_else(trames_linux::native_memory_source);
        source.map(Some).ok_or(RuntimeError::Configuration(
            "host-managed memory requires a shared host memory source",
        ))
    }

    fn gpu_budget(self) -> trames_vulkan::Budget {
        if self.is_host_managed() {
            trames_vulkan::Budget::host_managed()
        } else {
            trames_vulkan::Budget::for_guest_memory(self.total)
        }
    }
    fn configure_shared_memory(self, vfs: &trames_vfs::Vfs) {
        if self.is_host_managed() {
            vfs.use_host_shared_memory();
        }
    }
    fn reported(
        self,
        used: usize,
        host: Option<trames_linux::HostMemoryInfo>,
    ) -> trames_linux::HostMemoryInfo {
        if self.is_host_managed() {
            let host = host.unwrap_or_default();
            return trames_linux::HostMemoryInfo {
                total: host.total,
                free: host.free.min(host.total),
                available: host.available.min(host.total),
            };
        }
        let free = self.total.saturating_sub(used);
        trames_linux::HostMemoryInfo {
            total: self.total,
            free,
            available: free,
        }
    }
    pub fn validate(self) -> Result<(), RuntimeError> {
        // This is the shared accounting sentinel, not permission to map past
        // the selected ABI's independent user VA ceiling (notably LP64 amd64).
        if self.per_process == 0
            || self.total < self.per_process
            || (self.per_process != DEFAULT_MEMORY_LIMIT
                && self.per_process as u64 > crate::profile::ADDRESS_LIMIT)
            || (!self.is_host_managed() && self.total as u64 > crate::profile::ADDRESS_LIMIT)
            || !self.per_process.is_multiple_of(PAGE_SIZE as usize)
            || !self.total.is_multiple_of(PAGE_SIZE as usize)
        {
            return Err(RuntimeError::Configuration(
                "memory budgets must be positive page multiples, process <= total <= guest address space",
            ));
        }
        Ok(())
    }
}

#[derive(Default, Clone, Copy)]
pub struct RuntimeOptions {
    pub memory_limits: MemoryLimits,
    /// Explicit host opt-in to the bounded NativeCall v1 pure profile.
    pub pure_accelerator: bool,
    /// Experimental bsearch wrapper routing; default retains original musl.
    pub native_bsearch: bool,
    /// Experimental original-source allocator routing; default stays guest.
    pub native_allocator: bool,
    /// Experimental standard Vulkan ICD compute bridge; host opt-in only.
    pub vulkan_accelerator: bool,
    /// VideoToolbox-backed guest VA-API; independent of the GPU execution profile.
    pub video_accelerator: bool,
    /// Host opt-ins; capture still requires the platform microphone permission.
    pub audio_output: bool,
    pub audio_input: bool,
}

pub use trames_linux::image::{STACK_SIZE, STACK_TOP};
/// Execution is unmetered unless the caller requests an exact diagnostic
/// budget. Hardware and interpreter backends accept the same sentinel.
pub const DEFAULT_INSTRUCTION_LIMIT: u64 = trames_kernel::execution::budget::UNLIMITED;

#[derive(Debug)]
pub enum RuntimeError {
    Elf(ElfError),
    Memory(MemoryError),
    Arguments(&'static str),
    Configuration(&'static str),
    Cpu(CpuFault),
    Backend(String),
    HostIo(alloc::sync::Arc<trames_shared::io::Error>),
    BudgetExceeded(u64),
    Deadlock,
    Cancelled,
}
impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Elf(e) => e.fmt(f),
            Self::Memory(e) => e.fmt(f),
            Self::Cpu(e) => e.fmt(f),
            Self::Backend(e) => write!(f, "execution backend: {e}"),
            Self::HostIo(e) => write!(f, "native host events: {e}"),
            Self::Arguments(s) => write!(f, "initial stack: {s}"),
            Self::Configuration(s) => write!(f, "runtime configuration: {s}"),
            Self::BudgetExceeded(n) => write!(f, "guest instruction limit exceeded ({n})"),
            Self::Deadlock => write!(
                f,
                "all virtual processes are blocked without an event source"
            ),
            Self::Cancelled => write!(f, "session cancelled by its host"),
        }
    }
}
impl core::error::Error for RuntimeError {}
impl From<ElfError> for RuntimeError {
    fn from(e: ElfError) -> Self {
        Self::Elf(e)
    }
}
impl From<MemoryError> for RuntimeError {
    fn from(e: MemoryError) -> Self {
        Self::Memory(e)
    }
}

pub use trames_kernel::seccomp;
pub use trames_vulkan::Display as VulkanDisplay;

/// Embedding-supplied policy for a new Linux process tree. These are guest
/// resources and guest syscall filters. No host thread limits are changed.
#[derive(Default)]
pub struct ProcessPolicy {
    pub limits: Vec<(u64, trames_kernel::limits::Pair)>,
    pub seccomp: seccomp::Version,
    pub oom_score_adj: Option<i32>,
}
pub struct Runtime<C: Cpu> {
    /// Configure before the first run. Existing spaces retain their endpoints.
    #[cfg(target_os = "none")]
    pub media: Media,
    continuation: Option<process::Continuation>,
    pub memory_limits: MemoryLimits,
    pub vulkan_display: VulkanDisplay,
    pub cpu: C,
    pub engine: C::Engine,
    pub memory: Memory,
    pub linux: Linux,
    pub terminal: Option<terminal::Terminal>,
    pub metrics: RuntimeMetrics,
    pub profile_syscalls: bool,
    /// Virtual CPU executor limit; single-CPU sessions use the same source lifecycle.
    pub cpu_count: usize,
}
/// Host monotonic timings; these are diagnostics, never guest clock values.
#[derive(Default, Debug)]
pub struct RuntimeMetrics {
    pub instructions: u64,
    pub parallel_snapshots: trames_memory::MemoryStats,
    pub gpu_compiles: u64,
    pub gpu_peak_pending: usize,
    /// Sum over pending-call windows; overlapping waits may count retirement twice.
    pub gpu_peer_instructions: u64,
    pub gpu_wait_time: core::time::Duration,
    pub gpu_transfers: trames_vulkan::TransferMetrics,
    pub cpu_count: usize,
    pub parallel_rounds: u64,
    /// Pending calls returned at a whole-cohort join, collected only with
    /// profile_syscalls. Several pending calls can share one join; these are
    /// occurrences, not unique first-stop causes or worker-local completions.
    pub cohort_return_syscalls: alloc::collections::BTreeMap<u32, u64>,
    pub cohort_return_native: alloc::collections::BTreeMap<(u64, u64), u64>,
    /// Mapping checkpoint groups and actual address spaces quiesced locally.
    pub vm_checkpoint_groups: u64,
    pub vm_checkpoint_spaces: u64,
    /// Calls requiring an mm checkpoint: brk, munmap, mremap, mmap, mprotect,
    /// mincore, destructive madvise, advisory madvise. Counts are not pauses.
    pub vm_checkpoint_calls: [u64; 10],
    /// Group wall times: quiescence, owner queue, commit, syscalls, rebuild, resume, exclusive CPU.
    /// Disjoint groups can overlap, so summed durations are not session wall time.
    pub vm_checkpoint_time: [core::time::Duration; 7],
    /// Quiescence samples below 5/20/100/500/1000/2000/5000 us, then >=5000 us.
    pub vm_checkpoint_wait_bins: [u64; 8],
    /// Exclusive windows used, CPU runs, and extra mapping calls coalesced.
    pub vm_checkpoint_batch: [u64; 3],
    pub vm_local_syscalls: u64,
    /// Host control checks that retain the current jobs and translations.
    pub persistent_control_checks: u64,
    pub worker_slices: u64,
    /// Worker-local CPU slices, including polls and native returns; no messages
    /// or barriers are required between these slices.
    pub worker_chunks: u64,
    /// Completed on CPU workers without coordinator RPC; included in syscalls.
    pub worker_syscalls: u64,
    /// Worker-local shared-resource I/O; included in worker_syscalls, no RPC.
    pub worker_direct_syscalls: u64,
    /// Valid private/shared WAKE/WAKE_BITSET calls completed locally, including zero returns.
    pub worker_futex_wakes: u64,
    /// Tickets actually woken by local wake/requeue calls.
    pub worker_futex_woken: u64,
    /// Successful local REQUEUE/CMP_REQUEUE calls, including zero returns.
    pub worker_futex_requeues: u64,
    pub worker_futex_waits: u64,
    pub worker_task_resumes: u64,
    pub worker_task_yields: u64,
    pub worker_io_waits: u64,
    /// Retained diagnostic compatibility field; always zero after RPC retirement.
    pub worker_service_waits: u64,
    pub worker_file_syscalls: u64,
    pub worker_socket_syscalls: u64,
    pub worker_timer_syscalls: u64,
    pub worker_poll_syscalls: u64,
    pub worker_uring_syscalls: u64,
    pub worker_fd_syscalls: u64,
    pub worker_gpu_calls: u64,
    pub worker_gpu_waits: u64,
    /// Retained diagnostic compatibility field; the FD/network RPC no longer exists.
    pub service_requests: u64,
    /// Host disk reads submitted during CPU epochs (not all guest reads).
    pub disk_reads: u64,
    pub peak_disk_reads: usize,
    pub disk_read_bytes: u64,
    /// Retained diagnostic compatibility field; always zero after RPC retirement.
    pub serviced_syscalls: u64,
    /// Retained diagnostic compatibility field; always zero after RPC retirement.
    pub service_wait_time: core::time::Duration,
    /// Peak tracking is collected with profile_syscalls; parked resource callers
    /// are excluded. Production avoids its shared counter updates.
    pub peak_parallel_cpus: usize,
    /// Global native-overlap instrumentation, collected with profile_syscalls.
    /// Production calls otherwise avoid its cross-worker atomic RMW operations.
    pub peak_parallel_native_calls: usize,
    pub parallel_memory_time: core::time::Duration,
    pub parallel_dispatch_time: core::time::Duration,
    /// Time to drain peers after the first exit or a requested timed checkpoint.
    pub parallel_stop_time: core::time::Duration,
    pub cpu_time: core::time::Duration,
    pub syscall_time: core::time::Duration,
    pub idle_time: core::time::Duration,
    pub syscalls: u64,
    pub proc_refreshes: u64,
    pub context_switches: u64,
    pub decode_lookups: u64,
    pub instructions_decoded: u64,
    pub decode_misses: u64,
    pub native: trames_accel::native::Metrics,
}
pub use terminal::Terminal;
#[derive(Debug, PartialEq, Eq)]
pub struct Exit {
    pub code: u8,
    pub instructions: u64,
}

#[cfg(all(test, trames_interpreter_conformance))]
fn initial_stack(
    elf: &mut LoadedElf,
    argv: &[String],
    envp: &[String],
) -> Result<u64, RuntimeError> {
    initial_stack_bytes::<trames_cpu::Cpu>(
        elf,
        &argv
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect::<Vec<_>>(),
        &envp
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect::<Vec<_>>(),
        &trames_vfs::Credentials::default(),
        RuntimeOptions::default(),
        None,
    )
}
fn initial_stack_bytes<C: Cpu>(
    elf: &mut LoadedElf,
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    credentials: &trames_vfs::Credentials,
    options: RuntimeOptions,
    exec_filename: Option<&[u8]>,
) -> Result<u64, RuntimeError> {
    let mut entry = InitialEntry::new(&elf.memory, STACK_SIZE)?;
    let mut wait = None;
    loop {
        match entry.run::<C>(elf, argv, envp, credentials, options, exec_filename) {
            Err(RuntimeError::Memory(trames_memory::MemoryError::Pending(fault))) => {
                let wait = match &mut wait {
                    Some(wait) => wait,
                    slot @ None => slot.insert(
                        trames_shared::EmbeddingWait::new()
                            .map_err(|_| trames_memory::MemoryError::BackingIo(5))?,
                    ),
                };
                wait.resource(fault.wait.as_ref())
                    .map_err(|_| trames_memory::MemoryError::BackingIo(5))?;
            }
            result => return result,
        }
    }
}
struct InitialEntry {
    vdso: crate::profile::VdsoInstall,
    stack: Option<crate::profile::InitialStack>,
    stack_limit: u64,
}
impl InitialEntry {
    fn new(memory: &trames_memory::Memory, stack_limit: u64) -> Result<Self, RuntimeError> {
        Ok(Self {
            vdso: crate::profile::VdsoInstall::new(memory)?,
            stack_limit,
            stack: None,
        })
    }
    #[allow(clippy::too_many_arguments)]
    fn run<C: Cpu>(
        &mut self,
        elf: &mut LoadedElf,
        argv: &[Vec<u8>],
        envp: &[Vec<u8>],
        credentials: &trames_vfs::Credentials,
        options: RuntimeOptions,
        exec_filename: Option<&[u8]>,
    ) -> Result<u64, RuntimeError> {
        let base = self.vdso.run(&mut elf.memory)?;
        if self.stack.is_none() {
            let mut extra = stack_auxv(options);
            extra.push((trames_linux::vdso::AUXV, base));
            self.stack = Some(
                crate::profile::InitialStack::with_stack_limit(
                    elf,
                    argv,
                    envp,
                    credentials,
                    C::features(),
                    &extra,
                    exec_filename,
                    self.stack_limit,
                )
                .map_err(stack_error)?,
            );
        }
        self.stack
            .as_mut()
            .unwrap()
            .run(&mut elf.memory)
            .map_err(stack_error)
    }
}
#[cfg(feature = "guest-amd64")]
fn stack_auxv(options: RuntimeOptions) -> Vec<(u64, u64)> {
    vec![
        (
            trames_video::AUXV_KEY,
            if options.video_accelerator {
                trames_video::PROFILE
            } else {
                0
            },
        ),
        (
            trames_vulkan::AUXV_KEY,
            if options.vulkan_accelerator {
                trames_vulkan::PROFILE
            } else {
                0
            },
        ),
        (
            trames_audio::AUXV_KEY,
            if options.audio_output || options.audio_input {
                trames_audio::PROFILE
            } else {
                0
            },
        ),
        (
            trames_audio::CAPS_KEY,
            u64::from(options.audio_output) | (u64::from(options.audio_input) << 1),
        ),
    ]
}
fn stack_error(error: trames_linux::image::ImageError) -> RuntimeError {
    match error {
        trames_linux::image::ImageError::Arguments(reason) => RuntimeError::Arguments(reason),
        trames_linux::image::ImageError::Memory(error) => RuntimeError::Memory(error),
    }
}
#[cfg(not(feature = "guest-amd64"))]
fn prepare_compute(vfs: &mut trames_vfs::Vfs, enabled: bool) -> Result<(), RuntimeError> {
    for directory in [
        "/lib",
        "/usr/lib",
        "/lib/aarch64-linux-gnu",
        "/usr/lib/aarch64-linux-gnu",
    ] {
        for name in [
            "libz.so.1",
            "liblzma.so.5",
            "libzstd.so.1",
            "libcrypto.so.3",
        ] {
            let path = format!("{directory}/{name}");
            match vfs.transform_private_executable(path.as_bytes(), |bytes| {
                trames_accel::compute_elf::adapt(bytes, enabled)
            }) {
                Ok(_) | Err(trames_vfs::Errno(11 | 13 | 18 | 26 | 28 | 30)) => {}
                Err(e) => return Err(RuntimeError::Elf(ElfError::Interpreter(e.0))),
            }
        }
    }
    Ok(())
}
#[cfg(not(feature = "guest-amd64"))]
fn stack_auxv(options: RuntimeOptions) -> Vec<(u64, u64)> {
    vec![
        (
            trames_accel::compute::AUXV_KEY,
            if trames_accel::HOST_LIBRARIES && options.pure_accelerator {
                trames_accel::compute::PROFILE
            } else {
                0
            },
        ),
        (
            trames_audio::AUXV_KEY,
            if options.audio_output || options.audio_input {
                trames_audio::PROFILE
            } else {
                0
            },
        ),
        (
            trames_audio::CAPS_KEY,
            u64::from(options.audio_output) | (u64::from(options.audio_input) << 1),
        ),
        (
            trames_video::AUXV_KEY,
            if options.video_accelerator {
                trames_video::PROFILE
            } else {
                0
            },
        ),
        (
            trames_vulkan::AUXV_KEY,
            if options.vulkan_accelerator {
                trames_vulkan::PROFILE
            } else {
                0
            },
        ),
        (
            trames_accel::native::AUXV_KEY,
            if options.pure_accelerator {
                trames_accel::native::PROFILE
            } else {
                0
            },
        ),
        (
            trames_accel::native::FEATURES_AUXV_KEY,
            if options.pure_accelerator {
                trames_accel::native::FEATURES
            } else {
                0
            },
        ),
        (
            trames_accel::streams::AUXV_KEY,
            if options.pure_accelerator && trames_accel::streams::ENABLED {
                trames_accel::streams::PROFILE
            } else {
                0
            },
        ),
        (
            trames_accel::callbacks::AUXV_KEY,
            if options.pure_accelerator {
                trames_accel::callbacks::PROFILE
            } else {
                0
            },
        ),
        (
            trames_accel::callbacks::SEARCH_AUXV_KEY,
            u64::from(options.pure_accelerator && options.native_bsearch),
        ),
        (
            trames_accel::numeric::AUXV_KEY,
            if trames_accel::HOST_LIBRARIES && options.pure_accelerator {
                trames_accel::numeric::PROFILE
            } else {
                0
            },
        ),
        (
            trames_accel::integer::AUXV_KEY,
            if trames_accel::HOST_LIBRARIES && options.pure_accelerator {
                trames_accel::integer::PROFILE
            } else {
                0
            },
        ),
        (
            trames_accel::allocator::AUXV_KEY,
            if trames_accel::HOST_LIBRARIES && options.pure_accelerator && options.native_allocator
            {
                trames_accel::allocator::PROFILE
            } else {
                0
            },
        ),
    ]
}

impl<C: Cpu> Runtime<C> {
    pub fn enable_terminal(&mut self, terminal: Terminal) -> Result<(), trames_vfs::Errno> {
        self.linux.vfs.enable_terminal()?;
        self.terminal = Some(terminal);
        Ok(())
    }
    fn load_guest_execfn(
        bytes: trames_elf::Input<'_>,
        argv: &[Vec<u8>],
        envp: &[Vec<u8>],
        vfs: &trames_vfs::Vfs,
        options: RuntimeOptions,
        exec_filename: Option<&[u8]>,
        accepted: Option<alloc::sync::Arc<trames_vfs::ExecutingFile>>,
    ) -> Result<Self, RuntimeError> {
        options.memory_limits.validate()?;
        options.memory_limits.configure_shared_memory(vfs);
        if options.video_accelerator {
            #[cfg(windows)]
            if options.vulkan_accelerator {
                trames_vulkan::enable_video_interop();
            }
            vfs.enable_video_device();
        }
        let interpreter = if let Some(path) = bytes.interpreter::<crate::profile::GuestAbi>()? {
            let file = vfs
                .executable_file_at(trames_vfs::AT_FDCWD, path, 0)
                .map_err(|e| ElfError::Interpreter(e.0))?;
            let access = file
                .begin_execution()
                .map_err(|e| ElfError::Interpreter(e.0))?;
            let mut source =
                executable_input::open(&access).map_err(|e| ElfError::Interpreter(e.0))?;
            trames_elf::wait_for(|| source.prepare::<crate::profile::GuestAbi>())?;
            Some((source, Some(vfs.executable_mapping(&file))))
        } else {
            None
        };
        let elf = trames_elf::ImageLoader::<crate::profile::GuestAbi>::in_address_space(
            bytes,
            C::image_memory(options.memory_limits.per_process),
            accepted.as_ref().map(|f| vfs.executable_mapping(f.file())),
            interpreter,
            C::VA_LIMIT,
        )?
        .with_map_count(vfs.map_count_limit())
        .load_blocking()?;
        let accepted = match (accepted, argv.first()) {
            (None, Some(path)) => vfs
                .executable_file_at(trames_vfs::AT_FDCWD, path, 0)
                .ok()
                .map(|f| f.begin_execution())
                .transpose()
                .map_err(|e| ElfError::Interpreter(e.0))?,
            (accepted, _) => accepted,
        };
        Self::start_image(elf, argv, envp, vfs, options, exec_filename, accepted)
    }
    fn start_image(
        elf: LoadedElf,
        argv: &[Vec<u8>],
        envp: &[Vec<u8>],
        vfs: &trames_vfs::Vfs,
        options: RuntimeOptions,
        exec_filename: Option<&[u8]>,
        executable: Option<alloc::sync::Arc<trames_vfs::ExecutingFile>>,
    ) -> Result<Self, RuntimeError> {
        Self::start_image_at(
            elf,
            argv,
            envp,
            vfs,
            options,
            exec_filename,
            executable,
            None,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn start_image_at(
        mut elf: LoadedElf,
        argv: &[Vec<u8>],
        envp: &[Vec<u8>],
        vfs: &trames_vfs::Vfs,
        options: RuntimeOptions,
        exec_filename: Option<&[u8]>,
        executable: Option<alloc::sync::Arc<trames_vfs::ExecutingFile>>,
        stack: Option<u64>,
    ) -> Result<Self, RuntimeError> {
        let mut linux = Linux::new(elf.brk_base);
        linux.arguments = argv.to_vec();
        linux.environment = envp.to_vec();
        linux.executable_path = argv.first().cloned().unwrap_or_default();
        linux.command_name.set(
            &(linux
                .executable_path
                .rsplit(|b| *b == b'/')
                .next()
                .unwrap_or_default()
                .iter()
                .copied()
                .take(15)
                .collect::<Vec<_>>()),
        );
        if let Some(access) = executable {
            linux.executable_path = vfs.executable_display(access.file());
            linux.executable_file = Some(access.file().clone());
            linux.executing_file = Some(access);
        } else if let Ok(path) = vfs.resolve(trames_vfs::AT_FDCWD, &linux.executable_path) {
            linux.executable_path = path.into_bytes();
        } else if !linux.executable_path.is_empty() {
            linux.executable_path =
                executable_input::display(&vfs.cwd().unwrap_or_default(), &linux.executable_path);
        }
        let sp = match stack {
            Some(sp) => sp,
            None => initial_stack_bytes::<C>(
                &mut elf,
                argv,
                envp,
                &vfs.credentials,
                options,
                exec_filename,
            )?,
        };
        for i in 0..argv.len() {
            linux
                .argument_pointers
                .push(elf.memory.read_u64(sp + 8 + i as u64 * 8)?);
        }
        let mut aux = sp + 8 * (2 + argv.len() + envp.len() + 1) as u64;
        loop {
            let key = elf.memory.read_u64(aux)?;
            let value = elf.memory.read_u64(aux + 8)?;
            alloc::sync::Arc::make_mut(&mut linux.auxiliary).extend(key.to_le_bytes());
            alloc::sync::Arc::make_mut(&mut linux.auxiliary).extend(value.to_le_bytes());
            aux += 16;
            if key == 0 {
                break;
            }
        }
        let mut cpu = C::new(elf.start_entry, sp);
        cpu.set_native_calls(options.pure_accelerator);
        cpu.set_vulkan_calls(options.vulkan_accelerator);
        cpu.set_video_calls(options.video_accelerator);
        cpu.set_audio_calls(options.audio_output || options.audio_input);
        Ok(Self {
            #[cfg(target_os = "none")]
            media: Default::default(),
            continuation: None,
            memory_limits: options.memory_limits,
            vulkan_display: VulkanDisplay::default(),
            cpu,
            engine: Default::default(),
            memory: elf.memory,
            linux,
            terminal: None,
            metrics: RuntimeMetrics::default(),
            profile_syscalls: false,
            cpu_count: trames_shared::execution_slots(),
        })
    }
    pub fn load(bytes: &[u8], argv: &[String], envp: &[String]) -> Result<Self, RuntimeError> {
        Self::load_with_vfs(bytes, argv, envp, trames_vfs::Vfs::default())
    }
    pub fn load_with_vfs(
        bytes: &[u8],
        argv: &[String],
        envp: &[String],
        vfs: trames_vfs::Vfs,
    ) -> Result<Self, RuntimeError> {
        Self::load_with_options(bytes, argv, envp, vfs, RuntimeOptions::default())
    }
    pub fn load_with_options(
        bytes: &[u8],
        argv: &[String],
        envp: &[String],
        vfs: trames_vfs::Vfs,
        options: RuntimeOptions,
    ) -> Result<Self, RuntimeError> {
        Self::load_input(
            trames_elf::Input::borrowed(bytes),
            argv,
            envp,
            vfs,
            options,
            None,
        )
    }

    /// Initial launch from an actual guest inode. Keep this lease through
    /// script resolution and mapping even if the namespace changes.
    pub fn load_file_with_options(
        file: alloc::sync::Arc<trames_vfs::ExecutableFile>,
        argv: &[String],
        envp: &[String],
        vfs: trames_vfs::Vfs,
        options: RuntimeOptions,
    ) -> Result<Self, RuntimeError> {
        let access = file
            .begin_execution()
            .map_err(|e| ElfError::Interpreter(e.0))?;
        let bytes = executable_input::open(&access).map_err(|e| ElfError::Interpreter(e.0))?;
        Self::load_input(bytes, argv, envp, vfs, options, Some(access))
    }
    pub fn load_source_with_options(
        bytes: trames_elf::Input<'_>,
        argv: &[String],
        envp: &[String],
        vfs: trames_vfs::Vfs,
        options: RuntimeOptions,
    ) -> Result<Self, RuntimeError> {
        Self::load_input(bytes, argv, envp, vfs, options, None)
    }
    #[allow(unused_mut)] // ARM's compute preparation mutates this input.
    fn load_input(
        mut bytes: trames_elf::Input<'_>,
        argv: &[String],
        envp: &[String],
        mut vfs: trames_vfs::Vfs,
        options: RuntimeOptions,
        mut accepted: Option<alloc::sync::Arc<trames_vfs::ExecutingFile>>,
    ) -> Result<Self, RuntimeError> {
        crate::profile::validate_options(options)?;
        #[cfg(not(feature = "guest-amd64"))]
        prepare_compute(&mut vfs, options.pure_accelerator)?;
        let mut argv: Vec<_> = argv.iter().map(|s| s.as_bytes().to_vec()).collect();
        let envp: Vec<_> = envp.iter().map(|s| s.as_bytes().to_vec()).collect();
        trames_elf::wait_for(|| bytes.prepare::<crate::profile::GuestAbi>())?;
        let filename = bytes
            .prefix()
            .starts_with(b"#!")
            .then(|| argv.first().cloned().unwrap_or_default());
        for depth in 0..=5 {
            let Some((interpreter, optional)) = trames_vfs::script_interpreter(bytes.prefix())
                .map_err(|e| RuntimeError::Elf(ElfError::Interpreter(e.0)))?
            else {
                break;
            };
            if depth == 5 {
                return Err(RuntimeError::Elf(ElfError::Interpreter(40)));
            }
            let script =
                argv.first()
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .ok_or(RuntimeError::Arguments(
                        "script launch requires a guest filename",
                    ))?;
            let file = vfs
                .executable_file_at(trames_vfs::AT_FDCWD, &interpreter, 0)
                .map_err(|e| RuntimeError::Elf(ElfError::Interpreter(e.0)))?;
            let mut next = vec![interpreter];
            next.extend(optional);
            next.push(script);
            next.extend(argv.into_iter().skip(1));
            argv = next;
            let access = file
                .begin_execution()
                .map_err(|e| ElfError::Interpreter(e.0))?;
            bytes = executable_input::open(&access).map_err(|e| ElfError::Interpreter(e.0))?;
            trames_elf::wait_for(|| bytes.prepare::<crate::profile::GuestAbi>())?;
            accepted = Some(access);
        }
        let mut runtime = Self::load_guest_execfn(
            bytes,
            &argv,
            &envp,
            &vfs,
            options,
            filename.as_deref(),
            accepted,
        )?;
        runtime.linux.vfs = vfs;
        Ok(runtime)
    }

    fn execution_slots(&self) -> usize {
        self.cpu_count.max(1)
    }

    pub fn run(
        &mut self,
        output: &mut impl GuestOutput,
        instruction_limit: u64,
    ) -> Result<Exit, RuntimeError> {
        self.run_with_policy(output, instruction_limit, ProcessPolicy::default())
    }

    pub fn run_with_policy(
        &mut self,
        output: &mut impl GuestOutput,
        instruction_limit: u64,
        policy: ProcessPolicy,
    ) -> Result<Exit, RuntimeError> {
        if self.continuation.is_some()
            && (!policy.limits.is_empty()
                || policy.seccomp.mode() != 0
                || policy.oom_score_adj.is_some())
        {
            return Err(RuntimeError::Configuration(
                "cannot replace a live process policy",
            ));
        }
        if !C::EXACT_INSTRUCTIONS && instruction_limit != u64::MAX {
            return Err(RuntimeError::Configuration(
                "exact instruction budgets are unavailable for this execution backend",
            ));
        }
        let oom = match policy.oom_score_adj {
            Some(value) => trames_vfs::OomTask::with_adjustment(value)
                .map_err(|_| RuntimeError::Configuration("invalid initial oom_score_adj"))?,
            None => trames_vfs::OomTask::default(),
        };
        let initial = if policy.limits.is_empty() {
            None
        } else {
            let limits = trames_kernel::limits::Limits::new(&self.linux.vfs);
            let fixed = trames_kernel::limits::Fixed {
                address_space: self.memory_limits.address_space_limit(),
                stack: STACK_SIZE,
                tasks: self.linux.task_limit.max(1) as u64,
            };
            limits.initialize(&policy.limits, fixed).map_err(|error| {
                RuntimeError::Backend(format!("invalid initial process limits: {error}"))
            })?;
            Some(limits)
        };
        output
            .initialize(&mut self.linux.vfs)
            .map_err(|_| RuntimeError::Arguments("host session initialization failed"))?;
        let pair = self.terminal.take().map(|state| {
            let pair = self
                .linux
                .vfs
                .embedding_terminal()
                .expect("enabled embedding terminal");
            *pair.terminal.borrow_mut() = state;
            pair
        });
        let count = self.execution_slots();
        let workers = workers::Pool::<C>::with_profiling(count, self.profile_syscalls);
        let mut adapter = terminal::Adapter::new(output, pair, workers.terminal_executor());
        let result = process::run(
            self,
            &mut adapter,
            instruction_limit,
            workers,
            initial,
            policy.seccomp,
            oom,
        );
        self.terminal = adapter.finish();
        result
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
mod tests {
    use trames_cpu::Cpu;
    type Runtime = crate::Runtime<Cpu>;

    use super::*;
    #[test]
    fn host_managed_memory_selects_native_heap_accounting_without_changing_caps() {
        let host = MemoryLimits::host_managed().gpu_budget();
        assert_eq!(host.limit(), u64::MAX);
        assert_eq!(host.used(), 0);
        assert_eq!(MemoryLimits::default().gpu_budget().limit(), host.limit());
        let bounded = MemoryLimits::configured(None, Some(1 << 30))
            .unwrap()
            .gpu_budget();
        assert_eq!(bounded.limit(), 1 << 30);
        assert_eq!(bounded.used(), 0);
    }
    #[test]
    fn memory_budget_validation_accepts_large_limits_without_preallocation() {
        let limits = MemoryLimits {
            per_process: 2 << 30,
            total: 4 << 30,
        };
        limits.validate().unwrap();
        let memory = Memory::new(limits.per_process);
        assert_eq!(memory.limit(), 2 << 30);
        assert_eq!(memory.mapped_bytes(), 0);
        for limits in [
            MemoryLimits {
                per_process: 0,
                total: 4096,
            },
            MemoryLimits {
                per_process: 8192,
                total: 4096,
            },
            MemoryLimits {
                per_process: 4097,
                total: 8192,
            },
            MemoryLimits {
                per_process: 4096,
                total: 8193,
            },
            MemoryLimits {
                per_process: 4096,
                total: trames_memory::ADDRESS_LIMIT as usize + 4096,
            },
        ] {
            assert!(limits.validate().is_err());
        }
    }
    #[test]
    fn initial_session_retains_configured_task_capacity_when_linux_is_moved() {
        // getrlimit(RLIMIT_NPROC, 0x2000); exit_group(0).
        let words = [
            0xd28000c0u32,
            0xd2840001,
            0xd2801468,
            0xd4000001,
            0xd2800000,
            0xd2800bc8,
            0xd4000001,
        ];
        let mut memory = Memory::default();
        memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        for (i, word) in words.into_iter().enumerate() {
            memory
                .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut linux = Linux::new(0);
        linux.task_limit = 1024;
        let mut runtime = Runtime {
            continuation: None,
            memory_limits: MemoryLimits::default(),
            vulkan_display: VulkanDisplay::default(),
            cpu: Cpu::new(0x1000, 0),
            engine: Default::default(),
            memory,
            linux,
            terminal: None,
            metrics: RuntimeMetrics::default(),
            profile_syscalls: false,
            cpu_count: 1,
        };
        assert_eq!(
            runtime
                .run(&mut trames_linux::CapturedOutput::default(), 100)
                .unwrap()
                .code,
            0
        );
        assert_eq!(
            runtime.memory.read_array::<8>(0x2000).unwrap(),
            1024u64.to_le_bytes()
        );
    }
    #[test]
    fn virtual_devices_work_without_any_proc_access_or_snapshot_refresh() {
        // openat(AT_FDCWD,"/dev/zero",0); read(fd,path,8); exit(0)
        let words = [
            0x92800c60u32,
            0xd2800708,
            0xd4000001,
            0xd2800102,
            0xd28007e8,
            0xd4000001,
            0xd2800000,
            0xd2800ba8,
            0xd4000001,
        ];
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        for (i, word) in words.iter().enumerate() {
            memory
                .write(0x1000 + i as u64 * 4, &word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        memory.write(0x2100, b"/dev/zero\0").unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(1, 0x2100);
        let mut runtime = Runtime {
            continuation: None,
            memory_limits: MemoryLimits::default(),
            cpu,
            engine: Default::default(),
            memory,
            linux: Linux::new(0),
            terminal: None,
            metrics: RuntimeMetrics::default(),
            profile_syscalls: false,
            cpu_count: 1,
            vulkan_display: VulkanDisplay::default(),
        };
        let exit = runtime
            .run(&mut trames_linux::CapturedOutput::default(), 100)
            .unwrap();
        assert_eq!(exit.code, 0);
        assert_eq!(runtime.memory.read_array::<8>(0x2100).unwrap(), [0; 8]);
        assert_eq!(runtime.metrics.proc_refreshes, 1); // initial mount setup only
    }
    fn elf() -> LoadedElf {
        LoadedElf {
            abi: core::marker::PhantomData,
            memory: Memory::default(),
            entry: 0x4000,
            phdr: Some(0x4040),
            phnum: 2,
            start_entry: 0x4000,
            interpreter_base: 0,
            code: (0x4000, 0x5000),
            data: (0x5000, 0x5000),
            brk_base: 0x5000,
        }
    }
    #[test]
    fn stack_layout_contains_argv_envp_auxv_and_aligned_sp() {
        let mut e = elf();
        let sp = initial_stack(
            &mut e,
            &["program".into(), "value".into()],
            &["KEY=1".into()],
        )
        .unwrap();
        assert_eq!(sp % 16, 0);
        assert_eq!(e.memory.read_u64(sp).unwrap(), 2);
        let arg0 = e.memory.read_u64(sp + 8).unwrap();
        let mut name = [0; 8];
        e.memory.read(arg0, &mut name).unwrap();
        assert_eq!(&name, b"program\0");
        let arg1 = e.memory.read_u64(sp + 16).unwrap();
        let env0 = e.memory.read_u64(sp + 32).unwrap();
        assert_eq!(arg1, arg0 + 8);
        assert_eq!(env0, arg1 + 6);
        assert_eq!(env0 + 6, STACK_TOP);
        assert_eq!(e.memory.read_u64(sp + 24).unwrap(), 0);
        assert_eq!(e.memory.read_u64(sp + 40).unwrap(), 0);
        assert_eq!(e.memory.read_u64(sp + 48).unwrap(), 6);
        assert_eq!(e.memory.read_u64(sp + 56).unwrap(), PAGE_SIZE);
        let mut capabilities = [None, None];
        for i in 0..32 {
            let key = e.memory.read_u64(sp + 48 + i * 16).unwrap();
            let value = e.memory.read_u64(sp + 56 + i * 16).unwrap();
            match key {
                16 => capabilities[0] = Some(value),
                26 => capabilities[1] = Some(value),
                0 => break,
                _ => {}
            }
        }
        assert_eq!(
            capabilities,
            [Some(trames_cpu::HWCAP), Some(trames_cpu::HWCAP2)]
        );
        // PAC, SVE and MTE are not advertised; BF16 has functional execution.
        assert_eq!(trames_cpu::HWCAP & ((1 << 22) | (1 << 30) | (1 << 31)), 0);
        assert_eq!(trames_cpu::HWCAP2 & (1 << 18), 0);
        assert_ne!(trames_cpu::HWCAP2 & (1 << 14), 0);
        assert!(e.memory.fetch_u32(sp).is_err());
        assert!(e.memory.read_u64(STACK_TOP - STACK_SIZE - 8).is_err());
        let image = e.memory.memory_report().image_ranges().unwrap();
        assert_eq!(image.arguments, (arg0, env0));
        assert_eq!(image.environment, (env0, STACK_TOP));
        e.memory.write(sp + 8, &0x1234u64.to_le_bytes()).unwrap();
        assert_eq!(
            e.memory.memory_report().image_ranges(),
            Some(image),
            "pointer-array rewrites do not replace the original proc string spans"
        );
    }
    #[test]
    fn image_ranges_exclude_exec_filename_and_keep_empty_environment_empty() {
        let mut e = elf();
        let sp = initial_stack_bytes::<Cpu>(
            &mut e,
            &[b"program".to_vec()],
            &[],
            &trames_vfs::Credentials::default(),
            RuntimeOptions::default(),
            Some(b"/different/filename"),
        )
        .unwrap();
        let arg0 = e.memory.read_u64(sp + 8).unwrap();
        let image = e.memory.memory_report().image_ranges().unwrap();
        assert_eq!(image.arguments, (arg0, arg0 + 8));
        assert_eq!(image.environment, (arg0 + 8, arg0 + 8));
        assert!(
            image.environment.1 < STACK_TOP,
            "AT_EXECFN bytes are outside argv/envp"
        );
    }
    #[test]
    fn exec_string_and_combined_vector_limits_include_nul_and_pointer_slots() {
        let max_string = trames_linux::image::EXEC_STRING_BYTES;
        let budget = trames_linux::image::EXEC_ARGUMENT_BYTES;
        let arg = "a".repeat(max_string - 1);
        let mut remaining = budget - max_string - 8;
        let mut env = Vec::new();
        while remaining > 0 {
            let bytes = remaining.min(max_string + 8);
            env.push("b".repeat(bytes - 9));
            remaining -= bytes;
        }
        assert!(initial_stack(&mut elf(), core::slice::from_ref(&arg), &env).is_ok());
        env.last_mut().unwrap().push('b');
        assert!(initial_stack(&mut elf(), &[arg], &env).is_err());
        assert!(initial_stack(&mut elf(), &["x".repeat(max_string)], &[]).is_err());
    }
    #[test]
    fn argument_limits_and_nuls_fail() {
        assert!(initial_stack(&mut elf(), &[], &[]).is_err());
        assert!(initial_stack(&mut elf(), &["a\0b".into()], &[]).is_err());
        assert!(initial_stack(&mut elf(), &["x".repeat(STACK_SIZE as usize)], &[]).is_err());
    }
    #[test]
    fn endless_guest_is_bounded() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1000, &0x14000000u32.to_le_bytes()).unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut cpu = Cpu::default();
        cpu.pc = 0x1000;
        let mut runtime = Runtime {
            continuation: None,
            memory_limits: MemoryLimits::default(),
            cpu,
            engine: Default::default(),
            memory,
            linux: Linux::new(0x2000),
            terminal: None,
            metrics: RuntimeMetrics::default(),
            profile_syscalls: false,
            cpu_count: 1,
            vulkan_display: VulkanDisplay::default(),
        };
        let mut out = trames_linux::CapturedOutput::default();
        assert!(matches!(
            runtime.run(&mut out, 17),
            Err(RuntimeError::BudgetExceeded(17))
        ));
    }

    #[test]
    fn resumed_vdso_keeps_the_original_clock_epoch_and_publication() {
        use core::time::Duration;
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        // Repeat clock_gettime through the actual guest vDSO; a budget may stop
        // in its reader, so resuming must retain both the epoch and sequence.
        for (i, word) in [0xd2800020u32, 0xd2840001, 0xd63f0260, 0x17fffffd]
            .into_iter()
            .enumerate()
        {
            memory
                .write(0x1000 + 4 * i as u64, &word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let base = trames_linux::vdso::install(&mut memory).unwrap();
        let mut linux = Linux::new(0x3000);
        linux.auxiliary = alloc::sync::Arc::new(
            [trames_linux::vdso::AUXV, base, 0, 0]
                .into_iter()
                .flat_map(u64::to_le_bytes)
                .collect(),
        );
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_x(19, base + 0x600);
        let mut runtime = Runtime {
            continuation: None,
            memory_limits: MemoryLimits::default(),
            vulkan_display: VulkanDisplay::default(),
            cpu,
            engine: Default::default(),
            memory,
            linux,
            terminal: None,
            metrics: RuntimeMetrics::default(),
            profile_syscalls: false,
            cpu_count: 1,
        };
        let mut out = trames_linux::CapturedOutput::default();
        let value = |runtime: &Runtime| {
            let bytes = runtime.memory.read_array::<16>(0x2000).unwrap();
            Duration::new(
                u64::from_le_bytes(bytes[..8].try_into().unwrap()),
                u64::from_le_bytes(bytes[8..].try_into().unwrap()) as u32,
            )
        };
        assert!(matches!(
            runtime.run(&mut out, 20000),
            Err(RuntimeError::BudgetExceeded(20000))
        ));
        let before = value(&runtime);
        let clock = runtime.linux.vdso_clock.clone().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(matches!(
            runtime.run(&mut out, 20000),
            Err(RuntimeError::BudgetExceeded(20000))
        ));
        assert!(value(&runtime) >= before + Duration::from_millis(20));
        assert!(alloc::sync::Arc::ptr_eq(
            &clock,
            runtime.linux.vdso_clock.as_ref().unwrap()
        ));
    }

    #[test]
    fn host_bootstrap_precedes_cpu_admission_and_errors_do_not_execute_guest() {
        struct Host {
            setups: usize,
            fail: bool,
        }
        impl GuestOutput for Host {
            fn initialize(&mut self, vfs: &mut trames_vfs::Vfs) -> trames_shared::io::Result<()> {
                self.setups += 1;
                vfs.set_umask(0o077);
                if self.fail {
                    Err(trames_shared::io::Error::other("bootstrap failed"))
                } else {
                    Ok(())
                }
            }
            fn source_console(&mut self) -> alloc::sync::Arc<dyn trames_vfs::ConsoleIo> {
                alloc::sync::Arc::new(trames_vfs::CapturedConsole::default())
            }
            fn poll_host(
                &mut self,
                vfs: &trames_vfs::Vfs,
            ) -> trames_shared::io::Result<trames_linux::HostState> {
                assert_eq!(self.setups, 1);
                assert_eq!(vfs.umask(), 0o077);
                Ok(trames_linux::HostState::Running)
            }
            fn write(
                &mut self,
                _: trames_linux::OutputFd,
                bytes: &[u8],
            ) -> trames_shared::io::Result<usize> {
                Ok(bytes.len())
            }
        }
        for cpus in [1, 4, 12] {
            for fail in [false, true] {
                let mut memory = Memory::default();
                memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
                // umask(0); exit(old_mask)
                for (index, word) in [
                    0xd2800000u32,
                    0xd28014c8,
                    0xd4000001,
                    0xd2800ba8,
                    0xd4000001,
                ]
                .into_iter()
                .enumerate()
                {
                    memory
                        .write_array(0x1000 + index as u64 * 4, word.to_le_bytes())
                        .unwrap();
                }
                memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
                let mut runtime = Runtime {
                    continuation: None,
                    memory_limits: MemoryLimits::default(),
                    cpu: Cpu::new(0x1000, 0),
                    engine: Default::default(),
                    memory,
                    linux: Linux::new(0x2000),
                    terminal: None,
                    metrics: RuntimeMetrics::default(),
                    profile_syscalls: false,
                    cpu_count: cpus,
                    vulkan_display: VulkanDisplay::default(),
                };
                let mut host = Host { setups: 0, fail };
                let result = runtime.run(&mut host, 100);
                assert_eq!(host.setups, 1);
                if fail {
                    assert!(matches!(
                        result,
                        Err(RuntimeError::Arguments(
                            "host session initialization failed"
                        ))
                    ));
                    assert_eq!(runtime.cpu.pc, 0x1000);
                    assert_eq!(runtime.linux.vfs.umask(), 0o077);
                } else {
                    assert_eq!(result.unwrap().code, 0o077);
                    assert_eq!(runtime.metrics.parallel_rounds, 1);
                    assert!(runtime.metrics.worker_slices > 0);
                }
            }
        }
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
mod accelerator_tests {
    use super::*;
    type Runtime = crate::Runtime<trames_cpu::Cpu>;
    #[test]
    fn default_budgets_run_with_plain_output_on_every_execution_width() {
        assert_eq!(DEFAULT_INSTRUCTION_LIMIT, u64::MAX);
        for cpus in [1, 4, 12] {
            let mut guest = runtime(8, Permissions::RW);
            guest.cpu_count = cpus;
            assert_eq!(guest.memory_limits, MemoryLimits::host_managed());
            let exit = guest
                .run(
                    &mut trames_linux::CapturedOutput::default(),
                    DEFAULT_INSTRUCTION_LIMIT,
                )
                .unwrap();
            assert_eq!(exit.code, 0);
            assert_eq!(guest.memory.read_array::<8>(0x2000).unwrap(), [0x91; 8]);
        }
    }
    fn runtime(len: u64, permissions: Permissions) -> Runtime {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, permissions).unwrap();
        let words = [
            0xd2800030u32,
            0xf2a00030,
            0xd2800071,
            trames_accel::native::INSTRUCTION,
            0xd65f03c0,
            0xd503201f,
            0xd503201f,
            0xd503201f,
            0xd2800000,
            0xd2800ba8,
            0xd4000001,
        ];
        for (i, word) in words.into_iter().enumerate() {
            memory
                .write(0x1000 + i as u64 * 4, &word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut cpu = trames_cpu::Cpu::new(0x1000, 0x3000);
        cpu.set_native_calls(true);
        cpu.set_x(0, 0x2000);
        cpu.set_x(1, 0x91);
        cpu.set_x(2, len);
        cpu.set_x(19, 0xabcdef);
        cpu.set_x(30, 0x1020);
        cpu.tpidr_el0 = 0x9988;
        Runtime {
            continuation: None,
            memory_limits: MemoryLimits::default(),
            cpu,
            engine: Default::default(),
            memory,
            linux: Linux::new(0),
            terminal: None,
            metrics: RuntimeMetrics::default(),
            profile_syscalls: false,
            cpu_count: 1,
            vulkan_display: VulkanDisplay::default(),
        }
    }
    #[test]
    fn committed_call_retires_once_and_preserves_guest_context() {
        let mut r = runtime(32, Permissions::RW);
        let exit = r
            .run(&mut trames_linux::CapturedOutput::default(), 20)
            .unwrap();
        assert_eq!(
            exit,
            Exit {
                code: 0,
                instructions: 8
            }
        );
        assert_eq!(r.memory.read_array::<32>(0x2000).unwrap(), [0x91; 32]);
        assert_eq!(r.cpu.x(19), 0xabcdef);
        assert_eq!(r.cpu.sp(), 0x3000);
        assert_eq!(r.cpu.tpidr_el0, 0x9988);
        assert_eq!(r.metrics.native.calls, 1);
    }
    #[test]
    fn budget_checkpoint_and_fault_do_not_fake_retirement() {
        let mut r = runtime(32, Permissions::RW);
        assert!(matches!(
            r.run(&mut trames_linux::CapturedOutput::default(), 3),
            Err(RuntimeError::BudgetExceeded(3))
        ));
        assert_eq!(r.metrics.native.calls, 0);
        assert_eq!(r.cpu.pc, 0x100c);
        assert_eq!(r.memory.read_array::<32>(0x2000).unwrap(), [0; 32]);
        // The former size ceiling is gone: oversized requests reach the CPU's
        // ordinary permission fault without retiring the HLT or writing bytes.
        let mut r = runtime((1 << 20) + 1, Permissions::R);
        assert_eq!(
            r.run(&mut trames_linux::CapturedOutput::default(), 4)
                .unwrap(),
            Exit {
                code: 139,
                instructions: 3
            }
        );
        assert_eq!(r.metrics.native.fallbacks, 0);
        assert_eq!(r.metrics.native.faults, 1);
        assert_eq!(r.cpu.pc, 0x100c);
        assert_eq!(r.cpu.x(0), 0x2000);
        assert_eq!(r.cpu.x(1), 0x91);
        let mut r = runtime(32, Permissions::R);
        let exit = r
            .run(&mut trames_linux::CapturedOutput::default(), 4)
            .unwrap();
        assert_eq!(
            exit,
            Exit {
                code: 139,
                instructions: 3
            }
        );
        assert_eq!(r.cpu.pc, 0x100c);
        assert_eq!(r.cpu.x(1), 0x91);
        assert_eq!(r.metrics.native.faults, 1);
    }
}

#[cfg(test)]
mod host_memory_reporting_tests {
    use super::*;
    use trames_linux::HostMemoryInfo;

    #[test]
    fn defaults_and_partial_limits_never_supply_an_unrequested_quota() {
        let auto = RuntimeOptions::default().memory_limits;
        assert_eq!(auto, MemoryLimits::configured(None, None).unwrap());
        assert_eq!(auto.address_space_limit(), u64::MAX);
        assert_eq!(Memory::default().limit(), auto.per_process);
        assert!(auto.is_host_managed());
        let aggregate = MemoryLimits::configured(None, Some(128 << 20)).unwrap();
        assert_eq!(aggregate.per_process, 128 << 20);
        assert_eq!(aggregate.total, aggregate.per_process);
        let process = MemoryLimits::configured(Some(2 << 30), None).unwrap();
        assert_eq!(process.address_space_limit(), 2 << 30);
        assert!(process.is_host_managed());
        assert_eq!(process.total, auto.total);
        for invalid in [0, 1, 4097, DEFAULT_MEMORY_LIMIT + 4096] {
            assert!(MemoryLimits::configured(Some(invalid), None).is_err());
            assert!(MemoryLimits::configured(None, Some(invalid)).is_err());
        }
        assert!(MemoryLimits::configured(Some(8192), Some(4096)).is_err());
    }

    #[test]
    fn host_management_uses_host_reports_without_a_fixed_resident_pool() {
        let limits = MemoryLimits::host_managed();
        limits.validate().unwrap();
        assert!(limits.per_process > 24usize << 30);
        assert!(limits.is_host_managed());
        let sample = HostMemoryInfo {
            total: 24usize << 30,
            free: 3usize << 30,
            available: 8usize << 30,
        };
        assert_eq!(limits.reported(5usize << 30, Some(sample)), sample);
        assert_eq!(limits.reported(0, None), HostMemoryInfo::default());
    }
    #[test]
    fn explicit_budgets_ignore_host_capacity_and_keep_saturating_guest_availability() {
        let limits = MemoryLimits {
            per_process: 1usize << 30,
            total: 4usize << 30,
        };
        let host = HostMemoryInfo {
            total: 24usize << 30,
            free: 20usize << 30,
            available: 22usize << 30,
        };
        assert!(!limits.is_host_managed());
        assert_eq!(
            limits.reported(1usize << 30, Some(host)),
            HostMemoryInfo {
                total: 4usize << 30,
                free: 3usize << 30,
                available: 3usize << 30
            }
        );
        assert_eq!(limits.reported(5usize << 30, Some(host)).free, 0);
    }
}

#[cfg(test)]
mod shared_memory_policy_tests {
    use super::*;
    #[test]
    fn resident_memory_policy_does_not_add_a_shared_inode_ceiling() {
        let mut vfs = trames_vfs::Vfs::default();
        let fd = vfs.memfd_create(b"wayland-pool", 0).unwrap();
        let file = vfs.shared_file(fd).unwrap();
        let old_limit = 128 << 20;
        file.set_len(old_limit + 65536).unwrap();
        file.reserve_range(0, old_limit).unwrap();
        MemoryLimits::configured(None, Some(1 << 30))
            .unwrap()
            .configure_shared_memory(&vfs);
        let mapping = file.map(old_limit, 65536).unwrap();
        assert_eq!(file.allocated(), old_limit + 65536);
        MemoryLimits::default().configure_shared_memory(&vfs);
        let alias = vfs.shared_file(fd).unwrap();
        let second = alias.map(old_limit, 65536).unwrap();
        assert_eq!(alias.allocated(), old_limit + 65536);
        assert_eq!(mapping.len(), second.len());
        assert_eq!(mapping.len(), 65536);
    }

    #[test]
    fn explicit_shared_budget_applies_to_the_retained_inode_until_released() {
        let budget = trames_shared::SharedBudget::new(65536);
        let file = trames_shared::SharedFile::anonymous_in(budget.clone()).unwrap();
        file.set_len(131072).unwrap();
        file.reserve_range(0, 65536).unwrap();
        assert_eq!(
            file.map(65536, 65536).err().unwrap().kind(),
            trames_shared::io::ErrorKind::StorageFull
        );
        assert_eq!(file.allocated(), 65536);
        budget.use_host_memory();
        let mapping = file.map(65536, 65536).unwrap();
        assert_eq!(file.allocated(), 131072);
        assert_eq!(mapping.len(), 65536);
    }
}

#[cfg(all(test, trames_interpreter_conformance))]
mod compute_tests;

#[cfg(test)]
mod memory_policy_tests {
    use super::*;

    #[test]
    fn host_managed_policy_uses_shared_accounting_with_the_selected_va_ceiling() {
        let limits = MemoryLimits::host_managed();
        limits.validate().unwrap();
        let mut memory = Memory::new(limits.per_process);
        // Hardware allocation ceilings are powers of two; the amd64 ABI also
        // reserves its final page independently of the allocator's ceiling.
        let va_limit = crate::profile::ADDRESS_LIMIT.next_power_of_two();
        memory.set_va_limit(va_limit).unwrap();
        memory
            .map(
                0x200000,
                trames_memory::HARDWARE_MAPPING_CHUNK_SIZE,
                trames_memory::Permissions::RW,
            )
            .unwrap();
        memory.prepare_hardware().unwrap();

        let view = memory.task_memory().unwrap();
        assert!(
            view.mm().hardware_ranges_enabled(),
            "the selected ABI must not disable native anonymous ranges"
        );
        drop(view);
        assert_eq!(memory.va_limit(), va_limit);
        assert!(memory.find_free(va_limit, PAGE_SIZE).is_none());
        assert_eq!(
            memory.mapped_bytes(),
            trames_memory::HARDWARE_MAPPING_CHUNK_SIZE as usize
        );
    }

    #[test]
    fn bounded_policy_keeps_its_original_quota_and_range_refusal() {
        let limits = MemoryLimits {
            per_process: 4 << 20,
            total: 8 << 20,
        };
        limits.validate().unwrap();
        assert!(!limits.is_host_managed());
        let mut memory = Memory::new(limits.per_process);
        memory
            .map(
                0x200000,
                trames_memory::HARDWARE_MAPPING_CHUNK_SIZE,
                trames_memory::Permissions::RW,
            )
            .unwrap();
        memory.prepare_hardware().unwrap();

        let view = memory.task_memory().unwrap();
        assert!(!view.mm().hardware_ranges_enabled());
    }
}
