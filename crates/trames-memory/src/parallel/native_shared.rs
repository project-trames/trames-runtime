// SPDX-License-Identifier: GPL-3.0-or-later
//! Frozen ordinary RAM under the original RawGuard ownership protocol.
use super::*;
use crate::{NativeBatchRange, SharedNativePage};
#[cfg(trames_thread_sanitizer)]
unsafe extern "C" {
    fn __tsan_read_range(pointer: *mut u8, length: usize);
    fn __tsan_write_range(pointer: *mut u8, length: usize);
}

fn regions(offset: usize, len: usize) -> u64 {
    let first = offset / 64;
    let last = (offset + len - 1) / 64;
    (u64::MAX >> (63 - (last - first))) << first
}

impl View {
    pub(super) fn shared_native_available(&self) -> bool {
        !self.hardware_mode
            && !self.snapshot.account.pressure_possible()
            && !crate::CgroupMemoryTarget::active()
            && !self.userfaults_active()
    }
    fn shared_native_frame(&self, address: u64, read: bool, write: bool) -> Option<&Frame> {
        let frame = self
            .frame(address, if write { Access::Write } else { Access::Read })
            .ok()?;
        if !frame.direct
            || frame.backed
            || frame.error.is_some()
            || (write && frame.write_error.is_some())
            || frame.permissions.execute
            || (read && !frame.permissions.read)
            || (write && !frame.permissions.write)
            || frame.bytes.executable.load(Ordering::Relaxed)
            || frame.bytes.source.is_some()
            || !frame.charge.write_ready()
        {
            return None;
        }
        Some(frame)
    }
    pub(super) fn shared_native_page(&self, address: u64, write: bool) -> Option<SharedNativePage> {
        if !self.shared_native_available() {
            return None;
        }
        let base = address & 0x00ff_ffff_ffff_f000;
        let frame = self.shared_native_frame(base, !write, write)?;
        if self.raw_frame(frame) { return None; }
        let page = frame.bytes.mutable()?;
        let mut guard = page.raw_lock(0, PAGE_SIZE as usize);
        let mut export = guard.native_ram(write)?;
        if write {
            // No software monitor exists while this complete page mask is held.
            // Prepublish dirty membership/version before the first raw store;
            // cached native writers advance version again when retiring it.
            self.changed(frame, &mut guard.ownership, 0, PAGE_SIZE as usize);
        }
        export.base = base;
        if !frame.permissions.read {
            export.read = 0;
        }
        Some(export)
    }
    pub(super) unsafe fn shared_native_batch<T>(
        &self,
        ranges: &[NativeBatchRange],
        operation: impl FnOnce(&[usize]) -> T,
    ) -> Option<T> {
        if !self.shared_native_available() || ranges.is_empty() || ranges.len() > 4 {
            return None;
        }
        #[derive(Clone, Copy)]
        struct Part<'a> {
            frame: &'a Frame,
            offset: usize,
            len: usize,
            request: usize,
            write: bool,
        }
        #[derive(Clone, Copy)]
        struct Page<'a> {
            page: &'a page::MutablePage,
            mask: u64,
            write_mask: u64,
        }
        struct Leases<'a> {
            guards: [Option<page::RawGuard<'a>>; 4],
            written: [Option<&'a AtomicU64>; 4],
        }
        impl Drop for Leases<'_> {
            fn drop(&mut self) {
                // Publish after actual stores, including partial writes during
                // unwind, while the same byte ownership is still held.
                for version in self.written.iter().flatten() {
                    version.fetch_add(1, Ordering::Release);
                }
            }
        }
        // Four intervals can each cross at most five logical pages. Physical
        // aliases are unioned into at most four guarded pages. All admission
        // scratch lives on the stack; a batch performs no heap allocation.
        let mut parts = [None; 20];
        let mut part_count = 0;
        let mut pages: [Option<Page<'_>>; 4] = [None; 4];
        let mut page_count = 0;
        for (request, range) in ranges.iter().enumerate() {
            if range.length == 0
                || range.length > 4 * PAGE_SIZE as usize
                || (!range.read && !range.write)
            {
                return None;
            }
            let mut at = range.address & 0x00ff_ffff_ffff_ffff;
            let end = at.checked_add(range.length as u64)?;
            if end > crate::ADDRESS_LIMIT {
                return None;
            }
            while at < end {
                let offset = (at % PAGE_SIZE) as usize;
                let len = ((end - at) as usize).min(PAGE_SIZE as usize - offset);
                let frame = self.shared_native_frame(at, range.read, range.write)?;
                let page = frame.bytes.mutable()?.as_ref();
                if let Some(existing) = pages[..page_count]
                    .iter_mut()
                    .flatten()
                    .find(|p| p.page.identity == page.identity)
                {
                    existing.mask |= regions(offset, len);
                    if range.write {
                        existing.write_mask |= regions(offset, len);
                    }
                } else {
                    if page_count == 4 {
                        return None;
                    }
                    pages[page_count] = Some(Page {
                        page,
                        mask: regions(offset, len),
                        write_mask: if range.write { regions(offset, len) } else { 0 },
                    });
                    page_count += 1;
                }
                parts[part_count] = Some(Part {
                    frame,
                    offset,
                    len,
                    request,
                    write: range.write,
                });
                part_count += 1;
                at += len as u64;
            }
        }
        // The same physical identity order as alias-aware native copy. Union
        // same-page masks first, so opposing/aliased ranges cannot self-deadlock.
        pages[..page_count].sort_unstable_by_key(|p| p.unwrap().page.identity);
        let mut leases = Leases {
            guards: std::array::from_fn(|_| None),
            written: [None; 4],
        };
        for (i, p) in pages[..page_count].iter().flatten().enumerate() {
            leases.guards[i] = Some(p.page.raw_mask(p.mask));
        }
        let mut exports: [Option<SharedNativePage>; 4] = std::array::from_fn(|_| None);
        for (i, p) in pages[..page_count].iter().flatten().enumerate() {
            exports[i] = Some(leases.guards[i].as_ref()?.native_ram_mask(p.write_mask)?);
        }
        let mut pointers = [0usize; 4];
        let mut offsets = [0usize; 4];
        for part in parts[..part_count].iter().flatten() {
            let page = part.frame.bytes.mutable()?.identity;
            let i = pages[..page_count]
                .iter()
                .position(|p| p.unwrap().page.identity == page)?;
            let pointer = exports[i].as_ref()?.read.checked_add(part.offset)?;
            let r = part.request;
            if offsets[r] == 0 {
                pointers[r] = pointer;
            } else if pointers[r].checked_add(offsets[r])? != pointer {
                return None;
            }
            offsets[r] += part.len;
        }
        for part in parts[..part_count].iter().flatten() {
            if part.write {
                let identity = part.frame.bytes.mutable()?.identity;
                let i = pages[..page_count]
                    .iter()
                    .position(|p| p.unwrap().page.identity == identity)?;
                self.changed(
                    part.frame,
                    &mut leases.guards[i].as_mut()?.ownership,
                    part.offset,
                    part.len,
                );
            }
        }
        for (i, p) in pages[..page_count].iter().flatten().enumerate() {
            if p.write_mask != 0 {
                leases.written[i] = Some(&p.page.version);
            }
        }
        #[cfg(trames_thread_sanitizer)]
        for part in parts[..part_count].iter().flatten() {
            let page = part.frame.bytes.mutable()?.identity;
            let i = pages[..page_count]
                .iter()
                .position(|p| p.unwrap().page.identity == page)?;
            let pointer = exports[i].as_ref()?.read.checked_add(part.offset)? as *mut u8;
            unsafe {
                if part.write {
                    __tsan_write_range(pointer, part.len);
                } else {
                    __tsan_read_range(pointer, part.len);
                }
            }
        }
        // No guest slice is constructed. The callback cannot reenter the View;
        // RAII releases every physical mask before any later fault retry.
        Some(operation(&pointers[..ranges.len()]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn memory() -> Memory {
        let mut m = Memory::default();
        m.map(0x40000, 8 * PAGE_SIZE, Permissions::RW).unwrap();
        m.write(0x40000, &vec![0; 8 * PAGE_SIZE as usize]).unwrap();
        m
    }
    fn range(address: u64) -> NativeBatchRange {
        NativeBatchRange {
            address,
            length: 8,
            read: true,
            write: true,
        }
    }
    unsafe fn increment(pointer: usize) {
        let mut value = 0u64;
        unsafe {
            crate::raw::copy(
                pointer as *const u8,
                std::ptr::from_mut(&mut value).cast(),
                8,
            )
        };
        value = value.wrapping_add(1);
        unsafe { crate::raw::copy(std::ptr::from_ref(&value).cast(), pointer as *mut u8, 8) };
    }
    #[test]
    fn shared_export_preserves_an_incumbent_slice_bit_on_contention() {
        let mut m = memory();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        let export = unsafe { v.cpu_native_shared_page(0x40000, true) }.unwrap();
        let page = v
            .frame(0x40000, Access::Read)
            .unwrap()
            .bytes
            .mutable()
            .unwrap()
            .clone();
        let (ready, received) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            page.with_read(0, 8, |bytes| {
                ready.send(()).unwrap();
                wait.recv().unwrap();
                assert_eq!(bytes, &[0; 8]);
            });
        });
        received.recv().unwrap();
        let held = unsafe { &*export.held };
        let old = held.fetch_or(1, Ordering::Acquire);
        assert_eq!(old & 1, 1);
        // A failed OR owns nothing: clearing this bit would permit a racing
        // write through the holder's immutable Rust reference.
        assert_eq!(held.load(Ordering::Relaxed) & 1, 1);
        release.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(held.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn first_exclusive_read_revokes_an_already_exported_writer() {
        let mut m = memory();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        let export = unsafe { v.cpu_native_shared_page(0x40000, true) }.unwrap();
        let mut peer = v.clone();
        let mut bytes = [0; 8];
        let token = peer.exclusive_read(0x40000, &mut bytes).unwrap();
        let held = unsafe { &*export.held };
        assert_eq!(held.fetch_or(1, Ordering::Acquire) & 1, 0);
        assert!(!unsafe { &*export.unmonitored }.load(Ordering::Relaxed));
        held.fetch_and(!1, Ordering::Release);
        v.write_array(0x40000, 7u64.to_le_bytes()).unwrap();
        assert!(
            !peer
                .exclusive_write(0x40000, &9u64.to_le_bytes(), Some(token))
                .unwrap()
        );
        assert!(unsafe { v.cpu_native_shared_page(0x40000, true) }.is_none());
    }
    #[test]
    fn disjoint_first_monitor_publication_does_not_lose_later_overlapping_monitors() {
        let mut m = memory();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        let export = unsafe { v.cpu_native_shared_page(0x40000, true) }.unwrap();
        let mut peer = v.clone();
        let held = unsafe { &*export.held };
        assert_eq!(held.fetch_or(1, Ordering::Acquire) & 1, 0);
        assert!(unsafe { &*export.unmonitored }.load(Ordering::Relaxed));
        let mut other = [0; 8];
        // A first LDXR in region 1 may initialize the table after region 0's
        // writer admitted itself. It cannot yet monitor the owned region 0.
        let disjoint = peer.exclusive_read(0x40040, &mut other).unwrap();
        unsafe { increment(export.write) };
        held.fetch_and(!1, Ordering::Release);
        unsafe { &*export.version }.fetch_add(1, Ordering::Release);
        let mut first = [0; 8];
        let overlapping = peer.exclusive_read(0x40000, &mut first).unwrap();
        assert_eq!(u64::from_le_bytes(first), 1);
        assert!(
            peer.exclusive_write(0x40000, &2u64.to_le_bytes(), Some(overlapping))
                .unwrap()
        );
        assert!(
            peer.exclusive_write(0x40040, &3u64.to_le_bytes(), Some(disjoint))
                .unwrap()
        );
        // Every later ordinary writer sees revocation and uses the canonical
        // row invalidation protocol instead of retaining the earlier permit.
        assert!(unsafe { v.cpu_native_shared_page(0x40000, true) }.is_none());
    }
    #[test]
    fn physically_ordered_batches_share_pages_with_reversed_and_duplicate_ranges() {
        let mut m = memory();
        let view = m.parallel_view(&mut Registry::default()).unwrap();
        let ready = Arc::new(std::sync::Barrier::new(4));
        let joins: Vec<_> = (0..4)
            .map(|rank| {
                let mut v = view.clone();
                let ready = ready.clone();
                std::thread::spawn(move || {
                    let a = range(0x40000);
                    let b = range(0x41000);
                    let ranges = if rank % 2 == 0 { [a, b, a] } else { [b, a, b] };
                    ready.wait();
                    for _ in 0..32 {
                        unsafe {
                            v.cpu_native_shared_batch(&ranges, |p| {
                                assert_eq!(p[0], p[2]);
                                for _ in 0..256 {
                                    increment(p[0]);
                                    increment(p[1]);
                                }
                            })
                        }
                        .unwrap();
                    }
                })
            })
            .collect();
        for join in joins {
            join.join().unwrap();
        }
        for at in [0x40000, 0x41000] {
            assert_eq!(u64::from_le_bytes(view.read_array(at).unwrap()), 32768);
        }
    }
    #[test]
    fn batch_unwind_releases_all_bits_and_publishes_partial_stores() {
        let mut m = memory();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        let page = v
            .frame(0x40000, Access::Read)
            .unwrap()
            .bytes
            .mutable()
            .unwrap()
            .clone();
        let before = page.revision();
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            v.cpu_native_shared_batch(&[range(0x40000)], |p| {
                increment(p[0]);
                panic!("batch callback unwind");
            })
        }));
        assert!(out.is_err());
        assert_eq!(u64::from_le_bytes(v.read_array(0x40000).unwrap()), 1);
        assert!(page.revision() > before);
        assert!(unsafe { v.cpu_native_shared_batch(&[range(0x40000)], |_| ()) }.is_some());
    }
    #[test]
    fn shared_admission_preserves_rights_residency_and_monitor_boundaries() {
        let mut m = memory();
        m.protect(0x41000, PAGE_SIZE, Permissions::R).unwrap();
        m.protect(0x42000, PAGE_SIZE, Permissions::RX).unwrap();
        m.map(0x50000, PAGE_SIZE, Permissions::RW).unwrap(); // unpaid zero
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        assert!(v.cpu_native_shared_available());
        assert!(unsafe { v.cpu_native_shared_page(0x41000, false) }.is_some());
        for at in [0x41000, 0x42000, 0x50000] {
            assert!(unsafe { v.cpu_native_shared_page(at, true) }.is_none());
        }
        let mut too_wide = range(0x40000);
        too_wide.length = 5 * PAGE_SIZE as usize;
        assert!(
            unsafe { v.cpu_native_shared_batch::<()>(&[too_wide], |_| panic!("oversized batch")) }
                .is_none()
        );
        let mut bytes = [0; 8];
        v.exclusive_read(0x40000, &mut bytes).unwrap();
        assert!(
            unsafe {
                v.cpu_native_shared_batch::<()>(&[range(0x40000)], |_| panic!("monitored batch"))
            }
            .is_none()
        );
    }
}

