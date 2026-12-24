// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use alloc::sync::Arc;
use trames_memory::{
    CgroupMemoryKind, CgroupMemoryTarget, CgroupPageCharge, CgroupReclaim, MemoryCgroup, PageWait,
};

struct Held(Arc<PageWait>);
impl CgroupReclaim for Held {
    fn reclaim(&self, _: &MemoryCgroup, _: usize) -> usize {
        0
    }
    fn writeback(&self, _: &Arc<MemoryCgroup>, _: usize) -> Option<Arc<PageWait>> {
        (!self.0.ready()).then(|| self.0.clone())
    }
}
fn image(pages: usize, dynamic: bool, interpreter: bool) -> Vec<u8> {
    let mut bytes = vec![41; pages * PAGE_SIZE as usize];
    bytes[..176].fill(0);
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    bytes[16..18].copy_from_slice(&(if dynamic { 3u16 } else { 2u16 }).to_le_bytes());
    bytes[18..20].copy_from_slice(&183u16.to_le_bytes());
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    bytes[24..32].copy_from_slice(&0x1078u64.to_le_bytes());
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
    bytes[56..58].copy_from_slice(&(if interpreter { 2u16 } else { 1u16 }).to_le_bytes());
    bytes[64..68].copy_from_slice(&1u32.to_le_bytes());
    bytes[68..72].copy_from_slice(&5u32.to_le_bytes());
    bytes[80..88].copy_from_slice(&0x1000u64.to_le_bytes());
    bytes[96..104].copy_from_slice(&(pages as u64 * PAGE_SIZE).to_le_bytes());
    bytes[104..112].copy_from_slice(&(pages as u64 * PAGE_SIZE).to_le_bytes());
    bytes[112..120].copy_from_slice(&PAGE_SIZE.to_le_bytes());
    if interpreter {
        bytes[120..124].copy_from_slice(&3u32.to_le_bytes());
        bytes[128..136].copy_from_slice(&256u64.to_le_bytes());
        bytes[152..160].copy_from_slice(&7u64.to_le_bytes());
        bytes[256..263].copy_from_slice(b"/ld.so\0");
    }
    bytes
}
#[test]
fn sparse_metadata_preserves_absolute_offsets_and_rejects_short_reads() {
    let mut bytes = image(8, true, true);
    let ph = 8192 - 16;
    let path = 24576 - 1;
    bytes[32..40].copy_from_slice(&(ph as u64).to_le_bytes());
    bytes[128..136].copy_from_slice(&(path as u64).to_le_bytes());
    bytes.copy_within(64..176, ph);
    bytes.copy_within(256..263, path);
    let ranges = [0..64, ph..ph + 112, path..path + 7];
    let mut calls = Vec::new();
    let header = Header::<Aarch64Abi>::parse_with(bytes.len(), 0x400000, |r| {
        calls.push(r.clone());
        bytes.get(r)
    })
    .unwrap();
    assert_eq!(calls, ranges);
    assert_eq!(header.interpreter, Some(&b"/ld.so"[..]));
    let layout = header.plan(|s| assert_eq!(s.filesz, bytes.len())).unwrap();
    assert_eq!((layout.phoff, layout.phend), (ph, ph + 112));
    assert_eq!(layout.entry, 0x401078);
    for fail in ranges {
        let result = Header::<Aarch64Abi>::parse_with(bytes.len(), 0x400000, |mut r| {
            if r == fail {
                r.end -= 1;
            }
            bytes.get(r)
        });
        assert!(matches!(
            result,
            Err(PlanError::Invalid("short metadata read"))
        ));
    }
}
#[test]
fn first_mapping_wait_keeps_the_accepted_elf_and_resumes_the_same_segment() {
    struct File {
        wait: Arc<PageWait>,
        read_header: bool,
    }
    impl Source for File {
        fn read(&mut self, range: core::ops::Range<usize>) -> Result<Vec<u8>, ElfError> {
            assert_eq!(range, 0..PAGE_SIZE as usize);
            assert!(!self.read_header, "reopened prepared input");
            self.read_header = true;
            Ok(image(1, false, false))
        }
        fn mapping(
            &self,
            offset: u64,
        ) -> Result<Option<Arc<dyn trames_memory::PageBacking>>, ElfError> {
            assert_eq!(offset, 0);
            if !self.wait.ready() {
                return Err(self.wait.fault(offset).into());
            }
            Ok(None)
        }
    }
    let wait = Arc::new(PageWait::default());
    let mut input = Input::file(
        PAGE_SIZE as usize,
        File {
            wait: wait.clone(),
            read_header: false,
        },
    )
    .unwrap();
    input.prepare::<Aarch64Abi>().unwrap();
    let mut loader =
        Loader::from_inputs(input, 4096, None, None, trames_memory::ADDRESS_LIMIT).unwrap();
    assert!(loader.run().unwrap().is_none());
    assert!(Arc::ptr_eq(loader.wait().unwrap(), &wait));
    assert!(loader.run().unwrap().is_none());
    wait.finish();
    let loaded = loader.run().unwrap().unwrap();
    assert_eq!(loaded.memory.read_array::<1>(0x1000 + 300).unwrap(), [41]);
}

