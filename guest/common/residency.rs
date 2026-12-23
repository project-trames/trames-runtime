// SPDX-License-Identifier: GPL-3.0-or-later
//! A processor may keep its translation context after giving up execution.
//! Only Active authorizes access to user addresses, including from the kernel.
//! Retirement never waits for another processor to leave the scheduler.
#[cfg(session_write_probe)]
use super::session;
use super::{arch, Space, Tables};
use crate::session::{ram, TablePage};
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{
    AtomicBool, AtomicU16, AtomicU64,
    Ordering::{Acquire, Relaxed},
};
use core::{
    ops::{Deref, DerefMut},
    ptr::NonNull,
};
use trames_memory::{HardwarePublication, HardwareStorage, HardwareWriteEntry, MemoryError, Mm};
use trames_shared::state::Slot;

/// Each branch lives in the descriptor of its own physical table page.
/// A dormant CPU could still speculatively follow a cached branch on x86.
/// Until invalidation, keep such pages zeroed or reuse them *only* as tables
/// of the same depth in this same root. Accessed bits are preset. Neither
/// private data pages nor mm, job, or mapping references are retained here.
pub(super) struct Branch {
    pub page: TablePage,
    pub entries: AtomicU16,
    next: Option<Link>,
}

/// Sole ownership moves between an uninstalled table, its parent PTE,
/// deferred retirement, and the root's cleared list. No heap node or
/// separate per-VA index is needed. Never access the link after release.
pub(super) struct Link(NonNull<Branch>);
// SAFETY: equivalent to owning a Branch. Its storage stays at a stable
// address until the uniquely owned TablePage is released.
unsafe impl Send for Link {}
unsafe impl Sync for Link {}
impl Link {
    fn locate(pa: u64, shift: u32) -> NonNull<Branch> {
        let frame = ram::descriptor(pa).expect("authorized table RAM");
        assert_eq!(frame.table_shift(), Some(shift));
        NonNull::new(frame.payload::<Branch>()).unwrap()
    }
    /// The descriptor must belong to a present child protected by the
    /// caller's table loan, which must outlive the returned borrow.
    pub(super) unsafe fn child(_parent: &super::Page, pa: u64, shift: u32) -> &Branch {
        // SAFETY: published by link, only removed by the exclusive writer.
        unsafe { Self::locate(pa, shift).as_ref() }
    }
    /// The caller transfers this sole owner to a previously empty PTE.
    pub(super) fn link(self, slot: &AtomicU64) {
        debug_assert_eq!(slot.load(Relaxed), 0);
        let bits = self.page.physical_address() | arch::BRANCH;
        core::mem::forget(self);
        slot.store(bits, core::sync::atomic::Ordering::Release);
    }
    /// SAFETY: called exactly once for a broken parent PTE, after the
    /// last software walk and before allowing its storage to be reused.
    pub(super) unsafe fn detached(pa: u64, shift: u32) -> Self {
        Self(Self::locate(pa, shift))
    }
}
impl Deref for Link {
    type Target = Branch;
    fn deref(&self) -> &Branch {
        // SAFETY: Link owns an initialized Branch in the page descriptor.
        unsafe { self.0.as_ref() }
    }
}
impl DerefMut for Link {
    fn deref_mut(&mut self) -> &mut Branch {
        // SAFETY: only the sole detached owner can change the cache link.
        unsafe { self.0.as_mut() }
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        // SAFETY: move out BEFORE the allocator can reuse the bitmap.
        // Dropping in place would let field cleanup touch recycled RAM.
        let branch = unsafe { self.0.as_ptr().read() };
        debug_assert!(branch.next.is_none());
        drop(branch);
    }
}

#[derive(Default)]
struct Cleared([Option<Link>; 3]);

