// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold mm reclamation runs at the existing original-address-space checkpoint.
use crate::*;
use alloc::{sync::Arc, sync::Weak};
use core::{
    sync::atomic::AtomicBool, sync::atomic::Ordering::Acquire, sync::atomic::Ordering::Release,
};
use trames_shared::state::Catalog;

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
        let report = MemoryReport(self.owner.upgrade()?.0.get()?.upgrade()?);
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
    fn reclaim_clean_mappings(&mut self, group: &MemoryCgroup) -> bool {
        // The source checkpoint already committed all returned workers. An
        // external View/byte pin keeps its real physical lease independently.
        if self
            .parallel_cache
            .as_ref()
            .is_some_and(|cache| cache.has_uncommitted())
        {
            return false;
        }
        self.scan_pressure_pages();
        // The provider already selected how many physical pages to evict.
        // Retire every stale alias, even when several map the same allocation.
        // The requested byte count is not a count of virtual addresses.
        let mut run: Option<core::ops::Range<u64>> = None;
        let release = |range| {
            if let Some(state) = &self.execution_state {
                state.release_joined_mappings(range);
            }
        };
        for (&base, &index) in &self.pages {
            let page = self.frames[index].as_mut().unwrap();
            let Some(backing) = &page.backing else {
                continue;
            };
            if backing.private_copy {
                continue;
            }
            // Provider writeback/layout admission discarded reconstructible
            // canonical bytes first. This retires only the original mm's old
            // PTE and its cached direct/native aliases, preserving private COW.
            // A different mm may already have reloaded and dirtied the current
            // canonical page. Retiring this PTE does not evict that provider's
            // new bytes; provider custody and dirty writeback remain intact.
            if (!page.charge.evicted() && backing.object.mapped_residents().is_some())
                || !backing.object.reclaimed(group)
            {
                continue;
            }
            page.charge.retire_mapping();
            let charge = page.charge.fresh();
            backing.attach(&charge);
            page.charge = charge;
            page.bytes = Arc::new(PageBytes::Zero);
            page.data_revision = page.data_revision.wrapping_add(1);
            page.instruction_revision = page.instruction_revision.wrapping_add(1);
            if self.parallel_cache.is_some() {
                self.parallel_mappings.insert(base);
            }
            if let Some(previous) = run.as_mut().filter(|r| r.end == base) {
                previous.end += PAGE_SIZE;
            } else if let Some(previous) = run.replace(base..base + PAGE_SIZE) {
                release(previous);
            }
        }
        if let Some(last) = run {
            release(last);
            self.invalidate_translations();
            self.revision = self.revision.wrapping_add(1);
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
