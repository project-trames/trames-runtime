// SPDX-License-Identifier: GPL-3.0-or-later
//! On-demand physical accounting. A proc descriptor retains formatted bytes,
//! never an execution view, a guest page, or a second reference to a COW owner.
use super::*;
use trames_shared::io::Write;
use trames_shared::queue::{self, Prepared, Registration};
use trames_shared::Published;
use trames_shared::{IoSignal, IoSubscription, Readiness};

#[derive(Default)]
struct Totals {
    pages: [u64; 4],
    pss: u64,
    anonymous: u64,
    locked: u64,
}
impl Totals {
    fn page(&mut self, owners: usize, dirty: bool, anon: bool, locked: bool) {
        self.pages[2 * usize::from(owners == 1) + usize::from(dirty)] += 1;
        let proportional = (PAGE_SIZE << 12) / owners as u64;
        self.pss += proportional;
        self.anonymous += u64::from(anon);
        self.locked += if locked { proportional } else { 0 };
    }
    fn add(&mut self, other: &Self) {
        for (a, b) in self.pages.iter_mut().zip(other.pages) {
            *a += b;
        }
        self.pss += other.pss;
        self.anonymous += other.anonymous;
        self.locked += other.locked;
    }
    fn write(&self, out: &mut Vec<u8>) {
        let kb = PAGE_SIZE / 1024;
        for (name, n) in [
            ("Rss", self.pages.iter().sum::<u64>() * kb),
            ("Pss", self.pss >> 22),
            ("Shared_Clean", self.pages[0] * kb),
            ("Shared_Dirty", self.pages[1] * kb),
            ("Private_Clean", self.pages[2] * kb),
            ("Private_Dirty", self.pages[3] * kb),
            ("Anonymous", self.anonymous * kb),
            ("Swap", 0),
            ("Locked", self.locked >> 22),
        ] {
            writeln!(out, "{name}: {n} kB").unwrap();
        }
    }
}
impl Memory {
    /// Call while the original structural owner is admitted. Scanning page-table
    /// metadata and atomic residency does not require execution views to return.
    pub fn serve_mapping_statistics(&self, report: &MemoryReport) -> bool {
        if !self.has_memory_report(report) {
            return false;
        }
        report.finish_smaps(Some(self));
        // A reader woken by finish_smaps can already have queued another
        // sample. It carries its own wake. Leave it for the next pass so
        // continuous statistics requests cannot starve the owner.
        !report.needs_quiescent_memory()
    }
    // A sparse range may carry shmem or a file page. Temporary byte and
    // hardware references do not represent Linux mappings of that backing.
    fn account_mapping(&self, area: &mut Totals, base: u64, p: &Page, locked: bool) {
        if p.check_backing(base).is_err() {
            return;
        }
        let (owners, dirty, anon) = match &p.backing {
            Some(b) if !b.private_copy => {
                let pending = self.worker_dirty_backing(base);
                if pending == Some(true) && !b.shared {
                    (1, true, true)
                } else {
                    (
                        b.object.mapped_residents().map_or(1, |m| {
                            (m.resident_count() + b.object.range_residents()).max(1)
                        }),
                        b.object.proc_dirty() || pending == Some(false),
                        false,
                    )
                }
            }
            _ => (Arc::strong_count(&p.bytes), true, true),
        };
        area.page(
            owners,
            dirty,
            anon,
            locked && self.owner.mm.locks.overlaps(base, base + PAGE_SIZE),
        );
    }
    pub fn smaps(&self, rollup: bool) -> Result<Arc<[u8]>, MemoryError> {
        self.smaps_at_root(rollup, None)
    }
    fn smaps_at_root(
        &self,
        rollup: bool,
        root: Option<&MappingRoot>,
    ) -> Result<Arc<[u8]>, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().smaps_at_root(rollup, root);
        }
        let mut total = Totals::default();
        let mut result = Ok(());
        let layout = self.owner.mm.region_layout.read();
        let stack = layout.image.map(|r| r.start_stack);
        let text = layout.describe_maps(stack, !rollup, root, |out, start, end, perm, mapping| {
            if result.is_err() {
                return;
            }
            let mut area = Totals::default();
            let locked = self.owner.mm.locks.overlaps(start, end);
            for (a, r) in self.owner.anonymous.overlapping(start, end) {
                let lo = a.max(start);
                let hi = r.end.min(end);
                result = r
                    .template
                    .store
                    .visit_resident(lo, hi, |base, resident, shmem| {
                        if let Some((alias, i)) = shmem {
                            return area.page(
                                alias.owners(i).max(1),
                                alias.set.dirty(i),
                                false,
                                locked && self.owner.mm.locks.overlaps(base, base + PAGE_SIZE),
                            );
                        }
                        if let Some(page) = resident.and_then(|p| p.descriptor()) {
                            return self.account_mapping(&mut area, base, &page, locked);
                        }
                        let owners = resident.map_or(1, |page| page.owner_count());
                        area.page(
                            owners,
                            true,
                            true,
                            locked && self.owner.mm.locks.overlaps(base, base + PAGE_SIZE),
                        );
                    });
                if result.is_err() {
                    return;
                }
            }
            for (&base, &index) in self.owner.pages.range(start..end) {
                let p = self.owner.frames[index].as_ref().expect("mapped frame");
                match p.charge.page_resident(p.bytes.shared().map(Arc::as_ref)) {
                    Ok(0) => continue,
                    Err(e) => {
                        result = Err(e);
                        return;
                    }
                    _ => {}
                }
                self.account_mapping(&mut area, base, p, locked);
            }
            if rollup {
                total.add(&area);
            } else {
                writeln!(
                    out,
                    "Size: {} kB\nKernelPageSize: {} kB\nMMUPageSize: {} kB",
                    (end - start) / 1024,
                    PAGE_SIZE / 1024,
                    PAGE_SIZE / 1024
                )
                .unwrap();
                area.write(out);
                let shared = mapping.is_some_and(|m| m.shared);
                let may_write = mapping.is_none_or(|m| m.may_write);
                out.extend_from_slice(b"VmFlags:");
                for (flag, on) in [
                    ("rd", perm.read && !mapping.is_some_and(|m| m.write_only)),
                    ("wr", perm.write),
                    ("ex", perm.execute),
                    ("sh", shared && may_write),
                    ("mr", true),
                    ("mw", may_write),
                    ("me", mapping.is_none_or(|m| m.may_execute)),
                    ("ms", shared),
                    ("lo", locked),
                    (
                        "dd",
                        layout.policy.nodump.contains(start) || !self.backing_dumpable(start),
                    ),
                    (
                        "dc",
                        layout.policy.nofork.contains(start)
                            || self
                                .mapping_attributes(start)
                                .is_some_and(|p| !p.inherit_on_fork()),
                    ),
                    ("de", !self.mapping_expandable(start)),
                ] {
                    if on {
                        write!(out, " {flag}").unwrap();
                    }
                }
                out.push(b'\n');
            }
        });
        result?;
        if !rollup {
            return Ok(text);
        }
        let Some((first, end)) = layout.index.bounds() else {
            return Ok(text);
        };
        let mut out = Vec::new();
        writeln!(
            out,
            "{:08x}-{end:08x} ---p 00000000 00:00 0 [rollup]",
            first
        )
        .unwrap();
        total.write(&mut out);
        Ok(out.into())
    }
}

