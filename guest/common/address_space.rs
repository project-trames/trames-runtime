// SPDX-License-Identifier: GPL-3.0-or-later
//! One hardware root per Linux mm. A short mapping reader covers table
//! installation. Actual user access is a revocable per-CPU registration.
//! No mapping reader or table loan crosses user entry or a scheduling point.
use super::{arch, session, Page, CPUS};
use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, vec::Vec};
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
use residency::{Branch, Pin};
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
        tables.map_batch(
            va,
            access,
            grant,
            prefault_access,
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
        let retired = core::cell::RefCell::new(Vec::new());
        let defer = !arch::BROADCAST_REVOKE && self.users.any_except(None);
        let removed = tables.remove(ranges, defer.then_some(&retired));
        if !defer {
            return Ok(0.into());
        }
        let generation = tables.root.page.generation();
        drop(slot);
        if !removed {
            // Another writer may still be waiting for this same translation.
            // Join its barrier without invalidating or kicking a new user.
            return Ok(MappingWithdrawal {
                generation: 0,
                wait: self.users.pending(),
            });
        }
        let wait = self.users.withdraw(retired.into_inner());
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
    fn harvest_hardware_writes(&self, mark: &mut dyn FnMut(u64)) {
        self.joined(|tables| {
            // A dormant root may still describe an older mapping generation.
            if tables.root.page.pending.swap(false, Relaxed) {
                tables.harvest(mark);
            }
        });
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
            assert!(!tables.root.page.pending.load(Relaxed));
            drop(tables);
        }
        true
    }
    fn release_joined_mappings(&self, range: Range<u64>) {
        self.joined(|tables| {
            // Sleeping CPUs may not reenter for a long time. Return their
            // pins now, but leave version and publication validation intact.
            assert!(!tables.root.page.pending.load(Relaxed));
            tables.withdraw(core::iter::once(range.clone()));
        });
    }
}
// The sparse index owns the populated descriptors. The root alone has a
// lifetime beyond its mm. Never retain user storage in a dormant CPU token.
trait PageOwner {
    fn frame(&self) -> &Page;
}
impl PageOwner for Arc<Pin> {
    fn frame(&self) -> &Page {
        &self.page
    }
}
impl PageOwner for Box<Branch> {
    fn frame(&self) -> &Page {
        &self.page
    }
}

struct Level<T, const SHIFT: u32, P = Box<Branch>> {
    page: P,
    children: BTreeMap<u64, T>,
}
impl<T, const SHIFT: u32, P: PageOwner> Level<T, SHIFT, P> {
    fn slot(&self, va: u64) -> *mut u64 {
        self.page
            .frame()
            .pointer()
            .cast::<u64>()
            .wrapping_add(((va >> SHIFT) & 511) as usize)
    }
    fn keys(range: &Range<u64>) -> core::ops::RangeInclusive<u64> {
        debug_assert!(!range.is_empty());
        (range.start >> SHIFT)..=((range.end - 1) >> SHIFT)
    }
}
impl<T, const SHIFT: u32, const NEXT: u32, P: PageOwner> Level<Level<T, NEXT>, SHIFT, P> {
    fn descend(&mut self, pin: &Pin, va: u64) -> Result<&mut Level<T, NEXT>, MemoryError> {
        use alloc::collections::btree_map::Entry;
        let slot = self.slot(va);
        match self.children.entry(va >> SHIFT) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let next = entry.insert(Level {
                    page: pin.branch(NEXT)?,
                    children: BTreeMap::new(),
                });
                // SAFETY: only this writer installs a branch. Publish the
                // initialized, pinned zero page before a peer can walk it.
                unsafe { &*slot.cast::<core::sync::atomic::AtomicU64>() }.store(
                    next.page.frame().physical_address() | arch::BRANCH,
                    core::sync::atomic::Ordering::Release,
                );
                Ok(next)
            }
        }
    }
}

// A branch must not reenter the same-level cache while any CPU could
// follow it from an obsolete parent. Once old *users* have left, Pin still
// delays reuse outside this root until dormant translations have flushed.
enum Retired {
    Data {
        _storage: Arc<dyn HardwareStorage>,
    },
    Branch {
        pin: Arc<Pin>,
        page: Option<Box<Branch>>,
        shift: u32,
    },
}
impl Drop for Retired {
    fn drop(&mut self) {
        if let Self::Branch { pin, page, shift } = self {
            pin.retire(page.take().unwrap(), *shift);
        }
    }
}

struct Retirement<'a> {
    pin: &'a Arc<Pin>,
    held: Option<&'a core::cell::RefCell<Vec<Retired>>>,
}

