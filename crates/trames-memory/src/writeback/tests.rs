// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{CpuMemory, HardwareWrites, Permissions};
use core::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Mutex;

const A: u64 = 0x10000;
const B: u64 = 0x20000;
struct TestPage {
    bytes: Arc<SharedPage>,
    id: u64,
    fail: AtomicBool,
    seen: Mutex<Vec<(usize, usize)>>,
    closed: Arc<AtomicUsize>,
    versioned: bool,
}
impl TestPage {
    fn new(versioned: bool) -> Arc<Self> {
        Arc::new(Self {
            bytes: Arc::new(SharedPage::zero()),
            id: new_backing_identity(),
            fail: AtomicBool::new(false),
            seen: Default::default(),
            closed: Default::default(),
            versioned,
        })
    }
    fn map(self: &Arc<Self>, m: &mut Memory, at: u64) {
        m.map_linear(at, PAGE_SIZE, self.clone(), true, Permissions::RW, false)
            .unwrap();
    }
}
struct Close(Arc<AtomicUsize>);
impl SyncResource for Close {
    fn layout(&self) -> Option<Arc<layout::Layout>> {
        None
    }
    fn sync(&self) -> Result<(), MemoryError> {
        self.0.fetch_add(1, Relaxed);
        Ok(())
    }
}
impl PageBacking for TestPage {
    fn fixed_storage(&self) -> bool {
        true
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        Some(self.bytes.clone())
    }
    fn write_tracking(&self) -> WriteTracking {
        if self.versioned {
            WriteTracking::File
        } else {
            WriteTracking::Exact
        }
    }
    fn linear_mapping(&self) -> bool {
        true
    }
    fn writable(&self) -> bool {
        true
    }
    fn version(&self) -> u64 {
        self.bytes.revision()
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.id, 0))
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn check(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        self.bytes.copy_read(offset, out);
        Ok(())
    }
    fn write(&self, offset: usize, input: &[u8]) -> Result<(), MemoryError> {
        self.bytes.copy_write(offset, input);
        self.publish_write(offset, input.len())
    }
    fn publish_write(&self, offset: usize, len: usize) -> Result<(), MemoryError> {
        if offset == 128 && self.fail.swap(false, Relaxed) {
            return Err(MemoryError::BackingIo(5));
        }
        self.seen.lock().unwrap().push((offset, len));
        Ok(())
    }
    fn sync_key(&self) -> Option<u64> {
        Some(self.id)
    }
    fn sync(&self) -> Result<(), MemoryError> {
        self.closed.fetch_add(1, Relaxed);
        Ok(())
    }
    fn close_resource(&self) -> Option<Arc<dyn SyncResource>> {
        Some(Arc::new(Close(self.closed.clone())))
    }
}

#[test]
fn sparse_aliases_keep_dirty_suffix_and_close_on_original_resource() {
    let mut m = Memory::unprojected(1 << 26);
    let file = TestPage::new(true);
    file.map(&mut m, A);
    file.map(&mut m, B);
    let sync = m.prepare_sync(A, PAGE_SIZE).unwrap();
    assert_eq!(m.resident_bytes(), 0);
    let mut task = m.task_memory().unwrap();
    assert_eq!(task.read_array::<1>(A), Ok([0]));
    assert!(task.mm().hosted_root().hardware_write_frame(A).is_err());
    task.write_array(A, [9]).unwrap();
    task.write_array(B, [10]).unwrap();
    task.write_array(B + 128, [11]).unwrap();
    assert_eq!(task.read_array::<1>(A), Ok([10]));
    assert!(m.owner.pages.is_empty() && m.owner.frames.is_empty());
    assert!(m.owner.mm.writes.load().is_none());
    assert_eq!(m.worker_dirty_backing(A), Some(false));
    drop(task);
    file.fail.store(true, Relaxed);
    // A live shmem withdrawal cannot consume a fallible provider or
    // advance its failure/retry sequence.
    m.owner.mm.file_writes.finish_withdrawal();
    assert!(file.seen.lock().unwrap().is_empty());
    assert_eq!(m.publish_joined(), Err(MemoryError::BackingIo(5)));
    assert!(m.task_memory().is_none());
    assert_eq!(*file.seen.lock().unwrap(), [(0, 64)]);
    m.publish_joined().unwrap();
    m.publish_joined().unwrap();
    assert_eq!(*file.seen.lock().unwrap(), [(0, 64), (128, 64)]);
    assert_eq!(m.worker_dirty_backing(B), None);
    assert_eq!(m.close_resources().len(), 1);
    m.unmap(A, PAGE_SIZE).unwrap();
    m.unmap(B, PAGE_SIZE).unwrap();
    let target = TestPage::new(true);
    target.map(&mut m, A);
    sync.run().unwrap();
    let closed = m.take_closed_resources();
    assert_eq!(closed.len(), 1);
    closed[0].sync().unwrap();
    assert_eq!(file.closed.load(Relaxed), 2);
    assert_eq!(target.closed.load(Relaxed), 0);
}

