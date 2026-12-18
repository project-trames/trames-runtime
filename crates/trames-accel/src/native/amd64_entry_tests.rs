// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::Permissions;
#[test]
fn amd64_media_stub_checks_unaligned_cross_page_bytes_and_live_permissions() {
    for offset in [0, 1, 2, 3, 4096 - 13, 4096 - 16] {
        let mut memory = Memory::default();
        memory.map(0x1000, 8192, Permissions::RW).unwrap();
        let start = 0x1000 + offset;
        memory
            .write(
                start,
                &trames_execution::x86_64_native::stub(AUDIO_PROFILE as u32, 1),
            )
            .unwrap();
        memory.protect(0x1000, 8192, Permissions::RX).unwrap();
        let mut registry = Registry::default();
        for _ in 0..3 {
            registry
                .authorize_stateful_amd64(&memory, start + 12, AUDIO_PROFILE, 1)
                .unwrap();
        }
        assert_eq!(registry.metrics.validation_hits, 2);
        memory.protect(0x1000, 8192, Permissions::R).unwrap();
        assert!(matches!(
            registry.authorize_stateful_amd64(&memory, start + 12, AUDIO_PROFILE, 1),
            Err(Error::InvalidEntry)
        ));
        memory.protect(0x1000, 8192, Permissions::RW).unwrap();
        memory.write(start + 16, &[0x90]).unwrap();
        memory.protect(0x1000, 8192, Permissions::RX).unwrap();
        assert!(matches!(
            registry.authorize_stateful_amd64(&memory, start + 12, AUDIO_PROFILE, 1),
            Err(Error::InvalidEntry)
        ));
    }
}
#[test]
fn architecture_cache_hits_never_authorize_the_other_instruction_layout() {
    let mut memory = Memory::default();
    memory.map(0x1000, 4096, Permissions::RW).unwrap();
    for (i, word) in [
        0xd2800110u32,
        0xf2a00030,
        0xd2800031,
        INSTRUCTION,
        0xd65f03c0,
    ]
    .into_iter()
    .enumerate()
    {
        memory
            .write_array(0x1000 + 4 * i as u64, word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, 4096, Permissions::RX).unwrap();
    let mut registry = Registry::default();
    registry
        .authorize_stateful(&memory, 0x100c, AUDIO_PROFILE, 1)
        .unwrap();
    assert!(matches!(
        registry.authorize_stateful_amd64(&memory, 0x100c, AUDIO_PROFILE, 1),
        Err(Error::InvalidEntry)
    ));
    memory.protect(0x1000, 4096, Permissions::RW).unwrap();
    memory
        .write(
            0x1000,
            &trames_execution::x86_64_native::stub(AUDIO_PROFILE as u32, 1),
        )
        .unwrap();
    memory.protect(0x1000, 4096, Permissions::RX).unwrap();
    registry
        .authorize_stateful_amd64(&memory, 0x100c, AUDIO_PROFILE, 1)
        .unwrap();
    assert!(matches!(
        registry.authorize_stateful(&memory, 0x100c, AUDIO_PROFILE, 1),
        Err(Error::InvalidEntry)
    ));
    assert!(matches!(
        registry.authorize_stateful_amd64(&memory, 0xab00_0000_0000_100c, AUDIO_PROFILE, 1),
        Err(Error::InvalidEntry)
    ));
}

#[derive(Clone, Copy)]
enum FaultMode {
    None,
    FetchPendingAt(u64),
    FetchPermissionAt(u64),
    IdentityPendingOnCall(usize),
}

struct ContendedMemory {
    memory: Memory,
    mode: core::cell::Cell<FaultMode>,
    id_calls: core::cell::Cell<usize>,
    wait: alloc::sync::Arc<trames_memory::PageWait>,
}

impl ContendedMemory {
    fn new(memory: Memory) -> Self {
        Self {
            memory,
            mode: core::cell::Cell::new(FaultMode::None),
            id_calls: core::cell::Cell::new(0),
            wait: alloc::sync::Arc::new(trames_memory::PageWait::default()),
        }
    }
    fn set(&self, mode: FaultMode) {
        self.id_calls.set(0);
        self.mode.set(mode);
    }
}

impl trames_memory::CpuMemory for ContendedMemory {
    fn read(&self, a: u64, b: &mut [u8]) -> Result<(), MemoryError> {
        self.memory.read(a, b)
    }
    fn write(&mut self, a: u64, b: &[u8]) -> Result<(), MemoryError> {
        self.memory.write(a, b)
    }
    fn check(&self, a: u64, n: usize, x: trames_memory::Access) -> Result<(), MemoryError> {
        self.memory.check(a, n, x)
    }
    fn check_translation(&self, a: u64) -> Result<(), MemoryError> {
        self.memory.check_translation(a)
    }
    fn fetch_u32(&self, a: u64) -> Result<u32, MemoryError> {
        match self.mode.get() {
            FaultMode::FetchPendingAt(target) if a == target => Err(self.wait.clone().fault(a)),
            FaultMode::FetchPermissionAt(target) if a == target => Err(MemoryError::Permission {
                address: a,
                access: trames_memory::Access::Execute,
            }),
            _ => self.memory.fetch_u32(a),
        }
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        self.memory.instruction_identity()
    }
    fn instruction_page_identity(&self, a: u64) -> Result<(u64, u64, u64), MemoryError> {
        let call = self.id_calls.get();
        self.id_calls.set(call + 1);
        if matches!(self.mode.get(), FaultMode::IdentityPendingOnCall(target) if call == target) {
            return Err(self.wait.clone().fault(a));
        }
        self.memory.instruction_page_identity(a)
    }
    fn atomic_update<T>(
        &mut self,
        a: u64,
        n: usize,
        f: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        self.memory.atomic_update(a, n, f)
    }
    fn exclusive_read(&mut self, a: u64, b: &mut [u8]) -> Result<u128, MemoryError> {
        self.memory.exclusive_read(a, b)
    }
    fn mapped_at_or_after(&self, a: u64) -> bool {
        self.memory.mapped_at_or_after(a)
    }
    fn exclusive_write(&mut self, a: u64, b: &[u8], t: Option<u128>) -> Result<bool, MemoryError> {
        self.memory.exclusive_write(a, b, t)
    }
}

impl trames_memory::NativeMemory for ContendedMemory {
    fn native_writable_range(&self, a: u64, n: usize) -> Result<bool, NativeAccessError> {
        <Memory as NativeMemory>::native_writable_range(&self.memory, a, n)
    }
    fn native_output_range(&self, a: u64, n: usize) -> Result<bool, NativeAccessError> {
        <Memory as NativeMemory>::native_output_range(&self.memory, a, n)
    }
    fn native_read(&self, a: u64, b: &mut [u8]) -> Result<(), NativeAccessError> {
        <Memory as NativeMemory>::native_read(&self.memory, a, b)
    }
    fn with_read_chunk<T>(
        &self,
        a: u64,
        n: usize,
        f: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), NativeAccessError> {
        <Memory as NativeMemory>::with_read_chunk(&self.memory, a, n, f)
    }
    fn with_read_pair<T>(
        &self,
        l: u64,
        r: u64,
        n: usize,
        f: impl FnOnce(&[u8], &[u8]) -> T,
    ) -> Result<(T, bool, bool), NativeAccessError> {
        <Memory as NativeMemory>::with_read_pair(&self.memory, l, r, n, f)
    }
    fn fill_with(
        &mut self,
        a: u64,
        n: usize,
        f: impl FnMut(&mut [u8]),
    ) -> Result<Transfer, NativeAccessError> {
        <Memory as NativeMemory>::fill_with(&mut self.memory, a, n, f)
    }
    fn copy_with(
        &mut self,
        d: u64,
        s: u64,
        n: usize,
        f: impl FnMut(&mut [u8], &[u8]),
    ) -> Result<Transfer, NativeAccessError> {
        <Memory as NativeMemory>::copy_with(&mut self.memory, d, s, n, f)
    }
}

#[test]
fn pending_fetch_or_identity_suspends_instead_of_rejecting_valid_stubs() {
    // Test cross-page unaligned amd64 Vulkan stub.
    let mut mem = Memory::default();
    mem.map(0x1000, 8192, Permissions::RW).unwrap();
    let start = 0x1000 + 4096 - 13;
    let pc = start + 12; // 0x1fff, crosses into 0x2000
    mem.write(
        start,
        &trames_execution::x86_64_native::stub(VULKAN_PROFILE as u32, 1),
    )
    .unwrap();
    mem.protect(0x1000, 8192, Permissions::RX).unwrap();
    let contended = ContendedMemory::new(mem);
    let mut registry = Registry::default();

    // Pending during aligned fetch on first page or second page propagates MemoryError::Pending
    // without incrementing rejected or caching an unverified entry.
    for target in [start & !3, 0x2000] {
        contended.set(FaultMode::FetchPendingAt(target));
        assert!(matches!(
            registry.authorize_stateful_amd64(&contended, pc, VULKAN_PROFILE, 1),
            Err(Error::Memory(MemoryError::Pending(fault))) if fault.address == target
        ));
        assert_eq!(registry.metrics.rejected, 0);
        assert_eq!(registry.metrics.validation_hits, 0);
    }

    // Pending during pre-check or post-check instruction_page_identity also propagates Pending.
    for call in 0..4 {
        contended.set(FaultMode::IdentityPendingOnCall(call));
        assert!(matches!(
            registry.authorize_stateful_amd64(&contended, pc, VULKAN_PROFILE, 1),
            Err(Error::Memory(MemoryError::Pending(_)))
        ));
        assert_eq!(registry.metrics.rejected, 0);
        assert_eq!(registry.metrics.validation_hits, 0);
    }

    // Non-pending fetch error still rejects cleanly as InvalidEntry (Linux SIGILL).
    contended.set(FaultMode::FetchPermissionAt(0x2000));
    assert!(matches!(
        registry.authorize_stateful_amd64(&contended, pc, VULKAN_PROFILE, 1),
        Err(Error::InvalidEntry)
    ));
    assert_eq!(registry.metrics.rejected, 1);

    // Once contention clears, authorization succeeds and caches.
    contended.set(FaultMode::None);
    registry
        .authorize_stateful_amd64(&contended, pc, VULKAN_PROFILE, 1)
        .unwrap();
    registry
        .authorize_stateful_amd64(&contended, pc, VULKAN_PROFILE, 1)
        .unwrap();
    assert_eq!(registry.metrics.validation_hits, 1);

    // Same Pending propagation guarantee on ARM64 stubs.
    let mut arm_mem = Memory::default();
    arm_mem.map(0x1000, 8192, Permissions::RW).unwrap();
    let arm_start = 0x1000 + 4096 - 12;
    let arm_pc = arm_start + 12; // 0x2000
    for (i, word) in [
        0xd28000d0u32,
        0xf2a00030,
        0xd2800031,
        INSTRUCTION,
        0xd65f03c0,
    ]
    .into_iter()
    .enumerate()
    {
        arm_mem
            .write_array(arm_start + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    arm_mem.protect(0x1000, 8192, Permissions::RX).unwrap();
    let arm_contended = ContendedMemory::new(arm_mem);
    let mut arm_registry = Registry::default();
    arm_contended.set(FaultMode::FetchPendingAt(arm_pc));
    assert!(matches!(
        arm_registry.authorize_stateful(&arm_contended, arm_pc, VULKAN_PROFILE, 1),
        Err(Error::Memory(MemoryError::Pending(fault))) if fault.address == arm_pc
    ));
    assert_eq!(arm_registry.metrics.rejected, 0);
    arm_contended.set(FaultMode::None);
    arm_registry
        .authorize_stateful(&arm_contended, arm_pc, VULKAN_PROFILE, 1)
        .unwrap();
}
