// SPDX-License-Identifier: GPL-3.0-or-later
//! One hardware root per Linux mm. A short mapping reader covers table
//! installation. Actual user access is a revocable per-CPU registration.
//! No mapping reader or table loan crosses user entry or a scheduling point.
use super::{arch, session, Page, CPUS};
use alloc::{sync::Arc, vec::Vec};
#[path = "page_table.rs"]
mod page_table;
use page_table::{LeafPin, Prepared, Retired, Table};
#[path = "residency.rs"]
mod residency;
use core::{
    ops::Range,
    sync::atomic::{
        AtomicBool, AtomicU64,
        Ordering::{Relaxed, Release},
    },
};
pub(super) use residency::Resident;
use residency::{Link, Pin};
use trames_memory::{
    parallel::{HardwareAdmission, MappingRead, View},
    Access, ExecutionState, HardwarePublication, HardwareStorage, HardwareUsers, HardwareWrites,
    MappingWithdrawal, MemoryError, PageWait,
};
#[cfg(session_write_probe)]
use trames_shared::state::Slot;
use trames_shared::{access::Gate, sync::RwLock};

// Diagnostics check real concurrent hardware use independently of admission.
#[cfg(session_write_probe)]
struct Walkers {
    active: [bool; CPUS],
    count: usize,
    root: u64,
}
#[cfg(session_write_probe)]
impl Default for Walkers {
    fn default() -> Self {
        Self {
            active: [false; CPUS],
            count: 0,
            root: 0,
        }
    }
}

#[derive(Default)]
pub(crate) struct Space {
    tables: RwLock<Option<Tables>>,
    users: HardwareUsers<Retired, CPUS>,
    // Changes only under the mm writer or after all actors joined. TLB
    // generations on the physical root still cover in-place revocation.
    incarnation: AtomicU64,
    #[cfg(session_write_probe)]
    walkers: Slot<Walkers>,
}

fn busy(va: u64) -> impl FnOnce(Arc<dyn trames_shared::ResourceWait>) -> MemoryError {
    move |wait| PageWait::resource(wait).fault(va)
}

impl Space {
    fn retire_binding(&self) {
        let previous = self.incarnation.load(Relaxed);
        self.incarnation
            .store(previous.checked_add(1).unwrap(), Release);
    }

    // The original Session has returned all jobs of this mm.
    fn joined(&self, update: impl FnOnce(&mut Tables)) {
        assert!(!self.users.any_except(None));
        let mut slot = self.tables.try_write().expect("joined address space");
        if let Some(tables) = slot.as_mut() {
            assert!(!tables.admission.has_readers());
            update(tables);
        }
    }

    pub(super) fn publish_explicit(&self, view: &View, pc: u64) -> Result<(), MemoryError> {
        let slot = self.tables.read_or_wait().map_err(busy(pc))?;
        let writes = &slot.as_ref().expect("active root").writes;
        #[cfg(session_write_probe)]
        {
            let (words, epochs) = writes.publication_sizes();
            let probe = &session::local().translations;
            probe.explicit.fetch_add(1, Relaxed);
            probe.words.fetch_add(words, Relaxed);
            probe.epochs.fetch_add(epochs, Relaxed);
        }
        writes.publish(view)
    }

    pub(crate) fn fault(
        &self,
        view: &mut View,
        va: u64,
        access: Access,
    ) -> Result<(), MemoryError> {
        if va >= arch::USER_END {
            return Err(MemoryError::InvalidRange);
        }
        view.try_with_mapping_read(|read| self.install_fault(read, va, access))
            .map_err(|wait| wait.fault(va))?
    }

