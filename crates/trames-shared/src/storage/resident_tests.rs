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
    fn prepare_clear(&self, at: usize) -> io::Result<Box<dyn FnOnce() + '_>> {
        Ok(Box::new(move || {
            self.write(at, &[0; ResidentStorage::SIZE][at..]).unwrap()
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