impl Cleared {
    fn at(&mut self, shift: u32) -> &mut Option<Link> {
        &mut self.0[((shift - 12) / 9) as usize]
    }
    fn pop(&mut self, shift: u32) -> Option<Link> {
        let head = self.at(shift);
        let mut first = head.take()?;
        *head = first.next.take();
        Some(first)
    }
}
impl Drop for Cleared {
    fn drop(&mut self) {
        // Bounded stack use even after a sparse, multi-gigabyte teardown.
        for head in &mut self.0 {
            while let Some(mut page) = head.take() {
                *head = page.next.take();
                #[cfg(session_write_probe)]
                session::local().translations.freed.fetch_add(1, Relaxed);
            }
        }
    }
}

#[derive(Default)]
struct Holders {
    attached: usize,
    stale: usize,
    cleared: Cleared,
}

pub(super) struct Pin {
    pub page: TablePage,
    pub pending: AtomicBool,
    // Only the serialized mm writer can advance this sequence. The table
    // loan orders admission. Holders serializes retirement with a switch
    // *away* from this root, which need not hold the outgoing loan.
    generation: AtomicU64,
    holders: Slot<Holders>,
}

impl Pin {
    pub fn new() -> Result<Arc<Self>, MemoryError> {
        let page = TablePage::new(39)?;
        arch::init_root(&page);
        Ok(Arc::new(Self {
            page,
            pending: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            holders: Slot::default(),
        }))
    }

    pub fn branch(&self, shift: u32) -> Result<Link, MemoryError> {
        if !arch::BROADCAST_REVOKE {
            if let Some(page) = self.holders.with(|h| h.cleared.pop(shift)) {
                #[cfg(session_write_probe)]
                session::local().translations.freed.fetch_add(1, Relaxed);
                return Ok(page);
            }
        }
        let page = TablePage::new(shift)?;
        let link = Link::locate(page.physical_address(), shift);
        // SAFETY: fresh table with exclusive payload, not yet reachable.
        unsafe {
            link.as_ptr().write(Branch {
                page,
                entries: AtomicU16::new(0),
                next: None,
            });
        }
        Ok(Link(link))
    }

    pub fn retire(&self, mut page: Link, shift: u32) {
        debug_assert_eq!(page.entries.load(Relaxed), 0);
        #[cfg(session_write_probe)]
        session::local().translations.retired.fetch_add(1, Relaxed);
        // The parent descriptor was cleared before this point. No kernel
        // pointer into the old table survives the table writer.
        if !arch::BROADCAST_REVOKE
            && self
                .holders
                .with(|h| {
                    if h.stale == 0 {
                        return Some(page);
                    }
                    let head = h.cleared.at(shift);
                    page.next = head.take();
                    *head = Some(page);
                    None
                })
                .is_none()
        {
            return;
        }
        #[cfg(session_write_probe)]
        session::local().translations.freed.fetch_add(1, Relaxed);
    }

    /// Called after breaking descriptors, before storage reuse. ARM can
    /// complete break-before-make across its shareable domain here. x86
    /// publishes a mandatory reload for every attached CPU. During a live
    /// edit HardwareUsers additionally retains old storage and tables until
    /// every active old user has relinquished access.
    pub fn revoke(&self) {
        if arch::BROADCAST_REVOKE {
            arch::revoke();
        } else {
            self.holders.with(|h| {
                if h.attached != 0 {
                    h.stale = h.attached;
                    let generation = self.generation.load(Relaxed);
                    self.generation
                        .store(generation.checked_add(1).unwrap(), Relaxed);
                }
            });
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Relaxed)
    }

    fn flushed(&self, old: u64, leaving: bool) {
        let ready = self.holders.with(|h| {
            if leaving {
                h.attached -= 1;
            }
            if self.generation.load(Relaxed) == old {
                return None;
            }
            h.stale -= 1;
            (h.stale == 0).then(|| core::mem::take(&mut h.cleared))
        });
        drop(ready);
    }
}

