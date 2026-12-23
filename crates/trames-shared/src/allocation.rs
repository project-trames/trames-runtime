// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared inode accounting. File handles, physical page size, lock policy,
//! and the original transaction admission come from the backing provider.
use crate::{io, prelude::*};
use alloc::{collections::BTreeMap, sync::Arc};
use core::{
    ops::{DerefMut, Range},
    sync::atomic::{AtomicUsize, Ordering},
};

/// Default byte accounting has no extra per-file or per-session ceiling.
/// Callers with an explicit quota pass it to SharedBudget::new.
pub const MAX_SHARED_BYTES: usize = usize::MAX;
/// Sparse logical address space is distinct from the retained working-set quota.
pub const MAX_SHARED_LENGTH: usize = isize::MAX as usize;
/// Staging for a read whose length has already been shortened to EOF.
pub fn read_buffer(size: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    bytes.resize(size, 0);
    Ok(bytes)
}
/// Physical storage accounting survives descriptor/inode closure and GPU leases.
#[derive(Clone)]
pub struct SharedBudget(Arc<BudgetInner>);
struct BudgetInner {
    limit: AtomicUsize,
    used: AtomicUsize,
}
impl Default for SharedBudget {
    fn default() -> Self {
        Self::new(MAX_SHARED_BYTES)
    }
}
impl SharedBudget {
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(BudgetInner {
            limit: AtomicUsize::new(limit),
            used: AtomicUsize::new(0),
        }))
    }
    pub fn available(&self) -> usize {
        self.0
            .limit
            .load(Ordering::Relaxed)
            .saturating_sub(self.0.used.load(Ordering::Acquire))
    }
    /// Host-managed sessions retain accounting/leases without a separate
    /// shared-storage byte ceiling. No storage or mappings are allocated here.
    pub fn use_host_memory(&self) {
        self.0.limit.store(usize::MAX, Ordering::Relaxed);
    }
    fn reserve(&self, bytes: usize) -> io::Result<()> {
        self.0
            .used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes)
                    .filter(|next| *next <= self.0.limit.load(Ordering::Relaxed))
            })
            .map(|_| ())
            .map_err(|_| io::Error::from(io::ErrorKind::StorageFull))
    }
    fn release(&self, bytes: usize) {
        self.0.used.fetch_sub(bytes, Ordering::AcqRel);
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SharedFileAccess {
    Allocate,
    Write,
    Map,
}
/// Resource accounting follows the original shared inode across native FD
/// transfer. Implementations contain no guest pointers or borrowed task views.
pub trait SharedFileAccounting: core::any::Any + Send + Sync {
    fn as_any(&self) -> &dyn core::any::Any;
    fn reserve(
        &self,
        offset: usize,
        length: usize,
        access: SharedFileAccess,
    ) -> io::Result<Box<dyn SharedFileCharge>>;
    /// Keep the provider's original rollback contract by default. Providers
    /// with uncharged ranges can defer publication without allocating a loan.
    fn admit(
        &self,
        offset: usize,
        length: usize,
        access: SharedFileAccess,
    ) -> io::Result<FileCharge<'_>> {
        self.reserve(offset, length, access)
            .map(FileCharge::Reserved)
    }
    fn truncate(&self, length: usize);
    fn context(&self) -> Option<Arc<dyn SharedFileContext>> {
        None
    }
    fn write_chunk(&self, _offset: usize, length: usize) -> usize {
        length
    }
}
pub trait SharedFileContext: Send + Sync {
    /// Enter only when the native consumer has no explicit task/resource actor.
    /// The returned thread-local guard is never sent to another executor.
    fn enter(&self) -> Box<dyn core::any::Any>;
}
pub trait SharedFileCharge: Send {
    /// New resource state uses the file's existing allocation transaction.
    /// Existing byte operations retain their original concurrent execution.
    fn changed(&self) -> bool;
    /// Commit the completed prefix. Only a real external charge needs to be
    /// retained by a mapping after the transaction ends.
    fn commit(self: Box<Self>, used: usize) -> ChargePin;
}
/// Page charges in byte-offset order. Reserving a sparse range costs time
/// proportional to its overlapping extents, including when quota rejects it.
#[derive(Default)]
pub struct Charges(BTreeMap<usize, usize>);
impl Charges {
    fn extension(&self, range: Range<usize>) -> Option<(Range<usize>, usize)> {
        let first = self.0.range(..=range.start).next_back();
        if first.is_some_and(|(_, &end)| end >= range.end) {
            return None;
        }
        let start = first
            .filter(|(_, &end)| end >= range.start)
            .map_or(range.start, |(&start, _)| start);
        let mut end = range.end;
        let mut covered = 0;
        for (&from, &to) in self.0.range(start..=range.end) {
            covered += to - from;
            end = end.max(to);
        }
        let extra = (end - start) - covered;
        Some((start..end, extra))
    }
    fn insert(&mut self, range: Range<usize>) {
        while let Some((&key, _)) = self.0.range(range.clone()).next() {
            self.0.remove(&key);
        }
        self.0.insert(range.start, range.end);
    }
}

