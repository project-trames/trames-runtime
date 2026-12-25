// SPDX-License-Identifier: GPL-3.0-or-later
//! NativeCall v1 catalog: bounded guest-memory operations and versioned musl
//! adapters. Matching guest code never grants host pointers or kernel authority.
pub(crate) mod raw_reads;
#[cfg(test)]
use trames_memory::Memory;
use trames_memory::{MemoryError, NativeAccessError, NativeMemory, Transfer, PAGE_SIZE};
use trames_shared::time::Instant;
pub const AUXV_KEY: u64 = 0x5452_0001;
/// Optional function bitmap: bit (id - 1). Absent on old hosts.
pub const FEATURES_AUXV_KEY: u64 = 0x5452_0002;
pub const FUNCTION_COUNT: usize = 32;
// The last two optional entries require pinned C integer/float parsers.
pub const FEATURES: u64 = if crate::HOST_LIBRARIES {
    (1 << FUNCTION_COUNT) - 1
} else {
    (1 << 30) - 1
};
pub const PROFILE: u64 = 0x0001_0001; // protocol 1, pure module 1
#[cfg(feature = "guest-amd64")]
pub use trames_execution::x86_64_native::INSTRUCTION as AMD64_INSTRUCTION;
pub const INSTRUCTION: u32 = 0xd44a8a40; // HLT #0x5452, opt-in virtual encoding
pub const VULKAN_PROFILE: u64 = 0x0001_0006;
pub const AUDIO_PROFILE: u64 = 0x0001_0008;
pub const VIDEO_PROFILE: u64 = 0x0001_0007;
pub const MAX_BYTES: usize = 64 * 1024;
// Bulk and string requests have no artificial byte ceiling. The original CPU
// memory model handles reached mappings; only backing/semantic admission can
// request an original-code fallback before writes, never the request length.
#[cfg(test)]
const MAX_BULK_BYTES: usize = 1024 * 1024;
#[cfg(test)]
const MAX_STRING_BYTES: usize = 1024 * 1024;
#[derive(Default, Debug)]
#[cfg_attr(not(target_os = "none"), derive(serde::Serialize))]
pub struct Metrics {
    pub calls: u64,
    pub worker_calls: u64,
    pub compute_calls: u64,
    pub stream_calls: u64,
    pub stream_native_steps: u64,
    pub stream_learns: u64,
    pub stream_cache_misses: u64,
    pub stream_native_operations: [u64; 5],
    pub stream_learn_operations: [u64; 5],
    pub compute_operations: [u64; crate::compute::FUNCTION_COUNT as usize],
    pub compute_fallbacks: [u64; crate::compute::FUNCTION_COUNT as usize],
    pub glibc_calls: u64,
    pub glibc_operations: [u64; 2],
    pub glibc_fallbacks: [u64; 2],
    pub bionic_calls: u64,
    pub bionic_operations: [u64; 13],
    pub bionic_fallbacks: [u64; 13],
    pub bionic_nanoseconds: [u64; 13],
    pub checkpoint_retries: u64,
    pub function_calls: [u64; FUNCTION_COUNT],
    pub function_fallbacks: [u64; FUNCTION_COUNT],
    pub integer_calls: u64,
    pub integer_conversions: u64,
    pub allocator_calls: u64,
    pub allocator_load_callbacks: u64,
    pub allocator_page_callbacks: u64,
    pub allocator_direct_loads: u64,
    pub allocator_journal_writes: u64,
    pub allocator_allocations: u64,
    pub allocator_slot_reservations: u64,
    pub allocator_frees: u64,
    pub allocator_free_resumes: u64,
    pub callback_calls: u64,
    pub callback_requests: u64,
    pub callback_yields: u64,
    pub callback_sorts: u64,
    pub callback_searches: u64,
    pub callback_state_bytes: u64,
    pub numeric_calls: u64,
    pub numeric_conversions: u64,
    pub numeric_replays: u64,
    pub numeric_input_bytes: u64,
    pub numeric_result_bytes: u64,
    pub fallbacks: u64,
    pub rejected: u64,
    pub validation_hits: u64,
    pub validation_misses: u64,
    /// Accepted calls suspended for a page. The worker retries the instruction.
    pub page_waits: u64,
    pub faults: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub direct_bytes_read: u64,
    pub direct_bytes_written: u64,
    pub buffered_bytes_read: u64,
    pub buffered_bytes_written: u64,
    pub nanoseconds: u64,
}
impl Metrics {
    pub(crate) fn record_transfer(&mut self, transfer: Transfer) {
        self.bytes_read = self
            .bytes_read
            .saturating_add(transfer.direct_read + transfer.buffered_read);
        self.bytes_written = self
            .bytes_written
            .saturating_add(transfer.direct_write + transfer.buffered_write);
        self.direct_bytes_read = self.direct_bytes_read.saturating_add(transfer.direct_read);
        self.direct_bytes_written = self
            .direct_bytes_written
            .saturating_add(transfer.direct_write);
        self.buffered_bytes_read = self
            .buffered_bytes_read
            .saturating_add(transfer.buffered_read);
        self.buffered_bytes_written = self
            .buffered_bytes_written
            .saturating_add(transfer.buffered_write);
    }
    pub(crate) fn record_read(&mut self, count: usize, direct: bool) {
        self.record_transfer(Transfer {
            direct_read: if direct { count as u64 } else { 0 },
            buffered_read: if direct { 0 } else { count as u64 },
            ..Transfer::default()
        });
    }

