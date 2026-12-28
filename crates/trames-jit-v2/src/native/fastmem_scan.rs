// SPDX-License-Identifier: GPL-3.0-or-later
//! Sequential data misses on demand-zero anonymous memory. The hint never
//! grants access. The original mm rechecks the VMA, ownership and budget.
use super::*;
use trames_memory::{FastmemBlock, FastmemWrite};

const REGION: u64 = 1 << REGION_BITS;
const SHORT: u64 = 16 * PAGE_SIZE;
const LONG: u64 = 64 * PAGE_SIZE;

#[derive(Clone)]
pub(super) struct Sequence {
    span: Range<u64>,
    reverse: Option<bool>,
    // Repeated short, separated bursts would otherwise pay for the
    // entire first run at each gap. Require one more miss in that case.
    confirm: bool,
}

impl Sequence {
    fn step(&self, page: u64) -> Option<bool> {
        let reverse = page + PAGE_SIZE == self.span.start;
        if (!reverse && page != self.span.end) || self.reverse.is_some_and(|old| old != reverse) {
            return None;
        }
        Some(reverse)
    }
}

impl Arena {
    // At a stripe boundary the next region has a different installer.
    // Read only a hint, never hold both shards or wait for the other one.
    pub(super) fn scan_frontier(&self, address: u64, write: bool) -> Option<Sequence> {
        if address >= 1 << ARENA_BITS {
            return None;
        }
        let page = address & !(PAGE_SIZE - 1);
        let (adjacent, reverse) = match page % REGION {
            0 if page > 0 => (page - PAGE_SIZE, false),
            offset if offset == REGION - PAGE_SIZE => (page + PAGE_SIZE, true),
            _ => return None,
        };
        let shard = self.shards[index(adjacent)].try_lock().ok()?;
        let last = shard.scan[write as usize].as_ref()?;
        // A sparse stream need not finish on the very last page of its
        // region. Carry only the extra confirmation across a nearby gap.
        // This can delay a grant but can never extend one across the gap.
        if last.confirm && last.reverse == Some(reverse) {
            let gap = if reverse {
                last.span.start.checked_sub(page + PAGE_SIZE)
            } else {
                page.checked_sub(last.span.end)
            };
            if gap.is_some_and(|n| (PAGE_SIZE..=LONG).contains(&n)) {
                return Some(last.clone());
            }
        }
        if last.step(page) != Some(reverse)
            || last.span.end - last.span.start < LONG
            || !shard.block_at(adjacent)?.1.active()
        {
            return None;
        }
        Some(last.clone())
    }
}

impl Shard {
    pub(super) fn write_grant(&self, address: u64, mask: u64) -> Option<(usize, FastmemWrite<'_>)> {
        if let Some(binding) = self.resident.get(&(address & !mask)) {
            return binding.write.then_some((
                (address & mask) as usize,
                FastmemWrite::Page(&binding.mapping),
            ));
        }
        let (start, block) = self.block_at(address)?;
        Some(((address - start) as usize, FastmemWrite::Block(block)))
    }

    pub(super) fn block_at(&self, address: u64) -> Option<(u64, &FastmemBlock)> {
        let (&start, block) = self.blocks.range(..=address).next_back()?;
        (address - start < block.byte_len() as u64).then_some((start, block))
    }

    pub(super) fn reconcile_blocks(&mut self, view: &View, ranges: Option<&[Range<u64>]>) {
        self.scan = Default::default();
        let Some(ranges) = ranges else {
            self.blocks
                .retain(|&at, block| view.retains_fastmem_block(at, block));
            return;
        };
        for range in ranges {
            let start = self.block_at(range.start).map_or(range.start, |(at, _)| at);
            let mut from = start;
            while let Some((&at, block)) = self.blocks.range(from..range.end).next() {
                from = at + block.byte_len() as u64;
                if !view.retains_fastmem_block(at, block) {
                    self.blocks.remove(&at);
                }
                if from >= range.end {
                    break;
                }
            }
        }
    }

