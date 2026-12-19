// SPDX-License-Identifier: GPL-3.0-or-later
//! One hardware root per Linux mm. A mapping permit pins the tree during
//! execution. Only software access to its sparse index needs an object loan.
//! No table borrow crosses user entry, a page wait or a scheduling point.
use super::{arch, session, Page, CPUS};
use alloc::{collections::BTreeMap, sync::Arc};
use core::{
    ops::Range,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};
use trames_memory::{
    parallel::{HardwareAdmission, MappingLease, MappingRead, View},
    Access, ExecutionState, HardwarePublication, HardwareStorage, HardwareWrites, MemoryError,
    PageWait,
};
use trames_shared::{state::Slot, sync::RwLock};

struct Walkers {
    active: [bool; CPUS],
    count: usize,
    #[cfg(session_write_probe)]
    root: u64,
    drained: Option<Arc<PageWait>>,
}
impl Default for Walkers {
    fn default() -> Self {
        Self {
            active: [false; CPUS],
            count: 0,
            #[cfg(session_write_probe)]
            root: 0,
            drained: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Space {
    tables: RwLock<Option<Tables>>,
    walkers: Slot<Walkers>,
}

fn busy(va: u64) -> impl FnOnce(Arc<dyn trames_shared::ResourceWait>) -> MemoryError {
    move |wait| PageWait::resource(wait).fault(va)
}

impl Space {
    // The table writer excludes new registrations. An older snapshot may
    // still be running. Queue the retry on the last local TLB retirement.
    fn require_detached(&self, pc: u64) -> Result<(), MemoryError> {
        if self.walkers.with(|w| w.count == 0) {
            return Ok(());
        }
        let next = Arc::new(PageWait::default());
        let wait = self
            .walkers
            .with(|w| (w.count != 0).then(|| w.drained.get_or_insert(next).clone()));
        match wait {
            Some(wait) => Err(wait.fault(pc)),
            None => Ok(()),
        }
    }

    fn detach(&self, cpu: usize) {
        arch::detach();
        let wait = self.walkers.with(|w| {
            assert!(core::mem::replace(&mut w.active[cpu], false));
            w.count -= 1;
            if w.count == 0 {
                w.drained.take()
            } else {
                None
            }
        });
        if let Some(wait) = wait {
            wait.finish();
        }
    }

    // Called under the mm writer or after the original Session joined the mm.
    fn joined(&self, update: impl FnOnce(&mut Tables)) {
        let mut slot = self.tables.try_write().expect("joined address space");
        assert!(self.walkers.with(|w| w.count == 0));
        if let Some(tables) = slot.as_mut() {
            update(tables);
        }
    }

    pub(super) fn publish(&self, view: &View, pc: u64) -> Result<(), MemoryError> {
        let slot = self.tables.read_or_wait().map_err(busy(pc))?;
        slot.as_ref().expect("active root").writes.publish(view)
    }

    pub(crate) fn fault(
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
            extras[extra_count] = Some((next, extra));
            extra_count += 1;
            next = next.saturating_add(4096);
        }
        let mut slot = self.tables.write_or_wait().map_err(busy(va))?;
        let tables = slot.as_mut().expect("active root");
        tables.map_batch(va, access, grant, prefault_access, &mut extras[..extra_count])
    }
}

impl ExecutionState for Space {
    fn concurrent_mappings(&self) -> bool {
        true
    }
    fn invalidate_mappings(&self, range: Range<u64>) -> Result<u64, MemoryError> {
        // edit_anonymous_live holds the exclusive mapping gate. Every
        // walker retired its local TLB before releasing admission. If the
        // writer cannot enter, Session quiesces the affected mm in Guest.
        // Only private anonymous leaves are eligible. Keep unrelated
        // unharvested file writes in the shared journal.
        #[cfg(session_write_probe)]
        session::local().mapping_edits.fetch_add(1, Relaxed);
        self.joined(|tables| tables.withdraw(core::iter::once(range.clone())));
        Ok(0)
    }
    fn complete_mapping_edit(&self, generation: u64) -> Result<(), MemoryError> {
        // Withdrawal is synchronous, including the single-CPU ASID flush.
        debug_assert_eq!(generation, 0);
        Ok(())
    }
    fn invalidate_instructions(&self) {
        arch::sync_code();
    }
    fn harvest_hardware_writes(&self, mark: &mut dyn FnMut(u64)) {
        self.joined(|tables| {
            // A dormant root may still describe an older mapping generation.
            if tables.pending.swap(false, Relaxed) {
                tables.harvest(mark);
            }
        });
    }
    fn reclaim_joined_translations(&self) -> bool {
        let mut slot = self.tables.try_write().expect("joined address space");
        assert!(self.walkers.with(|w| w.count == 0));
        let old = slot.take();
        drop(slot);
        if let Some(tables) = old {
            assert!(!tables.pending.load(Relaxed));
            drop(tables);
        }
        true
    }
    fn release_joined_mappings(&self, range: Range<u64>) {
        self.joined(|tables| {
            // Sleeping CPUs may not reenter for a long time. Return their
            // pins now, but leave version and publication validation intact.
            assert!(!tables.pending.load(Relaxed));
            tables.withdraw(core::iter::once(range.clone()));
        });
    }
}
// Mirror just the populated descriptors. Keys are full virtual prefixes,
// not truncated indices, so a single journal interval can cross every
// level of the tree. No walk or allocation proportional to a VMA hole.
struct Level<T, const SHIFT: u32> {
    page: Page,
    children: BTreeMap<u64, T>,
}
impl<T, const SHIFT: u32> Level<T, SHIFT> {
    fn new() -> Result<Self, MemoryError> {
        Ok(Self {
            page: Page::new()?,
            children: BTreeMap::new(),
        })
    }
    fn slot(&self, va: u64) -> *mut u64 {
        self.page
            .pointer()
            .cast::<u64>()
            .wrapping_add(((va >> SHIFT) & 511) as usize)
    }
}
impl<T, const SHIFT: u32, const NEXT: u32> Level<Level<T, NEXT>, SHIFT> {
    fn descend(&mut self, va: u64) -> Result<&mut Level<T, NEXT>, MemoryError> {
        use alloc::collections::btree_map::Entry;
        let slot = self.slot(va);
        match self.children.entry(va >> SHIFT) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let next = entry.insert(Level::new()?);
                // SAFETY: only this writer installs a branch. Publish the
                // initialized, pinned zero page before a peer can walk it.
                unsafe { &*slot.cast::<core::sync::atomic::AtomicU64>() }.store(
                    next.page.physical_address() | arch::BRANCH,
                    core::sync::atomic::Ordering::Release,
                );
                Ok(next)
            }
        }
    }
}
trait Revoke {
    /// Called only while detached. True releases the descriptor and its pin.
    fn revoke(&mut self, range: &Range<u64>) -> bool;
}
impl Revoke for Arc<dyn HardwareStorage> {
    fn revoke(&mut self, _: &Range<u64>) -> bool {
        true
    }
}
impl<T: Revoke, const SHIFT: u32> Revoke for Level<T, SHIFT> {
    fn revoke(&mut self, range: &Range<u64>) -> bool {
        debug_assert!(!range.is_empty());
        let keys = (range.start >> SHIFT)..=((range.end - 1) >> SHIFT);
        let page = self.page.pointer().cast::<u64>();
        for (key, child) in self
            .children
            .extract_if(keys, |_, child| child.revoke(range))
        {
            // SAFETY: all walkers detached and retired translations.
            // The mm writer excludes concurrent installation.
            unsafe { page.add((key & 511) as usize).write_volatile(0) };
            drop(child);
        }
        self.children.is_empty()
    }
}
type Leaves = Level<Arc<dyn HardwareStorage>, 12>;
type Root = Level<Level<Level<Leaves, 21>, 30>, 39>;