    fn install_fault(
        &self,
        view: &MappingRead<'_>,
        va: u64,
        access: Access,
    ) -> Result<(), MemoryError> {
        // Admission may allocate or return a provider wait. Never hold the
        // page-table loan across it. The mapping reader forbids concurrent
        // unmap, permission revocation and storage replacement.
        let split = if access == Access::Write {
            // SAFETY: split holds sole mm custody during the callback. Clear
            // the old leaf and retire its local translation before allowing
            // another walker, even if the subsequent installation must park.
            unsafe {
                view.split_hardware_fork(va, Page::export, |base| {
                    let mut slot = self.tables.try_write().expect("exclusive COW");
                    slot.as_mut().expect("active root").clear_fork(base);
                })
            }?
        } else {
            None
        };
        let grant = if let Some(grant) = split {
            #[cfg(session_write_probe)]
            session::local().cow_splits.fetch_add(1, Relaxed);
            grant
        } else {
            // SAFETY: the same frame supplies the retained owner and writer.
            // Competing admissions converge on its published physical bytes.
            unsafe { view.admit_hardware_page(va, access, Page::export, Page::import) }?
        };
        Tables::validate(va, access, &grant.info)?;
        // Fault-around: speculatively collect up to 15 adjacent already-exported
        // pages within the same 2 MiB leaf table (64 KiB window) before acquiring
        // the exclusive page-table lock, cutting repeat/shared-lib #PF traps.
        const FAULT_AROUND: usize = 15;
        let mut extras: [Option<(u64, HardwareAdmission)>; FAULT_AROUND] =
            [const { None }; FAULT_AROUND];
        let mut extra_count = 0usize;
        let base = va & !4095;
        let leaf_end = (base & !((1u64 << 21) - 1)) + (1u64 << 21);
        let prefault_access = if access == Access::Write {
            Access::Read
        } else {
            access
        };
        let mut next = base.saturating_add(4096);
        while extra_count < FAULT_AROUND && next < leaf_end {
            // SAFETY: mapping read scope held; never allocates, charges, or triggers COW.
            let Some(extra) =
                (unsafe { view.try_admit_existing_hardware_page(next, prefault_access) })
            else {
                break;
            };
            if Tables::validate(next, prefault_access, &extra.info).is_err() {
                break;
            }
            extras[extra_count] = Some((next, extra));
            extra_count += 1;
            next = next.saturating_add(4096);
        }
        let mut prepared;
        let mut slot = self.tables.write_or_wait().map_err(busy(va))?;
        let mut tables = slot.as_mut().expect("active root");
        let mut level = Table::root(&tables.root).walk(va);
        if level.shift != 12 {
            let shift = level.shift;
            let root = tables.root.clone();
            drop(slot);
            // The mapping reader excludes a root replacement. Another
            // installer may fill the missing path while we allocate.
            prepared = Prepared::new(root, shift)?;
            slot = self.tables.write_or_wait().map_err(busy(va))?;
            tables = slot.as_mut().expect("active root");
            level = prepared.install(&tables.root, va);
        }
        Tables::map_batch(
            level,
            &mut tables.writes,
            &tables.root.pending,
            va,
            grant,
            &mut extras[..extra_count],
        )
    }
}

impl ExecutionState for Space {
    fn concurrent_mappings(&self) -> bool {
        true
    }
    fn sole_hardware_user(&self) -> bool {
        !self.users.any_except(Some(session::trames_guest_cpu()))
    }

    fn invalidate_mappings(&self, ranges: &[Range<u64>]) -> Result<MappingWithdrawal, MemoryError> {
        // Only private anonymous mappings are admitted here. The writer
        // excludes installs and explicit publication. Active user CPUs may
        // still use old translations until the architecture barrier completes.
        #[cfg(session_write_probe)]
        session::local().mapping_edits.fetch_add(1, Relaxed);
        let mut slot = self.tables.try_write().expect("exclusive mapping edit");
        let Some(tables) = slot.as_mut() else {
            return Ok(0.into());
        };
        assert!(!tables.admission.has_readers());
        for range in ranges {
            tables.writes.remove_range(range.clone());
        }
        let mut retired = Vec::new();
        let defer = !arch::BROADCAST_REVOKE && self.users.any_except(None);
        let removed = tables.remove(ranges, defer.then_some(&mut retired));
        if !defer {
            return Ok(0.into());
        }
        let generation = tables.root.generation();
        drop(slot);
        if !removed {
            // Another writer may still be waiting for this same translation.
            // Join its barrier without invalidating or kicking a new user.
            return Ok(MappingWithdrawal {
                generation: 0,
                wait: self.users.pending(),
            });
        }
        let wait = self.users.withdraw(retired);
        Ok(MappingWithdrawal {
            generation: if wait.is_some() { generation } else { 0 },
            wait,
        })
    }