#[test]
fn sparse_dirty_obligations_belong_to_each_mm() {
    let mut left = Memory::unprojected(1 << 26);
    let mut right = Memory::unprojected(1 << 26);
    let file = TestPage::new(true);
    file.map(&mut left, A);
    file.map(&mut right, B);
    left.task_memory().unwrap().write_array(A, [1]).unwrap();
    right
        .task_memory()
        .unwrap()
        .write_array(B + 128, [2])
        .unwrap();
    left.publish_joined().unwrap();
    assert_eq!(*file.seen.lock().unwrap(), [(0, 64)]);
    assert_eq!(right.worker_dirty_backing(B), Some(false));
    right.publish_joined().unwrap();
    assert_eq!(*file.seen.lock().unwrap(), [(0, 64), (128, 64)]);
    assert_eq!(left.worker_dirty_backing(A), None);
}

#[test]
fn sparse_harvest_and_conservative_publish_do_not_need_a_slot_or_follow_va_reuse() {
    for (tracked, versioned) in [(true, true), (false, true), (false, false), (true, false)] {
        let mut m = Memory::unprojected(1 << 26);
        let file = TestPage::new(versioned);
        file.map(&mut m, A);
        file.map(&mut m, B);
        let mut task = m.task_memory().unwrap();
        let mut writes = if tracked {
            HardwareWrites::with_dirty_tracking()
        } else {
            HardwareWrites::default()
        };
        task.write_array(A, [1]).unwrap();
        task.write_array(B, [2]).unwrap();
        let root = task.mm().hosted_root();
        let old = root.hardware_write_frame(A).unwrap();
        assert_eq!(old.publication_word(), None);
        writes.replace(A, Some(old.clone()));
        writes.replace(B, Some(root.hardware_write_frame(B).unwrap()));
        drop(root);
        drop(task);
        m.publish_joined().unwrap();
        file.seen.lock().unwrap().clear();
        writes.publish(&m.owner.mm).unwrap();
        writes.publish(&m.owner.mm).unwrap();
        if tracked && versioned {
            assert!(!m.has_uncommitted());
            writes.record_dirty(B, &mut |_| panic!("explicit binding"));
        }
        writes.remove_range(B..B + PAGE_SIZE);
        m.publish_joined().unwrap();
        assert_eq!(*file.seen.lock().unwrap(), [(0, PAGE_SIZE as usize)]);
        m.unmap(A, PAGE_SIZE).unwrap();
        let replacement = TestPage::new(versioned);
        replacement.map(&mut m, A);
        let mut task = m.task_memory().unwrap();
        task.write_array(A, [3]).unwrap();
        assert_eq!(
            task.mm().hosted_root().publish_dirty(&old),
            Err(MemoryError::InvalidRange)
        );
        assert_eq!(writes.publish(task.mm()), Err(MemoryError::InvalidRange));
        drop(task);
        m.publish_joined().unwrap();
        assert_eq!(*replacement.seen.lock().unwrap(), [(0, 64)]);
    }
}

