// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{IoSignal, IoWake};
use core::sync::atomic::AtomicU8;

struct Bytes(Arc<ResidentStorage>);
impl Bytes {
    fn byte(&self, index: usize) -> &AtomicU8 {
        assert!(index < ResidentStorage::SIZE);
        // SAFETY: the test provider uses only atomic byte accesses throughout
        // the initialized allocation, retained by this owner.
        unsafe { &*self.0.pointer().add(index).cast::<AtomicU8>() }
    }
}
impl ResidentPage for Bytes {
    fn read(&self, at: usize, out: &mut [u8]) -> io::Result<()> {
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = self.byte(at + i).load(Ordering::Relaxed);
        }
        Ok(())
    }
    fn write(&self, at: usize, bytes: &[u8]) -> io::Result<()> {
        for (i, byte) in bytes.iter().enumerate() {
            self.byte(at + i).store(*byte, Ordering::Relaxed);
        }
        Ok(())
    }
    fn prepare_clear(&self, at: usize, len: usize) -> io::Result<Box<dyn FnOnce() + '_>> {
        Ok(Box::new(move || {
            self.write(at, &[0; ResidentStorage::SIZE][..len]).unwrap()
        }))
    }
}
impl SharedFile {
    pub(crate) fn anonymous() -> io::Result<Self> {
        Self::anonymous_in(Default::default())
    }
    pub(crate) fn anonymous_in(budget: SharedBudget) -> io::Result<Self> {
        Self::resident_in(budget, |storage| Arc::new(Bytes(storage)))
    }
}

#[test]
fn contended_file_admission_wakes_without_acquiring_or_charging() {
    struct Task;
    impl IoWake for Task {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    let target: Arc<dyn IoWake> = Arc::new(Task);
    let signal = IoSignal::new(1, Arc::downgrade(&target));
    let file = SharedFile::anonymous().unwrap();
    let held = file.0.allocation.charged.lock().unwrap();
    let wait = file.begin_transaction().err().unwrap();
    let pending = ResourcePending::from_io(&file.write_at(0, b"x").unwrap_err()).unwrap();
    let _listener = wait.subscribe(&signal);
    assert!(!wait.ready() && !pending.ready() && !signal.ready());
    assert_eq!((file.len(), file.allocated()), (0, 0));
    drop(held);
    assert!(wait.ready() && pending.ready() && signal.ready());
    assert_eq!(file.write_at(0, b"x").unwrap(), 1);
}

#[test]
fn escaped_single_page_is_cleared_without_rebinding_after_truncate() {
    let budget = SharedBudget::new(2 * WINDOW);
    let file = SharedFile::anonymous_in(budget.clone()).unwrap();
    file.set_len(WINDOW).unwrap();
    let page = file.map(0, WINDOW).unwrap().into_page().unwrap();
    let alias = file.map(0, WINDOW).unwrap().into_page().unwrap();
    assert!(Arc::ptr_eq(&page, &alias));
    drop(alias);
    page.write(0, b"old").unwrap();
    assert_eq!(file.read_at(0, 3).unwrap(), b"old");
    file.set_len(0).unwrap();
    let mut bytes = [1; 3];
    page.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 3]);
    file.set_len(WINDOW).unwrap();
    let next = file.map(0, WINDOW).unwrap().into_page().unwrap();
    assert!(!Arc::ptr_eq(&page, &next));
    page.write(0, b"old").unwrap();
    next.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 3]);
    drop(file);
    drop(next);
    assert_eq!(budget.available(), WINDOW);
    drop(page);
    assert_eq!(budget.available(), 2 * WINDOW);
}