    fn complete_mapping_edit(&self, generation: u64) -> Result<(), MemoryError> {
        if generation != 0 {
            self.users.notify(super::mapping_ipi);
        }
        Ok(())
    }
    fn invalidate_instructions(&self) {
        arch::sync_code();
    }
    fn harvest_hardware_writes(&self, mark: &mut dyn FnMut(u64)) -> bool {
        let mut aliases = false;
        self.joined(|tables| {
            // A dormant root may still describe an older mapping generation.
            if tables.root.pending.swap(false, Relaxed) {
                aliases = tables.writes.has_write_aliases();
                tables.harvest(mark);
            }
        });
        aliases
    }
    fn reclaim_joined_translations(&self) -> bool {
        assert!(!self.users.any_except(None));
        let mut slot = self.tables.try_write().expect("joined address space");
        if let Some(tables) = slot.as_ref() {
            assert!(!tables.admission.has_readers());
            self.retire_binding();
        }
        let old = slot.take();
        drop(slot);
        if let Some(tables) = old {
            assert!(!tables.root.pending.load(Relaxed));
            drop(tables);
        }
        true
    }
    fn release_joined_mappings(&self, range: Range<u64>) {
        self.joined(|tables| {
            // Sleeping CPUs may not reenter for a long time. Return their
            // pins now, but leave version and publication validation intact.
            assert!(!tables.root.pending.load(Relaxed));
            tables.withdraw(core::iter::once(range.clone()));
        });
    }
}

pub(crate) struct Tables {
    root: Arc<Pin>,
    writes: HardwareWrites,
    admission: Arc<Gate<false>>,
    version: u64,
    publication: HardwarePublication,
}
impl Tables {
    fn new(view: &MappingRead<'_>) -> Result<Self, MemoryError> {
        Ok(Self {
            root: Pin::new()?,
            writes: HardwareWrites::with_dirty_tracking(),
            admission: view.admission(),
            version: view.hardware_view_version().0,
            publication: view.hardware_publication(),
        })
    }
    fn harvest(&self, mark: &mut dyn FnMut(u64)) {
        use core::sync::atomic::AtomicU64;
        let mut changed = false;
        for (base, mask) in self.writes.tracked_chunks() {
            #[cfg(session_write_probe)]
            let mark = &mut {
                session::local().write_candidates.fetch_add(
                    mask.iter().map(|w| w.count_ones() as usize).sum(),
                    core::sync::atomic::Ordering::Relaxed,
                );
                |va| {
                    session::local()
                        .write_marks
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    mark(va)
                }
            };
            let leaves = Table::root(&self.root).walk(base);
            assert_eq!(leaves.shift, 12, "tracked writer has a retained leaf table");
            let page = leaves.page.pointer().cast::<AtomicU64>();
            changed |= trames_execution::memory::dirty::harvest_chunk(
                base,
                mask,
                |index| {
                    // SAFETY: aligned, pinned PTEs. No installer or user
                    // can run until changed permissions have been published.
                    arch::take_dirty(unsafe { &*page.add(index) })
                },
                mark,
            );
        }
        if changed {
            self.root.revoke();
        }
    }
    fn remove(&mut self, ranges: &[Range<u64>], mut held: Option<&mut Vec<Retired>>) -> bool {
        let root = Table::root(&self.root);
        let mut changed = false;
        root.clear(0, ranges, &mut changed);
        if changed {
            self.root.revoke();
            root.prune(0, ranges, &self.root, &mut held);
        }
        changed
    }
    fn withdraw(&mut self, ranges: impl IntoIterator<Item = Range<u64>>) {
        for range in ranges {
            if !range.is_empty() {
                self.writes.remove_range(range.clone());
                self.remove(core::slice::from_ref(&range), None);
            }
        }
    }
    fn synchronize(&mut self, view: &View) -> bool {
        let version = view.hardware_view_version().0;
        if self.version == version && view.hardware_publication_matches(&self.publication) {
            return true;
        }
        // Same joined journal as Hosted. COW, replaced publication domains
        // and expired histories require dropping the entire detached root.
        let Some(ranges) = view.hardware_sync_ranges(self.version, self.publication.identity().0)
        else {
            return false;
        };
        if !ranges.is_empty() {
            self.withdraw(ranges);
        }
        self.version = version;
        self.publication = view.hardware_publication();
        true
    }
    // Only the faulting CPU can be attached. Keep all ancestor pages
    // intact as the root is live. Reclaim empty branches at the next join.
    fn clear_fork(&mut self, base: u64) {
        let leaves = Table::root(&self.root).walk(base);
        if leaves.shift != 12 {
            return;
        }
        let slot = leaves.slot(base);
        let word = slot.load(Relaxed);
        if word != 0 {
            let old = LeafPin(arch::descriptor_pa(word, 12));
            // SAFETY: split holds exclusive mapping admission until return.
            unsafe { Self::install(slot.as_ptr(), base, 0, false) };
            leaves.decrement();
            // install(0) has invalidated the faulting CPU. An architecture
            // without broadcast must also retire dormant translations here.
            if !arch::BROADCAST_REVOKE {
                self.root.revoke();
            }
            self.writes.replace(base, None);
            drop(old);
        }
    }