/// One allocation owner per backing object. The original owner keeps the
/// same gate for transactions and resize. A held gate must permit allocation.
pub struct SharedAllocation<L> {
    pub(crate) charged: L,
    allocated: AtomicUsize,
    budget: SharedBudget,
}
impl<L> Drop for SharedAllocation<L> {
    fn drop(&mut self) {
        self.budget.release(*self.allocated.get_mut());
    }
}

pub type ChargePin = Option<Arc<dyn Send + Sync>>;
/// An uncovered, uncharged extent has no resource to refund. The allocation
/// gate still protects its publication, including short writes.
pub trait RangeCommit: Sync {
    fn publish(&self, offset: usize, used: usize);
}
pub enum FileCharge<'a> {
    Existing,
    Uncharged(&'a dyn RangeCommit),
    Reserved(Box<dyn SharedFileCharge>),
}
impl FileCharge<'_> {
    fn changed(&self) -> bool {
        match self {
            Self::Existing => false,
            Self::Uncharged(_) => true,
            Self::Reserved(loan) => loan.changed(),
        }
    }
    fn commit(self, offset: usize, used: usize) -> ChargePin {
        match self {
            Self::Existing => None,
            Self::Uncharged(owner) => {
                if used != 0 {
                    owner.publish(offset, used);
                }
                None
            }
            Self::Reserved(loan) => loan.commit(used),
        }
    }
}
pub type Admission<'a, G> = (G, Option<FileCharge<'a>>);
impl<L: From<Charges>> SharedAllocation<L> {
    pub fn new(budget: SharedBudget) -> Self {
        Self {
            charged: Charges::default().into(),
            allocated: AtomicUsize::new(0),
            budget,
        }
    }
    pub fn allocated(&self) -> usize {
        self.allocated.load(Ordering::Acquire)
    }

    /// Call admit with this inode's gate. Already covered byte ranges can
    /// proceed without the gate unless the file's accounting itself changes.
    pub fn with_charge<'a, T, G: DerefMut<Target = Charges> + 'a>(
        &'a self,
        offset: usize,
        length: usize,
        page: impl FnOnce() -> usize,
        admit: impl FnOnce(&'a L) -> io::Result<Admission<'a, G>>,
        used: impl FnOnce(&T) -> usize,
        operation: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<(T, ChargePin)> {
        let end = offset
            .checked_add(length)
            .filter(|n| *n <= MAX_SHARED_LENGTH + 1)
            .ok_or(io::ErrorKind::InvalidInput)?;
        if length == 0 {
            return operation().map(|value| (value, None));
        }
        let page = page();
        if !page.is_power_of_two() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // The checked end and maximum power-of-two page are each at
        // most isize::MAX + 1, so rounding cannot overflow usize.
        let mask = page - 1;
        let range = (offset & !mask)..((end + mask) & !mask);
        let (mut charges, accounting) = admit(&self.charged)?;
        let Some((extent, extra)) = charges.extension(range) else {
            if accounting.as_ref().is_none_or(|charge| !charge.changed()) {
                drop(charges);
            }
            return operation().map(|value| {
                let count = used(&value);
                (
                    value,
                    accounting.and_then(|charge| charge.commit(offset, count)),
                )
            });
        };
        self.budget.reserve(extra)?;
        match operation() {
            Ok(value) => {
                let count = used(&value);
                // The provider may complete only a prefix. Never account a
                // hole or splice two extents across an unwritten suffix.
                let committed = if count == length {
                    Some((extent, extra))
                } else if count == 0 {
                    None
                } else {
                    assert!(count < length);
                    charges.extension((offset & !mask)..((offset + count + mask) & !mask))
                };
                let bytes = if let Some((extent, bytes)) = committed {
                    charges.insert(extent);
                    self.allocated.fetch_add(bytes, Ordering::Release);
                    bytes
                } else {
                    0
                };
                if bytes != extra {
                    self.budget.release(extra - bytes);
                }
                Ok((
                    value,
                    accounting.and_then(|charge| charge.commit(offset, count)),
                ))
            }
            Err(error) => {
                self.budget.release(extra);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
#[path = "allocation_tests.rs"]
mod tests;
