// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded first-write admission. The lead fault is evidence of locality,
//! never authority over an adjacent mapping or an existing physical owner.
use super::*;
use crate::fastmem::RunStorage;
use core::ops::Range as Span;

impl Shard {
    fn vacant(&self, base: u64, len: usize) -> bool {
        !self.occupied(base, len) && !self.overlaps(base, len) && !self.preparing(base, len)
    }

    fn vacant_prefix(&self, mut span: Span<u64>, reverse: bool) -> Span<u64> {
        if reverse {
            if let Some((&at, _)) = self.pages.range(span.clone()).next_back() {
                span.start = at + PAGE_SIZE;
            }
            if let Some((&at, r)) = self.ranges.range(..span.end).next_back() {
                span.start = span.start.max(at + r.len as u64);
            }
            if let Some((_, &end)) = self.preparing.range(..span.end).next_back() {
                span.start = span.start.max(end);
            }
        } else {
            if self.covering(span.start).is_some() || self.preparing(span.start, PAGE_SIZE as usize)
            {
                return span.start..span.start;
            }
            if let Some((&at, _)) = self.pages.range(span.clone()).next() {
                span.end = at;
            }
            if let Some((&at, _)) = self.ranges.range(span.clone()).next() {
                span.end = at;
            }
            if let Some((&at, _)) = self.preparing.range(span.clone()).next() {
                span.end = at;
            }
        }
        span
    }
}

impl Mappings {
    pub(crate) fn fastmem_block(
        &self,
        fault: u64,
        request: Span<u64>,
        allocator: &mut FastmemAllocator,
    ) -> Option<(u64, Arc<RunStorage>)> {
        let (start, range) = {
            let roots = self.read();
            let (start, range) = covering(&roots.ranges, fault)?;
            (start, range.clone())
        };
        let store = &range.template.store;
        if range.template.page.permissions != Permissions::RW
            || range.template.page.backing.is_some()
            || !store.coarse
            || !store.account.block_allowed()
        {
            return None;
        }
        let window = fault & !(HARDWARE_MAPPING_CHUNK_SIZE - 1);
        let capacity = store.account.available() as u64 & !(PAGE_SIZE - 1);
        let reverse = request.start != fault;
        let mut span = if reverse {
            // Both leading faults must belong to this same VMA.
            if range.end - request.end < 2 * PAGE_SIZE {
                return None;
            }
            request
                .start
                .max(start)
                .max(window)
                .max(request.end.saturating_sub(capacity))..request.end
        } else {
            if fault - start < 2 * PAGE_SIZE {
                return None;
            }
            fault
                ..request
                    .end
                    .min(range.end)
                    .min(window + HARDWARE_MAPPING_CHUNK_SIZE)
                    .min(fault.saturating_add(capacity))
        };
        let shard = store.shard(fault);
        span = shard.inspect(|s| s.vacant_prefix(span.clone(), reverse));
        let len = span.end.checked_sub(span.start)? as usize;
        if len < 2 * PAGE_SIZE as usize {
            return None;
        }
        let base = span.start;
        let ticket = residency::BlockTicket::reserve(&store.account, len)?;
        let run = RunStorage::new(allocator, base, len)?;
        let candidate = NativeRange {
            storage: RangeStorage::Fastmem(run.clone()),
            charge: RangeCharge::Paid(ticket),
            cow_epoch: store.account.cow_epoch(),
            offset: 0,
            len,
        };
        // A competing ordinary fault may have won while preparing. Neither
        // a failed reservation nor a losing candidate publishes any mapping.
        shard
            .edit(|s| {
                if !s.vacant(base, len) {
                    return false;
                }
                s.ranges.insert(base, candidate.clone());
                true
            })
            .then_some((base, run))
    }
}
