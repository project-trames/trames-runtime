// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous missing faults share the original mm and PageWait with CPU,
//! native and syscall users. No execution thread waits inside this resource.
use crate::*;
use alloc::sync::Weak;
use core::sync::atomic::AtomicBool;
use trames_shared::{intervals::Index, state::Catalog};
mod pending;
use pending::Pending;
#[cfg(test)]
mod tests;

trames_shared::thread_local! {
    static USER: Cell<bool> = const { Cell::new(false) };
    static RESOLVING: Cell<bool> = const { Cell::new(false) };
}
pub struct UserAccessScope(bool, core::marker::PhantomData<alloc::rc::Rc<()>>);
impl UserAccessScope {
    #[inline]
    pub fn for_memory(memory: &impl CpuMemory) -> Option<Self> {
        memory.userfaults_active().then(Self::enter)
    }
    #[inline]
    pub fn enter() -> Self {
        Self(USER.with(|v| v.replace(true)), core::marker::PhantomData)
    }
}
impl Drop for UserAccessScope {
    #[inline]
    fn drop(&mut self) {
        USER.with(|v| v.set(self.0));
    }
}
struct Resolving(bool);
impl Drop for Resolving {
    fn drop(&mut self) {
        RESOLVING.with(|v| v.set(self.0));
    }
}

#[derive(Default)]
pub(super) struct Faults(Catalog<State>, AtomicBool);
#[derive(Clone, Default)]
struct State {
    ranges: Index<Registration>,
    present: Index<()>,
    pending: Pending<Event>,
}
#[derive(Clone)]
struct Registration {
    end: u64,
    id: u64,
    file: Weak<UserfaultFile>,
}
pub(super) struct InPlace {
    ranges: Vec<(u64, Registration)>,
    present: Vec<u64>,
    old_end: u64,
    new_end: u64,
}
struct Event {
    page: u64,
    write: bool,
    id: u64,
    faults: Weak<Faults>,
    sequence: trames_shared::Published<u64>,
    detached: AtomicBool,
    wait: trames_shared::Published<Weak<PageWait>>,
    changed: Arc<trames_shared::Readiness>,
    allocation: CgroupMemoryContext,
}
pub struct UserfaultFile {
    id: u64,
    report: MemoryReport,
    // The descriptor only needs a subscription after it owns a range. The
    // original mm remains the authority, including foreign UNREGISTER.
    faults: trames_shared::Published<Arc<Faults>>,
    user_only: bool,
    initialized: AtomicBool,
    changed: Arc<trames_shared::Readiness>,
    epoch: AtomicU64,
    allocation: CgroupMemoryContext,
}
impl State {
    fn registration(&self, page: u64) -> Option<&Registration> {
        self.ranges
            .range(..=page)
            .next_back()
            .map(|(_, r)| r)
            .filter(|r| page < r.end)
    }
    fn split(&mut self, start: u64, end: u64, owner: Option<u64>) {
        let keys: Vec<_> = self
            .ranges
            .range(..end)
            .filter_map(|(&a, r)| (r.end > start && owner.is_none_or(|id| id == r.id)).then_some(a))
            .collect();
        for a in keys {
            let r = self.ranges.remove(&a).unwrap();
            if r.end > end {
                self.ranges.insert(end, r.clone());
            }
            if a < start {
                self.ranges.insert(a, Registration { end: start, ..r });
            }
        }
    }
    fn forget(&mut self, start: u64, end: u64) {
        let keys: Vec<_> = self
            .present
            .range(start..end)
            .map(|(&page, _)| page)
            .collect();
        for key in keys {
            self.present.remove(&key);
        }
    }
}
impl Faults {
    fn update_ranges<R>(&self, edit: impl Fn(&mut State) -> R) -> R {
        self.0.edit_and_publish(edit, |state| {
            self.1.store(!state.ranges.is_empty(), Ordering::Relaxed)
        })
    }
    #[inline]
    pub(super) fn active(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }
    /// Registrations are disjoint. Only the last interval starting before
    /// the end can overlap the access. An empty registry takes no loan.
    pub(super) fn intersects(&self, start: u64, end: u64) -> bool {
        start < end
            && self.active()
            && self.0.inspect(|state| {
                state
                    .ranges
                    .range(..end)
                    .next_back()
                    .is_some_and(|(_, r)| r.end > start)
            })
    }
    pub(super) fn missing(&self, page: u64) -> bool {
        self.active()
            && self.0.inspect(|state| {
                !state.present.contains_key(&page)
                    && state
                        .registration(page)
                        .is_some_and(|r| r.file.strong_count() != 0)
            })
    }
    pub(super) fn in_place(&self, start: u64, old_end: u64, new_end: u64) -> InPlace {
        self.0.inspect(|state| InPlace {
            ranges: state
                .ranges
                .range(..old_end)
                .filter_map(|(&a, r)| (r.end > start).then_some((a.max(start), r.clone())))
                .collect(),
            present: state
                .present
                .range(start..old_end.min(new_end))
                .map(|(&page, _)| page)
                .collect(),
            old_end,
            new_end,
        })
    }
    pub(super) fn restore_in_place(&self, saved: InPlace) {
        self.update_ranges(|state| {
            for (a, range) in &saved.ranges {
                let end = if range.end == saved.old_end {
                    saved.new_end
                } else {
                    range.end.min(saved.new_end)
                };
                if *a < end && range.file.strong_count() != 0 {
                    state.ranges.insert(
                        *a,
                        Registration {
                            end,
                            ..range.clone()
                        },
                    );
                }
            }
            for &page in &saved.present {
                if state.registration(page).is_some() {
                    state.present.insert(page, ());
                }
            }
        });
    }
    pub(super) fn check(self: &Arc<Self>, address: u64, access: Access) -> Result<(), MemoryError> {
        if !self.active() || RESOLVING.with(Cell::get) {
            return Ok(());
        }
        let page = address & !(PAGE_SIZE - 1);
        loop {
            let file = self.0.inspect(|state| {
                if state.present.contains_key(&page) {
                    return None;
                }
                state.registration(page)?.file.upgrade()
            });
            let Some(file) = file else {
                return Ok(());
            };
            if file.user_only && !USER.with(Cell::get) {
                return Err(MemoryError::Bus(address));
            }
            let event = Arc::new(Event {
                page,
                write: access == Access::Write,
                id: file.id,
                faults: Arc::downgrade(self),
                sequence: Default::default(),
                detached: AtomicBool::new(false),
                wait: Default::default(),
                changed: file.changed.clone(),
                allocation: CgroupMemoryContext::capture(),
            });
            let wait = PageWait::resource(event.clone());
            let _ = event.wait.set(Arc::downgrade(&wait));
            // Check registration and presence again when publishing both
            // indices. A fill or unregister cannot miss an accepted waiter.
            let key = self.0.edit(|state| {
                if state.present.contains_key(&page) || state.registration(page)?.id != file.id {
                    return None;
                }
                Some(state.pending.submit(page, file.id, &event))
            });
            if let Some(key) = key {
                let _ = event.sequence.set(key);
                file.changed();
                return Err(wait.fault(address));
            }
        }
    }

