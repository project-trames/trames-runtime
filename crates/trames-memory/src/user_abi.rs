// SPDX-License-Identifier: GPL-3.0-or-later
//! User-copy ABI over the original memory provider. No address-space owner,
//! permission policy, memory-loan admission, fence, or allocation is added.
use crate::{Access, CpuMemory, Memory, MemoryError};
use trames_execution::{Aarch64Abi, GuestAbi, X86_64Abi};
use trames_shared::prelude::*;

/// Structural authority belongs to the same address space as CpuMemory.
/// It is explicit, so byte handlers cannot silently
/// dereference through to an unqualified Memory while accepting a user view.
pub trait UserMemoryAccess: CpuMemory {
    fn owner(&self) -> &Memory;
    fn owner_mut(&mut self) -> &mut Memory;
}
impl UserMemoryAccess for Memory {
    #[inline(always)]
    fn owner(&self) -> &Memory {
        self
    }
    #[inline(always)]
    fn owner_mut(&mut self) -> &mut Memory {
        self
    }
}
/// The selected user view cannot silently become a raw Memory parameter.
/// ```compile_fail
/// use trames_memory::{Memory, UserAbi};
/// use trames_execution::X86_64Abi;
/// let mut memory = Memory::default();
/// X86_64Abi::with_owner(&mut memory, |view: &mut Memory| {});
/// ```
pub trait UserAbi: GuestAbi {
    type User<'a, M: CpuMemory + 'a>: CpuMemory;
    type Owner<'a>: UserMemoryAccess;
    fn with_user<'a, M: CpuMemory + 'a, R>(
        memory: &'a mut M,
        operation: impl FnOnce(&mut Self::User<'a, M>) -> R,
    ) -> R;
    fn with_owner<'a, R>(
        memory: &'a mut Memory,
        operation: impl FnOnce(&mut Self::Owner<'a>) -> R,
    ) -> R;
}
impl UserAbi for Aarch64Abi {
    type User<'a, M: CpuMemory + 'a> = M;
    type Owner<'a> = Memory;
    #[inline(always)]
    fn with_user<'a, M: CpuMemory + 'a, R>(
        memory: &'a mut M,
        operation: impl FnOnce(&mut M) -> R,
    ) -> R {
        operation(memory)
    }
    #[inline(always)]
    fn with_owner<'a, R>(
        memory: &'a mut Memory,
        operation: impl FnOnce(&mut Self::Owner<'a>) -> R,
    ) -> R {
        operation(memory)
    }
}
impl UserAbi for X86_64Abi {
    type User<'a, M: CpuMemory + 'a> = X86_64UserMemory<'a, M>;
    type Owner<'a> = X86_64UserMemory<'a, Memory>;
    #[inline(always)]
    fn with_user<'a, M: CpuMemory + 'a, R>(
        memory: &'a mut M,
        operation: impl FnOnce(&mut Self::User<'a, M>) -> R,
    ) -> R {
        operation(&mut X86_64UserMemory::new(memory))
    }
    #[inline(always)]
    fn with_owner<'a, R>(
        memory: &'a mut Memory,
        operation: impl FnOnce(&mut Self::Owner<'a>) -> R,
    ) -> R {
        Self::with_user(memory, operation)
    }
}
/// LP64 copy view, for the current no-LAM, four-level address profile. Mapping
/// permissions, backing faults, COW, atomics and concurrency stay with `M`.
pub struct X86_64UserMemory<'a, M> {
    memory: &'a mut M,
}
impl<'a, M: CpuMemory> X86_64UserMemory<'a, M> {
    #[inline(always)]
    pub fn new(memory: &'a mut M) -> Self {
        Self { memory }
    }
    // Geometry-only admission: out-of-profile mappings are unmapped, rather
    // than invalid user-copy buffers. Permissions/residency stay with M.
    fn mapping_range(address: u64, len: u64) -> Result<(), MemoryError> {
        if address
            .checked_add(len)
            .is_none_or(|end| end > X86_64Abi::ADDRESS_LIMIT)
        {
            Err(MemoryError::Unmapped(address))
        } else {
            Ok(())
        }
    }
    #[inline(always)]
    pub fn range(address: u64, len: usize) -> Result<(), MemoryError> {
        if address
            .checked_add(len as u64)
            .is_none_or(|end| end > X86_64Abi::ADDRESS_LIMIT)
        {
            Err(MemoryError::AddressRange(address))
        } else {
            Ok(())
        }
    }
}
impl<M: UserMemoryAccess> UserMemoryAccess for X86_64UserMemory<'_, M> {
    #[inline(always)]
    fn owner(&self) -> &Memory {
        self.memory.owner()
    }
    #[inline(always)]
    fn owner_mut(&mut self) -> &mut Memory {
        self.memory.owner_mut()
    }
}
impl<M: CpuMemory> CpuMemory for X86_64UserMemory<'_, M> {
    #[cfg(any(feature = "software-execution", test))]
    fn refresh_mappings(&mut self) {
        self.memory.refresh_mappings();
    }
    #[cfg(any(feature = "software-execution", test))]
    fn interpreter_mapping_epoch(&self) -> Option<u64> {
        self.memory.interpreter_mapping_epoch()
    }
    #[cfg(any(feature = "software-execution", test))]
    fn refresh_interpreter_mappings(
        &mut self,
        previous: u64,
        invalidate: impl FnOnce(Option<&[core::ops::Range<u64>]>),
    ) -> u64 {
        self.memory
            .refresh_interpreter_mappings(previous, invalidate)
    }
    fn request_mapping_completion(&mut self) -> Option<alloc::sync::Arc<crate::PageWait>> {
        self.memory.request_mapping_completion()
    }
    #[cfg(not(target_os = "none"))]
    fn finish_mapping_edit(&mut self) {
        self.memory.finish_mapping_edit();
    }
    #[inline(always)]
    fn check_user_range(&self, address: u64, len: usize) -> Result<(), MemoryError> {
        Self::range(address, len)
    }
    #[inline(always)]
    fn user_pointer(&self, address: u64) -> u64 {
        address
    }
    fn async_faults_possible(&self) -> bool {
        self.memory.async_faults_possible()
    }
    // These cold capabilities retain the provider's original resources and
    // custody. A worker View still declines structural mutations; an owner
    // keeps them. The ABI view must not erase either capability.
    fn mapping_owner(&mut self) -> Option<&mut Memory> {
        self.memory.mapping_owner()
    }
    // Preserve structural import authority through the ABI view. Workers still
    // decline and park; only the original owner can replace the mapping.
    fn can_import_mapping(&self) -> bool {
        self.memory.can_import_mapping()
    }
    fn import_mapping(
        &mut self,
        address: u64,
        len: u64,
        mapping: crate::SharedMapping,
    ) -> Result<(), MemoryError> {
        Self::mapping_range(address, len)?;
        self.memory.import_mapping(address, len, mapping)
    }
    fn data_page_identity(&mut self, address: u64) -> Option<(u64, u64, u64)> {
        if address < X86_64Abi::ADDRESS_LIMIT {
            self.memory.data_page_identity(address)
        } else {
            None
        }
    }
    fn numa_mode_at(&self, address: u64) -> u32 {
        if address < X86_64Abi::ADDRESS_LIMIT {
            self.memory.numa_mode_at(address)
        } else {
            0
        }
    }
    fn range_locked(&self, address: u64, len: u64) -> bool {
        Self::mapping_range(address, len).is_ok() && self.memory.range_locked(address, len)
    }
    fn advise_fork(
        &mut self,
        address: u64,
        len: u64,
        advice: u32,
    ) -> Option<Result<(), MemoryError>> {
        if let Err(error) = Self::mapping_range(address, len) {
            return Some(Err(error));
        }
        self.memory.advise_fork(address, len, advice)
    }
    fn prepare_sync(
        &self,
        address: u64,
        len: u64,
    ) -> Option<Result<crate::SyncRange, MemoryError>> {
        if let Err(error) = Self::mapping_range(address, len) {
            return Some(Err(error));
        }
        self.memory.prepare_sync(address, len)
    }
    fn validate_mapped(&self, address: u64, len: u64) -> Option<Result<(), MemoryError>> {
        if let Err(error) = Self::mapping_range(address, len) {
            return Some(Err(error));
        }
        self.memory.validate_mapped(address, len)
    }
    fn resident(&self, address: u64, len: u64) -> Option<Result<Vec<u8>, MemoryError>> {
        if let Err(error) = Self::mapping_range(address, len) {
            return Some(Err(error));
        }
        self.memory.resident(address, len)
    }
    fn mapped_at_or_after(&self, address: u64) -> bool {
        address < X86_64Abi::ADDRESS_LIMIT && self.memory.mapped_at_or_after(address)
    }
    #[inline(always)]
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        Self::range(address, out.len())?;
        self.memory.read(address, out)
    }
    #[inline(always)]
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        Self::range(address, bytes.len())?;
        self.memory.write(address, bytes)
    }
    #[inline(always)]
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        Self::range(address, len)?;
        self.memory.check(address, len, access)
    }
    // Keep the provider's optimized typed copies, rather than reintroducing
    // the generic zero-initialized-array fallback at the ABI boundary.
    #[inline(always)]
    fn read_array<const N: usize>(&self, address: u64) -> Result<[u8; N], MemoryError> {
        Self::range(address, N)?;
        self.memory.read_array(address)
    }
    #[inline(always)]
    fn write_array<const N: usize>(
        &mut self,
        address: u64,
        bytes: [u8; N],
    ) -> Result<(), MemoryError> {
        Self::range(address, N)?;
        self.memory.write_array(address, bytes)
    }
    #[inline(always)]
    fn read_u64(&self, address: u64) -> Result<u64, MemoryError> {
        Self::range(address, 8)?;
        self.memory.read_u64(address)
    }
    fn check_translation(&self, address: u64) -> Result<(), MemoryError> {
        Self::range(address, 1)?;
        self.memory.check_translation(address)
    }
    fn fetch_u32(&self, address: u64) -> Result<u32, MemoryError> {
        Self::range(address, 4)?;
        self.memory.fetch_u32(address)
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        self.memory.instruction_identity()
    }
    fn instruction_page_identity(&self, address: u64) -> Result<(u64, u64, u64), MemoryError> {
        Self::range(address, 1)?;
        self.memory.instruction_page_identity(address)
    }
    fn atomic_op(
        &mut self,
        address: u64,
        len: usize,
        op: crate::AtomicOp,
    ) -> Result<u128, MemoryError> {
        Self::range(address, len)?;
        self.memory.atomic_op(address, len, op)
    }
    fn atomic_update<T>(
        &mut self,
        address: u64,
        len: usize,
        update: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        Self::range(address, len)?;
        self.memory.atomic_update(address, len, update)
    }
    fn exclusive_read(&mut self, address: u64, out: &mut [u8]) -> Result<u128, MemoryError> {
        Self::range(address, out.len())?;
        self.memory.exclusive_read(address, out)
    }
    fn exclusive_write(
        &mut self,
        address: u64,
        bytes: &[u8],
        token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        Self::range(address, bytes.len())?;
        self.memory.exclusive_write(address, bytes, token)
    }
    fn fence(&self, order: core::sync::atomic::Ordering) {
        self.memory.fence(order)
    }
    fn userfaults_active(&self) -> bool {
        self.memory.userfaults_active()
    }
    fn raw_concurrent(&self, address: u64) -> bool {
        Self::range(address, 1).is_ok() && self.memory.raw_concurrent(address)
    }
    fn shared_futex_key(&self, address: u64) -> Result<Option<(u64, u64, u64)>, MemoryError> {
        Self::range(address, 1)?;
        self.memory.shared_futex_key(address)
    }
    #[cfg(feature = "native-code")]
    fn cpu_hardware_ordering(&self) -> bool {
        self.memory.cpu_hardware_ordering()
    }
    #[cfg(feature = "native-code")]
    fn cpu_atomic_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        release: bool,
        acquire: bool,
        operation: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<(T, bool), MemoryError> {
        Self::range(address, len)?;
        self.memory
            .cpu_atomic_chunk(address, len, release, acquire, operation)
    }
    #[cfg(feature = "native-code")]
    fn cpu_acquire_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        Self::range(address, len)?;
        self.memory.cpu_acquire_chunk(address, len, operation)
    }
    #[cfg(feature = "native-code")]
    fn cpu_release_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        Self::range(address, len)?;
        self.memory.cpu_release_chunk(address, len, operation)
    }
    #[cfg(feature = "native-code")]
    fn cpu_exclusive_read<T>(
        &mut self,
        address: u64,
        len: usize,
        acquire: bool,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, u128, bool), MemoryError> {
        Self::range(address, len)?;
        self.memory
            .cpu_exclusive_read(address, len, acquire, operation)
    }
    #[cfg(feature = "native-code")]
    fn cpu_exclusive_write(
        &mut self,
        address: u64,
        len: usize,
        token: Option<u128>,
        release: bool,
        operation: impl FnOnce(&mut [u8]) -> bool,
    ) -> Result<(bool, bool), MemoryError> {
        Self::range(address, len)?;
        self.memory
            .cpu_exclusive_write(address, len, token, release, operation)
    }
    fn pin_buffer_rw(
        &mut self,
        address: u64,
        length: usize,
    ) -> Option<Result<crate::PinnedBuffer, MemoryError>> {
        if let Err(error) = Self::range(address, length) {
            return Some(Err(error));
        }
        self.memory.pin_buffer_rw(address, length)
    }
    fn proc_address_space(&self) -> Option<u64> {
        self.memory.proc_address_space()
    }
    fn proc_read_chunk(&self, address: u64, out: &mut [u8]) -> Option<Result<(), MemoryError>> {
        if let Err(e) = Self::range(address, out.len()) {
            return Some(Err(e));
        }
        self.memory.proc_read_chunk(address, out)
    }
    fn cpu_read_chunk<T>(
        &self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&[u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        Self::range(address, len)?;
        self.memory.cpu_read_chunk(address, len, operation)
    }
    fn cpu_store_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        Self::range(address, len)?;
        self.memory.cpu_store_chunk(address, len, operation)
    }
    fn cpu_write_chunk<T>(
        &mut self,
        address: u64,
        len: usize,
        operation: impl FnOnce(&mut [u8]) -> T,
    ) -> Result<(T, bool), MemoryError> {
        Self::range(address, len)?;
        self.memory.cpu_write_chunk(address, len, operation)
    }
}

#[cfg(test)]
mod tests;