#[test]
fn sparse_scatter_preserves_partial_tail_and_retires_whole_pages() {
    let budget = SharedBudget::new(2 * WINDOW);
    let file = SharedFile::anonymous_in(budget.clone()).unwrap();
    file.set_len(MAX_SHARED_LENGTH).unwrap();
    assert_eq!(file.allocated(), 0);
    let base = MAX_SHARED_LENGTH + 1 - WINDOW;
    assert!(file.map(base - 2 * WINDOW, 3 * WINDOW).is_err());
    assert_eq!(budget.available(), 2 * WINDOW);
    let range = file.map(base - 3, 6).unwrap();
    assert_eq!(range.page_count(), 2);
    assert!(range.clone().into_page().is_none());
    assert_eq!(range.allocation_offset(), WINDOW - 3);
    range.page(0).unwrap().write(WINDOW - 3, b"foo").unwrap();
    range.page(1).unwrap().write(0, b"bar").unwrap();
    assert_eq!(file.read_at((base - 3) as u64, 6).unwrap(), b"foobar");
    file.write_at((base + 1) as u64, b"xy").unwrap();
    let mut out = [0; 3];
    range.page(1).unwrap().read(0, &mut out).unwrap();
    assert_eq!(&out, b"bxy");
    file.set_len(base - 1).unwrap();
    file.set_len(MAX_SHARED_LENGTH).unwrap();
    range.page(1).unwrap().read(0, &mut out).unwrap();
    assert_eq!(out, [0; 3]);
    range.page(1).unwrap().write(0, b"old").unwrap();
    assert_eq!(file.read_at((base - 3) as u64, 6).unwrap(), b"fo\0\0\0\0");
    drop(file);
    assert_eq!(budget.available(), 0);
    drop(range);
    assert_eq!(budget.available(), 2 * WINDOW);
}

#[test]
fn first_full_write_publishes_initialized_bytes_and_reuses_the_alias() {
    let file = SharedFile::anonymous().unwrap();
    file.write_at(0, &[0x5a; WINDOW]).unwrap();
    let page = file.map(0, WINDOW).unwrap().into_page().unwrap();
    let mut data = [0; WINDOW];
    page.read(0, &mut data).unwrap();
    assert_eq!(data, [0x5a; WINDOW]);
    file.write_at(0, &[0xa5; WINDOW]).unwrap();
    page.read(0, &mut data).unwrap();
    assert_eq!(data, [0xa5; WINDOW]);
    file.write_at((WINDOW + 1) as u64, &[7; WINDOW]).unwrap();
    file.set_len(3 * WINDOW).unwrap();
    let tail = file.read_at(WINDOW as u64, 2 * WINDOW).unwrap();
    assert_eq!(tail[0], 0);
    assert_eq!(&tail[1..=WINDOW], &[7; WINDOW]);
    assert!(tail[WINDOW + 1..].iter().all(|b| *b == 0));
}

#[test]
fn frame_runs_are_lazy_and_return_only_their_own_budget_after_detachment() {
    let budget = SharedBudget::new(70 * WINDOW);
    let file = SharedFile::anonymous_in(budget.clone()).unwrap();
    file.set_len(1024 * WINDOW).unwrap();
    assert_eq!(file.allocated(), 0);
    let frames = file.fault_frames(2, 64).unwrap();
    assert!(file
        .0
        .physical
        .pages
        .inspect(|table| table.range(0..1024).all(|(_, page)| page.bytes.is_none())));
    let old = frames.as_slice()[12].clone();
    let keep = frames.as_slice()[13].clone();
    let page = file.map(14 * WINDOW, WINDOW).unwrap().into_page().unwrap();
    page.write(5, b"old").unwrap();
    let alias = file.fault_frames(14, 2).unwrap();
    assert!(alias.as_slice()[0].same(&old));
    assert!(alias.as_slice()[1].same(&keep));
    drop(alias);
    drop(frames);
    file.punch_hole(14 * WINDOW, WINDOW).unwrap();
    assert_eq!(file.allocated(), 63 * WINDOW);
    assert_eq!(budget.available(), 6 * WINDOW);
    let next = file.fault_frames(14, 2).unwrap();
    assert!(!next.as_slice()[0].same(&old));
    assert!(next.as_slice()[1].same(&keep));
    let mut buf = [1; 3];
    page.read(5, &mut buf).unwrap();
    assert_eq!(buf, [0; 3]);
    page.write(5, b"old").unwrap();
    assert_eq!(file.read_at((14 * WINDOW + 5) as u64, 3).unwrap(), [0; 3]);
    drop(next);
    drop(file);
    assert_eq!(budget.available(), 68 * WINDOW);
    drop(page);
    assert_eq!(budget.available(), 68 * WINDOW);
    drop(old);
    assert_eq!(budget.available(), 69 * WINDOW);
    drop(keep);
    assert_eq!(budget.available(), 70 * WINDOW);
}