    // Validate the primary access before reserving or linking any
    // missing levels. A speculative neighbor may be skipped independently.
    fn validate(
        va: u64,
        access: Access,
        info: &trames_memory::HardwarePageInfo,
    ) -> Result<(), MemoryError> {
        let p = info.permissions;
        if (!p.read && !p.execute) || (access == Access::Write && !info.writable) {
            return Err(MemoryError::Permission {
                address: va,
                access,
            });
        }
        Ok(())
    }

    fn map_in_leaves(
        leaves: Table<'_>,
        writes: &mut HardwareWrites,
        pending: &AtomicBool,
        va: u64,
        grant: HardwareAdmission,
        skip_mapped: bool,
    ) -> Result<(), MemoryError> {
        let p = grant.info.permissions;
        let slot = leaves.slot(va);
        let old = slot.load(Relaxed);
        let pa = grant.owner.physical_address();
        if old != 0 {
            if skip_mapped {
                return Ok(());
            }
            // No address replacement is legal under concurrent mapping
            // readers. Only a write promotion may change a live descriptor.
            // In particular, a late read fault cannot undo a peer's store.
            assert_eq!(arch::descriptor_pa(old, 12), pa);
            // SAFETY: the leaf table is pinned and writers are serialized.
            if !grant.info.writable || unsafe { Self::writable(slot.as_ptr()) } {
                arch::refresh(va);
                return Ok(());
            }
        }
        let leaf = Self::leaf(pa, p.read, grant.info.writable, p.execute);
        let frame = if old == 0 {
            let frame = session::ram::descriptor(pa).ok_or(MemoryError::InvalidRange)?;
            assert!(frame.table_shift().is_none());
            Some(frame)
        } else {
            None
        };
        if !arch::HARDWARE_DIRTY && grant.write.as_ref().is_some_and(|w| w.needs_publication()) {
            pending.store(true, Relaxed);
        }
        writes.replace(va & !4095, grant.write);
        if let Some(frame) = frame {
            // SAFETY: the grant pins this page. Each new PTE contributes
            // one pin. Promotions retain the original pin.
            unsafe { frame.pin(|| grant.owner) };
            leaves.increment();
        }
        // SAFETY: physical pin and writer membership precede permission.
        unsafe { Self::install(slot.as_ptr(), va, leaf, p.execute) };
        Ok(())
    }

    fn map_batch(
        leaves: Table<'_>,
        writes: &mut HardwareWrites,
        pending: &AtomicBool,
        va: u64,
        grant: HardwareAdmission,
        extras: &mut [Option<(u64, HardwareAdmission)>],
    ) -> Result<(), MemoryError> {
        Self::map_in_leaves(leaves, writes, pending, va, grant, false)?;
        for item in extras.iter_mut() {
            if let Some((next, extra)) = item.take() {
                let _ = Self::map_in_leaves(leaves, writes, pending, next, extra, true);
            }
        }
        Ok(())
    }
}

impl Drop for Tables {
    fn drop(&mut self) {
        // Dormant CPUs hold only the physical root, never the mm. Leave the
        // supervisor half intact and break the user half before returning
        // any subordinate storage, including on failed full revalidation.
        self.remove(&[0..arch::USER_END], None);
    }
}

/// A CPU registration covers use of this mm, never a mapping reader or a
/// task snapshot. A synchronous syscall can retain it, but crossing a
/// withdrawal requires leaving the slot and revalidating the resident root.
pub(super) struct Active {
    space: Arc<Space>,
    cpu: usize,
}

