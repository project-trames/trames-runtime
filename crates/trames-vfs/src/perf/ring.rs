// SPDX-License-Identifier: GPL-3.0-or-later
//! Perf control/data pages retain their original event and shared byte domain.
use super::*;
use trames_memory::{MemoryError, PageBacking, SharedPage, PAGE_SIZE};

const PAGE: usize = PAGE_SIZE as usize;
use super::producer::{Producer, Record};
pub(super) struct Ring {
    pub(super) event: Arc<Event>,
    pages: Vec<Arc<SharedPage>>,
    owners: Vec<trames_memory::MappedResidents>,
    writable: bool,
    pub(super) identity: u64,
    producer: Producer,
    pending: core::sync::atomic::AtomicU32,
    epoch: AtomicU64,
    maps: core::sync::atomic::AtomicUsize,
    attached: Catalog<Vec<alloc::sync::Weak<output::Output>>>,
}
struct Mapping {
    ring: Arc<Ring>,
    _open: Arc<SharedOpenDescription>,
    _charge: accounting::Charge,
}
struct Page {
    index: usize,
    // A VMA retains the exact OFD, including flock and final-release lifetime.
    mapping: Arc<Mapping>,
}
impl Ring {
    pub(super) fn mapped(&self) -> bool {
        self.maps.load(Ordering::Relaxed) != 0
    }
    pub(super) fn subscribe(&self, output: &Arc<output::Output>) {
        let weak = Arc::downgrade(output);
        self.attached.edit(|attached| {
            attached.retain(|other| other.strong_count() != 0);
            if !attached.iter().any(|other| other.ptr_eq(&weak)) {
                attached.push(weak.clone());
            }
        });
    }
    pub(super) fn waiters(&self) -> Vec<Arc<Readiness>> {
        self.attached.inspect(|attached| {
            attached
                .iter()
                .filter_map(alloc::sync::Weak::upgrade)
                .filter(|output| output.buffer.load(Ordering::Relaxed) == self.identity)
                .map(|output| output.changed.clone())
                .collect()
        })
    }
    fn alias(&self, output: &output::Output, count: usize) -> Result<bool> {
        if !self.mapped() {
            return Ok(false);
        }
        if self.pages.len() != count {
            return Err(Errno(22));
        }
        if !core::ptr::eq(output, self.event.output.as_ref()) {
            return Err(Errno(16));
        }
        // A zero count is terminal, even while a sampler pins the old ring.
        Ok(self
            .maps
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n != 0).then(|| n + 1)
            })
            .is_ok())
    }
    pub(super) fn size(&self) -> usize {
        (self.pages.len() - 1) * PAGE
    }
    fn write(&self, mut at: u64, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let offset = at as usize & (self.size() - 1);
            let n = bytes.len().min(PAGE - offset % PAGE);
            self.pages[1 + offset / PAGE].copy_write(offset % PAGE, &bytes[..n]);
            bytes = &bytes[n..];
            at = at.wrapping_add(n as u64);
        }
    }
    pub(super) fn userpage(&self, value: u64, enabled: u64, time: u64) {
        let page = &self.pages[0];
        let mut sequence = [0; 4];
        page.copy_read(8, &mut sequence);
        let sequence = u32::from_le_bytes(sequence).wrapping_add(1) | 1;
        page.copy_write(8, &sequence.to_le_bytes());
        // The mmap ABI's actual sequence publication: odd precedes data,
        // final even releases it. Ordinary guest memory accesses add no fence.
        core::sync::atomic::fence(Ordering::Release);
        page.copy_write(16, &value.to_le_bytes());
        page.copy_write(24, &enabled.to_le_bytes());
        page.copy_write(32, &time.to_le_bytes());
        unsafe {
            page.store_release_u32(8, sequence.wrapping_add(1));
        }
    }
    pub(super) fn pause(&self, paused: bool) {
        self.producer.pause(paused);
    }
    pub(super) fn output(
        &self,
        record: &[u8],
        context: &Sample,
        is_sample: bool,
        source: &sample::Identity<'_>,
        lost: &AtomicU64,
    ) -> bool {
        let size = self.size();
        if size == 0 || !self.mapped() {
            return false;
        }
        let watermark = if self.event.attr.watermark && self.event.attr.wakeup != 0 {
            u64::from(self.event.attr.wakeup).min(size as u64)
        } else {
            size as u64 / 2
        };
        let samples = (is_sample && !source.attr.watermark && source.attr.wakeup != 0)
            .then_some(u64::from(source.attr.wakeup));
        self.producer
            .submit(
                Record {
                    size,
                    len: record.len(),
                    watermark,
                    samples,
                },
                // SAFETY: the aligned ABI word never selects an address or geometry.
                || {
                    self.writable
                        .then(|| unsafe { self.pages[0].load_acquire_u64(1032) })
                },
                || {
                    let mut prefix = vec![0; 24];
                    prefix[8..16].copy_from_slice(&source.id.to_le_bytes());
                    source.sample_id(context, &mut prefix);
                    sample::header(&mut prefix, 2, 0);
                    prefix
                },
                |head, prefix| {
                    self.write(head, prefix);
                    self.write(head.wrapping_add(prefix.len() as u64), record);
                },
                |head, wakes| {
                    // SAFETY: release publishes all earlier data pages, including
                    // copies handed off by the other completed producers.
                    unsafe {
                        self.pages[0].store_release_u64(1024, head);
                    }
                    if wakes != 0 {
                        self.pending.store(1, Ordering::Relaxed);
                        self.epoch.fetch_add(wakes, Ordering::Relaxed);
                    }
                },
            )
            .unwrap_or_else(|| {
                lost.fetch_add(1, Ordering::Relaxed);
                false
            })
    }
    pub(super) fn poll(&self, events: u16, consume: bool) -> (u16, [u64; 2]) {
        let pending = if consume {
            self.pending.swap(0, Ordering::Relaxed)
        } else {
            self.pending.load(Ordering::Relaxed)
        };
        (
            pending as u16 & (events & 1 | 16),
            [self.epoch.load(Ordering::Relaxed), 0],
        )
    }
}
impl Event {
    pub(crate) fn source(
        self: &Arc<Self>,
        open: Arc<SharedOpenDescription>,
        range: (u64, u64),
        shared: bool,
        writable: bool,
        policy: &Policy,
        mm: u64,
    ) -> Result<Arc<dyn PageBacking>> {
        let (offset, len) = range;
        if self.attr.inherit && self.clock.0.filter.is_none()
            || !shared
            || offset != 0
            || len == 0
            || !len.is_multiple_of(PAGE_SIZE)
        {
            return Err(Errno(22));
        }
        let count = usize::try_from(len / PAGE_SIZE).map_err(|_| Errno(12))?;
        if count > i32::MAX as usize {
            return Err(Errno(12));
        }
        if count != 1 && !(count - 1).is_power_of_two() {
            return Err(Errno(22));
        }
        let destination = self.output.mapping.write()?;
        // Linux charges aliases to user locked_vm without a fresh limit check.
        let existing = match self.output.capture() {
            Some(ring) if ring.alias(&self.output, count)? => Some(ring),
            _ => None,
        };
        let (ring, charge) = if let Some(ring) = existing {
            (ring, policy.alias(mm, len))
        } else {
            let charge = policy.reserve(mm, len, self.cpus)?;
            let mut pages = Vec::new();
            pages.try_reserve_exact(count).map_err(|_| Errno(12))?;
            for _ in 0..count {
                pages.push(Arc::new(SharedPage::zero()));
            }
            pages[0].copy_write(40, &2u64.to_le_bytes()); // deprecated cap bit 0 is clear
            pages[0].copy_write(1040, &PAGE_SIZE.to_le_bytes());
            pages[0].copy_write(1048, &((count as u64 - 1) * PAGE_SIZE).to_le_bytes());
            let ring = Arc::new(Ring {
                event: self.clone(),
                pages,
                owners: (0..count).map(|_| Default::default()).collect(),
                writable,
                identity: trames_memory::new_backing_identity(),
                producer: Producer::default(),
                pending: Default::default(),
                epoch: Default::default(),
                maps: core::sync::atomic::AtomicUsize::new(1),
                attached: Default::default(),
            });
            self.output.attach(&ring)?;
            (ring, charge)
        };
        let mapping = Arc::new(Mapping {
            ring: ring.clone(),
            _open: open,
            _charge: charge,
        });
        drop(destination);
        {
            let mut state = self.group.lock();
            state.settle(self.clock.read());
            ring.userpage(
                state.members[&self.id].value,
                state.members[&self.id].enabled_time,
                state.members[&self.id].time,
            );
        }
        Ok(Arc::new(Page { mapping, index: 0 }))
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        if self.ring.maps.fetch_sub(1, Ordering::Relaxed) != 1 {
            return;
        }
        let attached = self.ring.attached.edit(core::mem::take);
        let mut changes = Vec::new();
        for output in attached.into_iter().filter_map(|weak| weak.upgrade()) {
            if output.detach(self.ring.identity) {
                changes.push(output.changed.clone());
            }
        }
        for changed in changes {
            changed.notify_atomic();
        }
    }
}
impl PageBacking for Page {
    fn write_tracking(&self) -> trames_memory::WriteTracking {
        trames_memory::WriteTracking::Ram
    }
    fn mapped_residents(&self) -> Option<&trames_memory::MappedResidents> {
        Some(&self.mapping.ring.owners[self.index])
    }
    fn inherit_on_fork(&self) -> bool {
        false
    }
    fn expandable(&self) -> bool {
        false
    }
    fn dumpable(&self) -> bool {
        false
    }
    fn indivisible_mapping(&self) -> Option<(u64, u64)> {
        Some((
            self.index as u64 * PAGE_SIZE,
            self.mapping.ring.pages.len() as u64 * PAGE_SIZE,
        ))
    }
    fn retain_in_view(&self) -> bool {
        true
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.mapping.ring.identity, self.index as u64))
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        Some(self.mapping.ring.pages[self.index].clone())
    }
    fn parallel_versioned(&self) -> bool {
        true
    }
    fn parallel_metadata_domain(&self) -> Option<(u64, u64)> {
        Some((self.mapping.ring.identity, 0))
    }
    fn check(&self, _: u64) -> core::result::Result<(), MemoryError> {
        Ok(())
    }
    fn write_fault(&self, address: u64) -> Option<MemoryError> {
        (self.index != 0).then_some(MemoryError::Bus(address))
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> core::result::Result<(), MemoryError> {
        self.mapping.ring.pages[self.index].copy_read(offset, out);
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> core::result::Result<(), MemoryError> {
        if self.index != 0 {
            return Err(MemoryError::Bus(0));
        }
        self.mapping.ring.pages[0].copy_write(offset, bytes);
        Ok(())
    }
    fn with_read(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> core::result::Result<bool, MemoryError> {
        self.mapping.ring.pages[self.index].with_read(offset, len, f);
        Ok(true)
    }
    fn with_write(
        &self,
        offset: usize,
        len: usize,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> core::result::Result<bool, MemoryError> {
        if self.index != 0 {
            return Err(MemoryError::Bus(0));
        }
        self.mapping.ring.pages[0].with_write(offset, len, f);
        Ok(true)
    }
    fn publish_write(&self, _: usize, _: usize) -> core::result::Result<(), MemoryError> {
        Ok(())
    }
    fn sync(&self) -> core::result::Result<(), MemoryError> {
        Ok(())
    }
    fn sync_required(&self) -> bool {
        false
    }
    fn native_resident(&self) -> bool {
        true
    }
    fn executable(&self) -> bool {
        false
    } // anon_inodefs SB_I_NOEXEC
    fn writable(&self) -> bool {
        true
    }
    fn version(&self) -> u64 {
        self.mapping.ring.pages[self.index].revision()
    }
    fn fixed_storage(&self) -> bool {
        true
    }
    fn linear_mapping(&self) -> bool {
        true
    }
    fn next_page(&self, pages: u64) -> core::result::Result<Arc<dyn PageBacking>, MemoryError> {
        let index = self
            .index
            .checked_add(pages as usize)
            .filter(|i| *i < self.mapping.ring.pages.len())
            .ok_or(MemoryError::BackingIo(14))?;
        Ok(Arc::new(Self {
            mapping: self.mapping.clone(),
            index,
        }))
    }
}