#[test]
fn mixed_root_keeps_observers_on_the_original_journal_after_unbind() {
    let mut m = Memory::unprojected(1 << 26);
    let direct = TestPage::new(true);
    let explicit = TestPage::new(true);
    let ram = A + PAGE_SIZE;
    m.map_shared_anonymous(ram, PAGE_SIZE, Permissions::RW, false)
        .unwrap();
    direct.map(&mut m, A);
    m.map_backed(B, vec![explicit.clone()], true, Permissions::RW, false)
        .unwrap();
    let mut writes = HardwareWrites::default();
    {
        let mut task = m.task_memory().unwrap();
        task.write_array(A, [1]).unwrap();
        task.write_array(B, [2]).unwrap();
        task.write_array(ram, [3]).unwrap();
        let root = task.mm().hosted_root();
        for va in [A, ram, B] {
            writes.replace(va, Some(root.hardware_write_frame(va).unwrap()));
        }
    }
    m.publish_joined().unwrap();
    writes.publish(&m.owner.mm).unwrap();
    writes.remove_range(A..B + PAGE_SIZE);
    for file in [&direct, &explicit] {
        assert!(file.bytes.hardware_writers.get().unwrap().pending());
    }
    m.publish_joined().unwrap();
    for file in [&direct, &explicit] {
        assert!(!file.bytes.hardware_writers.get().unwrap().pending());
        assert_eq!(
            *file.seen.lock().unwrap(),
            [(0, 64), (0, PAGE_SIZE as usize)]
        );
    }
}

#[test]
fn conservative_withdrawal_can_precede_the_first_capture() {
    let mut m = Memory::unprojected(1 << 26);
    let file = TestPage::new(true);
    let survivor = TestPage::new(true);
    file.map(&mut m, A);
    survivor.map(&mut m, B);
    let mut writes = HardwareWrites::default();
    {
        let mut task = m.task_memory().unwrap();
        for va in [A, B] {
            task.write_array(va, [17]).unwrap();
            let root = task.mm().hosted_root();
            writes.replace(va, Some(root.hardware_write_frame(va).unwrap()));
        }
    }
    m.publish_joined().unwrap();
    file.seen.lock().unwrap().clear();
    survivor.seen.lock().unwrap().clear();
    writes.withdraw_conservative(A..A + PAGE_SIZE).unwrap();
    m.publish_joined().unwrap();
    assert_eq!(*file.seen.lock().unwrap(), [(0, PAGE_SIZE as usize)]);
    assert!(survivor.seen.lock().unwrap().is_empty());
    writes.publish(&m.owner.mm).unwrap();
    m.publish_joined().unwrap();
    assert_eq!(*survivor.seen.lock().unwrap(), [(0, PAGE_SIZE as usize)]);
    assert_eq!(file.seen.lock().unwrap().len(), 1);
}

#[test]
fn shared_ram_tracks_hardware_visibility_without_file_writeback() {
    for tracked in [false, true] {
        let mut m = Memory::unprojected(1 << 26);
        let page = crate::SharedAnonymousPages::fixed_mapping(1).pop().unwrap();
        let bytes = page.shared_page().unwrap();
        let mut writes = if tracked {
            HardwareWrites::with_dirty_tracking()
        } else {
            HardwareWrites::default()
        };
        for at in [A, B] {
            m.map_linear(at, PAGE_SIZE, page.clone(), true, Permissions::RW, false)
                .unwrap();
        }
        let mut task = m.task_memory().unwrap();
        task.write_array(A, [42]).unwrap();
        task.write_array(B, [43]).unwrap();
        assert_eq!(task.read_array::<1>(A).unwrap(), [43]);
        assert!(!m.has_uncommitted(), "kernel stores need no file writer");
        let root = task.mm().hosted_root();
        for at in [A, B] {
            let token = root.hardware_write_frame(at).unwrap();
            assert!(token.direct.is_none());
            assert_eq!(token.publication_word(), None);
            writes.replace(at, Some(token));
        }
        assert!(!writes.tracks_files());
        assert!(writes.tracked_chunks().next().is_none());
        let before = bytes.revision();
        writes.publish(task.mm()).unwrap();
        assert_eq!(bytes.revision(), before + 1);
        writes.replace(A, None);
        writes.publish(task.mm()).unwrap();
        writes.replace(B, None);
        assert_eq!(bytes.revision(), before + 2);
        assert!(!bytes.hardware_writers.get().unwrap().pending());
        assert!(!m.has_uncommitted());
    }
}
