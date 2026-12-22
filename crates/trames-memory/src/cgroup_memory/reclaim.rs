// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold mm reclamation runs at the existing original-address-space checkpoint.
use crate::*;
use alloc::{sync::Arc, sync::Weak};
use core::{
    sync::atomic::AtomicBool, sync::atomic::Ordering::Acquire, sync::atomic::Ordering::Release,
};
use trames_shared::state::Catalog;

// Candidates hold only addresses, never references to files, pages or tasks.
// Grow in physical-page-sized blocks. Publishers allocate privately and join
// the same list without ever removing another publisher's pending addresses.
const ENTRIES: usize = (PAGE_SIZE as usize - 2 * core::mem::size_of::<usize>()) / 8;
struct Block {
    previous: Option<Box<Block>>,
    len: usize,
    bases: [u64; ENTRIES],
}
impl Block {
    fn allocate() -> Option<Box<Self>> {
        let block = Self {
            previous: None,
            len: 0,
            bases: [0; ENTRIES],
        };
        #[cfg(target_os = "none")]
        {
            Box::try_new(block).ok()
        }
        #[cfg(not(target_os = "none"))]
        {
            Some(Box::new(block))
        }
    }
}
#[derive(Default)]
struct Pending {
    head: Option<Box<Block>>,
    scan: bool,
}
impl Pending {
    fn pop(&mut self) -> Option<Box<Block>> {
        let mut head = self.head.take()?;
        self.head = head.previous.take();
        Some(head)
    }
    fn append(&mut self, base: u64) -> bool {
        if self.scan {
            return true;
        }
        let Some(block) = self.head.as_mut().filter(|b| b.len < ENTRIES) else {
            return false;
        };
        block.bases[block.len] = base;
        block.len += 1;
        true
    }
    fn visit(mut self, mut visit: impl FnMut(u64)) {
        // Sort each block in place. Late duplicates in another block are
        // harmless: the original mm checks the current charge on every hit.
        while let Some(mut block) = self.pop() {
            let bases = &mut block.bases[..block.len];
            bases.sort_unstable();
            for (i, &base) in bases.iter().enumerate() {
                if i == 0 || base != bases[i - 1] {
                    visit(base);
                }
            }
        }
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        // Large address spaces must not recurse through the kernel stack.
        while self.pop().is_some() {}
    }
}
#[derive(Default)]
pub(crate) struct Targets(trames_shared::state::Slot<Pending>);
impl Targets {
    pub(crate) fn require_scan(&self) {
        drop(self.0.replace(Pending {
            head: None,
            scan: true,
        }));
    }
    pub(crate) fn push(&self, base: u64) {
        if !self.0.with(|pending| pending.append(base)) {
            self.extend(base, Block::allocate());
        }
    }
    fn extend(&self, base: u64, mut fresh: Option<Box<Block>>) {
        self.0.with(|pending| {
            // A peer may have supplied capacity, or the checkpoint may
            // already have taken the previous list. Publish into the live one.
            if pending.append(base) {
                return;
            }
            if let Some(mut block) = fresh.take() {
                block.bases[0] = base;
                block.len = 1;
                block.previous = pending.head.take();
                pending.head = Some(block);
            } else {
                pending.scan = true;
            }
        });
        // Drop an unused allocation outside the short object gate.
    }
    #[cfg(test)]
    pub(crate) fn take_addresses(&self) -> Vec<u64> {
        let mut addresses = Vec::new();
        self.take()
            .expect("targeted eviction")
            .visit(|base| addresses.push(base));
        addresses
    }
    fn take(&self) -> Option<Pending> {
        let pending = self.0.replace(Pending::default());
        (!pending.scan).then_some(pending)
    }
}