/// A cached validation is keyed by the mm, its table incarnation, the
/// mapping generation and its publication schema. A Weak cannot prolong
/// the lifetime of the mm, and keeps its identity from being reused. The
/// clock alone retains no page, write permission or execution snapshot.
struct Attached {
    space: Weak<Space>,
    incarnation: u64,
    version: u64,
    publication: HardwarePublication,
    root: Arc<Pin>,
    seen: u64,
    writes: HardwareWriteEntry,
}
impl Attached {
    fn matches(&self, mm: &Mm) -> bool {
        self.version == mm.hardware_generation()
            && mm.hardware_publication_matches(&self.publication)
    }
    fn resume(&mut self) {
        let generation = self.root.generation();
        if self.seen == generation {
            #[cfg(all(session_scatter_probe, session_write_probe))]
            if session::local().translations.hits.load(Relaxed) == 0 {
                session::withdraw_test_alias();
            }
            arch::retain();
            #[cfg(session_write_probe)]
            session::local().translations.hits.fetch_add(1, Relaxed);
        } else {
            arch::activate(self.root.page.physical_address(), false);
            self.root.flushed(self.seen, false);
            self.seen = generation;
            #[cfg(session_write_probe)]
            session::local().translations.revoked.fetch_add(1, Relaxed);
        }
    }
}

/// Owned by the original worker on this CPU. No borrowed execution state.
#[derive(Default)]
pub(in super::super) struct Resident(Option<Attached>);

impl Resident {
    pub(super) fn matches(&self, mm: &Mm) -> bool {
        self.0.as_ref().is_some_and(|active| active.matches(mm))
    }

    // The CPU, not a parked bit in an old mm, owns the installed root.
    pub(super) fn installed(&self, space: &Space) -> bool {
        self.0
            .as_ref()
            .is_some_and(|active| core::ptr::eq(active.space.as_ptr(), space))
    }

    /// The caller has reentered the original mm admission. It excludes
    /// root replacement and mapping edits, but permits peer fault installs.
    /// Do not borrow the sparse page-table index on this path.
    pub(super) fn resume(&mut self, space: &Space, mm: &Mm) -> bool {
        let Some(active) = &mut self.0 else {
            return false;
        };
        if !core::ptr::eq(active.space.as_ptr(), space)
            || active.incarnation != space.incarnation.load(Acquire)
            || !active.matches(mm)
        {
            return false;
        }
        active.resume();
        true
    }

    /// Under the incoming table loan and mm admission.
    pub(super) fn enter(&mut self, tables: &Tables, space: &Arc<Space>) {
        let root = &tables.root;
        let incarnation = space.incarnation.load(Acquire);
        if let Some(active) = &mut self.0 {
            if Arc::ptr_eq(&active.root, root) {
                debug_assert!(core::ptr::eq(active.space.as_ptr(), Arc::as_ptr(space)));
                active.version = tables.version;
                active.publication = tables.publication;
                active.incarnation = incarnation;
                active.resume();
                return;
            }
        }

        // Retain the incoming root first. Drop the old root and acknowledge
        // its generation only after the architecture has finished switching.
        let next = Attached {
            space: Arc::downgrade(space),
            incarnation,
            version: tables.version,
            publication: tables.publication,
            root: root.clone(),
            seen: root.generation(),
            writes: tables.writes.tracked_entry(),
        };
        root.holders.with(|h| h.attached += 1);
        arch::activate(root.page.physical_address(), self.0.is_none());
        #[cfg(session_write_probe)]
        {
            let counts = &session::local().translations;
            let counter = if self.0.is_none() {
                &counts.first
            } else {
                &counts.switches
            };
            counter.fetch_add(1, Relaxed);
        }
        if let Some(old) = self.0.replace(next) {
            old.root.flushed(old.seen, true);
        }
    }

    pub(super) fn pin(&self) -> &Pin {
        &self.0.as_ref().expect("installed root").root
    }

    pub(in super::super) fn try_publish(&self) -> bool {
        self.0
            .as_ref()
            .expect("installed root")
            .writes
            .try_publish()
    }
}

impl Drop for Resident {
    fn drop(&mut self) {
        if let Some(old) = self.0.take() {
            arch::detach();
            old.root.flushed(old.seen, true);
            #[cfg(session_write_probe)]
            session::local().translations.detach.fetch_add(1, Relaxed);
        }
    }
}