pub type SmapsResult = Result<Arc<[u8]>, MemoryError>;
pub struct SmapsRead {
    registration: Published<Registration<Self>>,
    rollup: bool,
    root: Option<MappingRoot>,
    body: Published<SmapsResult>,
    event: Arc<Readiness>,
}
impl SmapsRead {
    pub fn result(&self) -> Option<&SmapsResult> {
        self.body.get()
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.event.subscribe(signal)
    }
}
pub(super) type Requests = queue::Requests<SmapsRead>;
impl MemoryReport {
    pub fn request_smaps(&self, rollup: bool) -> Arc<SmapsRead> {
        self.request_smaps_at_root(rollup, None)
    }
    pub fn request_smaps_at_root(&self, rollup: bool, root: Option<MappingRoot>) -> Arc<SmapsRead> {
        let r = Arc::new(SmapsRead {
            registration: Published::new(),
            root,
            rollup,
            body: Default::default(),
            event: Default::default(),
        });
        let requests = self.0.smaps.get_or_publish(Default::default);
        if let Some(registration) = requests.submit_if(&mut Prepared::new(&r), || self.alive()) {
            assert!(r.registration.set(registration).is_ok());
            self.wake_reads();
        } else {
            let _ = r.body.set(Ok(Arc::from([])));
        }
        r
    }
    pub(super) fn requested_smaps(&self) -> bool {
        self.0.smaps.get().is_some_and(|q| !q.is_empty())
    }
    pub(super) fn finish_smaps(&self, mm: Option<&Memory>) {
        let Some(q) = self.0.smaps.get() else {
            return;
        };
        let requests = q.drain();
        let mut texts = [None, None];
        for r in requests {
            let render = || {
                mm.map_or_else(
                    || Ok(Arc::from([])),
                    |m| m.smaps_at_root(r.rollup, r.root.as_ref()),
                )
            };
            // Rollups have no file labels. Only unrooted headers can share the default sample.
            let text = if r.rollup || r.root.is_none() {
                texts[usize::from(r.rollup)]
                    .get_or_insert_with(render)
                    .clone()
            } else {
                render()
            };
            let _ = r.body.set(text);
            r.event.notify_locked();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fields(mm: &Memory, rollup: bool) -> BTreeMap<String, u64> {
        let body = mm.smaps(rollup).unwrap();
        let text = core::str::from_utf8(&body).unwrap();
        let mut fields = BTreeMap::new();
        for line in text.lines() {
            if let Some((name, value)) = line.split_once(": ") {
                if let Some(value) = value.strip_suffix(" kB") {
                    *fields.entry(name.to_string()).or_default() += value.parse::<u64>().unwrap();
                }
            }
        }
        fields
    }
    #[test]
    fn canceled_smaps_read_is_unlinked_before_the_next_checkpoint() {
        let mm = Memory::default();
        let report = mm.memory_report();
        let read = report.request_smaps(false);
        assert!(report.requested_smaps());
        drop(read);
        assert!(!report.requested_smaps());
    }

    #[test]
    fn smaps_wakeup_can_queue_rollup_without_a_vm_checkpoint() {
        // Deliver the next request exactly between publishing the sample
        // and deciding whether this mm needs its execution views returned.
        struct Next(MemoryReport, Published<Arc<SmapsRead>>);
        impl trames_shared::IoWake for Next {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                assert!(self.1.set(self.0.request_smaps(true)).is_ok());
            }
        }
        let mut mm = Memory::default();
        mm.map(PAGE_SIZE, PAGE_SIZE, Permissions::RW).unwrap();
        let report = mm.memory_report();
        let (tx, rx) = std::sync::mpsc::channel();
        report.bind_read_waker(Arc::new(move |_| tx.send(()).unwrap()));
        let first = report.request_smaps(false);
        rx.try_recv().unwrap();
        let next = Arc::new(Next(report.clone(), Published::new()));
        let wake: Arc<dyn trames_shared::IoWake> = next.clone();
        let signal = IoSignal::new(1, Arc::downgrade(&wake));
        let _subscription = first.subscribe(&signal);
        assert!(mm.serve_mapping_statistics(&report));
        assert!(first.result().unwrap().is_ok());
        rx.try_recv().unwrap();
        let second = next.1.get().unwrap();
        assert!(report.has_requested_reads() && second.result().is_none());
        assert!(mm.serve_mapping_statistics(&report));
        assert!(second.result().unwrap().is_ok());
        assert!(!report.has_requested_reads());
        // A page request in the same batch still needs the original mm.
        let page = report.request_read_page(PAGE_SIZE).unwrap();
        let sample = report.request_smaps(false);
        assert!(!mm.serve_mapping_statistics(&report));
        assert!(sample.result().unwrap().is_ok());
        assert!(mm.activate_proc_reads());
        assert!(!report.has_requested_reads());
        drop(page);
    }
    #[test]
    fn sparse_census_never_populates_or_pins_pages_and_tracks_fork_and_cow() {
        let mut parent = Memory::default();
        parent.map(PAGE_SIZE, 1 << 38, Permissions::RW).unwrap();
        assert_eq!(fields(&parent, false)["Rss"], 0);
        assert_eq!(parent.resident_bytes(), 0);
        assert!(parent
            .owner
            .anonymous
            .containing(PAGE_SIZE)
            .unwrap()
            .1
            .template
            .store
            .lookup(PAGE_SIZE)
            .is_none());
        assert!(parent.owner.pages.is_empty());
        parent.write(PAGE_SIZE, &[1]).unwrap();
        parent.write(1 << 36, &[1]).unwrap();
        let mut child = parent.try_fork().unwrap();
        for mm in [&child, &parent] {
            let stats = fields(mm, true);
            assert_eq!(
                (stats["Rss"], stats["Pss"], stats["Shared_Dirty"]),
                (8, 4, 8)
            );
            assert_eq!(stats["Anonymous"], 8);
        }
        child.write(PAGE_SIZE, &[2]).unwrap();
        for mm in [&child, &parent] {
            let stats = fields(mm, false);
            assert_eq!(
                (stats["Rss"], stats["Pss"], stats["Private_Dirty"]),
                (8, 6, 4)
            );
            assert_eq!(fields(mm, true)["Pss"], stats["Pss"]);
        }
        drop(child);
        assert_eq!(fields(&parent, true)["Private_Dirty"], 8);
    }

    #[test]
    fn sparse_census_uses_original_cow_identity_across_protection_and_exit() {
        let base = 1 << 32;
        let mut parent = Memory::unprojected(1 << 26);
        parent.map(base, 1 << 30, Permissions::RW).unwrap();

        let mut view = parent.task_memory().unwrap();
        view.write_array(base, [11]).unwrap();
        drop(view);
        parent.publish_joined().unwrap();
        let child = parent.try_fork().unwrap();
        parent.protect(base, PAGE_SIZE, Permissions::R).unwrap();
        for mm in [&parent, &child] {
            let stats = fields(mm, true);
            assert_eq!(
                (stats["Rss"], stats["Pss"], stats["Shared_Dirty"]),
                (4, 2, 4)
            );
        }
        assert_eq!(parent.read_array::<1>(base).unwrap(), [11]);
        assert_eq!(fields(&parent, true)["Pss"], 2);
        drop(child);
        let stats = fields(&parent, true);
        assert_eq!((stats["Pss"], stats["Private_Dirty"]), (4, 4));
    }

    #[test]
    fn sparse_shmem_counts_mappings_not_descriptors_or_translation_pins() {
        for mut mm in [Memory::default(), Memory::unprojected(64 << 20)] {
            mm.map_shared_anonymous(PAGE_SIZE, 2 * PAGE_SIZE, Permissions::RW, false)
                .unwrap();
            let mut task = mm.task_memory().unwrap();
            for base in [PAGE_SIZE, 2 * PAGE_SIZE] {
                task.write_array(base, [1]).unwrap();
            }
            let pins = [PAGE_SIZE, 2 * PAGE_SIZE].map(|base| {
                if let Some(&slot) = mm.owner.pages.get(&base) {
                    return mm.owner.frames[slot].as_ref().unwrap().bytes.clone();
                }
                mm.owner
                    .anonymous
                    .containing(base)
                    .unwrap()
                    .1
                    .template
                    .store
                    .lookup(base)
                    .unwrap()
                    .descriptor()
                    .unwrap()
                    .bytes
                    .clone()
            });
            drop(task);
            mm.publish_joined().unwrap();
            for rollup in [true, false] {
                let stats = fields(&mm, rollup);
                assert_eq!(
                    (
                        stats["Rss"],
                        stats["Pss"],
                        stats["Private_Dirty"],
                        stats["Anonymous"]
                    ),
                    (8, 8, 8, 0)
                );
            }
            let mut child = mm.try_fork().unwrap();
            for m in [&mm, &child] {
                let stats = fields(m, true);
                assert_eq!(
                    (stats["Pss"], stats["Shared_Dirty"], stats["Anonymous"]),
                    (4, 8, 0)
                );
            }
            child.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
            assert_eq!(fields(&mm, true)["Pss"], 6);
            drop(child);
            assert_eq!(fields(&mm, true)["Pss"], 8);
            drop(pins);
        }
    }

    #[test]
    fn shmem_proportional_residency_follows_mapping_lifetimes() {
        let mut mm = Memory::default();
        mm.map_shared_anonymous(PAGE_SIZE, PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        mm.write(PAGE_SIZE, &[1]).unwrap();
        let mut child = mm.try_fork().unwrap();
        for m in [&mm, &child] {
            let stats = fields(m, true);
            assert_eq!(
                (
                    stats["Rss"],
                    stats["Pss"],
                    stats["Shared_Dirty"],
                    stats["Anonymous"]
                ),
                (4, 2, 4, 0)
            );
        }
        child.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
        assert_eq!(fields(&mm, true)["Private_Dirty"], 4);
        assert_eq!(fields(&mm, true)["Pss"], 4);
    }
}