#[derive(Default)]
pub(crate) struct Requests(Catalog<State>);
#[derive(Clone, Default)]
struct State {
    pending: Vec<Weak<Request>>,
    completed: Vec<Completed>,
}
#[derive(Clone)]
struct Completed {
    group: Weak<MemoryCgroup>,
    generation: (u64, u64),
}
struct Request {
    group: Arc<MemoryCgroup>,
    generation: (u64, u64),
    done: AtomicBool,
    changed: Arc<trames_shared::Readiness>,
}
impl Request {
    fn finish(&self) {
        self.done.store(true, Release);
        self.changed.notify_atomic();
    }
}
impl trames_shared::ResourceWait for Request {
    fn event_only(&self) -> bool {
        true
    }
    fn ready(&self) -> bool {
        self.done.load(Acquire)
    }
    fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Vec<trames_shared::IoSubscription> {
        vec![self.changed.subscribe(signal)]
    }
}
impl crate::CgroupReclaim for crate::report::Report {
    fn reclaim(&self, _: &MemoryCgroup, _: usize) -> usize {
        0
    }
    fn release_mappings(&self, group: &Arc<MemoryCgroup>, bytes: usize) -> Option<Arc<PageWait>> {
        if bytes == 0 {
            return None;
        }
        let report = MemoryReport(self.weak.upgrade()?);
        if !report.alive() || !report.supports_reads() {
            return None;
        }
        // Every checkpoint drains all stale aliases for this group.
        // A larger target alone cannot make a completed scan useful again.
        let generation = report.reclaim_generation();
        let request = self
            .reclaims
            .get_or_publish(Default::default)
            .0
            .edit(|requests| {
                // Retirement either drains this request or preceded entry
                // into the published queue. Never park after its final drain.
                if !report.alive() {
                    return None;
                }
                requests
                    .pending
                    .retain(|request| request.strong_count() != 0);
                requests
                    .completed
                    .retain(|entry| entry.group.strong_count() != 0);
                if requests.completed.iter().any(|entry| {
                    entry.group.as_ptr() == Arc::as_ptr(group) && entry.generation == generation
                }) {
                    return None;
                }
                if let Some(request) =
                    requests
                        .pending
                        .iter()
                        .filter_map(Weak::upgrade)
                        .find(|request| {
                            !request.done.load(Acquire)
                                && Arc::ptr_eq(&request.group, group)
                                && request.generation == generation
                        })
                {
                    Some(request)
                } else {
                    let request = Arc::new(Request {
                        group: group.clone(),
                        generation,
                        done: AtomicBool::new(false),
                        changed: Arc::default(),
                    });
                    requests.pending.push(Arc::downgrade(&request));
                    Some(request)
                }
            })?;
        report.wake_reads();
        Some(PageWait::resource(request))
    }
}
impl MemoryReport {
    pub(crate) fn has_reclaims(&self) -> bool {
        self.0.reclaims.get().is_some_and(|requests| {
            requests.0.inspect(|state| {
                state
                    .pending
                    .iter()
                    .filter_map(Weak::upgrade)
                    .any(|request| !request.done.load(Acquire))
            })
        })
    }
    pub(crate) fn finish_reclaims(&self, mut memory: Option<&mut Memory>) {
        let requests: Vec<_> = self.0.reclaims.get().map_or_else(Vec::new, |requests| {
            requests.0.inspect(|state| {
                state
                    .pending
                    .iter()
                    .filter_map(Weak::upgrade)
                    .filter(|request| !request.done.load(Acquire))
                    .collect()
            })
        });
        for request in requests {
            if memory
                .as_deref_mut()
                .is_some_and(|memory| memory.reclaim_clean_mappings(&request.group))
            {
                self.0.reclaims.get().unwrap().0.edit(|state| {
                    state.completed.retain(|entry| {
                        entry.group.strong_count() != 0
                            && entry.group.as_ptr() != Arc::as_ptr(&request.group)
                    });
                    state.completed.push(Completed {
                        group: Arc::downgrade(&request.group),
                        generation: request.generation,
                    });
                });
            }
            request.finish();
        }
    }
}
impl Memory {
    // Joined, after the old translations have been withdrawn. Reuse the
    // original sparse fault path instead of reconstructing every evicted
    // worker frame immediately on the next dispatch.
    fn fold_evicted_ranges(&mut self, range: core::ops::Range<u64>) {
        let mut base = range.start;
        while base < range.end {
            let Some(&slot) = self.owner.pages.get(&base) else {
                base += PAGE_SIZE;
                continue;
            };
            let first = self.owner.frames[slot].as_ref().unwrap();
            let key = |page: &Page| {
                let b = page.backing.as_ref()?;
                if b.shared || b.private_copy || !page.bytes.is_zero() || page.charge.resident() {
                    return None;
                }
                let (owner, offset) = b.object.refault_extent()?;
                Some((
                    owner,
                    offset,
                    page.mapping,
                    page.permissions,
                    page.instruction_revision,
                ))
            };
            let Some((owner, offset, mapping, permissions, code)) = key(first) else {
                base += PAGE_SIZE;
                continue;
            };
            let mut end = base + PAGE_SIZE;
            while end < range.end {
                let Some(&slot) = self.owner.pages.get(&end) else {
                    break;
                };
                let page = self.owner.frames[slot].as_ref().unwrap();
                let Some(next) = offset.checked_add(end - base) else {
                    break;
                };
                if key(page) != Some((owner, next, mapping, permissions, code)) {
                    break;
                }
                end += PAGE_SIZE;
            }
            // Amortize a sparse store over at least its own weight in
            // discarded worker frame metadata, before counting other indexes.
            let count = ((end - base) / PAGE_SIZE) as usize;
            if count
                >= core::mem::size_of::<anonymous::Store>().div_ceil(core::mem::size_of::<Page>())
            {
                let mut template = first.clone();
                template.backing = Some(template.backing.take().unwrap().into_template(base));
                let Ok(charge) = Charge::try_new(&self.owner.mm.account) else {
                    return;
                };
                template.charge = charge;
                #[cfg(any(feature = "software-execution", test))]
                {
                    template.translation_dirty = false;
                }
                let Ok(store) = anonymous::Store::try_new(self.owner.mm.account.clone()) else {
                    return;
                };
                let Ok(template) = crate::fork::try_arc(anonymous::Template::new(template, store))
                else {
                    return;
                };
                let mut stop = base;
                while stop < end {
                    let index = self.owner.pages[&stop];
                    if self.owner.free_frames.try_push(index).is_err() {
                        break;
                    }
                    self.owner.pages.remove(&stop);
                    let old = self.owner.frames[index].take().unwrap();
                    old.backing.as_ref().unwrap().detach(&old.charge);
                    stop += PAGE_SIZE;
                }
                if stop != base {
                    self.owner.anonymous.insert_template(base, stop, template);
                    self.note_anonymous_change(base, stop);
                }
            }
            base = end;
        }
    }