impl Drop for Active {
    fn drop(&mut self) {
        let cpu = self.cpu;
        debug_assert_eq!(cpu, session::trames_guest_cpu());
        #[cfg(session_write_probe)]
        self.space.walkers.with(|w| {
            assert!(core::mem::replace(&mut w.active[cpu], false));
            w.count -= 1;
        });
        self.space.users.leave(cpu);
    }
}

impl Active {
    pub(super) fn space(&self) -> &Space {
        &self.space
    }

    pub(super) fn matches(&self, view: &View, resident: &Resident) -> bool {
        !self.space.users.stale(self.cpu)
            && view.mm().uses_execution_state(self.space.as_ref())
            && resident.matches(view)
    }

    pub(super) fn install(
        view: &mut View,
        pc: u64,
        resident: &mut Resident,
    ) -> Result<Self, MemoryError> {
        let space = view
            .mm()
            .execution_state::<Space>()
            .ok_or(MemoryError::InvalidRange)?;
        let cpu = session::trames_guest_cpu();
        let result = view
            .try_with_mapping_read(|read| Self::admit(read, &space, pc, resident, cpu))
            .map_err(|wait| wait.fault(pc))?;
        if let Err(error) = result {
            // A root change can need older users to relinquish this mm.
            // Neither the installation reader nor the table loan is held.
            space.users.notify(super::mapping_ipi);
            return Err(error);
        }
        Ok(Self { space, cpu })
    }

    fn admit(
        view: &MappingRead<'_>,
        space: &Arc<Space>,
        pc: u64,
        resident: &mut Resident,
        cpu: usize,
    ) -> Result<(), MemoryError> {
        if !resident.resume(space, view) {
            #[cfg(session_write_probe)]
            session::local().translations.indexes.fetch_add(1, Relaxed);
            Self::install_tables(view, pc, space, resident)?;
        }
        let pin = resident.pin();
        #[cfg(session_write_probe)]
        {
            let root = pin.page.physical_address();
            space.walkers.with(|w| {
                if w.count == 0 {
                    w.root = root;
                } else {
                    assert_eq!(w.root, root, "concurrent walkers must share a root");
                    session::local().shared_roots.fetch_add(1, Relaxed);
                }
                assert!(!core::mem::replace(&mut w.active[cpu], true));
                w.count += 1;
            });
            session::local().installs.fetch_add(1, Relaxed);
        }
        // Only a joined commit can clear these flags. The permission
        // acquired above lasts until finish_execution or an explicit detach.
        if arch::HARDWARE_DIRTY && !pin.pending.load(Relaxed) {
            pin.pending.store(true, Relaxed);
        }
        view.mark_hardware_private_writes();
        space.users.enter(cpu);
        Ok(())
    }

    fn install_tables(
        view: &MappingRead<'_>,
        pc: u64,
        space: &Arc<Space>,
        resident: &mut Resident,
    ) -> Result<(), MemoryError> {
        let current = |tables: &Tables| {
            tables.version == view.hardware_view_version().0
                && view.hardware_publication_matches(&tables.publication)
        };
        let slot = space.tables.read_or_wait().map_err(busy(pc))?;
        if let Some(tables) = slot.as_ref().filter(|t| current(t)) {
            resident.enter(tables, space);
            return Ok(());
        }
        drop(slot);
        let mut slot = space.tables.write_or_wait().map_err(busy(pc))?;
        if let Some(tables) = slot.as_mut() {
            if !current(tables) {
                // Atomic promotion excludes *all* snapshots of the mm.
                // Retire the cache token before touching an old binding,
                // including failure to allocate its replacement.
                let kept = view
                    .replace_root(|| {
                        if let Some(wait) = space.users.withdraw(Vec::new()) {
                            return Err(wait);
                        }
                        space.retire_binding();
                        Ok(tables.synchronize(view))
                    })
                    .and_then(core::convert::identity)
                    .map_err(|wait| {
                        #[cfg(session_write_probe)]
                        session::local().translations.drains.fetch_add(1, Relaxed);
                        wait.fault(pc)
                    })?;
                if !kept {
                    *slot = None;
                }
            }
        }
        if slot.is_none() {
            *slot = Some(Tables::new(view)?);
        }
        resident.enter(slot.as_ref().unwrap(), space);
        Ok(())
    }
}

#[cfg(session_scatter_probe)]
#[path = "user_table_probe.rs"]
mod user_table_probe;
#[cfg(session_scatter_probe)]
pub(crate) use user_table_probe::probe_user_tables;
