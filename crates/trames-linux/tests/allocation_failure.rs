// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise actual allocator refusal in an isolated test binary.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};
use trames_linux::DirectSyscalls;
use trames_memory::{Memory, Permissions};
use trames_vfs::{Errno, FileEpoch, Vfs, AT_FDCWD};

const SIZE: usize = 65536;
#[derive(Clone, Copy)]
enum Refusal {
    Transfer,
    Next,
}
thread_local! {
    static REFUSE: Cell<Option<Refusal>> = const { Cell::new(None) };
}
struct TestAllocator;

// SAFETY: reject one matching allocation on the calling thread and forward all other
// requests to System unchanged. Default realloc preserves the old allocation
// if the replacement allocation fails.
unsafe impl GlobalAlloc for TestAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let refused = REFUSE.try_with(|v| match v.get() {
            None => false,
            Some(Refusal::Transfer) if layout.size() != SIZE || layout.align() != 1 => false,
            Some(_) => {
                v.set(None);
                true
            }
        });
        if refused.unwrap_or(false) {
            return core::ptr::null_mut();
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: TestAllocator = TestAllocator;

#[test]
fn rejected_write_does_not_publish_data_or_advance_the_open_file() {
    let mut memory = Memory::default();
    memory.map(0x1000, 0x11000, Permissions::RW).unwrap();
    let payload = vec![0x5a; SIZE];
    memory.write(0x2000, &payload).unwrap();
    for (i, value) in [0x2000u64, 0x8000, 0xa000, 0x8000].into_iter().enumerate() {
        memory
            .write_array(0x1000 + i as u64 * 8, value.to_le_bytes())
            .unwrap();
    }
    for number in [64, 66, 68, 70, 287] {
        let mut vfs = Vfs::default();
        vfs.import_file(b"/file", b"old".to_vec()).unwrap();
        let fd = vfs.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
        let mut epoch = FileEpoch::default();
        let direct =
            DirectSyscalls::new(vfs.direct_descriptors()).with_files(epoch.capture(&vfs, true));
        let (address, count) = if matches!(number, 64 | 68) {
            (0x2000, SIZE as u64)
        } else {
            (0x1000, 2)
        };
        let args = [fd as u64, address, count, 1, 0, 0];
        REFUSE.set(Some(Refusal::Transfer));
        let result = direct.invoke_file(number, args, &mut memory);
        assert!(
            REFUSE.replace(None).is_none(),
            "transfer not observed for {number}"
        );
        assert_eq!(result, Some(Err(Errno(12))));
        assert_eq!(vfs.seek(fd, 0, 1).unwrap(), 0);
        assert_eq!(vfs.pread(fd, SIZE, 0).unwrap(), b"old");
        assert_eq!(
            direct.invoke_file(number, args, &mut memory),
            Some(Ok(SIZE as u64))
        );
        assert_eq!(
            vfs.seek(fd, 0, 1).unwrap(),
            if number < 67 { SIZE as u64 } else { 0 }
        );
        assert_eq!(
            vfs.pread(fd, SIZE, u64::from(number >= 67)).unwrap(),
            payload
        );
    }
}

#[test]
fn journal_allocation_failure_never_reports_an_incomplete_delta() {
    use trames_execution::memory::revocation::{
        HardwareHistory, HardwareMappingReset, HARDWARE_HISTORY_ENTRIES,
    };
    let mut history = HardwareHistory::default();
    let edit = |i: u64| vec![2 * i..2 * i + 1, 2 * i + 1..2 * i + 2];
    let ranges = edit(1);
    REFUSE.set(Some(Refusal::Next));
    history.record(1, ranges);
    assert!(REFUSE.replace(None).is_none());
    assert_eq!(history.range_count(), 0);
    assert!(matches!(
        history.delta(1, 2, 0),
        Err(HardwareMappingReset::HistoryExpired)
    ));
    history.record(2, edit(2));
    for i in 3..HARDWARE_HISTORY_ENTRIES as u64 {
        let ranges = edit(i);
        REFUSE.set(Some(Refusal::Next));
        history.record(i, ranges);
        if REFUSE.replace(None).is_some() {
            continue;
        }
        assert!(matches!(
            history.delta(2, i + 1, 0),
            Err(HardwareMappingReset::HistoryExpired)
        ));
        assert!(history.delta(i, i + 1, 0).unwrap().eq(edit(i)));
        history.record(i + 1, edit(i + 1));
        let retained = history.range_count() / 2;
        let start = i + 2 - retained as u64;
        assert!(history
            .delta(start, i + 2, 0)
            .unwrap()
            .eq((start..i + 2).flat_map(edit)));
        assert!(matches!(
            history.delta(start - 1, i + 2, 0),
            Err(HardwareMappingReset::HistoryExpired)
        ));
        return;
    }
    panic!("journal did not grow");
}

#[test]
fn failed_scratch_growth_preserves_the_previous_buffer_and_file_position() {
    let mut linux = trames_linux::Linux::new(0);
    let mut memory = Memory::default();
    memory.map(0x1000, SIZE as u64, Permissions::RW).unwrap();
    memory.write(0x1000, &vec![0x31; SIZE]).unwrap();
    linux.vfs.import_file(b"/file", b"old".to_vec()).unwrap();
    let fd = linux.vfs.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
    let mut output = trames_linux::CapturedOutput::default();
    let mut scratch = vec![0x21; SIZE / 2];
    let original = scratch.as_ptr();
    let args = [fd as u64, 0x1000, SIZE as u64, 0, 0, 0];
    REFUSE.set(Some(Refusal::Transfer));
    let failed = linux.write_scratch(args, &memory, &mut output, &mut scratch);
    assert!(REFUSE.replace(None).is_none());
    assert_eq!(failed, Err(Errno(12)));
    assert_eq!(scratch.as_ptr(), original);
    assert_eq!(scratch, vec![0x21; SIZE / 2]);
    assert_eq!(linux.vfs.seek(fd, 0, 1).unwrap(), 0);
    assert_eq!(linux.vfs.pread(fd, SIZE, 0).unwrap(), b"old");
    assert_eq!(
        linux.write_scratch(args, &memory, &mut output, &mut scratch),
        Ok(SIZE as u64)
    );
    assert_eq!(linux.vfs.seek(fd, 0, 1).unwrap(), SIZE as u64);
    assert_eq!(linux.vfs.pread(fd, SIZE, 0).unwrap(), vec![0x31; SIZE]);
}