    fn reclaim_clean_mappings(&mut self, group: &MemoryCgroup) -> bool {
        // The source checkpoint already committed all returned workers. An
        // external View/byte pin keeps its real physical lease independently.
        if self.has_uncommitted() {
            return false;
        }
        let _stall = CgroupMemoryTarget::pressure_task().map(|task| task.stall());
        let candidates = self.owner.mm.account.targets.take();
        let mut inspected = 0;
        // The provider already selected how many physical pages to evict.
        // Retire every stale alias, even when several map the same allocation.
        // The requested byte count is not a count of virtual addresses.
        let mut run: Option<core::ops::Range<u64>> = None;
        let mut cold = Slots::new();
        let compact = self.shares_physical_heap();
        let reclaim = !self.has_accessors() && self.below_physical_low();
        let original = &mut *self.owner;
        let track = original.projected() || original.mm.tracking_mappings();
        let mut retained = original.mm.state.as_ref();
        if reclaim && retained.is_some_and(|state| state.reclaim_joined_translations()) {
            retained = None;
            #[cfg(any(feature = "software-execution", test))]
            if let Some(cache) = &mut original.software_cache {
                cache.shrink_fastmem_cache();
            }
        }
        let mut release = |range: core::ops::Range<u64>| {
            if compact && range.end - range.start >= PAGE_SIZE * 2 {
                // Failure to record optional compaction must not block eviction.
                let _ = cold.try_push(range.clone());
            }
            if let Some(state) = retained {
                state.release_joined_mappings(range);
            }
        };
        let mut retire = |base: u64, index: usize| {
            inspected += 1;
            let page = original.frames[index].as_mut().unwrap();
            let Some(backing) = &page.backing else {
                return;
            };
            if backing.private_copy {
                return;
            }
            // Provider writeback/layout admission discarded reconstructible
            // canonical bytes first. This retires only the original mm's old
            // PTE and its cached direct/native aliases, preserving private COW.
            // A different mm may already have reloaded and dirtied the current
            // canonical page. Retiring this PTE does not evict that provider's
            // new bytes; provider custody and dirty writeback remain intact.
            if !page.charge.evicted() && backing.object.mapped_residents().is_some() {
                return;
            }
            if !backing.object.reclaimed(group) {
                // Another controller may own this eviction. Its checkpoint
                // needs the same address even if no further discard occurs.
                original.mm.account.targets.push(base);
                return;
            }
            page.charge.retire_mapping();
            let charge = page.charge.fresh();
            backing.attach(&charge);
            page.charge = charge;
            page.bytes = Arc::new(PageBytes::Zero);
            page.data_revision = page.data_revision.wrapping_add(1);
            page.instruction_revision = page.instruction_revision.wrapping_add(1);
            if track {
                original.edits.explicit.insert(base);
            }
            if let Some(previous) = run.as_mut().filter(|r| r.end == base) {
                previous.end += PAGE_SIZE;
            } else if let Some(previous) = run.replace(base..base + PAGE_SIZE) {
                release(previous);
            }
        };
        if let Some(pages) = candidates {
            pages.visit(|base| {
                if let Some(&index) = original.pages.get(&base) {
                    retire(base, index);
                }
            });
        } else {
            for (&base, &index) in &original.pages {
                retire(base, index);
            }
        }
        if let Some(last) = &run {
            release(last.clone());
        }
        self.record_pressure_scan(inspected);
        if run.is_some() {
            self.invalidate_translations();
            self.owner.revision = self.owner.revision.wrapping_add(1);
            for range in cold.iter() {
                self.fold_evicted_ranges(range.clone());
            }
            // Drop old frame owners through the joined TLB/MMU journal.
            // Keep all unrelated descriptors and their physical storage.
            self.reclaim_unused();
        }
        // The requesting pressure pass retries the providers after all
        // address spaces join. Never rescan the entire group once per mm.
        true
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_publishers_extend_without_losing_an_eviction_or_forcing_a_scan() {
        let targets = Targets::default();
        let spare = Block::allocate();
        targets.push(PAGE_SIZE);
        targets.extend(0, spare);
        targets.push(PAGE_SIZE);
        let mut first = Vec::new();
        targets.take().unwrap().visit(|base| first.push(base));
        assert_eq!(first, [0, PAGE_SIZE]);

        std::thread::scope(|scope| {
            for lane in 0..4 {
                let targets = &targets;
                scope.spawn(move || {
                    for i in 0..ENTRIES + 1 {
                        targets.push(((i * 4 + lane) as u64) * PAGE_SIZE);
                    }
                });
            }
        });
        let mut all = Vec::new();
        targets.take().unwrap().visit(|base| all.push(base));
        all.sort_unstable();
        assert!(all
            .into_iter()
            .eq((0..4 * (ENTRIES as u64 + 1)).map(|i| i * PAGE_SIZE)));
        // A failed allocation still uses capacity just published by a peer.
        targets.push(0);
        targets.extend(PAGE_SIZE, None);
        let mut seen = Vec::new();
        targets.take().unwrap().visit(|base| seen.push(base));
        assert_eq!(seen, [0, PAGE_SIZE]);
        targets.extend(PAGE_SIZE, None);
        assert!(targets.take().is_none());
        assert!(targets.take().unwrap().head.is_none());
        targets.require_scan();
        targets.push(PAGE_SIZE);
        assert!(targets.take().is_none());
    }
    fn register(memory: &Memory, group: &Arc<MemoryCgroup>) -> MemoryReport {
        let report = memory.memory_report();
        report.bind_read_waker(Arc::new(|_| {}));
        group.register_reclaimer(&(report.0.clone() as Arc<dyn CgroupReclaim>));
        report
    }
    #[test]
    fn cancelled_and_completed_checkpoint_requests_do_not_resubmit_an_unchanged_mm() {
        let mut memory = Memory::default();
        let group = MemoryCgroup::new(None);
        let report = register(&memory, &group);
        let cancelled = group.release_mappings(PAGE_SIZE as usize).unwrap();
        assert!(report.has_requested_reads());
        drop(cancelled);
        assert!(!report.has_requested_reads());
        let first = group.release_mappings(PAGE_SIZE as usize).unwrap();
        let second = group.release_mappings(2 * PAGE_SIZE as usize).unwrap();
        assert!(memory.activate_proc_reads());
        assert!(first.ready() && second.ready());
        drop((first, second));
        assert!(group.release_mappings(4 * PAGE_SIZE as usize).is_none());
        assert_eq!(group.reclaimed_bytes(), 0);
    }
    #[test]
    fn retiring_the_original_mm_finishes_waiters_without_retaining_memory_or_group() {
        let memory = Memory::default();
        let group = MemoryCgroup::new(None);
        let weak = Arc::downgrade(&group);
        let report = register(&memory, &group);
        let wait = group.release_mappings(PAGE_SIZE as usize).unwrap();
        drop(memory);
        assert!(wait.ready());
        assert!(!report.alive());
        drop(group);
        assert!(weak.upgrade().is_some());
        drop(wait);
        assert!(
            weak.upgrade().is_none(),
            "completed metadata holds only a weak group identity"
        );
    }
}