    /// Worker-local counters join here after every view user has stopped.
    pub fn merge(&mut self, other: Self) {
        self.compute_calls += other.compute_calls;
        self.stream_calls += other.stream_calls;
        self.stream_native_steps += other.stream_native_steps;
        self.stream_learns += other.stream_learns;
        self.stream_cache_misses += other.stream_cache_misses;
        for (a, b) in self
            .stream_native_operations
            .iter_mut()
            .zip(other.stream_native_operations)
        {
            *a += b;
        }
        for (a, b) in self
            .stream_learn_operations
            .iter_mut()
            .zip(other.stream_learn_operations)
        {
            *a += b;
        }
        for (a, b) in self
            .compute_operations
            .iter_mut()
            .zip(other.compute_operations)
        {
            *a += b;
        }
        for (a, b) in self
            .compute_fallbacks
            .iter_mut()
            .zip(other.compute_fallbacks)
        {
            *a += b;
        }
        self.glibc_calls = self.glibc_calls.saturating_add(other.glibc_calls);
        for (a, b) in self.glibc_operations.iter_mut().zip(other.glibc_operations) {
            *a = a.saturating_add(b);
        }
        for (a, b) in self.glibc_fallbacks.iter_mut().zip(other.glibc_fallbacks) {
            *a = a.saturating_add(b);
        }
        self.bionic_calls = self.bionic_calls.saturating_add(other.bionic_calls);
        for (a, b) in self
            .bionic_operations
            .iter_mut()
            .zip(other.bionic_operations)
        {
            *a = a.saturating_add(b);
        }
        for (a, b) in self.bionic_fallbacks.iter_mut().zip(other.bionic_fallbacks) {
            *a = a.saturating_add(b);
        }
        for (a, b) in self
            .bionic_nanoseconds
            .iter_mut()
            .zip(other.bionic_nanoseconds)
        {
            *a = a.saturating_add(b);
        }
        self.allocator_calls = self.allocator_calls.saturating_add(other.allocator_calls);
        self.allocator_load_callbacks = self
            .allocator_load_callbacks
            .saturating_add(other.allocator_load_callbacks);
        self.allocator_page_callbacks = self
            .allocator_page_callbacks
            .saturating_add(other.allocator_page_callbacks);
        self.allocator_direct_loads = self
            .allocator_direct_loads
            .saturating_add(other.allocator_direct_loads);
        self.allocator_journal_writes = self
            .allocator_journal_writes
            .saturating_add(other.allocator_journal_writes);
        self.allocator_allocations = self
            .allocator_allocations
            .saturating_add(other.allocator_allocations);
        self.allocator_slot_reservations = self
            .allocator_slot_reservations
            .saturating_add(other.allocator_slot_reservations);
        self.allocator_frees = self.allocator_frees.saturating_add(other.allocator_frees);
        self.allocator_free_resumes = self
            .allocator_free_resumes
            .saturating_add(other.allocator_free_resumes);
        self.calls = self.calls.saturating_add(other.calls);
        self.worker_calls = self.worker_calls.saturating_add(other.worker_calls);
        self.checkpoint_retries = self
            .checkpoint_retries
            .saturating_add(other.checkpoint_retries);
        self.integer_calls = self.integer_calls.saturating_add(other.integer_calls);
        self.integer_conversions = self
            .integer_conversions
            .saturating_add(other.integer_conversions);
        self.callback_calls = self.callback_calls.saturating_add(other.callback_calls);
        self.callback_requests = self
            .callback_requests
            .saturating_add(other.callback_requests);
        self.callback_yields = self.callback_yields.saturating_add(other.callback_yields);
        self.callback_sorts = self.callback_sorts.saturating_add(other.callback_sorts);
        self.callback_searches = self
            .callback_searches
            .saturating_add(other.callback_searches);
        self.callback_state_bytes = self
            .callback_state_bytes
            .saturating_add(other.callback_state_bytes);
        self.numeric_calls = self.numeric_calls.saturating_add(other.numeric_calls);
        self.numeric_conversions = self
            .numeric_conversions
            .saturating_add(other.numeric_conversions);
        self.numeric_replays = self.numeric_replays.saturating_add(other.numeric_replays);
        self.numeric_input_bytes = self
            .numeric_input_bytes
            .saturating_add(other.numeric_input_bytes);
        self.numeric_result_bytes = self
            .numeric_result_bytes
            .saturating_add(other.numeric_result_bytes);
        self.fallbacks = self.fallbacks.saturating_add(other.fallbacks);
        self.rejected = self.rejected.saturating_add(other.rejected);
        self.validation_hits = self.validation_hits.saturating_add(other.validation_hits);
        self.validation_misses = self
            .validation_misses
            .saturating_add(other.validation_misses);
        self.page_waits = self.page_waits.saturating_add(other.page_waits);
        self.faults = self.faults.saturating_add(other.faults);
        self.bytes_read = self.bytes_read.saturating_add(other.bytes_read);
        self.bytes_written = self.bytes_written.saturating_add(other.bytes_written);
        self.direct_bytes_read = self
            .direct_bytes_read
            .saturating_add(other.direct_bytes_read);
        self.direct_bytes_written = self
            .direct_bytes_written
            .saturating_add(other.direct_bytes_written);
        self.buffered_bytes_read = self
            .buffered_bytes_read
            .saturating_add(other.buffered_bytes_read);
        self.buffered_bytes_written = self
            .buffered_bytes_written
            .saturating_add(other.buffered_bytes_written);
        self.nanoseconds = self.nanoseconds.saturating_add(other.nanoseconds);
        for (a, b) in self.function_calls.iter_mut().zip(other.function_calls) {
            *a = a.saturating_add(b);
        }
        for (a, b) in self
            .function_fallbacks
            .iter_mut()
            .zip(other.function_fallbacks)
        {
            *a = a.saturating_add(b);
        }
    }
}

