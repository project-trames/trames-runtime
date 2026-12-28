// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded first-touch admission. The lead fault is evidence of locality,
//! never authority over an adjacent mapping or an existing physical owner.
use super::*;
use crate::fastmem::{Installation, RunStorage};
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
    // Losing a delta journal is not evidence that this interval changed.
    // Compare the exact owner in the live root without materializing a page.
    pub(crate) fn retains_fastmem_block(&self, base: u64, block: &FastmemBlock) -> bool {
        self.inspect_fastmem_range(base, block.byte_len(), |offset, len, run| {
            offset == 0 && len == block.byte_len() && block.owns(run)
        })
        .unwrap_or(false)
    }

    // Only a single, intact, private RW extent can satisfy an operand.
    // Inspection can retry. Take an owner here and access bytes only
    // after leaving the catalog and pinning the grant.
    pub(crate) fn inspect_fastmem_range<T>(
        &self,
        address: u64,
        len: usize,
        inspect: impl Fn(usize, usize, &Arc<RunStorage>) -> T,
    ) -> Option<T> {
        let range = self.lookup(address)?;
        let store = &range.template.store;
        if range.end - address < len as u64
            || range.template.page.permissions != Permissions::RW
            || range.template.page.backing.is_some()
            || !store.coarse
            || !store.account.block_allowed()
        {
            return None;
        }
        let shard = store.shards.get(store.stripe(address))?;
        shard.inspect(|s| {
            let (base, r) = s.covering(address)?;
            let RangeStorage::Fastmem(run) = &r.storage else {
                return None;
            };
            let offset = (address - base) as usize;
            if r.offset != 0 || len > r.len - offset || r.cow_epoch != store.account.cow_epoch() {
                return None;
            }
            Some(inspect(offset, r.len, run))
        })
    }

    pub(crate) fn fastmem_block(
        &self,
        fault: u64,
        request: Span<u64>,
        allocator: &mut FastmemAllocator,
        install: impl FnOnce(u64, &Arc<RunStorage>) -> Installation,
    ) -> Option<(u64, FastmemBlock)> {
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
        if !shard.edit(|s| {
            if !s.vacant(base, len) {
                return false;
            }
            s.ranges.insert(base, candidate.clone());
            true
        }) {
            return None;
        }
        match install(base, &run) {
            Installation::Granted(handle) => Some((base, handle)),
            Installation::Retained => None,
            Installation::Refused => {
                // No callback under the shard lock. If a racing page won
                // publication its ticket has split and must stay intact.
                drop(shard.edit(|s| {
                    let r = s.ranges.get(&base)?;
                    (r.len == len && r.charge.same(&candidate.charge))
                        .then(|| s.ranges.remove(&base))
                        .flatten()
                }));
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refused_projection_refunds_only_an_intact_ticket() {
        if crate::host_mapping_granule() != PAGE_SIZE as usize {
            return;
        }
        let at = HARDWARE_MAPPING_CHUNK_SIZE;
        let mut memory = Memory::new(64 * PAGE_SIZE as usize);
        memory.set_total_limit(12 * PAGE_SIZE as usize).unwrap();
        memory.map(at, 64 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut registry = crate::parallel::Registry::default();
        registry.use_fastmem();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        let mut allocator = FastmemAllocator::default();
        let base = at + 2 * PAGE_SIZE;
        for split in [false, true] {
            view.with_mapping_read(|view| {
                let index = view.mm().mappings.load().unwrap();
                let range = index.lookup(at).unwrap();
                let store = &range.template.store;
                assert_eq!(store.account.available(), 12 * PAGE_SIZE as usize);
                let mut called = false;
                assert!(index
                    .fastmem_block(
                        base,
                        base..base + 16 * PAGE_SIZE,
                        &mut allocator,
                        |start, _| {
                            called = true;
                            assert_eq!(start, base);
                            assert_eq!(store.account.available(), 0);
                            if split {
                                assert!(store.get(base + PAGE_SIZE).charge().resident());
                            }
                            Installation::Refused
                        }
                    )
                    .is_none());
                assert!(called);
                assert_eq!(store.native_contains(base), split);
                assert_eq!(
                    store.account.available(),
                    if split { 0 } else { 12 * PAGE_SIZE as usize }
                );
            });
        }
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(memory.resident_bytes(), 12 * PAGE_SIZE as usize);
        memory.unmap(at, 64 * PAGE_SIZE).unwrap();
        assert_eq!(memory.resident_bytes(), 0);
    }
}