    pub(super) fn project_fault(
        &mut self,
        view: &View,
        base: usize,
        address: u64,
        write: bool,
        previous: Option<Sequence>,
    ) -> bool {
        let page = address & !(PAGE_SIZE - 1);
        if page >= 1 << ARENA_BITS || trames_memory::host_mapping_granule() != PAGE_SIZE as usize {
            return self.project_resident(view, base, address, write);
        }
        if let Some((at, block)) = self.block_at(page) {
            if block.active() {
                return true;
            }
            self.blocks.remove(&at);
        }
        if self.resident.contains_key(&page) {
            return self.project_resident(view, base, address, write);
        }
        // Track the two sides of a copy independently. Reusing a grant
        // cannot train either stream. A read must first receive the mm's
        // private, paid write-ready grant through ordinary read admission.
        let mut next = Sequence {
            span: page..page + PAGE_SIZE,
            reverse: None,
            confirm: false,
        };
        let crossing = previous.is_some();
        if let Some(last) = previous.or(self.scan[write as usize].take()) {
            let covered = last.span.end - last.span.start;
            if let Some(reverse) = last.step(page) {
                // Pairs are common in sparse allocations. A third actual
                // miss starts a run unless the previous one hit a gap.
                let threshold = if last.confirm { 3 } else { 2 } * PAGE_SIZE;
                if covered < threshold {
                    next.span = page.min(last.span.start)..next.span.end.max(last.span.end);
                    next.reverse = Some(reverse);
                    next.confirm = last.confirm;
                } else if self.project_scan(view, base, page, reverse, last, write) {
                    return true;
                }
            } else if crossing || page / REGION == last.span.start / REGION {
                next.confirm = last.confirm || covered == SHORT + 2 * PAGE_SIZE;
            }
        }
        let ok = self.project_resident(view, base, address, write);
        if ok && (write || self.resident.get(&page).is_some_and(|r| r.write)) {
            self.scan[write as usize] = Some(next);
        }
        ok
    }

    fn project_scan(
        &mut self,
        view: &View,
        base: usize,
        page: u64,
        reverse: bool,
        last: Sequence,
        write: bool,
    ) -> bool {
        let region = page & !(REGION - 1);
        let covered = last.span.end - last.span.start;
        let len = if covered >= LONG && (page == region || page + PAGE_SIZE == region + REGION) {
            REGION
        } else if covered >= SHORT {
            LONG
        } else {
            SHORT
        };
        let mut request = if reverse {
            (page + PAGE_SIZE).saturating_sub(len).max(region)..page + PAGE_SIZE
        } else {
            page..(page + len).min(region + REGION)
        };
        // Truncate at any existing target, including a revoked handle that
        // has not yet been pruned. The mm independently checks its own index.
        if reverse {
            if let Some((&at, _)) = self.resident.range(request.clone()).next_back() {
                request.start = at + PAGE_SIZE;
            }
            if let Some((&at, block)) = self.blocks.range(..page).next_back() {
                request.start = request.start.max(at + block.byte_len() as u64);
            }
        } else {
            if let Some((&at, _)) = self.resident.range(request.clone()).next() {
                request.end = at;
            }
            if let Some((&at, _)) = self.blocks.range(request.clone()).next() {
                request.end = at;
            }
        }
        if request.end - request.start < 2 * PAGE_SIZE {
            return false;
        }
        // SAFETY: one region, one installer under the mapping read gate.
        // No resident target overlaps; the shard drops all grants before
        // the reservation is recycled.
        let Some((start, block)) =
            (unsafe { view.admit_fastmem_block(page, request, base, &mut self.allocator) })
        else {
            return false;
        };
        self.scan[write as usize] = Some(Sequence {
            span: start.min(last.span.start)..(start + block.byte_len() as u64).max(last.span.end),
            reverse: Some(reverse),
            confirm: false,
        });
        self.blocks.insert(start, block);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{parallel::Registry, Memory, Permissions};

    const P: u64 = PAGE_SIZE;
    const B: u64 = 2 << REGION_BITS;

    fn view(memory: &mut Memory, registry: &mut Registry, arena: &Arena) -> View {
        let mut view = memory.parallel_view(registry).unwrap();
        view.enable_fastmem();
        arena.sync(&mut view);
        view
    }

    fn fixture(pages: u64, capacity: u64) -> (Memory, Registry, Arena) {
        let mut memory = Memory::new((capacity * P) as usize);
        memory.map(B, pages * P, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        registry.use_fastmem();
        (memory, registry, Arena::new().unwrap())
    }

    fn grants(arena: &Arena) -> Vec<(u64, u64)> {
        arena.shards[index(B)]
            .lock()
            .unwrap()
            .blocks
            .iter()
            .filter(|(_, block)| block.active())
            .map(|(&at, block)| ((at - B) / P, block.byte_len() as u64 / P))
            .collect()
    }

    fn supports_scan() -> bool {
        trames_memory::host_mapping_granule() == P as usize
    }

    #[test]
    fn lost_mapping_history_rechecks_ownership_before_retiring_a_live_grant() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(120, 1024);
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 2, 18] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        let address = B + 27 * P;
        let pointer = (arena.base().unwrap() + address as usize) as *mut u8;
        // SAFETY: the original paid grant is still active.
        unsafe { pointer.write_volatile(48) };
        v.with_mapping_read(|view| {
            let mut shard = arena.shards[index(B)].lock().unwrap();
            shard.reconcile_blocks(view, None);
            let changed = address..address + P;
            shard.reconcile_blocks(view, Some(std::slice::from_ref(&changed)));
        });
        assert_eq!(grants(&arena), [(2, 16), (18, 64)]);
        drop(v);
        memory.publish_joined().unwrap();
        memory.protect(address, P, Permissions::R).unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        assert_eq!(grants(&arena), [(2, 16)]);
        assert!(!arena.project(&mut v, address, true));
        assert_eq!(v.read_array::<1>(address).unwrap(), [48]);
    }