#[derive(Debug)]
pub enum Error {
    InvalidEntry,
    /// No body effects: revalidate at a joined checkpoint or perform backing I/O.
    Checkpoint,
    Memory(MemoryError),
}
impl From<NativeAccessError> for Error {
    fn from(error: NativeAccessError) -> Self {
        match error {
            NativeAccessError::Memory(error) => Self::Memory(error),
            NativeAccessError::Checkpoint => Self::Checkpoint,
        }
    }
}
impl From<MemoryError> for Error {
    fn from(value: MemoryError) -> Self {
        Self::Memory(value)
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Return {
    pub value: u64,
    pub fallback: bool,
}
/// Authenticated wrappers use this signal to resume the displaced original
/// function. No return value is committed or input data touched on this path.
#[cfg(target_os = "none")]
fn original() -> Result<Return, Error> {
    Ok(Return {
        value: 0,
        fallback: true,
    })
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CheckedStub {
    pc: u64,
    module: u64,
    function: u64,
    first: (u64, u64, u64),
    last: (u64, u64, u64),
}
const VALIDATION_SLOTS: usize = 256;
/// Solo execution owns its counters. Worker CPUs keep only the reusable cache.
#[derive(Debug, Default)]
pub struct Registry {
    pub metrics: Metrics,
    cache: Cache,
}

#[derive(Debug)]
pub struct Cache {
    checked: [Option<CheckedStub>; VALIDATION_SLOTS],
    #[cfg(not(target_os = "none"))]
    streams: crate::streams::Shared,
    timing: bool,
}
impl Default for Cache {
    fn default() -> Self {
        Self {
            checked: [None; VALIDATION_SLOTS],
            #[cfg(not(target_os = "none"))]
            streams: crate::streams::Shared::default(),
            #[cfg(target_os = "none")]
            timing: false,
            #[cfg(not(target_os = "none"))]
            timing: {
                static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                *ENABLED.get_or_init(|| {
                    std::env::var("TRAMES_NATIVE_TIMING")
                        .is_ok_and(|s| matches!(s.as_str(), "1" | "true" | "on"))
                })
            },
        }
    }
}
impl Registry {
    /// These catalog arms only read guest byte chunks. They cannot enter guest
    /// code, mutate mappings/permissions, or invoke mutable provider callbacks.
    pub fn read_only(module: u64, function: u64) -> bool {
        module == PROFILE && matches!(function, 4..=13 | 20..=27)
    }
    /// Optional diagnostics. Disabled calls do not read the host clock.
    pub fn set_timing(&mut self, enabled: bool) {
        self.cache.timing = enabled;
    }
    pub fn entry(&mut self) -> Invocation<'_> {
        Invocation {
            cache: &mut self.cache,
            metrics: &mut self.metrics,
            worker: false,
        }
    }
    pub fn authorize_stateful(
        &mut self,
        memory: &impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
    ) -> Result<(), Error> {
        self.entry()
            .authorize_stateful(memory, pc, module, function)
    }
    #[cfg(feature = "guest-amd64")]
    pub fn authorize_stateful_amd64(
        &mut self,
        memory: &impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
    ) -> Result<(), Error> {
        self.entry()
            .authorize_stateful_amd64(memory, pc, module, function)
    }
    pub fn invoke(
        &mut self,
        memory: &mut impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
        a: [u64; 3],
    ) -> Result<Return, Error> {
        self.entry().invoke(memory, pc, module, function, a)
    }
    pub fn invoke_scoped<T>(
        &mut self,
        memory: &mut impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
        a: [u64; 3],
        scope: impl FnOnce() -> T,
    ) -> Result<Return, Error> {
        self.entry()
            .invoke_scoped(memory, pc, module, function, a, scope)
    }
}

/// Neither the CPU cache nor a deferred request holds a task borrow on return.
pub struct Invocation<'a> {
    cache: &'a mut Cache,
    metrics: &'a mut Metrics,
    worker: bool,
}

impl Cache {
    pub fn worker<'a>(&'a mut self, metrics: &'a mut Metrics) -> Invocation<'a> {
        Invocation {
            cache: self,
            metrics,
            worker: true,
        }
    }
    #[cfg(not(target_os = "none"))]
    pub fn with_stream_cache(streams: crate::streams::Shared) -> Self {
        Self {
            streams,
            ..Self::default()
        }
    }
}

impl Invocation<'_> {
    fn accept(&mut self) {
        self.metrics.calls = self.metrics.calls.saturating_add(1);
        if self.worker {
            self.metrics.worker_calls = self.metrics.worker_calls.saturating_add(1);
        }
    }
    /// Recheck executable page permissions, identity, code revision and live
    /// backing version on every entry. Only identical page tokens can reuse the
    /// exact five-word check; no host pointers or borrows are cached.
    fn valid(
        &mut self,
        memory: &impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
    ) -> Result<bool, Error> {
        let allowed = (module == PROFILE && (1..=FUNCTION_COUNT as u64).contains(&function))
            || (module == crate::bionic::PROFILE
                && (1..=crate::bionic::FUNCTION_COUNT).contains(&function))
            || (module == crate::glibc::PROFILE
                && (1..=crate::glibc::FUNCTION_COUNT).contains(&function))
            || (module == crate::compute::PROFILE
                && (1..=crate::compute::FUNCTION_COUNT).contains(&function))
            || (module == crate::streams::PROFILE && function == crate::streams::FUNCTION)
            || (module == crate::callbacks::PROFILE && function == 1)
            || (module == crate::numeric::PROFILE && function == 1)
            || (module == crate::integer::PROFILE && function == 1)
            || (module == crate::allocator::PROFILE && (1..=3).contains(&function))
            || (matches!(module, VULKAN_PROFILE | VIDEO_PROFILE | AUDIO_PROFILE) && function == 1);
        if !allowed || pc < 12 {
            return Ok(false);
        }
        self.valid_stub::<0>(memory, pc, module, function, |start| {
            let words = [
                0xd2800010 | ((module as u32 & 0xffff) << 5),
                0xf2a00030,
                0xd2800011 | (function as u32) << 5,
                INSTRUCTION,
                0xd65f03c0,
            ];
            for (i, word) in words.into_iter().enumerate() {
                match memory.fetch_u32(start + i as u64 * 4) {
                    Ok(actual) if actual == word => {}
                    Ok(_) => return Ok(false),
                    Err(error @ MemoryError::Pending(_)) => return Err(error),
                    Err(_) => return Ok(false),
                }
            }
            Ok(true)
        })
    }
    /// Layout is selected by a statically dispatched closure. ARM uses cache
    /// tag zero, so its key layout and lookup arithmetic remain unchanged.
    fn valid_stub<const CACHE_TAG: u64>(
        &mut self,
        memory: &impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
        matches: impl FnOnce(u64) -> Result<bool, MemoryError>,
    ) -> Result<bool, Error> {
        let start = pc - 12;
        let Some(end) = pc.checked_add(4) else {
            return Ok(false);
        };
        // amd64 bytes may start/end inside an aligned fetch word. Both
        // addresses still identify the same original executable pages.
        let first_at = if CACHE_TAG == 0 { start } else { start & !3 };
        let last_at = if CACHE_TAG == 0 { end } else { end & !3 };
        let first = match memory.instruction_page_identity(first_at) {
            Ok(id) => id,
            Err(error @ MemoryError::Pending(_)) => return Err(Error::Memory(error)),
            Err(_) => return Ok(false),
        };
        let last = if start / PAGE_SIZE == end / PAGE_SIZE {
            first
        } else {
            match memory.instruction_page_identity(last_at) {
                Ok(id) => id,
                Err(error @ MemoryError::Pending(_)) => return Err(Error::Memory(error)),
                Err(_) => return Ok(false),
            }
        };
        let key = CheckedStub {
            pc,
            module: module | CACHE_TAG,
            function,
            first,
            last,
        };
        let word_pc = (pc >> 2) as usize;
        let slot = (word_pc ^ (word_pc >> 8)) & (VALIDATION_SLOTS - 1);
        if self.cache.checked[slot] == Some(key) {
            self.metrics.validation_hits = self.metrics.validation_hits.saturating_add(1);
            return Ok(true);
        }
        self.metrics.validation_misses = self.metrics.validation_misses.saturating_add(1);
        let valid = matches(start)?;
        // Read-through backing versions may change during a fetch. Store only
        // a coherent observation; the next entry still checks the live tokens.
        let same = |at, expected| match memory.instruction_page_identity(at) {
            Ok(id) => Ok(id == expected),
            Err(error @ MemoryError::Pending(_)) => Err(Error::Memory(error)),
            Err(_) => Ok(false),
        };
        if !same(first_at, first)?
            || (start / PAGE_SIZE != end / PAGE_SIZE && !same(last_at, last)?)
        {
            return Err(Error::Checkpoint);
        }
        if valid {
            self.cache.checked[slot] = Some(key);
        }
        Ok(valid)
    }
    /// Authorize stateful transport against the calling CPU's memory. The GPU
    /// context owns resource synchronization; this grants no resource access.
    pub fn authorize_stateful(
        &mut self,
        memory: &impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
    ) -> Result<(), Error> {
        if !matches!(module, VULKAN_PROFILE | VIDEO_PROFILE | AUDIO_PROFILE)
            || function != 1
            || !self.valid(memory, pc, module, function)?
        {
            self.metrics.rejected = self.metrics.rejected.saturating_add(1);
            return Err(Error::InvalidEntry);
        }
        self.accept();
        Ok(())
    }
    /// amd64 stateful entry only. Pure-native ARM catalogs keep their original
    /// admission, and their cache hits cannot authorize an x86 stub (or vice versa).
    #[cfg(feature = "guest-amd64")]
    pub fn authorize_stateful_amd64(
        &mut self,
        memory: &impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
    ) -> Result<(), Error> {
        let allowed = matches!(module, VULKAN_PROFILE | VIDEO_PROFILE | AUDIO_PROFILE)
            && function == 1
            && (12..(1u64 << 47) - 4).contains(&pc);
        if !allowed
            || !self.valid_stub::<{ 1 << 63 }>(memory, pc, module, function, |start| {
                match trames_execution::x86_64_native::matches_bytes(
                    start,
                    &trames_execution::x86_64_native::stub(module as u32, function as u32),
                    |at| memory.fetch_u32(at),
                ) {
                    Ok(matched) => Ok(matched),
                    Err(error @ MemoryError::Pending(_)) => Err(error),
                    Err(_) => Ok(false),
                }
            })?
        {
            self.metrics.rejected = self.metrics.rejected.saturating_add(1);
            return Err(Error::InvalidEntry);
        }
        self.accept();
        Ok(())
    }
    pub fn invoke(
        &mut self,
        memory: &mut impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
        a: [u64; 3],
    ) -> Result<Return, Error> {
        if matches!(module, VULKAN_PROFILE | VIDEO_PROFILE | AUDIO_PROFILE) {
            return Err(Error::Checkpoint);
        }
        self.invoke_scoped(memory, pc, module, function, a, || ())
    }
    /// Enter a worker-local tracking scope only after authorization. The scope
    /// may hold timing/counter guards, never guest memory or kernel authority.
    pub fn invoke_scoped<T>(
        &mut self,
        memory: &mut impl NativeMemory,
        pc: u64,
        module: u64,
        function: u64,
        a: [u64; 3],
        scope: impl FnOnce() -> T,
    ) -> Result<Return, Error> {
        if matches!(module, VULKAN_PROFILE | VIDEO_PROFILE | AUDIO_PROFILE) {
            self.metrics.checkpoint_retries = self.metrics.checkpoint_retries.saturating_add(1);
            return Err(Error::Checkpoint);
        }
        // Reuse the interpreter's slice-scoped shared-address-space borrow.
        // Live/reentrant backings keep cpu_slice's original conservative path.
        // Neither this borrow nor the tracking scope survives a guest callback
        // or a scheduler/mapping checkpoint.
        let _guest_access = trames_memory::userfault::UserAccessScope::for_memory(memory);
        let mut slice = memory.cpu_slice();
        let memory = &mut *slice;
        let valid = match self.valid(memory, pc, module, function) {
            Ok(valid) => valid,
            Err(error) => {
                if matches!(error, Error::Checkpoint) {
                    self.metrics.checkpoint_retries =
                        self.metrics.checkpoint_retries.saturating_add(1);
                }
                return Err(error);
            }
        };
        if !valid {
            self.metrics.rejected = self.metrics.rejected.saturating_add(1);
            return Err(Error::InvalidEntry);
        }
        self.accept();
        let _scope = scope();
        let began = self.cache.timing.then(Instant::now);
        let result = if module == PROFILE {
            let count = &mut self.metrics.function_calls[function as usize - 1];
            *count = count.saturating_add(1);
            self.execute(memory, function, a)
        } else if module == crate::bionic::PROFILE {
            self.metrics.bionic_calls = self.metrics.bionic_calls.saturating_add(1);
            self.metrics.bionic_operations[function as usize - 1] += 1;
            crate::bionic::execute(memory, function, a, self.metrics)
        } else if module == crate::callbacks::PROFILE {
            self.metrics.callback_calls = self.metrics.callback_calls.saturating_add(1);
            crate::callbacks::step(memory, a, self.metrics)
        } else {
            #[cfg(not(target_os = "none"))]
            {
                self.library_call(memory, module, function, a)
            }
            #[cfg(target_os = "none")]
            {
                if module == crate::streams::PROFILE {
                    Ok(crate::streams::uncached(a))
                } else {
                    original()
                }
            }
        };
        if let Some(began) = began {
            let elapsed = began.elapsed().as_nanos().min(u64::MAX as u128) as u64;
            if module == crate::bionic::PROFILE {
                self.metrics.bionic_nanoseconds[function as usize - 1] =
                    self.metrics.bionic_nanoseconds[function as usize - 1].saturating_add(elapsed);
            }
            self.metrics.nanoseconds = self.metrics.nanoseconds.saturating_add(elapsed);
        }
        match &result {
            Ok(Return { fallback: true, .. }) => {
                if module == crate::bionic::PROFILE {
                    self.metrics.bionic_fallbacks[function as usize - 1] += 1;
                }
                if module == crate::compute::PROFILE {
                    self.metrics.compute_fallbacks[function as usize - 1] += 1;
                }
                if module == crate::glibc::PROFILE {
                    self.metrics.glibc_fallbacks[function as usize - 1] += 1;
                }
                self.metrics.fallbacks = self.metrics.fallbacks.saturating_add(1);
                if module == PROFILE {
                    let counter = &mut self.metrics.function_fallbacks[function as usize - 1];
                    *counter = counter.saturating_add(1);
                }
            }
            Err(Error::Checkpoint) => {
                self.metrics.checkpoint_retries = self.metrics.checkpoint_retries.saturating_add(1)
            }
            Err(Error::Memory(MemoryError::Pending(_))) => {
                self.metrics.page_waits = self.metrics.page_waits.saturating_add(1)
            }
            Err(_) => self.metrics.faults = self.metrics.faults.saturating_add(1),
            _ => {}
        }
        result
    }
    #[cfg(not(target_os = "none"))]
    fn library_call(
        &mut self,
        memory: &mut impl NativeMemory,
        module: u64,
        function: u64,
        a: [u64; 3],
    ) -> Result<Return, Error> {
        if module == crate::glibc::PROFILE {
            self.metrics.glibc_calls += 1;
            self.metrics.glibc_operations[function as usize - 1] += 1;
            crate::glibc::execute(memory, function, a, self.metrics)
        } else if module == crate::compute::PROFILE {
            self.metrics.compute_calls += 1;
            self.metrics.compute_operations[function as usize - 1] += 1;
            crate::compute::execute(memory, function, a, self.metrics)
        } else if module == crate::streams::PROFILE {
            self.metrics.stream_calls += 1;
            crate::streams::execute(&self.cache.streams, memory, a, self.metrics)
        } else if module == crate::allocator::PROFILE {
            self.metrics.allocator_calls = self.metrics.allocator_calls.saturating_add(1);
            crate::allocator::step(memory, function, a, self.metrics)
        } else if module == crate::integer::PROFILE {
            self.metrics.integer_calls = self.metrics.integer_calls.saturating_add(1);
            crate::integer::parse(memory, a, self.metrics)
        } else if module == crate::numeric::PROFILE {
            self.metrics.numeric_calls = self.metrics.numeric_calls.saturating_add(1);
            crate::numeric::parse(memory, a, self.metrics)
        } else {
            unreachable!("authorized native profile")
        }
    }
    fn execute(
        &mut self,
        memory: &mut impl NativeMemory,
        function: u64,
        a: [u64; 3],
    ) -> Result<Return, Error> {
        let (dst, src, length) = (a[0], a[1], a[2]);
        let done = |value| {
            Ok(Return {
                value,
                fallback: false,
            })
        };
        let len = length as usize;
        match function {
            1 | 2 => {
                if len == 0 || (function == 2 && dst == src) {
                    return done(dst);
                }
                let Some(transfer) =
                    (unsafe { memory.copy_raw_with(dst, src, len, trames_native::copy_raw)? })
                else {
                    return Ok(Return {
                        value: dst,
                        fallback: true,
                    });
                };
                self.metrics.record_transfer(transfer);
                done(dst)
            }
            3 => {
                if len == 0 {
                    return done(dst);
                }
                let transfer =
                    unsafe { memory.fill_raw_with(dst, src as u8, len, trames_native::fill_raw)? };
                self.metrics.record_transfer(transfer);
                done(dst)
            }
            4 | 9 | 10 => {
                // Compare only reached page fragments; mismatch/NUL ends the scan.
                let limit = if function == 9 { usize::MAX } else { len };
                let mut offset = 0;
                while offset < limit {
                    let la = (dst & 0x00ffffffffffffff) + offset as u64;
                    let ra = (src & 0x00ffffffffffffff) + offset as u64;
                    let count = (limit - offset)
                        .min((PAGE_SIZE - la % PAGE_SIZE) as usize)
                        .min((PAGE_SIZE - ra % PAGE_SIZE) as usize);
                    let (value, ld, rd) = unsafe {
                        memory.with_read_pair_pointer(la, ra, count, |left, right| {
                            raw_reads::compare(left, right, count, function != 4)
                        })
                    }?;
                    self.metrics.record_read(count, ld);
                    self.metrics.record_read(count, rd);
                    if let Some(value) = value {
                        return done(value as u32 as u64);
                    }
                    offset += count;
                }
                done(0)
            }
            5 | 8 => {
                // strnlen may stop before a huge bound. Only a scan exhausted at
                // the native limit requests the untouched original implementation.
                let limit = if function == 8 {
                    src as usize
                } else {
                    usize::MAX
                };
                let mut offset = 0;
                while offset < limit {
                    let address = (dst & 0x00ffffffffffffff) + offset as u64;
                    let count = (limit - offset).min((PAGE_SIZE - address % PAGE_SIZE) as usize);
                    let (index, direct) = unsafe {
                        memory.with_read_pointer(address, count, |pointer| {
                            raw_reads::first_zero(pointer, count)
                        })
                    }?;
                    self.metrics.record_read(count, direct);
                    if let Some(index) = index {
                        return done((offset + index) as u64);
                    }
                    offset += count;
                }
                done(src)
            }
            6 | 7 => {
                let mut remaining = len;
                while remaining != 0 {
                    let (offset, count) = if function == 7 {
                        let end = (dst & 0x00ffffffffffffff)
                            .checked_add(remaining as u64)
                            .ok_or(MemoryError::InvalidRange)?;
                        let count = remaining.min(((end - 1) % PAGE_SIZE + 1) as usize);
                        (remaining - count, count)
                    } else {
                        let offset = len - remaining;
                        let at = (dst & 0x00ffffffffffffff) + offset as u64;
                        (offset, remaining.min((PAGE_SIZE - at % PAGE_SIZE) as usize))
                    };
                    let (index, direct) = unsafe {
                        memory.with_read_pointer(
                            (dst & 0x00ffffffffffffff) + offset as u64,
                            count,
                            |pointer| raw_reads::byte(pointer, count, src as u8, function == 7),
                        )
                    }?;
                    self.metrics.record_read(count, direct);
                    if let Some(index) = index {
                        return done(dst.wrapping_add((offset + index) as u64));
                    }
                    remaining -= count;
                }
                done(0)
            }
            11..=19 | 29 | 30 => crate::strings::execute(self.metrics, memory, function, a),
            20..=27 => crate::strings::search::execute(memory, function - 19, a),
            28 => {
                let Some(transfer) =
                    (unsafe { memory.copy_raw_with(dst, src, len, trames_native::copy_raw)? })
                else {
                    return Ok(Return {
                        value: dst,
                        fallback: true,
                    });
                };
                self.metrics.record_transfer(transfer);
                done(dst.wrapping_add(length))
            }
            #[cfg(target_os = "none")]
            31 | 32 => original(),
            #[cfg(not(target_os = "none"))]
            31 => crate::integer::plain(memory, a),
            #[cfg(not(target_os = "none"))]
            32 => crate::numeric::parse_complete(memory, a, self.metrics),
            _ => unreachable!("signed-in pure profile"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};
    use trames_memory::Permissions;
    fn memory(function: u64) -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.map(0x2000, PAGE_SIZE * 2, Permissions::RW).unwrap();
        let words = [
            0xd2800030u32,
            0xf2a00030,
            0xd2800011 | (function as u32) << 5,
            INSTRUCTION,
            0xd65f03c0,
        ];
        for (i, word) in words.into_iter().enumerate() {
            m.write(0x1000 + i as u64 * 4, &word.to_le_bytes()).unwrap();
        }
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        m
    }
    #[test]
    fn calls_follow_task_across_cpus_and_validation_follows_cpu() {
        let mut m = memory(3);
        let (mut first, mut second) = (Metrics::default(), Metrics::default());
        let mut local = Cache::default();
        let mut remote = Cache::default();
        let call = |cache: &mut Cache, task: &mut Metrics, m: &mut Memory| {
            cache
                .worker(task)
                .invoke(m, 0x100c, PROFILE, 3, [1, 255, 0])
                .unwrap();
        };
        call(&mut local, &mut first, &mut m);
        call(&mut local, &mut second, &mut m);
        call(&mut remote, &mut first, &mut m);
        assert_eq!(
            (first.calls, first.worker_calls, first.validation_misses),
            (2, 2, 2)
        );
        assert_eq!(
            (second.calls, second.worker_calls, second.validation_hits),
            (1, 1, 1)
        );
        assert!(matches!(
            remote
                .worker(&mut second)
                .invoke(&mut m, 0x100c, PROFILE, 4, [0; 3]),
            Err(Error::InvalidEntry)
        ));
        assert_eq!(
            (second.worker_calls, second.rejected, first.rejected),
            (1, 1, 0)
        );
        let mut solo = Registry::default();
        solo.invoke(&mut m, 0x100c, PROFILE, 3, [1, 255, 0])
            .unwrap();
        assert_eq!((solo.metrics.calls, solo.metrics.worker_calls), (1, 0));
    }
    #[test]
    fn native_page_wait_retries_without_masking_a_real_fault() {
        let mut m = memory(23); // strspn
        m.write(0x2000, b"x\0").unwrap();
        m.memory_report()
            .bind_read_waker(alloc::sync::Arc::new(|_| {}));
        let file = m.userfaultfd(false);
        file.initialize().unwrap();
        let register = file.register(0x3000, PAGE_SIZE).unwrap();
        assert!(m.activate_proc_reads());
        register.result().unwrap().unwrap();

        let mut registry = Registry::default();
        let scan = |r: &mut Registry, m: &mut Memory, at| {
            r.invoke(m, 0x100c, PROFILE, 23, [at, 0x2000, 0])
        };
        let Err(Error::Memory(MemoryError::Pending(page))) = scan(&mut registry, &mut m, 0x3000)
        else {
            panic!("expected a missing page");
        };
        assert_eq!(page.address, 0x3000);
        assert_eq!(
            (registry.metrics.page_waits, registry.metrics.faults),
            (1, 0)
        );
        let fill = file.fill(0x3000, None, true).unwrap();
        assert!(m.activate_proc_reads());
        fill.result().unwrap().unwrap();
        assert!(page.wait.ready());
        m.write(0x3000, b"xxz\0").unwrap();
        assert_eq!(scan(&mut registry, &mut m, 0x3000).unwrap().value, 2);
        assert!(matches!(
            scan(&mut registry, &mut m, 0x4000),
            Err(Error::Memory(MemoryError::Unmapped(0x4000)))
        ));
        let mut total = Metrics::default();
        total.merge(registry.metrics);
        assert_eq!(
            (total.page_waits, total.faults, total.checkpoint_retries),
            (1, 1, 0)
        );
    }

    #[test]
    fn zero_length_fill_does_not_access_an_unmapped_destination() {
        let mut memory = memory(3);
        let mut registry = Registry::default();
        assert_eq!(
            registry
                .invoke(&mut memory, 0x100c, PROFILE, 3, [1, 255, 0])
                .unwrap()
                .value,
            1
        );
        assert_eq!(registry.metrics.faults, 0);
        assert_eq!(registry.metrics.bytes_written, 0);
        assert!(matches!(
            registry.invoke(&mut memory, 0x100c, PROFILE, 3, [1, 255, 1]),
            Err(Error::Memory(MemoryError::Unmapped(1)))
        ));
    }
    #[test]
    fn timing_is_optional_without_changing_counts_or_memory() {
        let mut m = memory(3);
        let mut registry = Registry::default();
        registry.set_timing(false);
        registry
            .invoke(&mut m, 0x100c, PROFILE, 3, [0x3800, 7, 128])
            .unwrap();
        assert_eq!(registry.metrics.calls, 1);
        assert_eq!(registry.metrics.nanoseconds, 0);
        assert_eq!(m.read_array::<128>(0x3800).unwrap(), [7; 128]);
        registry.set_timing(true);
        registry
            .invoke_scoped(&mut m, 0x100c, PROFILE, 3, [0x3800, 9, 128], || ())
            .unwrap();
        assert_eq!(registry.metrics.calls, 2);
        assert!(registry.metrics.nanoseconds > 0);
        let timed = registry.metrics.nanoseconds;
        registry.set_timing(false);
        registry
            .invoke(&mut m, 0x100c, PROFILE, 3, [0x3800, 11, 128])
            .unwrap();
        assert_eq!(registry.metrics.nanoseconds, timed);
        assert_eq!(m.read_array::<128>(0x3800).unwrap(), [11; 128]);
    }
    #[test]
    fn folded_validation_keeps_former_page_and_256_byte_aliases() {
        let mut m = memory(3);
        let code = m.read_array::<20>(0x1000).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x1100, &code).unwrap();
        m.map(0x5000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x5000, &code).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        m.protect(0x5000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut registry = Registry::default();
        for _ in 0..32 {
            for pc in [0x100c, 0x110c, 0x500c] {
                assert!(registry.entry().valid(&m, pc, PROFILE, 3).unwrap());
            }
        }
        assert_eq!(registry.metrics.validation_misses, 3);
        assert_eq!(registry.metrics.validation_hits, 93);
        m.protect(0x5000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x5000, 0u32.to_le_bytes()).unwrap();
        m.protect(0x5000, PAGE_SIZE, Permissions::RX).unwrap();
        assert!(!registry.entry().valid(&m, 0x500c, PROFILE, 3).unwrap());
    }
    #[test]
    fn device_transport_defers_without_effects_and_rechecks_code_before_authorization() {
        let mut m = memory(1);
        let mut registry = Registry::default();
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x1000, &0xd28000d0u32.to_le_bytes()).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        assert!(matches!(
            registry.invoke(&mut m, 0x100c, VULKAN_PROFILE, 1, [0, 0, 0]),
            Err(Error::Checkpoint)
        ));
        assert_eq!(registry.metrics.calls, 0);
        registry
            .authorize_stateful(&m, 0x100c, VULKAN_PROFILE, 1)
            .unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x1000, &0xd28000f0u32.to_le_bytes()).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        assert!(matches!(
            registry.authorize_stateful(&m, 0x100c, VULKAN_PROFILE, 1),
            Err(Error::InvalidEntry)
        ));
        registry
            .authorize_stateful(&m, 0x100c, VIDEO_PROFILE, 1)
            .unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x1000, &0xd2800110u32.to_le_bytes()).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        registry
            .authorize_stateful(&m, 0x100c, AUDIO_PROFILE, 1)
            .unwrap();
        assert!(matches!(
            registry.authorize_stateful(&m, 0x100c, VIDEO_PROFILE, 1),
            Err(Error::InvalidEntry)
        ));
    }
    #[test]
    fn all_pure_entries_match_coordinator_on_parallel_views() {
        let mut seed = Memory::default();
        seed.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        seed.map(0x4000, PAGE_SIZE * 4, Permissions::RW).unwrap();
        for function in 1..=FUNCTION_COUNT as u64 {
            let base = 0x1000 + (function - 1) * 32;
            for (i, word) in [
                0xd2800030u32,
                0xf2a00030,
                0xd2800011 | (function as u32) << 5,
                INSTRUCTION,
                0xd65f03c0,
            ]
            .iter()
            .enumerate()
            {
                seed.write(base + i as u64 * 4, &word.to_le_bytes())
                    .unwrap();
            }
        }
        seed.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        seed.write(0x5ff0, &[b'a'; 300]).unwrap();
        seed.write(0x5ff0 + 150, &[0]).unwrap();
        seed.write(0x4100, &[b'p'; 300]).unwrap();
        seed.write(0x4100 + 128, &[0]).unwrap();
        let request = [0x5ff0u64, 150, 0x4100, 16];
        for (i, value) in request.iter().enumerate() {
            seed.write_array(0x4000 + i as u64 * 8, value.to_le_bytes())
                .unwrap();
        }
        for function in 1..=FUNCTION_COUNT as u64 {
            let args = match function {
                1 | 4 | 9 | 10 | 14..=19 => [0x4100, 0x5ff0, 256],
                2 => [0x5ff1, 0x5ff0, 256],
                3 => [0x4100, 255, 256],
                5 => [0x5ff0, 0, 0],
                6 | 7 => [0x5ff0, b'a' as u64, 256],
                8 => [0x5ff0, u64::MAX, 0],
                11..=13 => [0x5ff0, b'z' as u64, 0],
                20 => [0x4000, 0, 0],
                21..=26 => [0x5ff0, 0x4100, 0],
                27 => [0x5ff0, 0x4100, 150],
                28..=30 => [0x4100, 0x5ff0, 256],
                31 => [0x5ff0, 64, 0],
                32 => [0x4100, 0x4800, 1],
                _ => unreachable!(),
            };
            let pc = 0x100c + (function - 1) * 32;
            let mut owned = seed.clone();
            let mut parallel = seed.clone();
            let mut view = parallel.parallel_view(&mut Default::default()).unwrap();
            let reference = Registry::default()
                .invoke(&mut owned, pc, PROFILE, function, args)
                .unwrap();
            let actual = Registry::default()
                .invoke(&mut view, pc, PROFILE, function, args)
                .unwrap();
            assert_eq!(actual, reference, "function {function}");
            drop(view);
            parallel.publish_joined().unwrap();
            let mut a = vec![0; PAGE_SIZE as usize * 4];
            let mut b = a.clone();
            owned.read(0x4000, &mut a).unwrap();
            parallel.read(0x4000, &mut b).unwrap();
            assert_eq!(a, b, "function {function}");
        }
    }

    #[test]
    fn multi_megabyte_copy_retires_one_native_entry_and_reverse_overflow_is_a_fault() {
        let mut m = memory(1);
        let n = 2 * 1024 * 1024 + 37;
        m.map(0x10000, 6 * 1024 * 1024, Permissions::RW).unwrap();
        let data: Vec<_> = (0..n).map(|i| (i * 37) as u8).collect();
        m.write(0x10000, &data).unwrap();
        let mut r = Registry::default();
        let out = r
            .invoke(&mut m, 0x100c, PROFILE, 1, [0x310000, 0x10000, n as u64])
            .unwrap();
        assert!(!out.fallback);
        assert_eq!(r.metrics.calls, 1);
        assert_eq!(r.metrics.function_calls[0], 1);
        let mut bytes = vec![0; n];
        m.read(0x310000, &mut bytes).unwrap();
        assert_eq!(bytes, data);
        let mut reverse = memory(7);
        assert!(matches!(
            Registry::default().invoke(&mut reverse, 0x100c, PROFILE, 7, [0x3000, 1, u64::MAX]),
            Err(Error::Memory(MemoryError::InvalidRange))
        ));
    }

    #[test]
    fn huge_compare_search_bounds_stop_early_and_complete_past_old_ceiling() {
        let mut m = memory(10);
        let mut r = Registry::default();
        m.write(0x2ffe, b"x\0").unwrap();
        m.write(0x3ffe, b"x\0").unwrap();
        let result = r
            .invoke(&mut m, 0x100c, PROFILE, 10, [0x2ffe, 0x3ffe, u64::MAX])
            .unwrap();
        assert!(!result.fallback);
        assert_eq!(result.value, 0);
        m.write(0x3ffe, b"y").unwrap();
        assert_eq!(
            r.entry()
                .execute(&mut m, 4, [0x2ffe, 0x3ffe, u64::MAX])
                .unwrap()
                .value as u32 as i32,
            -1
        );
        assert_eq!(
            r.entry()
                .execute(&mut m, 6, [0x2ffe, b'x' as u64, u64::MAX])
                .unwrap()
                .value,
            0x2ffe
        );
        m.map(0x10000, MAX_STRING_BYTES as u64 * 2, Permissions::RW)
            .unwrap();
        m.fill_with(0x10000, MAX_STRING_BYTES * 2, |b| b.fill(1))
            .unwrap();
        m.write_array(0x10ffff, [0]).unwrap();
        m.write_array(0x20ffff, [0]).unwrap();
        let result = r
            .invoke(&mut m, 0x100c, PROFILE, 10, [0x10000, 0x110000, u64::MAX])
            .unwrap();
        assert!(!result.fallback);
        assert_eq!(result.value, 0);
        assert_eq!(r.metrics.function_fallbacks[9], 0);
    }

    #[test]
    fn bulk_ceiling_copy_move_fill_search_and_first_invalid_page() {
        let mut m = memory(1);
        let mut r = Registry::default();
        m.map(0x10000, MAX_BULK_BYTES as u64 * 2, Permissions::RW)
            .unwrap();
        let data: Vec<_> = (0..MAX_BULK_BYTES).map(|i| (i * 73) as u8).collect();
        m.write(0x10000, &data).unwrap();
        assert!(
            !r.invoke(
                &mut m,
                0x100c,
                PROFILE,
                1,
                [0x110000, 0x10000, MAX_BULK_BYTES as u64]
            )
            .unwrap()
            .fallback
        );
        let mut out = vec![0; MAX_BULK_BYTES];
        m.read(0x110000, &mut out).unwrap();
        assert_eq!(out, data);
        assert!(
            !r.entry()
                .execute(&mut m, 2, [0x10001, 0x10000, MAX_BULK_BYTES as u64 - 1])
                .unwrap()
                .fallback
        );
        m.read(0x10001, &mut out[..MAX_BULK_BYTES - 1]).unwrap();
        assert_eq!(&out[..MAX_BULK_BYTES - 1], &data[..MAX_BULK_BYTES - 1]);
        assert!(
            !r.entry()
                .execute(&mut m, 3, [0x110000, 7, MAX_BULK_BYTES as u64])
                .unwrap()
                .fallback
        );
        assert_eq!(
            r.entry()
                .execute(&mut m, 6, [0x110000, 7, MAX_BULK_BYTES as u64])
                .unwrap()
                .value,
            0x110000
        );
        assert_eq!(
            r.entry()
                .execute(&mut m, 7, [0x110000, 7, MAX_BULK_BYTES as u64])
                .unwrap()
                .value,
            0x20ffff
        );
        assert!(r
            .entry()
            .execute(&mut m, 1, [1, 1, MAX_BULK_BYTES as u64 + 1])
            .is_err());
        m.unmap(0x200000, PAGE_SIZE).unwrap();
        assert!(r
            .entry()
            .execute(&mut m, 3, [0x110000, 0, MAX_BULK_BYTES as u64])
            .is_err());
        assert_eq!(m.read_array::<1>(0x110000).unwrap(), [7]);
    }

    #[test]
    fn rejection_and_invalid_large_ranges_have_no_memory_effects() {
        let mut m = memory(1);
        let mut r = Registry::default();
        m.write(0x2000, b"before").unwrap();
        for (module, function) in [
            (PROFILE + 1, 1),
            (PROFILE, FUNCTION_COUNT as u64 + 1),
            (PROFILE, 0),
        ] {
            assert!(matches!(
                r.invoke(&mut m, 0x100c, module, function, [0x2000, 1, 6]),
                Err(Error::InvalidEntry)
            ));
        }
        assert!(r
            .invoke(
                &mut m,
                0x100c,
                PROFILE,
                1,
                [1, 2, MAX_BULK_BYTES as u64 + 1]
            )
            .is_err());
        assert_eq!(m.read_array::<6>(0x2000).unwrap(), *b"before");
        // Caller bytes are revalidated after executable mutation, not just once.
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x1000, &0xd503201fu32.to_le_bytes()).unwrap();
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        assert!(matches!(
            r.invoke(&mut m, 0x100c, PROFILE, 1, [0x2000, 0x3000, 6]),
            Err(Error::InvalidEntry)
        ));
        assert_eq!(r.metrics.fallbacks, 0);
        assert_eq!(r.metrics.rejected, 4);
    }
    #[test]
    fn early_stops_and_precise_fault_leave_destination_untouched() {
        let mut m = memory(5);
        let mut r = Registry::default();
        m.write(0x3fff, &[0]).unwrap();
        assert_eq!(
            r.invoke(&mut m, 0x100c, PROFILE, 5, [0x3fff, 0, 0])
                .unwrap()
                .value,
            0
        );
        m.write(0x3fff, &[1]).unwrap();
        assert!(matches!(
            r.invoke(&mut m, 0x100c, PROFILE, 5, [0x3fff, 0, 0]),
            Err(Error::Memory(MemoryError::Unmapped(0x4000)))
        ));
        let mut m = memory(4);
        m.write(0x3fff, &[1]).unwrap();
        m.write(0x2fff, &[255]).unwrap();
        assert_eq!(
            r.invoke(&mut m, 0x100c, PROFILE, 4, [0x3fff, 0x2fff, 512])
                .unwrap()
                .value as u32 as i32,
            -254
        );
        let mut m = memory(1);
        m.write(0x2000, b"before").unwrap();
        assert!(matches!(
            r.invoke(&mut m, 0x100c, PROFILE, 1, [0x2000, 0x3fff, 6]),
            Err(Error::Memory(MemoryError::Unmapped(0x4000)))
        ));
        assert_eq!(m.read_array::<6>(0x2000).unwrap(), *b"before");
    }
    #[test]
    fn cached_stubs_recheck_pages_across_fork_remap_protection_and_cross_page_mutation() {
        let mut registry = Registry::default();
        let mut m = memory(3);
        let call =
            |r: &mut Registry, m: &mut Memory, pc| r.invoke(m, pc, PROFILE, 3, [0x3800, 7, 128]);
        call(&mut registry, &mut m, 0x100c).unwrap();
        call(&mut registry, &mut m, 0x100c).unwrap();
        assert_eq!(
            (
                registry.metrics.validation_hits,
                registry.metrics.validation_misses
            ),
            (1, 1)
        );
        m.map(0x9000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x9000, &[8]).unwrap();
        call(&mut registry, &mut m, 0x100c).unwrap();
        assert_eq!(registry.metrics.validation_hits, 2);
        let mut child = m.clone();
        call(&mut registry, &mut child, 0x100c).unwrap();
        assert_eq!(registry.metrics.validation_misses, 2);
        m.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert!(call(&mut registry, &mut m, 0x100c).is_err());
        m.map_fixed(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        assert!(call(&mut registry, &mut m, 0x100c).is_err());
        let mut crossing = Memory::default();
        crossing
            .map(0x1000, PAGE_SIZE * 3, Permissions::RW)
            .unwrap();
        let code = [
            0xd2800030u32,
            0xf2a00030,
            0xd2800071,
            INSTRUCTION,
            0xd65f03c0,
        ];
        for (i, word) in code.iter().enumerate() {
            crossing
                .write(0x1ff4 + i as u64 * 4, &word.to_le_bytes())
                .unwrap();
        }
        crossing
            .protect(0x1000, PAGE_SIZE * 2, Permissions::RX)
            .unwrap();
        call(&mut registry, &mut crossing, 0x2000).unwrap();
        call(&mut registry, &mut crossing, 0x2000).unwrap();
        crossing
            .protect(
                0x2000,
                PAGE_SIZE,
                Permissions {
                    execute: true,
                    ..Permissions::RW
                },
            )
            .unwrap();
        call(&mut registry, &mut crossing, 0x2000).unwrap();
        crossing
            .fill_with(0x2004, 4, |bytes| {
                bytes.copy_from_slice(&0xd503201fu32.to_le_bytes())
            })
            .unwrap();
        assert!(matches!(
            call(&mut registry, &mut crossing, 0x2000),
            Err(Error::InvalidEntry)
        ));
    }
    #[test]
    fn cached_stub_tokens_follow_live_backing_aliases_and_eof_checks() {
        use alloc::sync::Arc;
        use core::{sync::atomic::AtomicBool, sync::atomic::AtomicU64, sync::atomic::Ordering};
        use std::sync::Mutex;
        use trames_memory::{backing_changed, PageBacking};
        struct Backing {
            bytes: Mutex<[u8; PAGE_SIZE as usize]>,
            version: AtomicU64,
            valid: AtomicBool,
        }
        impl PageBacking for Backing {
            fn check(&self, address: u64) -> Result<(), MemoryError> {
                if self.valid.load(Ordering::Relaxed) {
                    Ok(())
                } else {
                    Err(MemoryError::Bus(address))
                }
            }
            fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
                out.copy_from_slice(&self.bytes.lock().unwrap()[offset..offset + out.len()]);
                Ok(())
            }
            fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
                self.bytes.lock().unwrap()[offset..offset + bytes.len()].copy_from_slice(bytes);
                self.version.fetch_add(1, Ordering::Relaxed);
                backing_changed();
                Ok(())
            }
            fn sync(&self) -> Result<(), MemoryError> {
                Ok(())
            }
            fn version(&self) -> u64 {
                self.version.load(Ordering::Relaxed)
            }
            fn writable(&self) -> bool {
                true
            }
            fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
                Err(MemoryError::InvalidRange)
            }
        }
        let backing = Arc::new(Backing {
            bytes: Mutex::new([0; PAGE_SIZE as usize]),
            version: AtomicU64::new(1),
            valid: AtomicBool::new(true),
        });
        for (i, word) in [
            0xd2800030u32,
            0xf2a00030,
            0xd2800071,
            INSTRUCTION,
            0xd65f03c0,
        ]
        .iter()
        .enumerate()
        {
            backing.write(i * 4, &word.to_le_bytes()).unwrap();
        }
        let mut m = Memory::default();
        m.map_backed(0x1000, vec![backing.clone()], true, Permissions::RX, false)
            .unwrap();
        m.map_backed(0x3000, vec![backing.clone()], true, Permissions::RW, false)
            .unwrap();
        m.map(0x5000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut r = Registry::default();
        for _ in 0..2 {
            r.invoke(&mut m, 0x100c, PROFILE, 3, [0x5000, 1, 128])
                .unwrap();
        }
        assert_eq!(r.metrics.validation_hits, 1);
        backing.valid.store(false, Ordering::Relaxed);
        assert!(matches!(
            r.invoke(&mut m, 0x100c, PROFILE, 3, [0x5000, 1, 128]),
            Err(Error::InvalidEntry)
        ));
        backing.valid.store(true, Ordering::Relaxed);
        m.fill_with(0x3000, 4, |bytes| {
            bytes.copy_from_slice(&0xd503201fu32.to_le_bytes())
        })
        .unwrap();
        assert!(matches!(
            r.invoke(&mut m, 0x100c, PROFILE, 3, [0x5000, 1, 128]),
            Err(Error::InvalidEntry)
        ));
        assert_eq!(r.metrics.validation_hits, 1);
    }
    #[test]
    fn copy_overlap_cow_and_tagged_return_are_preserved() {
        let mut m = memory(2);
        let mut r = Registry::default();
        m.write(0x2ffc, b"abcdefgh").unwrap();
        let parent = m.clone();
        let tagged = 0xab00_0000_0000_2ffe;
        assert_eq!(
            r.invoke(&mut m, 0x100c, PROFILE, 2, [tagged, 0x2ffc, 6])
                .unwrap()
                .value,
            tagged
        );
        assert_eq!(m.read_array::<8>(0x2ffc).unwrap(), *b"ababcdef");
        assert_eq!(parent.read_array::<8>(0x2ffc).unwrap(), *b"abcdefgh");
        assert_eq!(r.metrics.buffered_bytes_read, 0);
        assert_eq!(r.metrics.buffered_bytes_written, 0);
        assert_eq!(r.metrics.direct_bytes_written, 6);
    }
    #[test]
    fn searches_stop_at_reached_pages_preserve_tags_and_fault_at_reached_unmapped_pages() {
        let mut r = Registry::default();
        for function in [6, 7] {
            let mut m = memory(function);
            m.write(0x3fff, &[0xff]).unwrap();
            let tagged = 0xab00_0000_0000_3fff;
            assert_eq!(
                r.invoke(&mut m, 0x100c, PROFILE, function, [tagged, 0x1ff, 1])
                    .unwrap()
                    .value,
                tagged
            );
            assert_eq!(
                r.invoke(&mut m, 0x100c, PROFILE, function, [1, 1, 0])
                    .unwrap()
                    .value,
                0
            );
            if function == 7 {
                assert!(r
                    .invoke(
                        &mut m,
                        0x100c,
                        PROFILE,
                        function,
                        [1, 1, MAX_BULK_BYTES as u64 + 1]
                    )
                    .is_err());
            }
        }
        let mut m = memory(6);
        m.write(0x3fff, &[17]).unwrap();
        assert_eq!(
            r.invoke(&mut m, 0x100c, PROFILE, 6, [0x3fff, 17, 1024])
                .unwrap()
                .value,
            0x3fff
        );
        assert!(matches!(
            r.invoke(&mut m, 0x100c, PROFILE, 6, [0x3fff, 18, 1024]),
            Err(Error::Memory(MemoryError::Unmapped(0x4000)))
        ));
        let mut m = memory(8);
        m.write(0x3ffe, &[1, 0]).unwrap();
        assert_eq!(
            r.invoke(&mut m, 0x100c, PROFILE, 8, [0x3ffe, u64::MAX, 0])
                .unwrap()
                .value,
            1
        );
        assert_eq!(
            r.invoke(&mut m, 0x100c, PROFILE, 8, [1, 0, 0])
                .unwrap()
                .value,
            0
        );
        m.write(0x3fff, &[1]).unwrap();
        assert_eq!(
            r.invoke(&mut m, 0x100c, PROFILE, 8, [0x3fff, 1, 0])
                .unwrap()
                .value,
            1
        );
        for function in [9, 10] {
            let mut m = memory(function);
            m.write(0x3fff, &[0]).unwrap();
            m.write(0x2fff, &[0]).unwrap();
            assert_eq!(
                r.invoke(&mut m, 0x100c, PROFILE, function, [0x3fff, 0x2fff, 1024])
                    .unwrap()
                    .value,
                0
            );
            m.write(0x3fff, &[255]).unwrap();
            m.write(0x2fff, &[1]).unwrap();
            assert_eq!(
                r.invoke(&mut m, 0x100c, PROFILE, function, [0x3fff, 0x2fff, 1024])
                    .unwrap()
                    .value as u32 as i32,
                254
            );
        }
        assert_eq!(r.metrics.buffered_bytes_read, 0);
    }
}

#[cfg(all(test, feature = "guest-amd64"))]
mod amd64_entry_tests;