#[test]
fn sparse_punch_preserves_partial_edges_even_across_a_frame_directory() {
    let file = SharedFile::anonymous().unwrap();
    file.set_len(MAX_SHARED_LENGTH).unwrap();
    let begin = 63 * WINDOW;
    let end = MAX_SHARED_LENGTH + 1 - WINDOW;
    file.write_at(begin as u64, &[4; WINDOW]).unwrap();
    file.write_at(end as u64, &[7; WINDOW - 1]).unwrap();
    file.reserve_range(begin + WINDOW, 10 * WINDOW).unwrap();
    assert_eq!(file.allocated(), 12 * WINDOW);
    file.punch_hole(begin + 3, end - begin).unwrap();
    assert_eq!(file.len(), MAX_SHARED_LENGTH);
    assert_eq!(file.allocated(), 2 * WINDOW);
    assert_eq!(file.read_at(begin as u64, 5).unwrap(), [4, 4, 4, 0, 0]);
    assert_eq!(file.read_at(end as u64, 5).unwrap(), [0, 0, 0, 7, 7]);
    file.punch_hole(begin + 1, 1).unwrap();
    assert_eq!(file.read_at(begin as u64, 4).unwrap(), [4, 0, 4, 0]);
    file.set_len(begin + 1).unwrap();
    assert_eq!(file.allocated(), WINDOW);
    file.set_len(begin + WINDOW).unwrap();
    assert_eq!(file.read_at(begin as u64, 4).unwrap(), [4, 0, 0, 0]);
}

#[test]
fn rejected_run_issues_no_frames_and_keeps_an_existing_island() {
    let budget = SharedBudget::new(3 * WINDOW);
    let file = SharedFile::anonymous_in(budget.clone()).unwrap();
    file.set_len(128 * WINDOW).unwrap();
    let old = file.fault_frames(2, 1).unwrap();
    assert!(file.fault_frames(0, 4).is_err());
    assert!(file.fault_frames(126, 3).is_err());
    assert_eq!(budget.available(), 2 * WINDOW);
    assert_eq!(
        file.0
            .physical
            .pages
            .inspect(|table| table.range(0..128).count()),
        1
    );
    let again = file.fault_frames(1, 3).unwrap();
    assert!(again.as_slice()[1].same(&old.as_slice()[0]));
    drop(file);
    drop(again);
    assert_eq!(budget.available(), 2 * WINDOW);
    drop(old);
    assert_eq!(budget.available(), 3 * WINDOW);
}

#[test]
fn a_raw_pin_outliving_the_byte_mapping_still_observes_withdrawal() {
    let file = SharedFile::anonymous().unwrap();
    file.write_at(0, &[71; WINDOW]).unwrap();
    let frames = file.fault_frames(0, 1).unwrap();
    let frame = &frames.as_slice()[0];
    // SAFETY: this test's byte provider uses AtomicU8 over the pinned page.
    let byte = unsafe { &*frame.pointer().cast::<AtomicU8>() };
    assert_eq!(byte.load(Ordering::Relaxed), 71);
    file.punch_hole(0, WINDOW).unwrap();
    assert_eq!(byte.load(Ordering::Relaxed), 0);
    file.write_at(0, b"x").unwrap();
    assert_eq!(byte.load(Ordering::Relaxed), 0);
}