    #[test]
    fn short_repeated_bursts_wait_for_a_fourth_write_then_resume_scanning() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(256, 256);
        let mut v = view(&mut memory, &mut registry, &arena);
        for start in [0, 32, 64, 96, 128] {
            for i in start..start + 3 {
                assert!(arena.project(&mut v, B + i * P, true));
            }
        }
        assert_eq!(grants(&arena), [(2, 16)]);
        for i in [131, 147] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        assert_eq!(grants(&arena), [(2, 16), (131, 16), (147, 64)]);
    }

    #[test]
    fn nearby_sparse_bursts_do_not_retrain_at_every_stripe() {
        if !supports_scan() {
            return;
        }
        const COUNT: u64 = REGION / P;
        for reverse in [false, true] {
            let (mut memory, mut registry, arena) = fixture(3 * COUNT, 3 * COUNT);
            let mut v = view(&mut memory, &mut registry, &arena);
            let page = |n| B + (if reverse { 3 * COUNT - 1 - n } else { n }) * P;
            for start in (0..3 * COUNT).step_by(32) {
                for i in start..start + 3 {
                    assert!(arena.project(&mut v, page(i), true));
                }
            }
            drop(v);
            memory.publish_joined().unwrap();
            // 48 triples plus the unused 15 neighbors on the first grant.
            assert_eq!(memory.resident_bytes(), (159 * P) as usize);
        }
    }

    #[test]
    fn checked_cpu_operands_keep_grants_until_a_stable_owner_is_required() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(128, 128);
        memory.protect(B + 82 * P, P, Permissions::R).unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 2, 18] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        for i in [7, 37] {
            let address = B + i * P;
            let tagged = 0xa500_0000_0000_0000 | address;
            v.write_array(tagged, 89u64.to_le_bytes()).unwrap();
            assert_eq!(v.read_array::<8>(address).unwrap(), 89u64.to_le_bytes());
            v.check(tagged - 17, 64, Access::Write).unwrap();
            v.write(tagged - 17, &[52; 64]).unwrap();
            let mut data = [0; 64];
            v.read(address - 17, &mut data).unwrap();
            assert_eq!(data, [52; 64]);
            // SAFETY: both canonical grants are still active here.
            assert_eq!(grants(&arena), [(2, 16), (18, 64)]);
            let pointer = (arena.base().unwrap() + address as usize) as *mut u8;
            unsafe { pointer.write_volatile(31) };
            assert_eq!(v.read_array::<1>(tagged).unwrap(), [31]);
        }
        let edge = B + 82 * P - 4;
        v.write_array(edge, [81; 4]).unwrap();
        assert!(v.write_array(edge, [47; 8]).is_err());
        assert_eq!(v.read_array::<4>(edge).unwrap(), [81; 4]);
        assert!(v.check(B + 5 * P, 1, Access::Execute).is_err());
    }

    #[test]
    fn split_stores_pin_mixed_grants_and_preserve_both_sides_on_denial() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(128, 128);
        memory.protect(B + 82 * P, P, Permissions::R).unwrap();
        memory.write_array(B + 64 * P, [47]).unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 2, 18, 64] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        let ptr = (arena.base().unwrap() + B as usize) as *mut u8;
        for i in [2, 18, 64] {
            let at = i * P - 8;
            assert!(arena.write_split(&mut v, B + at, &[i as u8; 16]));
            // SAFETY: no concurrent access, both grants are active.
            assert_eq!(
                unsafe { ptr.add(at as usize).cast::<[u8; 16]>().read() },
                [i as u8; 16]
            );
        }
        assert_eq!(grants(&arena), [(2, 16), (18, 46)]);
        let (owner, _) = v.retained_hardware_page(B + 64 * P).unwrap();
        owner.begin_host_access();
        assert!(!arena.write_split(&mut v, B + 64 * P - 8, &[72; 16]));
        owner.end_host_access();
        assert_eq!(
            unsafe { ptr.add((64 * P - 8) as usize).read_volatile() },
            64
        );
        for i in [65, 66, 67] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        assert!(!arena.write_split(&mut v, B + 82 * P - 8, &[42; 16]));
        assert_eq!(v.read_array::<16>(B + 82 * P - 8).unwrap(), [0; 16]);
    }

    #[test]
    fn checked_stores_train_the_frontier_without_materializing_active_blocks() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(1024, 1024);
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in 1..1024 {
            assert!(arena.write_split(&mut v, B + i * P - 8, &[i as u8; 16]));
        }
        let at = B + REGION;
        let shard = arena.shards[index(at)].lock().unwrap();
        assert!(shard.resident.is_empty());
        assert_eq!(shard.blocks.len(), 1);
        assert_eq!(shard.block_at(at).unwrap().1.byte_len() as u64, REGION);
        drop(shard);
        for i in [1, 2, 18, 82, 511, 512, 513, 981, 1023] {
            assert_eq!(v.read_array::<16>(B + i * P - 8).unwrap(), [i as u8; 16]);
        }
        drop(v);
        memory.publish_joined().unwrap();
        assert_eq!(memory.resident_bytes(), 1024 * P as usize);
    }

    #[test]
    fn sustained_frontiers_cross_regions_in_both_directions_and_stop_at_existing_pages() {
        if !supports_scan() {
            return;
        }
        const COUNT: u64 = REGION / P;
        for reverse in [false, true] {
            let (mut memory, mut registry, arena) = fixture(COUNT * 3, COUNT * 4);
            let page = |n| B + (if reverse { 3 * COUNT - 1 - n } else { n }) * P;
            let old = page(2 * COUNT + 111);
            memory.write_array(old, [91]).unwrap();
            let mut v = view(&mut memory, &mut registry, &arena);
            for i in [
                0,
                1,
                2,
                18,
                82,
                146,
                210,
                274,
                338,
                402,
                466,
                COUNT,
                COUNT * 2,
            ] {
                assert!(arena.project(&mut v, page(i), true));
            }
            for (i, count) in [(COUNT, COUNT), (COUNT * 2, 111)] {
                let shard = arena.shards[index(page(i))].lock().unwrap();
                let (start, block) = shard.block_at(page(i)).unwrap();
                assert_eq!(start, page(i).min(page(i + count - 1)));
                assert_eq!(block.byte_len() as u64, count * P);
                assert!(block.active());
            }
            let address = page(COUNT + 347);
            // SAFETY: this is inside the full second grant, in both directions.
            unsafe { ((arena.base().unwrap() + address as usize) as *mut u8).write_volatile(74) };
            assert_eq!(v.read_array::<1>(address).unwrap(), [74]);
            assert_eq!(v.read_array::<1>(old).unwrap(), [91]);
            drop(v);
            memory.publish_joined().unwrap();
            assert_eq!(memory.resident_bytes(), ((COUNT * 2 + 112) * P) as usize);
            memory.unmap(B, 3 * REGION).unwrap();
            assert_eq!(memory.resident_bytes(), 0);
        }
    }

    #[test]
    fn crossing_a_region_never_grants_a_different_vma() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(512, 2048);
        memory.map(B + REGION, REGION, Permissions::RW).unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        assert!(!arena.project(&mut v, u64::MAX, true));
        for i in [430, 431, 432, 448] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        let edge = B + REGION;
        assert!(arena.scan_frontier(edge, true).is_some());
        assert!(arena.project(&mut v, edge, true));
        assert!(arena.shards[index(edge)].lock().unwrap().blocks.is_empty());
    }

    #[test]
    fn first_writes_grow_only_at_the_frontier_and_borrow_transfers_one_page() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(160, 1024);
        let mut v = view(&mut memory, &mut registry, &arena);
        assert!(arena.project(&mut v, B + 31, true));
        assert!(grants(&arena).is_empty());
        assert!(arena.project(&mut v, B + P + 27, true));
        assert!(grants(&arena).is_empty());
        assert!(arena.project(&mut v, B + 2 * P + 13, true));
        assert_eq!(grants(&arena), [(2, 16)]);
        assert!(arena.project(&mut v, B + 18 * P, true));
        assert_eq!(grants(&arena), [(2, 16), (18, 64)]);
        assert_eq!(arena.shards[index(B)].lock().unwrap().resident.len(), 2);
        let address = B + 72 * P;
        let guest = (arena.base().unwrap() + address as usize) as *mut u8;
        // SAFETY: the second RW grant covers all these bytes, without a
        // separate call to project the intervening 4 KiB pages.
        unsafe { guest.write_volatile(53) };
        assert!(arena.write_split(&mut v, address - 3, &[5; 8]));
        assert_eq!(grants(&arena).len(), 2);
        assert_eq!(v.read_array::<8>(address - 3).unwrap(), [5; 8]);
        assert_eq!(grants(&arena), [(2, 16), (18, 64)]);
        assert!(v.retained_hardware_page(address).is_none());
        assert_eq!(
            v.cpu_read_chunk(address, 1, |bytes| bytes[0]).unwrap(),
            (5, true)
        );
        let (owner, _) = v.retained_hardware_page(address).unwrap();
        assert_eq!(grants(&arena), [(2, 16)]);
        assert!(arena.project(&mut v, address, true));
        owner.begin_host_access();
        assert!(!arena.project(&mut v, address, true));
        let wait = arena.wait_for_access(&mut v, address).unwrap();
        assert!(!wait.ready());
        // SAFETY: ordinary strict host access after the transfer.
        unsafe { owner.pointer().write(73) };
        owner.end_host_access();
        assert!(wait.ready());
        assert!(arena.project(&mut v, address, true));
        assert_eq!(unsafe { guest.read_volatile() }, 73);
        drop(v);
        memory.publish_joined().unwrap();
        assert_eq!(memory.resident_bytes(), (82 * P) as usize);
        memory.unmap(B, 160 * P).unwrap();
        assert_eq!(memory.resident_bytes(), 0);
    }

    #[test]
    fn interleaved_read_and_write_misses_train_separate_private_scans() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(256, 256);
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 2, 18] {
            assert!(arena.project(&mut v, B + i * P, false));
            assert!(arena.project(&mut v, B + (128 + i) * P, true));
            if i == 1 {
                assert!(grants(&arena).is_empty());
            }
        }
        assert_eq!(grants(&arena), [(2, 16), (18, 64), (130, 16), (146, 64)]);
        let host = (arena.base().unwrap() + B as usize) as *mut u8;
        for i in 0..82 {
            // SAFETY: both paid ranges are active, private and write-ready.
            unsafe {
                let source = host.add(i * P as usize);
                assert_eq!(source.read_volatile(), 0);
                source.write_volatile(i as u8 + 1);
                host.add((128 + i) * P as usize)
                    .write_volatile(source.read_volatile());
            }
        }
        drop(v);
        memory.publish_joined().unwrap();
        assert_eq!(memory.resident_bytes(), 164 * P as usize);
        let child = memory.try_fork().unwrap();
        memory.write_array(B + 81 * P, [7]).unwrap();
        assert_eq!(child.read_array::<1>(B + 81 * P).unwrap(), [82]);
        assert_eq!(child.read_array::<1>(B + 209 * P).unwrap(), [82]);
        assert_eq!(memory.read_array::<1>(B + 81 * P).unwrap(), [7]);
    }

    #[test]
    fn reverse_read_scan_stops_at_existing_cow_and_the_aggregate_limit() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(64, 64);
        memory.write_array(B + 12 * P, [45]).unwrap();
        let child = memory.try_fork().unwrap();
        memory.set_total_limit(11 * P as usize).unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [18, 17, 16, 11, 10, 9] {
            assert!(arena.project(&mut v, B + i * P, false));
        }
        assert_eq!(grants(&arena), [(8, 2), (13, 4)]);
        assert!(!arena.project(&mut v, B + 7 * P, false));
        // A checked, untouched zero still needs no physical page.
        assert_eq!(v.read_array::<1>(B + 7 * P).unwrap(), [0]);
        assert_eq!(v.read_array::<1>(B + 12 * P).unwrap(), [45]);
        assert_eq!(child.read_array::<1>(B + 12 * P).unwrap(), [45]);
        drop(v);
        memory.publish_joined().unwrap();
        assert_eq!(memory.resident_bytes(), 11 * P as usize);
        memory.unmap(B, 64 * P).unwrap();
        assert_eq!(memory.resident_bytes(), 0);
    }

    #[test]
    fn sparse_misses_read_only_and_shared_mappings_do_not_create_write_grants() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(120, 1024);
        memory.protect(B + 41 * P, 9 * P, Permissions::R).unwrap();
        memory
            .map_shared_anonymous(B + 128 * P, 32 * P, Permissions::RW, false)
            .unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 9, 10, 96, 97, 19, 40] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        for i in 41..50 {
            assert!(arena.project(&mut v, B + i * P, false));
            assert!(!arena.project(&mut v, B + i * P, true));
        }
        assert!(grants(&arena).is_empty());
        drop(v);
        memory.publish_joined().unwrap();
        assert!(memory.resident_bytes() <= 17 * P as usize);
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in 128..131 {
            let _ = arena.project(&mut v, B + i * P, false);
        }
        assert!(grants(&arena).is_empty());
        for i in 140..143 {
            let _ = arena.project(&mut v, B + i * P, true);
        }
        assert!(grants(&arena).is_empty());
    }

    #[test]
    fn enabling_cgroup_accounting_keeps_data_and_stops_speculative_charges() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(128, 256);
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 2, 18] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        v.write_array(B + 49 * P, [83]).unwrap();
        assert_eq!(grants(&arena), [(2, 16), (18, 64)]);
        drop(v);
        memory.publish_joined().unwrap();
        memory.set_cgroup_controlled(true).unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        assert!(grants(&arena).is_empty());
        assert_eq!(v.read_array::<1>(B + 49 * P).unwrap(), [83]);
        for i in 91..96 {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        assert!(grants(&arena).is_empty());
        drop(v);
        memory.publish_joined().unwrap();
        assert_eq!(memory.resident_bytes(), 87 * P as usize);
    }

    #[test]
    fn userfault_registration_blocks_unseen_neighbors() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(32, 128);
        memory.memory_report().bind_read_waker(Arc::new(|_| {}));
        let file = memory.userfaultfd(false);
        file.initialize().unwrap();
        let request = file.register(B + 6 * P, P).unwrap();
        assert!(memory.activate_proc_reads());
        request.result().unwrap().unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in 0..4 {
            assert!(arena.project(&mut v, B + i * P, true));
            assert!(arena.project(&mut v, B + (8 + i) * P, false));
        }
        assert!(grants(&arena).is_empty());
        assert!(v.retained_hardware_page(B + 6 * P).is_none());
    }

    #[test]
    fn software_exclusive_observes_active_bytes_and_retires_the_write_grant() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(64, 1024);
        let mut v = view(&mut memory, &mut registry, &arena);
        assert!(arena.project(&mut v, B, true));
        assert!(arena.project(&mut v, B + P, true));
        assert!(arena.project(&mut v, B + 2 * P, true));
        assert_eq!(grants(&arena), [(2, 16)]);
        let address = B + 9 * P;
        // SAFETY: covered by the current active grant.
        unsafe { ((arena.base().unwrap() + address as usize) as *mut u64).write_volatile(47) };
        let mut out = [0u8; 8];
        let token = v.exclusive_read(address, &mut out).unwrap();
        assert_eq!(u64::from_le_bytes(out), 47);
        assert!(grants(&arena).is_empty());
        assert!(v
            .exclusive_write(address, &52u64.to_le_bytes(), Some(token))
            .unwrap());
        assert_eq!(v.read_array::<8>(address).unwrap(), 52u64.to_le_bytes());
    }

    #[test]
    fn quota_is_clipped_before_publication_and_refunded_on_partial_discard() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(96, 6);
        let mut v = view(&mut memory, &mut registry, &arena);
        assert!(arena.project(&mut v, B, true));
        assert!(arena.project(&mut v, B + P, true));
        assert!(arena.project(&mut v, B + 2 * P, true));
        assert_eq!(grants(&arena), [(2, 4)]);
        assert!(!arena.project(&mut v, B + 6 * P, true));
        let host = (arena.base().unwrap() + B as usize) as *mut u8;
        // SAFETY: the full six-page paid prefix is writable.
        for i in 0..6 {
            unsafe { host.add(i * P as usize).write_volatile(i as u8 + 1) };
        }
        drop(v);
        memory.publish_joined().unwrap();
        assert_eq!(memory.resident_bytes(), (6 * P) as usize);
        memory.discard(B + 2 * P, 2 * P).unwrap();
        assert_eq!(memory.resident_bytes(), (4 * P) as usize);
        let mut v = view(&mut memory, &mut registry, &arena);
        assert!(grants(&arena).is_empty());
        assert_eq!(v.read_array::<1>(B + P).unwrap(), [2]);
        assert_eq!(v.read_array::<1>(B + 2 * P).unwrap(), [0]);
        assert_eq!(v.read_array::<1>(B + 4 * P).unwrap(), [5]);
        assert!(arena.project(&mut v, B + 6 * P, true));
        drop(v);
        memory.publish_joined().unwrap();
        assert!(memory.resident_bytes() <= (6 * P) as usize);
    }

    #[test]
    fn racing_address_spaces_cannot_both_spend_the_last_block() {
        if !supports_scan() {
            return;
        }
        let (mut a, mut ra, arena_a) = fixture(64, 128);
        let (mut b, mut rb, arena_b) = fixture(64, 128);
        a.set_total_limit(20 * P as usize).unwrap();
        b.inherit_total_limit(&a).unwrap();
        let mut va = view(&mut a, &mut ra, &arena_a);
        let mut vb = view(&mut b, &mut rb, &arena_b);
        for page in [B, B + P] {
            assert!(arena_a.project(&mut va, page, true));
            assert!(arena_b.project(&mut vb, page, true));
        }
        // Four individual pages are live. Exactly one 16-page ticket fits.
        let ready = std::sync::Barrier::new(2);
        let winner = std::thread::scope(|s| {
            let thread = s.spawn(|| {
                ready.wait();
                arena_a.project(&mut va, B + 2 * P, true)
            });
            ready.wait();
            let second = arena_b.project(&mut vb, B + 2 * P, true);
            let first = thread.join().unwrap();
            assert_ne!(first, second);
            first
        });
        drop((va, vb));
        a.publish_joined().unwrap();
        b.publish_joined().unwrap();
        assert_eq!(a.resident_bytes() + b.resident_bytes(), 20 * P as usize);
        let (mut full, mut other) = if winner { (a, b) } else { (b, a) };
        assert_eq!(full.resident_bytes(), 18 * P as usize);
        assert!(other.write_array(B + 3 * P, [55]).is_err());
        full.unmap(B, 64 * P).unwrap();
        other.write_array(B + 3 * P, [55]).unwrap();
    }

    #[test]
    fn partial_direct_discard_refunds_only_the_hole_to_the_shared_budget() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(128, 256);
        memory.set_total_limit(83 * P as usize).unwrap();
        let mut other = Memory::new(128 * P as usize);
        other.inherit_total_limit(&memory).unwrap();
        other.map(B, 16 * P, Permissions::RW).unwrap();
        other.write_array(B, [7]).unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 2, 18] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        for i in [32, 33, 41, 42, 81] {
            v.write_array(B + i * P, [i as u8]).unwrap();
        }
        assert_eq!(grants(&arena), [(2, 16), (18, 64)]);
        drop(v);
        memory.publish_joined().unwrap();
        assert!(other.write_array(B + P, [1]).is_err());
        memory.discard(B + 33 * P, 9 * P).unwrap();
        assert_eq!(memory.resident_bytes(), 73 * P as usize);
        for i in 1..=9 {
            other.write_array(B + i * P, [i as u8]).unwrap();
        }
        assert!(other.write_array(B + 10 * P, [10]).is_err());
        for i in [32, 42, 81] {
            assert_eq!(memory.read_array::<1>(B + i * P).unwrap(), [i as u8]);
        }
        other.unmap(B, 16 * P).unwrap();
        for i in 33..42 {
            assert_eq!(memory.read_array::<1>(B + i * P).unwrap(), [0]);
        }
    }

    #[test]
    fn bidirectional_scans_stop_at_preexisting_cow_and_permission_boundaries() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(96, 1024);
        memory.write_array(B + 9 * P, [71]).unwrap();
        memory.protect(B + 19 * P, P, Permissions::R).unwrap();
        memory.protect(B + 26 * P, P, Permissions::NONE).unwrap();
        let child = memory.try_fork().unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 2, 18, 17, 16, 20, 21, 22] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        assert_eq!(grants(&arena), [(2, 7), (10, 7), (22, 4)]);
        assert!(!arena.project(&mut v, B + 19 * P, true));
        assert!(!arena.project(&mut v, B + 26 * P, false));
        assert_eq!(v.read_array::<1>(B + 9 * P).unwrap(), [71]);
        v.write_array(B + 9 * P, [67]).unwrap();
        assert_eq!(child.read_array::<1>(B + 9 * P).unwrap(), [71]);
        assert_eq!(v.read_array::<1>(B + 9 * P).unwrap(), [67]);
    }

    #[test]
    fn partial_unmap_and_replacement_do_not_lose_adjacent_direct_bytes() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, arena) = fixture(96, 1024);
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 2, 18] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        let address = B + 43 * P;
        let host = (arena.base().unwrap() + address as usize) as *mut u8;
        assert_eq!(grants(&arena), [(2, 16), (18, 64)]);
        // SAFETY: the three pages are inside the paid grant.
        unsafe {
            host.sub(P as usize).write_volatile(33);
            host.write_volatile(34);
            host.add(P as usize).write_volatile(35);
        }
        drop(v);
        memory.publish_joined().unwrap();
        memory.unmap(address, P).unwrap();
        assert_eq!(memory.resident_bytes(), 81 * P as usize);
        memory.map(address, P, Permissions::RW).unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        assert!(arena.project(&mut v, address, true));
        // SAFETY: the new mapping owns this address and starts at zero.
        assert_eq!(unsafe { host.read_volatile() }, 0);
        unsafe { host.write_volatile(62) };
        assert_eq!(v.read_array::<1>(address - P).unwrap(), [33]);
        assert_eq!(v.read_array::<1>(address + P).unwrap(), [35]);
        assert_eq!(v.read_array::<1>(address).unwrap(), [62]);
    }

    #[test]
    fn active_block_fork_move_protect_and_recycle_preserve_private_bytes() {
        if !supports_scan() {
            return;
        }
        let (mut memory, mut registry, mut arena) = fixture(96, 1024);
        let mut v = view(&mut memory, &mut registry, &arena);
        for i in [0, 1, 2, 18] {
            assert!(arena.project(&mut v, B + i * P, true));
        }
        let pointer = (arena.base().unwrap() + B as usize) as *mut u8;
        // SAFETY: current coarse grants include these pages.
        for i in [4, 9, 27, 65, 80] {
            unsafe { pointer.add(i * P as usize).write_volatile(i as u8) };
        }
        drop(v);
        memory.publish_joined().unwrap();
        memory.protect(B + 4 * P, P, Permissions::R).unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        assert!(!arena.project(&mut v, B + 4 * P, true));
        assert_eq!(v.read_array::<1>(B + 4 * P).unwrap(), [4]);
        drop(v);
        memory.publish_joined().unwrap();
        let mut child = memory.try_fork().unwrap();
        let mut v = view(&mut memory, &mut registry, &arena);
        assert!(grants(&arena).is_empty());
        assert!(arena.project(&mut v, B + 27 * P, true));
        // SAFETY: the parent has a fresh private write grant after COW.
        unsafe { pointer.add(27 * P as usize).write_volatile(91) };
        assert_eq!(child.read_array::<1>(B + 27 * P).unwrap(), [27]);
        child.write_array(B + 80 * P, [99]).unwrap();
        assert_eq!(v.read_array::<1>(B + 80 * P).unwrap(), [80]);
        drop(v);
        memory.publish_joined().unwrap();
        memory
            .remap(B + 64 * P, 32 * P, B * 2, 32 * P, false)
            .unwrap();
        assert_eq!(memory.read_array::<1>(B * 2 + P).unwrap(), [65]);
        arena.recycle();
        assert_eq!(memory.read_array::<1>(B + 27 * P).unwrap(), [91]);
        assert_eq!(memory.read_array::<1>(B + 9 * P).unwrap(), [9]);
        let mut next = Memory::default();
        next.map(B, 96 * P, Permissions::RW).unwrap();
        let mut other = view(&mut next, &mut Registry::default(), &arena);
        assert!(arena.project(&mut other, B, true));
        assert!(arena.project(&mut other, B + P, true));
        assert!(arena.project(&mut other, B + 2 * P, true));
        // SAFETY: only the new mm owns the recycled window.
        assert_eq!(unsafe { pointer.add(9 * P as usize).read_volatile() }, 0);
    }
}