    pub(super) fn remove(&self, start: u64, end: u64, unregister: bool, owner: Option<u64>) {
        let events = self.update_ranges(|state| {
            if let Some(owner) = owner {
                let owned: Vec<_> = state
                    .ranges
                    .range(..end)
                    .filter_map(|(&a, r)| {
                        (r.end > start && r.id == owner).then_some((a.max(start), r.end.min(end)))
                    })
                    .collect();
                for (a, b) in owned {
                    state.forget(a, b);
                }
            } else {
                state.forget(start, end);
            }
            if unregister {
                state.split(start, end, owner);
            }
            state.pending.resolve(start, end, owner, true)
        });
        Event::finish(events);
    }
    fn filled(&self, page: u64, owner: u64, wake: bool) {
        let events = self.0.edit(|state| {
            if state.registration(page).is_none_or(|r| r.id != owner) {
                return Vec::new();
            }
            state.present.insert(page, ());
            state
                .pending
                .resolve(page, page + PAGE_SIZE, Some(owner), wake)
        });
        Event::finish(events);
    }
}
impl Event {
    fn finish(events: Vec<Weak<Self>>) {
        for event in events.into_iter().filter_map(|e| e.upgrade()) {
            event.detached.store(true, Ordering::Relaxed);
            if let Some(wait) = event.wait.get().and_then(Weak::upgrade) {
                wait.finish();
            }
        }
    }
}
impl trames_shared::ResourceWait for Event {
    fn event_only(&self) -> bool {
        true
    }
    fn ready(&self) -> bool {
        false
    }
    fn subscribe(&self, _: &Arc<trames_shared::IoSignal>) -> Vec<trames_shared::IoSubscription> {
        Vec::new()
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        let Some(&key) = self.sequence.get() else {
            return;
        };
        if !self.detached.load(Ordering::Relaxed) {
            if let Some(faults) = self.faults.upgrade() {
                faults
                    .0
                    .edit(|state| state.pending.cancel(self.page, self.id, key));
            }
        }
        self.changed.notify_atomic();
    }
}
impl UserfaultFile {
    fn changed(&self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_atomic();
    }
    pub fn initialized(&self) -> bool {
        self.initialized.load(Ordering::Relaxed)
    }
    pub fn initialize(&self) -> Result<(), u32> {
        self.initialized
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .map(|_| self.changed())
            .map_err(|_| 22)
    }
    pub fn poll(&self, events: u16, nonblocking: bool) -> (u16, [u64; 2]) {
        let ready = if !self.initialized() || !nonblocking {
            8
        } else if self
            .faults
            .get()
            .is_some_and(|faults| faults.0.inspect(|state| state.pending.ready(self.id)))
        {
            events & 1
        } else {
            0
        };
        (ready, [self.epoch.load(Ordering::Relaxed), 0])
    }
    pub fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        self.changed.subscribe(signal)
    }
    pub fn read(&self, count: usize) -> Result<Vec<u8>, u32> {
        if !self.initialized() || count < 32 {
            return Err(22);
        }
        let events = self
            .faults
            .get()
            .ok_or(11u32)?
            .0
            .edit(|state| state.pending.read(self.id, count / 32));
        let mut out = Vec::with_capacity(events.len() * 32);
        for event in events {
            let mut msg = [0; 32];
            msg[0] = 0x12;
            msg[8..16].copy_from_slice(&u64::from(event.write).to_le_bytes());
            msg[16..24].copy_from_slice(&event.page.to_le_bytes());
            out.extend_from_slice(&msg);
        }
        if out.is_empty() {
            Err(11)
        } else {
            Ok(out)
        }
    }
    pub fn range(start: u64, len: u64) -> Result<u64, u32> {
        if !start.is_multiple_of(PAGE_SIZE) || len == 0 || !len.is_multiple_of(PAGE_SIZE) {
            return Err(22);
        }
        start
            .checked_add(len)
            .filter(|&end| end <= ADDRESS_LIMIT)
            .ok_or(22)
    }
    pub fn register(self: &Arc<Self>, start: u64, len: u64) -> Result<Arc<MmControl>, u32> {
        let end = Self::range(start, len)?;
        let file = self.clone();
        self.report.submit_control(move |memory| {
            memory.check_mapped_range(start, end).map_err(|_| 12u32)?;
            // Only private anonymous missing faults are advertised. Shared,
            // minor and WP registration are deliberately not negotiated.
            let mut at = start;
            while at < end {
                if let Some((_, range)) = memory.owner.anonymous.containing(at) {
                    if range.template.page.backing.is_some() {
                        return Err(22);
                    }
                    at = range.end.min(end);
                } else {
                    let page = memory.page_for_access_unchecked(at).ok_or(12u32)?;
                    if page.backing.is_some() {
                        return Err(22);
                    }
                    at += PAGE_SIZE;
                }
            }
            if memory.owner.mm.userfaults.as_ref().is_some_and(|faults| {
                faults.0.inspect(|state| {
                    state
                        .ranges
                        .range(..end)
                        .any(|(_, r)| r.end > start && r.id != file.id)
                })
            }) {
                return Err(16);
            }
            let mut present: BTreeSet<u64> = memory
                .owner
                .pages
                .range(start..end)
                .filter_map(|(&a, &i)| {
                    memory.owner.frames[i]
                        .as_ref()
                        .unwrap()
                        .charge
                        .present()
                        .then_some(a)
                })
                .collect();
            // The sparse store already enumerates every present charge,
            // including native subpages. Wrappers do not own residency.
            present.extend(
                memory
                    .owner
                    .anonymous
                    .populated()
                    .into_iter()
                    .filter(|&a| a >= start && a < end),
            );
            // The first transition revokes native mappings and joins old
            // readers. Publish to the file before any event can be enqueued.
            let faults = memory.registration_target()?;
            let attached = file.faults.get_or_publish(|| faults.clone());
            debug_assert!(Arc::ptr_eq(attached, faults));
            faults.update_ranges(|state| {
                for &page in &present {
                    state.present.insert(page, ());
                }
                state.split(start, end, Some(file.id));
                state.ranges.insert(
                    start,
                    Registration {
                        end,
                        id: file.id,
                        file: Arc::downgrade(&file),
                    },
                );
            });
            memory.invalidate_translations();
            #[cfg(any(feature = "software-execution", test))]
            {
                memory.owner.software_cache = None;
            }
            Ok(((1u64 << 2) | (1 << 3) | (1 << 4)).to_le_bytes().to_vec())
        })
    }
    pub fn unregister(self: &Arc<Self>, start: u64, len: u64) -> Result<Arc<MmControl>, u32> {
        let end = Self::range(start, len)?;
        let file = self.clone();
        self.report.submit_control(move |memory| {
            if !memory
                .owner
                .mm
                .region_layout
                .read()
                .index
                .overlapping(start, end)
                .next()
                .is_some()
            {
                return Err(22);
            }
            // Keep the requesting file alive through the original mm edit.
            // UNREGISTER also covers registrations by a different fd.
            let _requester = file;
            if let Some(faults) = &memory.owner.mm.userfaults {
                faults.remove(start, end, true, None);
                memory.invalidate_translations();
                #[cfg(any(feature = "software-execution", test))]
                {
                    memory.owner.software_cache = None;
                }
            }
            Ok(Vec::new())
        })
    }
    pub fn wake(&self, start: u64, len: u64) -> Result<(), u32> {
        let end = Self::range(start, len)?;
        if let Some(faults) = self.faults.get() {
            let events = faults
                .0
                .edit(|state| state.pending.resolve(start, end, Some(self.id), true));
            Event::finish(events);
        }
        self.changed();
        Ok(())
    }
    pub fn fill(
        self: &Arc<Self>,
        address: u64,
        bytes: Option<Vec<u8>>,
        wake: bool,
    ) -> Result<Arc<MmControl>, u32> {
        Self::range(address, PAGE_SIZE)?;
        if bytes
            .as_ref()
            .is_some_and(|bytes| bytes.len() != PAGE_SIZE as usize)
        {
            return Err(22);
        }
        let file = self.clone();
        self.report.submit_deferred_control(move |memory| {
            // Only choose the allocation context before copying. The set
            // of events to wake is determined when the PTE is published.
            let faults = file.faults.get().ok_or(2u32)?;
            let first = faults.0.inspect(|state| {
                if state.registration(address).is_none_or(|r| r.id != file.id) {
                    return Err(2u32);
                }
                if state.present.contains_key(&address) {
                    return Err(17u32);
                }
                Ok(state.pending.first(address))
            })?;
            let allocation =
                first.map_or_else(|| file.allocation.clone(), |e| e.allocation.clone());
            let _allocation = allocation.enter();
            let _resolving = Resolving(RESOLVING.with(|v| v.replace(true)));
            // Install bytes even in a read-only VMA, as UFFDIO_COPY does. The
            // original page and physical charge remain canonical for every View.
            if let Some(mut data) = bytes {
                memory
                    .forced_bytes(address, &mut data, true)
                    .map_err(|e| match e {
                        MemoryError::Pending(fault) => ControlError::Pending(fault.wait),
                        MemoryError::Limit => ControlError::Errno(12),
                        _ => ControlError::Errno(14),
                    })?;
            } else {
                let entry = memory.translation(address).ok_or(2u32)?;
                memory.translated_page(entry).charge.note_zero_read();
            }
            faults.filled(address, file.id, wake);
            memory.invalidate_translations();
            file.changed();
            Ok(Vec::new())
        })
    }
}
impl Drop for UserfaultFile {
    fn drop(&mut self) {
        if let Some(faults) = self.faults.get() {
            faults.remove(0, ADDRESS_LIMIT, true, Some(self.id));
        }
    }
}
impl Memory {
    pub fn userfaultfd(&mut self, user_only: bool) -> Arc<UserfaultFile> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().userfaultfd(user_only);
        }
        let report = self.memory_report();
        Arc::new(UserfaultFile {
            id: new_backing_identity(),
            report,
            faults: Default::default(),
            user_only,
            initialized: AtomicBool::new(false),
            changed: Arc::default(),
            epoch: AtomicU64::new(0),
            allocation: CgroupMemoryContext::capture_live(),
        })
    }
    fn registration_target(&mut self) -> Result<&Arc<Faults>, u32> {
        if self.owner.mm.userfaults.is_none() {
            let target = crate::fork::try_arc(Faults::default()).map_err(|_| 12u32)?;
            self.set_native_control(None, Some(true))
                .map_err(|_| 11u32)?;
            let mm = Arc::get_mut(&mut self.owner.mm).ok_or(11u32)?;
            mm.userfaults = Some(target);
        }
        Ok(self.owner.mm.userfaults.as_ref().unwrap())
    }
}

impl Mm {
    #[inline]
    pub(super) fn check_userfault(&self, address: u64, access: Access) -> Result<(), MemoryError> {
        if let Some(faults) = self.userfaults.as_ref() {
            faults.check(address, access)?;
        }
        Ok(())
    }
}
