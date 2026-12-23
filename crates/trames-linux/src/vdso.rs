// SPDX-License-Identifier: GPL-3.0-or-later
//! Statically selected Linux vDSO, independent of the execution backend.
//! Guest RX code uses ordinary memory; ARM also has adjacent R calibration data.
use core::marker::PhantomData;
use trames_execution::{Aarch64Abi, GuestAbi, X86_64Abi};
use trames_memory::{Memory, MemoryError, Permissions, PAGE_SIZE};
use trames_shared::prelude::*;
#[path = "vdso/code.rs"]
mod code;
mod live;
#[path = "vdso/x86_64_code.rs"]
mod x86_64_code;
pub use live::{bind, bind_with_counter, Clock};
pub const AUXV: u64 = 33; // AT_SYSINFO_EHDR
pub const DATA: u64 = PAGE_SIZE;
const MAGIC: [u8; 8] = *b"TRMCLK01";
const DYNAMIC: usize = 0x180;
const SYMTAB: usize = 0x280;
const STRTAB: usize = 0x3c0;
const HASH: usize = 0x540;
const VERSYM: usize = 0x590;
const VERDEF: usize = 0x5c0;
#[derive(Clone, Copy, Default)]
pub struct TimeBase {
    /// Backend supplies the current Runtime slot through the DPL3 LSL selector.
    pub getcpu_lsl: bool,
    pub counter_includes_suspend: bool,
    pub counter: u64,
    pub frequency: u64,
    pub seconds: u64,
    pub nanos: u64,
    pub realtime_seconds: u64,
    pub realtime_nanos: u64,
    pub boot_seconds: u64,
    pub boot_nanos: u64,
}
fn word(b: &mut [u8], at: usize, v: u64, n: usize) {
    b[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
}
fn hash(name: &str) -> u32 {
    let mut h = 0u32;
    for c in name.bytes() {
        h = (h << 4).wrapping_add(c as u32);
        let high = h & 0xf0000000;
        h ^= high >> 24;
        h &= !high;
    }
    h
}
fn string(bytes: &mut Vec<u8>, value: &str) -> u64 {
    let at = bytes.len();
    bytes.extend(value.bytes());
    bytes.push(0);
    at as u64
}
/// Each implementation owns its immutable image cache; a generic-local static
/// would accidentally share the first image between architectures.
pub trait VdsoAbi: GuestAbi {
    const PAGES: u64;
    const VERSION: &'static str;
    const SYMBOLS: &'static [(&'static str, u64, u64)];
    fn emit(bytes: &mut [u8]);
    fn cached_image() -> &'static [u8];
}
impl VdsoAbi for Aarch64Abi {
    const PAGES: u64 = 2;
    const VERSION: &'static str = "LINUX_2.6.39";
    const SYMBOLS: &'static [(&'static str, u64, u64)] = code::SYMBOLS;
    fn emit(bytes: &mut [u8]) {
        assert!(0x600 + code::CODE.len() * 4 <= PAGE_SIZE as usize);
        for (i, &op) in code::CODE.iter().enumerate() {
            word(bytes, 0x600 + i * 4, op as u64, 4);
        }
        bytes[PAGE_SIZE as usize + 96..PAGE_SIZE as usize + 104].copy_from_slice(&MAGIC);
    }
    fn cached_image() -> &'static [u8] {
        static IMAGE: trames_shared::Published<Vec<u8>> = trames_shared::Published::new();
        IMAGE.get_or_publish(image_for::<Self>)
    }
}
impl VdsoAbi for X86_64Abi {
    const PAGES: u64 = 2;
    const VERSION: &'static str = "LINUX_2.6";
    const SYMBOLS: &'static [(&'static str, u64, u64)] = x86_64_code::SYMBOLS;
    fn emit(bytes: &mut [u8]) {
        assert!(0x600 + x86_64_code::CODE.len() <= PAGE_SIZE as usize);
        bytes[0x600..0x600 + x86_64_code::CODE.len()].copy_from_slice(x86_64_code::CODE);
        bytes[PAGE_SIZE as usize + 96..PAGE_SIZE as usize + 104].copy_from_slice(&MAGIC);
    }
    fn cached_image() -> &'static [u8] {
        static IMAGE: trames_shared::Published<Vec<u8>> = trames_shared::Published::new();
        IMAGE.get_or_publish(image_for::<Self>)
    }
}
pub fn image() -> Vec<u8> {
    image_for::<Aarch64Abi>()
}
pub fn image_for<A: VdsoAbi>() -> Vec<u8> {
    assert!(SYMTAB + (A::SYMBOLS.len() + 1) * 24 <= STRTAB);
    let mut bytes = vec![0; (A::PAGES * PAGE_SIZE) as usize];
    bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    word(&mut bytes, 16, 3, 2);
    word(&mut bytes, 18, A::ELF_MACHINE as u64, 2);
    word(&mut bytes, 20, 1, 4);
    word(&mut bytes, 32, 64, 8);
    word(&mut bytes, 52, 64, 2);
    word(&mut bytes, 54, 56, 2);
    word(&mut bytes, 56, 2, 2);
    // One RX ELF load segment; the adjacent R calibration mapping is not an
    // ELF load segment. Older glibc uses a zero load address as an unset sentinel
    // and miscomputes the bias when a second PT_LOAD follows the zero-based one.
    for (i, (kind, flags, offset, len, align)) in [
        (1, 5, 0, PAGE_SIZE, PAGE_SIZE),
        (2, 4, DYNAMIC as u64, 160, 8),
    ]
    .into_iter()
    .enumerate()
    {
        let at = 64 + i * 56;
        word(&mut bytes, at, kind, 4);
        word(&mut bytes, at + 4, flags, 4);
        word(&mut bytes, at + 8, offset, 8);
        word(&mut bytes, at + 16, offset, 8);
        word(&mut bytes, at + 32, len, 8);
        word(&mut bytes, at + 40, len, 8);
        word(&mut bytes, at + 48, align, 8);
    }
    let mut strings = vec![0];
    let soname = string(&mut strings, "linux-vdso.so.1");
    let version = string(&mut strings, A::VERSION);
    let mut buckets = [0u32; 3];
    let mut chains = vec![0u32; A::SYMBOLS.len() + 1];
    for (i, &(name, value, size)) in A::SYMBOLS.iter().enumerate() {
        let index = i + 1;
        let at = SYMTAB + index * 24;
        let name_at = string(&mut strings, name);
        word(&mut bytes, at, name_at, 4);
        bytes[at + 4] = 0x12;
        word(&mut bytes, at + 6, 1, 2);
        word(&mut bytes, at + 8, value, 8);
        word(&mut bytes, at + 16, size, 8);
        word(&mut bytes, VERSYM + index * 2, 2, 2);
        let bucket = hash(name) as usize % buckets.len();
        let mut tail = buckets[bucket];
        if tail == 0 {
            buckets[bucket] = index as u32;
        } else {
            while chains[tail as usize] != 0 {
                tail = chains[tail as usize];
            }
            chains[tail as usize] = index as u32;
        }
    }
    assert!(STRTAB + strings.len() <= HASH);
    bytes[STRTAB..STRTAB + strings.len()].copy_from_slice(&strings);
    for (i, v) in [buckets.len() as u32, chains.len() as u32]
        .into_iter()
        .chain(buckets)
        .chain(chains)
        .enumerate()
    {
        word(&mut bytes, HASH + i * 4, v as u64, 4);
    }
    for (i, (tag, value)) in [
        (4, HASH as u64),
        (5, STRTAB as u64),
        (6, SYMTAB as u64),
        (10, strings.len() as u64),
        (11, 24),
        (14, soname),
        (0x6ffffff0, VERSYM as u64),
        (0x6ffffffc, VERDEF as u64),
        (0x6ffffffd, 1),
        (0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        word(&mut bytes, DYNAMIC + i * 16, tag, 8);
        word(&mut bytes, DYNAMIC + i * 16 + 8, value, 8);
    }
    for (at, v, n) in [
        (0, 1, 2),
        (4, 2, 2),
        (6, 1, 2),
        (8, hash(A::VERSION) as u64, 4),
        (12, 20, 4),
        (20, version, 4),
    ] {
        word(&mut bytes, VERDEF + at, v, n);
    }
    A::emit(&mut bytes);
    bytes
}
pub fn install(memory: &mut Memory) -> Result<u64, MemoryError> {
    install_for::<Aarch64Abi>(memory)
}
pub fn install_for<A: VdsoAbi>(memory: &mut Memory) -> Result<u64, MemoryError> {
    let mut install = InstallFor::<A>::new(memory)?;
    let mut wait = None;
    loop {
        match install.run(memory) {
            Err(MemoryError::Pending(fault)) => {
                let wait = match &mut wait {
                    Some(wait) => wait,
                    slot @ None => slot.insert(
                        trames_shared::EmbeddingWait::new()
                            .map_err(|_| MemoryError::BackingIo(5))?,
                    ),
                };
                wait.begin();
                wait.retain(fault.wait.subscribe(wait.signal()));
                if let Some(deadline) = fault.wait.deadline() {
                    wait.until(deadline);
                }
                if !fault.wait.ready() {
                    wait.wait().map_err(|_| MemoryError::BackingIo(5))?;
                }
            }
            result => return result,
        }
    }
}
pub type Install = InstallFor<Aarch64Abi>;
pub struct InstallFor<A: VdsoAbi> {
    abi: PhantomData<A>,
    base: u64,
    mapped: bool,
    written: usize,
    protected: u8,
    resources: trames_memory::CgroupMemoryContext,
}
impl<A: VdsoAbi> InstallFor<A> {
    pub fn new(memory: &Memory) -> Result<Self, MemoryError> {
        // Keep the stack/signal trampoline independent and randomize the free slot.
        let mut entropy = [0; 2];
        crate::fill_entropy(&mut entropy).map_err(|e| MemoryError::BackingIo(e.0))?;
        // Keep both vvar and vDSO above the trampoline. A stack limit
        // raised after exec must not run into a randomized VMA below it.
        let start = trames_execution::signal_trampoline_address(memory.va_limit())
            + PAGE_SIZE
            + ((u16::from_le_bytes(entropy) as u64 & 511) * PAGE_SIZE);
        let base = memory
            .find_free(start, A::PAGES * PAGE_SIZE)
            .ok_or(MemoryError::Limit)?;
        Ok(Self {
            abi: PhantomData,
            base,
            mapped: false,
            written: 0,
            protected: 0,
            resources: trames_memory::CgroupMemoryContext::capture(),
        })
    }
    pub fn run(&mut self, memory: &mut Memory) -> Result<u64, MemoryError> {
        let _resources = self.resources.enter();
        let base = self.base;
        if !self.mapped {
            memory.map(base, A::PAGES * PAGE_SIZE, Permissions::RW)?;
            self.mapped = true;
        }
        let bytes = A::cached_image();
        while self.written < bytes.len() {
            let count = (bytes.len() - self.written).min(PAGE_SIZE as usize);
            memory.write(
                base + self.written as u64,
                &bytes[self.written..self.written + count],
            )?;
            self.written += count;
        }
        if self.protected == 0 {
            memory.protect(base, PAGE_SIZE, Permissions::RX)?;
            self.protected = 1;
        }
        if A::PAGES == 2 && self.protected == 1 {
            memory.protect(base + DATA, PAGE_SIZE, Permissions::R)?;
            self.protected = 2;
        }
        memory.identify_vdso(base);
        Ok(base)
    }
}
pub fn initialize(memory: &mut Memory, base: u64, time: TimeBase) -> Result<(), MemoryError> {
    if time.frequency > u64::MAX / 1_000_000_000 || time.nanos >= 1_000_000_000 {
        return Err(MemoryError::InvalidRange);
    }
    bind(memory, base, alloc::sync::Arc::new(move || time)).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::Access;
    #[test]
    fn partial_install_keeps_its_original_address_owner_and_written_prefix() {
        use alloc::sync::Arc;
        use trames_memory::{
            CgroupMemoryKind, CgroupMemoryTarget, CgroupPageCharge, CgroupReclaim, MemoryCgroup,
            PageWait,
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
        let group = MemoryCgroup::new(None);
        group.set_limit(2 * PAGE_SIZE as usize);
        let other = MemoryCgroup::new(None);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let ballast = CgroupPageCharge::new(CgroupMemoryKind::File).unwrap();
        let held = Arc::new(Held(Arc::default()));
        ballast.register_reclaimer(&(held.clone() as Arc<dyn CgroupReclaim>));
        let mut memory = Memory::default();
        let mut work = Install::new(&memory).unwrap();
        let base = work.base;
        assert!(matches!(
            work.run(&mut memory),
            Err(MemoryError::Pending(_))
        ));
        assert_eq!(work.written, PAGE_SIZE as usize);
        memory.write(base + 300, &[99]).unwrap();
        target.set(Some(other.clone()));
        drop(ballast);
        held.0.finish();
        assert_eq!(work.run(&mut memory).unwrap(), base);
        assert_eq!(memory.read_array::<1>(base + 300).unwrap(), [99]);
        assert!(memory.check(base, 1, Access::Write).is_err());
        assert_eq!(group.current(), 2 * PAGE_SIZE as usize);
        assert_eq!(other.current(), 0);
        drop(memory);
        assert_eq!(group.current(), 0);
    }
    fn time() -> TimeBase {
        TimeBase {
            counter: 71,
            frequency: 24_000_000,
            seconds: 123,
            nanos: 999_999_999,
            ..TimeBase::default()
        }
    }
    #[test]
    fn elf_and_versioned_exports_have_separate_rx_code_and_readonly_data() {
        let mut m = Memory::default();
        let base = install(&mut m).unwrap();
        assert_eq!(m.read_array::<4>(base).unwrap(), *b"\x7fELF");
        assert!(m.check(base, PAGE_SIZE as usize, Access::Execute).is_ok());
        assert!(m.check(base, 1, Access::Write).is_err());
        assert!(m.check(base + DATA, 1, Access::Execute).is_err());
        assert!(m.check(base + DATA, 1, Access::Write).is_err());
        initialize(&mut m, base, time()).unwrap();
        assert_eq!(
            m.read_array::<8>(base + DATA + 24).unwrap(),
            71u64.to_le_bytes()
        );
        assert!(m.check(base + DATA, 1, Access::Write).is_err());
        assert_eq!(
            m.read_array::<8>(base + DATA + 40).unwrap(),
            999_999_999u64.to_le_bytes()
        );
    }
    #[test]
    fn recalibration_preserves_guest_permissions_and_can_disable_the_fast_clock() {
        let mut m = Memory::default();
        let base = install(&mut m).unwrap();
        assert!(matches!(
            m.protect(base + DATA, PAGE_SIZE, Permissions::RW),
            Err(MemoryError::Permission {
                access: Access::Write,
                ..
            })
        ));
        initialize(&mut m, base, time()).unwrap();
        assert!(m.check(base + DATA, 1, Access::Write).is_err());
        initialize(
            &mut m,
            base,
            TimeBase {
                frequency: 0,
                ..time()
            },
        )
        .unwrap();
        assert_eq!(m.read_array::<8>(base + DATA + 16).unwrap(), [0; 8]);
        assert!(initialize(
            &mut m,
            base,
            TimeBase {
                frequency: u64::MAX,
                ..time()
            }
        )
        .is_err());
    }
    #[test]
    fn a_removed_or_replaced_optional_mapping_is_not_overwritten_on_resume() {
        let mut m = Memory::default();
        let base = install(&mut m).unwrap();
        m.unmap(base, 2 * PAGE_SIZE).unwrap();
        initialize(&mut m, base, time()).unwrap();
        m.map(base, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        m.write(base + DATA, &[0xa7; 40]).unwrap();
        initialize(&mut m, base, time()).unwrap();
        assert_eq!(m.read_array::<40>(base + DATA).unwrap(), [0xa7; 40]);
    }
}

#[cfg(test)]
mod amd64_tests {
    use super::*;
    #[test]
    fn architecture_caches_elf_identity_versions_symbols_and_code_are_separate() {
        let x86 = X86_64Abi::cached_image();
        let arm = Aarch64Abi::cached_image();
        assert_eq!(&x86[18..20], &62u16.to_le_bytes());
        assert_eq!(&arm[18..20], &183u16.to_le_bytes());
        assert_eq!(arm, image());
        assert_eq!(x86, image_for::<X86_64Abi>());
        assert!(x86.windows(10).any(|v| v == b"LINUX_2.6\0"));
        assert!(!x86.windows(8).any(|v| v == b"__kernel"));
        for (i, (name, address, size)) in X86_64Abi::SYMBOLS.iter().enumerate() {
            let at = SYMTAB + (i + 1) * 24;
            assert_eq!(
                u64::from_le_bytes(x86[at + 8..at + 16].try_into().unwrap()),
                *address
            );
            assert!(*size > 0);
            assert!(x86.windows(name.len()).any(|v| v == name.as_bytes()));
            assert!(*address >= 0x600 && address + size <= PAGE_SIZE);
            if let Some(primary) = name.strip_prefix("__vdso_") {
                assert!(X86_64Abi::SYMBOLS.contains(&(primary, *address, *size)));
            }
        }
        let mut memory = Memory::default();
        let base = install_for::<X86_64Abi>(&mut memory).unwrap();
        assert_eq!(
            memory.read_array::<2>(base + 18).unwrap(),
            62u16.to_le_bytes()
        );
        assert!(memory
            .check(base + 0x600, 1, trames_memory::Access::Execute)
            .is_ok());
        assert!(memory
            .check(base + 0x600, 1, trames_memory::Access::Write)
            .is_err());
        assert!(memory
            .check(base + PAGE_SIZE, 1, trames_memory::Access::Execute)
            .is_err());
        assert!(memory
            .check(base + PAGE_SIZE, 1, trames_memory::Access::Read)
            .is_ok());
        let clock = bind(
            &mut memory,
            base,
            alloc::sync::Arc::new(|| TimeBase {
                getcpu_lsl: true,
                frequency: 3_600_000_000,
                ..TimeBase::default()
            }),
        )
        .unwrap()
        .unwrap();
        clock.refresh();
        assert_eq!(
            memory.read_array::<8>(base + DATA + 88).unwrap(),
            1u64.to_le_bytes()
        );
        assert!(memory
            .check(base + DATA, 1, trames_memory::Access::Write)
            .is_err());
    }
}