#[test]
fn main_and_interpreter_mapping_resume_original_pages_and_owner_after_migration() {
    for interpreted in [false, true] {
        let group = MemoryCgroup::new(None);
        group.set_limit((2 + usize::from(interpreted)) * PAGE_SIZE as usize);
        let other = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let ballast = CgroupPageCharge::new(CgroupMemoryKind::File).unwrap();
        let held = Arc::new(Held(Arc::default()));
        ballast.register_reclaimer(&(held.clone() as Arc<dyn CgroupReclaim>));
        let mut loader = Loader::new(
            image(if interpreted { 1 } else { 2 }, false, interpreted),
            16 * PAGE_SIZE as usize,
            None,
            interpreted.then(|| (image(2, true, false), None)),
        )
        .unwrap();
        assert!(loader.run().unwrap().is_none());
        assert!(target.take_oom().is_none());
        assert_eq!(group.current(), group.limit());
        target.set(Some(other.clone()));
        drop(ballast);
        held.0.finish();
        let loaded = loader.run().unwrap().unwrap();
        assert_eq!(loaded.memory.read_array::<1>(0x1000 + 300).unwrap(), [41]);
        let last = if interpreted {
            INTERPRETER_BASE + 0x2000
        } else {
            0x2000
        };
        assert_eq!(loaded.memory.read_array::<1>(last + 300).unwrap(), [41]);
        assert_eq!(other.current(), 0);
        assert_eq!(group.current(), group.limit());
        drop(loaded);
        assert_eq!(group.current(), 0);
    }
}
#[test]
fn cancelling_partial_elf_mapping_retires_only_its_original_physical_pages() {
    let group = MemoryCgroup::new(None);
    group.set_limit(2 * PAGE_SIZE as usize);
    let target = Arc::new(CgroupMemoryTarget::default());
    target.set(Some(group.clone()));
    let _scope = target.scope();
    let ballast = CgroupPageCharge::new(CgroupMemoryKind::File).unwrap();
    let held = Arc::new(Held(Arc::default()));
    ballast.register_reclaimer(&(held.clone() as Arc<dyn CgroupReclaim>));
    let mut loader =
        Loader::new(image(2, false, false), 8 * PAGE_SIZE as usize, None, None).unwrap();
    assert!(loader.run().unwrap().is_none());
    drop(loader);
    assert_eq!(group.current(), PAGE_SIZE as usize);
    assert!(target.take_oom().is_none());
    drop(ballast);
    assert_eq!(group.current(), 0);
}

#[test]
fn amd64_exec_pie_and_interpreter_require_the_selected_machine() {
    for dynamic in [false, true] {
        let mut bytes = image(1, dynamic, false);
        bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
        bytes[24..32].copy_from_slice(&0x1079u64.to_le_bytes());
        assert!(load(&bytes, 65536).is_err());
        let loaded = load_for::<X86_64Abi>(&bytes, 65536).unwrap();
        assert_eq!(loaded.entry, 0x1079 + if dynamic { 0x4000_0000 } else { 0 });
    }
    let arm = image(1, false, false);
    assert!(load_for::<X86_64Abi>(&arm, 65536).is_err());
    let mut main = image(1, false, true);
    main[18..20].copy_from_slice(&62u16.to_le_bytes());
    assert!(matches!(
        load_with_interpreter_for::<X86_64Abi>(&main, 65536, |_| Ok(arm.clone())),
        Err(ElfError::Interpreter(80))
    ));
    let mut interp = image(1, true, false);
    interp[18..20].copy_from_slice(&62u16.to_le_bytes());
    let loaded =
        load_with_interpreter_for::<X86_64Abi>(&main, 65536, |_| Ok(interp.clone())).unwrap();
    assert_eq!(loaded.interpreter_base, INTERPRETER_BASE);
    assert_eq!(loaded.start_entry, INTERPRETER_BASE + 0x1078);
    assert_eq!(loaded.entry, 0x1078);
}
#[test]
fn amd64_rejects_noncanonical_loads_elf32_and_x32() {
    let mut bytes = image(1, false, false);
    bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
    bytes[80..88].copy_from_slice(&(1u64 << 47).to_le_bytes());
    bytes[24..32].copy_from_slice(&((1u64 << 47) + 0x78).to_le_bytes());
    assert!(load_for::<X86_64Abi>(&bytes, 65536).is_err());
    for machine in [3u16, 62] {
        let mut bytes = image(1, false, false);
        bytes[4] = 1;
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        assert!(load_for::<X86_64Abi>(&bytes, 65536).is_err());
    }
}

#[test]
fn amd64_elf_execute_and_write_pages_have_implicit_data_read_permission() {
    for flags in [1u32, 3] {
        let mut bytes = image(1, false, false);
        bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
        bytes[68..72].copy_from_slice(&flags.to_le_bytes());
        let elf = load_for::<X86_64Abi>(&bytes, 65536).unwrap();
        assert_eq!(elf.memory.read_array::<1>(0x112c).unwrap(), [41]);
        let maps = String::from_utf8(elf.memory.memory_report().maps().to_vec()).unwrap();
        assert!(
            maps.contains(if flags == 1 { "--xp" } else { "-wxp" }),
            "{maps}"
        );
    }
}

#[test]
fn jit_va_limit_places_dynamic_interpreter_inside_the_arena() {
    let limit = 1 << 34;
    let mut loader = Loader::new_with_va_limit(
        image(1, false, true),
        16 * PAGE_SIZE as usize,
        None,
        Some((image(1, true, false), None)),
        limit,
    )
    .unwrap();
    let loaded = loader.run().unwrap().unwrap();
    assert_eq!(loaded.memory.va_limit(), limit);
    assert_eq!(loaded.interpreter_base, limit / 2);
    assert!(loaded.memory.highest_mapped_end() < limit);
    assert_eq!(loaded.memory.clone().va_limit(), limit);
}