// Break populated descriptors, publish a hardware barrier, then return
// pins to their owner or transfer them into a pending acknowledgement.
trait Revoke {
    fn clear(&self, ranges: &[Range<u64>], changed: &mut bool) -> bool;
    fn prune(&mut self, range: &Range<u64>, retirement: &Retirement<'_>) -> bool;
    fn retire(self, retirement: &Retirement<'_>);
}
impl Revoke for Arc<dyn HardwareStorage> {
    fn clear(&self, _: &[Range<u64>], _: &mut bool) -> bool {
        true
    }
    fn prune(&mut self, _: &Range<u64>, _: &Retirement<'_>) -> bool {
        true
    }
    fn retire(self, retirement: &Retirement<'_>) {
        if let Some(held) = retirement.held {
            held.borrow_mut().push(Retired::Data { _storage: self });
        }
    }
}
impl<T: Revoke, const SHIFT: u32, P: PageOwner> Level<T, SHIFT, P> {
    fn clear_entries(&self, ranges: &[Range<u64>], changed: &mut bool) -> bool {
        let mut remaining = self.children.len();
        // Source and destination can be the last two leaves in one branch.
        // Count both before deciding whether to break its parent descriptor.
        // Keys are full virtual page numbers, so a child can filter the same
        // two intervals without walking the mappings in between.
        for (i, range) in ranges.iter().enumerate() {
            for (&key, child) in self.children.range(Self::keys(range)) {
                if ranges[..i].iter().any(|r| Self::keys(r).contains(&key)) {
                    continue;
                }
                if child.clear(ranges, changed) {
                    // SAFETY: the mm writer excludes concurrent installers.
                    // Retain physical owners through the last old access.
                    let slot = self.slot(key << SHIFT);
                    unsafe { &*slot.cast::<core::sync::atomic::AtomicU64>() }.store(0, Relaxed);
                    *changed = true;
                    remaining -= 1;
                }
            }
        }
        remaining == 0
    }
    fn prune_entries(&mut self, range: &Range<u64>, retirement: &Retirement<'_>) -> bool {
        for (_, child) in self
            .children
            .extract_if(Self::keys(range), |_, child| child.prune(range, retirement))
        {
            child.retire(retirement);
        }
        self.children.is_empty()
    }
}
impl<T: Revoke, const SHIFT: u32> Revoke for Level<T, SHIFT> {
    fn clear(&self, ranges: &[Range<u64>], changed: &mut bool) -> bool {
        self.clear_entries(ranges, changed)
    }
    fn prune(&mut self, range: &Range<u64>, retirement: &Retirement<'_>) -> bool {
        self.prune_entries(range, retirement)
    }
    fn retire(self, retirement: &Retirement<'_>) {
        if let Some(held) = retirement.held {
            held.borrow_mut().push(Retired::Branch {
                pin: retirement.pin.clone(),
                page: Some(self.page),
                shift: SHIFT,
            });
        } else {
            retirement.pin.retire(self.page, SHIFT);
        }
    }
}
type Leaves = Level<Arc<dyn HardwareStorage>, 12>;
type Root = Level<Level<Level<Leaves, 21>, 30>, 39, Arc<Pin>>;

pub(crate) struct Tables {
    root: Root,
    writes: HardwareWrites,
    admission: Arc<Gate<false>>,
    version: u64,
    publication: HardwarePublication,
}
impl Tables {
    fn new(view: &MappingRead<'_>) -> Result<Self, MemoryError> {
        let root = Root {
            page: Pin::new()?,
            children: BTreeMap::new(),
        };
        Ok(Self {
            root,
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
            let leaves = self
                .root
                .children
                .get(&(base >> 39))
                .and_then(|l| l.children.get(&(base >> 30)))
                .and_then(|l| l.children.get(&(base >> 21)))
                .expect("tracked writer has a retained leaf table");
            let page = leaves.page.frame().pointer().cast::<AtomicU64>();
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
            self.root.page.revoke();
        }
    }
    fn remove(
        &mut self,
        ranges: &[Range<u64>],
        held: Option<&core::cell::RefCell<Vec<Retired>>>,
    ) -> bool {
        let mut changed = false;
        self.root.clear_entries(ranges, &mut changed);
        if changed {
            self.root.page.revoke();
            let root = self.root.page.clone();
            for range in ranges {
                self.root
                    .prune_entries(range, &Retirement { pin: &root, held });
            }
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
            // install(0) has invalidated the faulting CPU. An architecture
            // without broadcast must also retire dormant translations here.
            if !arch::BROADCAST_REVOKE {
                self.root.page.revoke();
            }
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
        let pin = self.root.page.clone();
        let leaves = self
            .root
            .descend(&pin, va)?
            .descend(&pin, va)?
            .descend(&pin, va)?;
        Self::map_in_leaves(
            leaves,
            &mut self.writes,
            &pin.pending,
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
                    &pin.pending,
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

impl Drop for Tables {
    fn drop(&mut self) {
        // Dormant CPUs hold only the physical root, never the mm. Leave the
        // supervisor half intact and break the user half before returning
        // any subordinate storage, including on failed full revalidation.
        if Arc::strong_count(&self.root.page) != 1 {
            self.remove(&[0..u64::MAX], None);
        }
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
            && view.mm().uses_execution_state(&self.space)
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