#[cfg(test)]
mod region_monitor_tests {
    use super::*;
    #[test]
    fn known_batch_write_mask_preserves_a_read_only_monitored_region() {
        let base = 0x40000;
        let mut m = Memory::default();
        m.map(base, PAGE_SIZE * 32, Permissions::RW).unwrap();
        let mut v = m.parallel_view(&mut Registry::default()).unwrap();
        v.write_array(base, 7u64.to_le_bytes()).unwrap();
        v.write_array(base + 64, 0u64.to_le_bytes()).unwrap();
        let mut old = [0; 8];
        let token = v.exclusive_read(base, &mut old).unwrap();
        assert!(
            unsafe { v.cpu_native_shared_page(base + 64, true) }.is_none(),
            "whole-page capability keeps its original gate"
        );
        let ranges = [
            NativeBatchRange {
                address: base,
                length: 8,
                read: true,
                write: false,
            },
            NativeBatchRange {
                address: base + 64,
                length: 8,
                read: false,
                write: true,
            },
        ];
        // SAFETY: exact certified intervals under their original unioned region
        // ownership. No Rust byte references or access outside these 8B ranges.
        assert!(
            unsafe {
                v.cpu_native_shared_batch(&ranges, |p| {
                    let mut local = [0; 8];
                    crate::raw::copy(p[0] as *const u8, local.as_mut_ptr(), 8);
                    crate::raw::copy(local.as_ptr(), p[1] as *mut u8, 8);
                })
            }
            .is_some()
        );
        assert_eq!(v.read_array::<8>(base + 64), Ok(7u64.to_le_bytes()));
        assert!(
            v.exclusive_write(base, &8u64.to_le_bytes(), Some(token))
                .unwrap()
        );
        let denied = [NativeBatchRange {
            address: base,
            length: 8,
            read: false,
            write: true,
        }];
        assert!(
            unsafe {
                v.cpu_native_shared_batch::<()>(&denied, |_| {
                    panic!("monitored bytes must not reach raw callback")
                })
            }
            .is_none()
        );
    }
}
