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
    pub(crate) fn unbounded(&self) -> bool {
        self.0.limit.load(Ordering::Relaxed) == MAX_SHARED_BYTES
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
    pub(crate) fn release(&self, bytes: usize) {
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
    /// A completed KEEP_SIZE punch. The supplied byte interval can extend
    /// past EOF into an unwritten reservation.
    fn punch(&self, _start: usize, _end: usize) {}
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
    /// Transfer individual physical loans for a successful resident fault.
    /// Ordinary mappings keep one range loan until the whole mapping retires.
    #[cfg(not(feature = "hosted"))]
    fn pin_frames(&mut self, _first: u64, _frames: &[crate::ResidentFrame]) {}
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
    /// Distinct host pages already backing some byte in the rounded span.
    /// Two disjoint Linux allocations may share the same native page.
    #[cfg(feature = "hosted")]
    fn physical_coverage(&self, range: Range<usize>, unit: usize) -> (usize, usize) {
        if range.is_empty() {
            return (0, 0);
        }
        let mask = unit - 1;
        let start = range.start & !mask;
        // usize::MAX is the open-ended truncation sentinel. Valid file
        // offsets are bounded by MAX_SHARED_LENGTH, so saturation is safe.
        let end = range.end.saturating_add(mask) & !mask;
        let scan = self
            .0
            .range(..=start)
            .next_back()
            .map_or(start, |(&at, _)| at);
        let mut cursor = start;
        let mut covered = 0;
        for (&a, &b) in self.0.range(scan..end) {
            let lo = (a & !mask).max(cursor);
            let hi = b.next_multiple_of(unit).min(end);
            if lo < hi {
                covered += hi - lo;
                cursor = hi;
            }
        }
        (end - start, covered)
    }

    fn remove(&mut self, range: Range<usize>) -> usize {
        if range.is_empty() {
            return 0;
        }
        let mut freed = 0;
        while let Some((&lo, &hi)) = self.0.range(..range.end).next_back() {
            if hi <= range.start {
                break;
            }
            self.0.remove(&lo);
            if hi > range.end {
                self.0.insert(range.end, hi);
            }
            if lo < range.start {
                self.0.insert(lo, range.start);
            }
            freed += hi.min(range.end) - lo.max(range.start);
        }
        freed
    }
    fn insert(&mut self, range: Range<usize>) {
        while let Some((&key, _)) = self.0.range(range.clone()).next() {
            self.0.remove(&key);
        }
        self.0.insert(range.start, range.end);
    }
}

// Only needed when a native page is larger than a Linux file page.
#[cfg(feature = "hosted")]
struct NativePages {
    unit: usize,
    held: AtomicUsize,
}

/// One allocation owner per backing object. The original owner keeps the
/// same gate for transactions and resize. A held gate must permit allocation.
pub struct SharedAllocation<L> {
    pub(crate) charged: L,
    allocated: AtomicUsize,
    #[cfg(feature = "hosted")]
    native: Option<NativePages>,
    // A physical resident run holds its own share of the budget. The file
    // still reports those offsets in st_blocks until punch or truncate.
    #[cfg(not(feature = "hosted"))]
    materialized: AtomicUsize,
    budget: SharedBudget,
}
impl<L> Drop for SharedAllocation<L> {
    fn drop(&mut self) {
        let left = *self.allocated.get_mut();
        #[cfg(feature = "hosted")]
        let left = self
            .native
            .as_mut()
            .map_or(left, |pages| *pages.held.get_mut());
        #[cfg(not(feature = "hosted"))]
        let left = left - *self.materialized.get_mut();
        self.budget.release(left);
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
            #[cfg(feature = "hosted")]
            native: None,
            #[cfg(not(feature = "hosted"))]
            materialized: AtomicUsize::new(0),
            budget,
        }
    }
    #[cfg(feature = "hosted")]
    pub(crate) fn native(budget: SharedBudget, unit: usize) -> Self {
        let mut allocation = Self::new(budget);
        if unit > 4096 {
            allocation.native = Some(NativePages {
                unit,
                held: AtomicUsize::new(0),
            });
        }
        allocation
    }

    pub(crate) fn can_prefault(&self) -> bool {
        self.budget.unbounded()
    }
    pub fn allocated(&self) -> usize {
        self.allocated.load(Ordering::Acquire)
    }

    // A detached resident frame assumes its budget until the last physical
    // reference, independently of st_blocks and any new generation at this VA.
    pub(crate) fn discard(&self, charges: &mut Charges, range: Range<usize>, retained: usize) {
        #[cfg(feature = "hosted")]
        if let Some(host) = &self.native {
            let before = charges.physical_coverage(range.clone(), host.unit).1;
            let freed = charges.remove(range.clone());
            if freed != 0 {
                self.allocated.fetch_sub(freed, Ordering::Release);
                let returned = before - charges.physical_coverage(range, host.unit).1;
                host.held.fetch_sub(returned, Ordering::Relaxed);
                self.budget.release(returned);
            }
            return;
        }
        let freed = charges.remove(range);
        if freed != 0 {
            self.allocated.fetch_sub(freed, Ordering::Release);
            #[cfg(not(feature = "hosted"))]
            self.materialized.fetch_sub(retained, Ordering::Relaxed);
            self.budget.release(freed - retained);
        }
        debug_assert!(retained <= freed);
    }
    #[cfg(not(feature = "hosted"))]
    pub(crate) fn lease_frames(&self, bytes: usize) {
        self.materialized.fetch_add(bytes, Ordering::Relaxed);
    }
    #[cfg(not(feature = "hosted"))]
    pub(crate) fn frame_budget(&self) -> SharedBudget {
        self.budget.clone()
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
        self.charged_operation(
            offset,
            length,
            page,
            admit,
            |value, _| used(value),
            |gate| {
                drop(gate);
                operation()
            },
        )
    }

    pub(crate) fn charged_operation<'a, T, G: DerefMut<Target = Charges> + 'a>(
        &'a self,
        offset: usize,
        length: usize,
        page: impl FnOnce() -> usize,
        admit: impl FnOnce(&'a L) -> io::Result<Admission<'a, G>>,
        used: impl FnOnce(&T, &mut Option<FileCharge<'a>>) -> usize,
        operation: impl FnOnce(Option<G>) -> io::Result<T>,
    ) -> io::Result<(T, ChargePin)> {
        let end = offset
            .checked_add(length)
            .filter(|n| *n <= MAX_SHARED_LENGTH + 1)
            .ok_or(io::ErrorKind::InvalidInput)?;
        if length == 0 {
            return operation(None).map(|value| (value, None));
        }
        let page = page();
        if !page.is_power_of_two() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // The checked end and maximum power-of-two page are each at
        // most isize::MAX + 1, so rounding cannot overflow usize.
        let mask = page - 1;
        let range = (offset & !mask)..((end + mask) & !mask);
        let (mut charges, mut accounting) = admit(&self.charged)?;
        let Some((extent, extra)) = charges.extension(range) else {
            // Even a prepaid page may have no frame yet. Hand the provider
            // the gate until it pins the current generation, never across
            // ordinary reads or writes to an existing frame.
            let mut held = Some(charges);
            let handoff = if accounting.as_ref().is_none_or(|charge| !charge.changed()) {
                held.take()
            } else {
                None
            };
            return operation(handoff).map(|value| {
                let count = used(&value, &mut accounting);
                (
                    value,
                    accounting.and_then(|charge| charge.commit(offset, count)),
                )
            });
        };
        #[cfg(feature = "hosted")]
        let physical = |charges: &Charges, extent: &Range<usize>, bytes: usize| {
            self.native.as_ref().map_or(bytes, |host| {
                let (span, used) = charges.physical_coverage(extent.clone(), host.unit);
                span - used
            })
        };
        #[cfg(feature = "hosted")]
        let reserve = physical(&charges, &extent, extra);
        #[cfg(not(feature = "hosted"))]
        let reserve = extra;
        self.budget.reserve(reserve)?;
        match operation(None) {
            Ok(value) => {
                let count = used(&value, &mut accounting);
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
                let bytes = if let Some((extent, logical)) = committed {
                    let held = logical;
                    #[cfg(feature = "hosted")]
                    let held = if let Some(host) = &self.native {
                        let charged = if count == length {
                            reserve
                        } else {
                            physical(&charges, &extent, logical)
                        };
                        host.held.fetch_add(charged, Ordering::Relaxed);
                        charged
                    } else {
                        held
                    };
                    charges.insert(extent);
                    self.allocated.fetch_add(logical, Ordering::Release);
                    held
                } else {
                    0
                };
                if bytes != reserve {
                    self.budget.release(reserve - bytes);
                }
                Ok((
                    value,
                    accounting.and_then(|charge| charge.commit(offset, count)),
                ))
            }
            Err(error) => {
                self.budget.release(reserve);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
#[path = "allocation_tests.rs"]
mod tests;