pub(crate) struct Tables {
    root: Root,
    writes: HardwareWrites,
    pending: AtomicBool,
    version: u64,
    publication: HardwarePublication,
}
impl Tables {
    pub(crate) fn root_address(&self) -> u64 {
        self.root.page.physical_address()
    }
    fn new(view: &View) -> Result<Self, MemoryError> {
        let root = Root::new()?;
        arch::init_root(&root.page);
        Ok(Self {
            root,
            writes: HardwareWrites::with_dirty_tracking(),
            pending: AtomicBool::new(false),
            version: view.hardware_view_version().0,
            publication: view.hardware_publication(),
        })
    }
    fn harvest(&self, mark: &mut dyn FnMut(u64)) {
        use core::sync::atomic::AtomicU64;
        let mut chunks = self.writes.tracked_chunks().peekable();
        if chunks.peek().is_none() {
            return;
        }
        // amd64 already switched CR3. On ARM a single CPU may still cache
        // this detached ASID. Flush it before rearming any write faults.
        self.quiesce();
        for (base, mask) in chunks {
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
            let leaves = self
                .root
                .children
                .get(&(base >> 39))
                .and_then(|l| l.children.get(&(base >> 30)))
                .and_then(|l| l.children.get(&(base >> 21)))
                .expect("tracked writer has a retained leaf table");
            let page = leaves.page.pointer().cast::<AtomicU64>();
            trames_execution::memory::dirty::harvest_chunk(
                base,
                mask,
                |index| {
                    // SAFETY: this detached, pinned 4 KiB table contains 512
                    // aligned descriptors. No installers or walkers remain.
                    arch::take_dirty(unsafe { &*page.add(index) })
                },
                mark,
            );
        }
    }
    fn withdraw(&mut self, ranges: impl IntoIterator<Item = Range<u64>>) {
        self.quiesce();
        for range in ranges {
            self.writes.remove_range(range.clone());
            self.root.revoke(&range);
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
        let Some(leaves) = self
            .root
            .children
            .get_mut(&(base >> 39))
            .and_then(|level| level.children.get_mut(&(base >> 30)))
            .and_then(|level| level.children.get_mut(&(base >> 21)))
        else {
            return;
        };
        if let Some(old) = leaves.children.remove(&(base >> 12)) {
            // SAFETY: split holds exclusive mapping admission until return.
            unsafe { Self::install(leaves.slot(base), base, 0, false) };
            self.writes.replace(base, None);
            drop(old);
        }
    }

    fn map_in_leaves(
        leaves: &mut Leaves,
        writes: &mut HardwareWrites,
        pending: &AtomicBool,
        va: u64,
        access: Access,
        grant: HardwareAdmission,
        skip_mapped: bool,
    ) -> Result<(), MemoryError> {
        let p = grant.info.permissions;
        if (!p.read && !p.execute) || (access == Access::Write && !grant.info.writable) {
            return Err(MemoryError::Permission {
                address: va,
                access,
            });
        }
        let key = va >> 12;
        let slot = leaves.slot(va);
        if let Some(old) = leaves.children.get(&key) {
            if skip_mapped {
                return Ok(());
            }
            // No address replacement is legal under concurrent mapping
            // readers. Only a write promotion may change a live descriptor.
            // In particular, a late read fault cannot undo a peer's store.
            assert_eq!(old.physical_address(), grant.owner.physical_address());
            // SAFETY: the leaf table is pinned and writers are serialized.
            if !grant.info.writable || unsafe { Self::writable(slot) } {
                arch::refresh(va);
                return Ok(());
            }
        }
        let leaf = Self::leaf(
            grant.owner.physical_address(),
            p.read,
            grant.info.writable,
            p.execute,
        );
        if !arch::HARDWARE_DIRTY && grant.write.as_ref().is_some_and(|w| w.needs_publication()) {
            pending.store(true, Relaxed);
        }
        writes.replace(va & !4095, grant.write);
        leaves.children.entry(key).or_insert(grant.owner);
        // SAFETY: physical pin and writer membership precede permission.
        unsafe { Self::install(slot, va, leaf, p.execute) };
        Ok(())
    }

    fn map_batch(
        &mut self,
        va: u64,
        access: Access,
        grant: HardwareAdmission,
        prefault_access: Access,
        extras: &mut [Option<(u64, HardwareAdmission)>],
    ) -> Result<(), MemoryError> {
        let leaves = self.root.descend(va)?.descend(va)?.descend(va)?;
        Self::map_in_leaves(
            leaves,
            &mut self.writes,
            &self.pending,
            va,
            access,
            grant,
            false,
        )?;
        for item in extras.iter_mut() {
            if let Some((next, extra)) = item.take() {
                let _ = Self::map_in_leaves(
                    leaves,
                    &mut self.writes,
                    &self.pending,
                    next,
                    prefault_access,
                    extra,
                    true,
                );
            }
        }
        Ok(())
    }
}

pub(super) struct Active {
    cpu: usize,
    pub(super) space: Arc<Space>,
    pub(super) lease: MappingLease,
    version: u64,
    publication: HardwarePublication,
}
impl Drop for Active {
    fn drop(&mut self) {
        debug_assert_eq!(self.cpu, session::trames_guest_cpu());
        // The mapping permit drops after local hardware retirement.
        self.space.detach(self.cpu);
    }
}
impl Active {
    pub(super) fn matches(&self, view: &View) -> bool {
        self.lease.covers(view)
            && self.version == view.hardware_view_version().0
            && view.hardware_publication_matches(&self.publication)
    }
    pub(super) fn install(view: &mut View, pc: u64) -> Result<Self, MemoryError> {
        let lease = MappingLease::acquire(view).map_err(|wait| wait.fault(pc))?;
        view.refresh_mappings();
        let space = view
            .execution_state::<Space>()
            .ok_or(MemoryError::InvalidRange)?;
        let cpu = session::trames_guest_cpu();
        // A table read/write loan spans validation through registration.
        // Hardware execution itself holds only the mapping admission.
        let activate = |tables: &Tables| {
            #[cfg(session_write_probe)]
            let root = tables.root_address();
            space.walkers.with(|w| {
                #[cfg(session_write_probe)]
                if w.count == 0 {
                    w.root = root;
                } else {
                    assert_eq!(w.root, root, "concurrent walkers must share a root");
                    session::local().shared_roots.fetch_add(1, Relaxed);
                }
                assert!(!core::mem::replace(&mut w.active[cpu], true));
                w.count += 1;
            });
            if arch::HARDWARE_DIRTY {
                tables.pending.store(true, Relaxed);
            }
            tables.activate();
            #[cfg(session_write_probe)]
            session::local().installs.fetch_add(1, Relaxed);
            (tables.version, tables.publication)
        };
        let current = |tables: &Tables| {
            tables.version == view.hardware_view_version().0
                && view.hardware_publication_matches(&tables.publication)
        };
        let slot = space.tables.read_or_wait().map_err(busy(pc))?;
        let retained = slot.as_ref().filter(|t| current(t)).map(activate);
        drop(slot);
        let (version, publication) = if let Some(identity) = retained {
            identity
        } else {
            let mut slot = space.tables.write_or_wait().map_err(busy(pc))?;
            if !slot.as_ref().is_some_and(current) {
                space.require_detached(pc)?;
                if !slot.as_mut().is_some_and(|t| t.synchronize(view)) {
                    *slot = None;
                    *slot = Some(Tables::new(view)?);
                }
            }
            activate(slot.as_ref().unwrap())
        };
        Ok(Self {
            cpu,
            space,
            lease,
            version,
            publication,
        })
    }
}