#[test]
fn busy_final_edge_aborts_the_entire_punch_before_any_visible_clear() {
    struct Busy(Bytes);
    impl ResidentPage for Busy {
        fn read(&self, at: usize, out: &mut [u8]) -> io::Result<()> {
            self.0.read(at, out)
        }
        fn write(&self, at: usize, bytes: &[u8]) -> io::Result<()> {
            self.0.write(at, bytes)
        }
        fn prepare_clear(&self, at: usize, len: usize) -> io::Result<Box<dyn FnOnce() + '_>> {
            if at == 0 && len < WINDOW {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.0.prepare_clear(at, len)
        }
    }
    let budget = SharedBudget::new(3 * WINDOW);
    let file =
        SharedFile::resident_in(budget.clone(), |storage| Arc::new(Busy(Bytes(storage)))).unwrap();
    for i in 0..3 {
        file.write_at((i * WINDOW) as u64, &[55; WINDOW]).unwrap();
    }
    assert_eq!(
        file.punch_hole(1, 2 * WINDOW).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(file.allocated(), 3 * WINDOW);
    assert_eq!(file.read_at(0, 3 * WINDOW).unwrap(), vec![55; 3 * WINDOW]);
    file.punch_hole(1, 2 * WINDOW - 1).unwrap();
    assert_eq!(budget.available(), WINDOW);
    assert_eq!(file.read_at(0, 2).unwrap(), [55, 0]);
    assert_eq!(file.read_at((2 * WINDOW) as u64, 1).unwrap(), [55]);
}

#[test]
fn fully_written_large_run_has_no_cold_wrappers_and_releases_punched_lanes() {
    let n = 512;
    let budget = SharedBudget::new(n * WINDOW);
    let file = SharedFile::anonymous_in(budget.clone()).unwrap();
    let mut data = vec![0x62; n * WINDOW];
    data[WINDOW] = 0x55;
    data[n * WINDOW - 1] = 0x99;
    assert_eq!(file.write_at(0, &data).unwrap(), data.len());
    file.0.physical.pages.with_snapshot(|s| {
        let first = s.get(0).unwrap();
        assert_eq!(s.range(0..512).count(), 512);
        assert!(s
            .range(0..512)
            .all(|(_, p)| p.bytes.is_none() && p.frame.same_run(&first.frame)));
    });
    assert_eq!(file.read_at((n * WINDOW - 1) as u64, 1).unwrap(), [0x99]);
    let pin = file.fault_frames(70, 1).unwrap();
    file.punch_hole(2 * WINDOW, (n - 4) * WINDOW).unwrap();
    assert_eq!(file.allocated(), 4 * WINDOW);
    assert_eq!(budget.available(), (n - 5) * WINDOW);
    assert_eq!(file.read_at(WINDOW as u64, 1).unwrap(), [0x55]);
    assert_eq!(file.read_at((n * WINDOW - 1) as u64, 1).unwrap(), [0x99]);
    drop(pin);
    assert_eq!(budget.available(), (n - 4) * WINDOW);
    drop(file);
    assert_eq!(budget.available(), n * WINDOW);
}

#[test]
fn fresh_full_io_skips_byte_objects_but_never_replaces_an_existing_pin() {
    let file = SharedFile::anonymous().unwrap();
    file.set_len(70 * WINDOW).unwrap();
    let old = file.map(5 * WINDOW, WINDOW).unwrap().into_page().unwrap();
    let data = (0..70 * WINDOW)
        .map(|i| (i / WINDOW + 1) as u8)
        .collect::<Vec<_>>();
    assert_eq!(file.write_at(0, &data).unwrap(), data.len());
    file.0.physical.pages.with_snapshot(|s| {
        assert!(s
            .range(0..70)
            .all(|(index, p)| p.bytes.is_some() == (index == 5)));
        assert!(s.get(8).unwrap().frame.same_run(&s.get(63).unwrap().frame));
        assert!(!s.get(63).unwrap().frame.same_run(&s.get(64).unwrap().frame));
    });
    let mut byte = [0];
    old.read(7, &mut byte).unwrap();
    assert_eq!(byte, [6]);
    assert_eq!(file.read_at(0, data.len()).unwrap(), data);
    let budget = SharedBudget::new(5 * WINDOW);
    let file = SharedFile::anonymous_in(budget.clone()).unwrap();
    let count = file.write_at(4, &data).unwrap();
    assert_eq!(count, 5 * WINDOW - 4);
    assert_eq!(file.len(), count + 4);
    assert_eq!(file.allocated(), 5 * WINDOW);
    assert_eq!(file.read_at(4, data.len()).unwrap(), &data[..count]);
    drop(file);
    assert_eq!(budget.available(), 5 * WINDOW);
}
