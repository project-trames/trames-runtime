// SPDX-License-Identifier: GPL-3.0-or-later
//! Sparse guest pages with copy-on-write fork. A wasm linear-memory address
//! is never accepted as a guest pointer. Executable pages come from the image.
use crate::{Result, EFAULT, EINVAL, ENOMEM};
use std::{cell::Cell, rc::Rc};
use trames_execution::{elf::Header, memory::Permissions, Aarch64Abi};
use trames_interpreter::{
    wasm::{random, Access, CpuMemory, MemoryError},
    Cpu,
};

const PAGE: usize = 4096;
const STACK_TOP: u64 = 64 << 20;
const STACK_SIZE: u64 = 2 << 20;
const LOADER: u64 = 6 << 20;
const MMAP_BASE: u64 = 8 << 20;
pub const RAM_BYTES: u64 = 64 << 20;
const MAX_PAGES: usize = RAM_BYTES as usize / PAGE;

type Bytes = [u8; PAGE];
#[derive(Clone, Default)]
pub struct Budget(Rc<Cell<usize>>);
struct Page {
    bytes: Box<Bytes>,
    budget: Budget,
}
impl Drop for Page {
    fn drop(&mut self) {
        self.budget.0.set(self.budget.0.get() - 1);
    }
}
impl Budget {
    pub fn available(&self) -> u64 {
        ((MAX_PAGES - self.0.get()) * PAGE) as u64
    }

    fn page(&self, from: Option<&Page>) -> Result<Rc<Page>> {
        if self.0.get() >= MAX_PAGES {
            return Err(ENOMEM);
        }
        self.0.set(self.0.get() + 1);
        let bytes = from.map_or_else(|| Box::new([0; PAGE]), |p| p.bytes.clone());
        Ok(Rc::new(Page {
            bytes,
            budget: self.clone(),
        }))
    }
}
#[derive(Clone)]
struct Slot {
    dirty: bool,
    rights: Permissions,
    page: Rc<Page>,
}
#[derive(Clone)]
pub struct Space {
    slots: Vec<Option<Slot>>,
    zero: Rc<Page>,
    budget: Budget,
    version: u64,
    brk: u64,
    heap_start: u64,
    entry: u64,
    phdr: u64,
    phnum: u64,
    base: u64,
    pc: u64,
}
fn round(n: u64) -> u64 {
    n.saturating_add(4095) & !4095
}
fn range(addr: u64, len: u64) -> Result<std::ops::Range<usize>> {
    let end = addr.checked_add(len).ok_or(ENOMEM)?;
    if addr < 4096 || end > STACK_TOP || addr & 4095 != 0 || len == 0 {
        return Err(EINVAL);
    }
    Ok((addr as usize / PAGE)..(round(end) as usize / PAGE))
}

impl Space {
    pub fn read(&self, addr: u64, out: &mut [u8]) -> Result<()> {
        CpuMemory::read(self, addr, out).map_err(|_| EFAULT)
    }
    pub fn read_array<const N: usize>(&self, addr: u64) -> Result<[u8; N]> {
        CpuMemory::read_array(self, addr).map_err(|_| EFAULT)
    }
    pub fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        CpuMemory::write(self, addr, bytes).map_err(|_| EFAULT)
    }
    // Linux stat reports virtual size in bytes but RSS in pages. Zero-backed
    // reservations have no private or shared resident frame yet.
    pub fn usage(&self) -> (usize, usize) {
        let mut mapped = 0;
        let mut resident = 0;
        for slot in self.slots.iter().flatten() {
            mapped += PAGE;
            resident += usize::from(!Rc::ptr_eq(&slot.page, &self.zero));
        }
        (mapped, resident)
    }
    // Count a COW frame only once across processes. Clean frames come from
    // the ELF loader or private file mappings. Guest writes are anonymous.
    pub fn resident_kib<'a>(spaces: impl Iterator<Item = &'a Self>) -> [usize; 2] {
        let mut seen = std::collections::BTreeSet::new();
        let mut kb = [0; 2];
        for space in spaces {
            for slot in space.slots.iter().flatten() {
                if !Rc::ptr_eq(&slot.page, &space.zero) && seen.insert(Rc::as_ptr(&slot.page)) {
                    kb[usize::from(slot.dirty)] += PAGE / 1024;
                }
            }
        }
        kb
    }
    // Group contiguous pages with equal permissions on demand. Count actual
    // frame owners, including the shared executable template, without cloning.
    pub fn smaps(&self) -> String {
        use std::fmt::Write;
        let stack = (STACK_TOP - STACK_SIZE) as usize / PAGE;
        let mut out = String::new();
        let mut start = 0;
        while start < self.slots.len() {
            let Some(first) = &self.slots[start] else {
                start += 1;
                continue;
            };
            let rights = first.rights;
            let mut kb = [0; 4];
            let mut end = start;
            for slot in &self.slots[start..] {
                let Some(s) = slot else { break };
                if s.rights != rights || (end == stack && start != stack) {
                    break;
                }
                if !Rc::ptr_eq(&s.page, &self.zero) {
                    let private = Rc::strong_count(&s.page) == 1;
                    kb[2 * usize::from(private) + usize::from(s.dirty)] += PAGE / 1024;
                }
                end += 1;
            }
            let label = if start == stack { " [stack]" } else { "" };
            writeln!(
                out,
                "{:08x}-{:08x} {}{}{}p 00000000 00:00 0{label}",
                start * PAGE,
                end * PAGE,
                if rights.read { 'r' } else { '-' },
                if rights.write { 'w' } else { '-' },
                if rights.execute { 'x' } else { '-' }
            )
            .unwrap();
            let [sc, sd, pc, pd] = kb;
            let size = (end - start) * PAGE / 1024;
            let rss = sc + sd + pc + pd;
            writeln!(
                out,
                "Size: {size} kB\nRss: {rss} kB\n\
                Shared_Clean: {sc} kB\nShared_Dirty: {sd} kB\n\
                Private_Clean: {pc} kB\nPrivate_Dirty: {pd} kB\nSwap: 0 kB"
            )
            .unwrap();
            start = end;
        }
        out
    }
    pub fn budget(&self) -> &Budget {
        &self.budget
    }
    pub fn image(elf: &[u8], loader: Option<&[u8]>, budget: &Budget) -> Result<Self> {
        let header = Header::<Aarch64Abi>::parse(elf, 0x400000).map_err(|_| 8)?;
        let dynamic = header.interpreter.is_some();
        if dynamic && header.interpreter != Some(b"/lib/ld-musl-aarch64.so.1") {
            return Err(8);
        }
        let plan = header.loads().map_err(|_| 8)?;
        let heap_start = round(plan.layout.end);
        if heap_start >= LOADER {
            return Err(8);
        }
        let mut mem = Self {
            slots: vec![None; STACK_TOP as usize / PAGE],
            zero: budget.page(None)?,
            budget: budget.clone(),
            version: 0,
            brk: heap_start,
            heap_start,
            entry: plan.layout.entry,
            phdr: plan.layout.phdr.ok_or(8)?,
            phnum: plan.layout.phnum.into(),
            base: 0,
            pc: plan.layout.entry,
        };
        mem.load(elf, plan)?;
        if dynamic {
            let ld = loader.ok_or(2)?;
            let plan = Header::<Aarch64Abi>::parse(ld, LOADER)
                .and_then(|h| h.loads())
                .map_err(|_| 8)?;
            if plan.layout.end >= MMAP_BASE || plan.layout.bias != LOADER {
                return Err(8);
            }
            mem.base = LOADER;
            mem.pc = plan.layout.entry;
            mem.load(ld, plan)?;
        }
        mem.map(STACK_TOP - STACK_SIZE, STACK_SIZE, Permissions::RW)?;
        Ok(mem)
    }
    fn load(&mut self, elf: &[u8], plan: trames_execution::elf::LoadPlan) -> Result<()> {
        for load in plan.loads {
            for (i, index) in range(load.base, load.size)?.enumerate() {
                let offset = i * PAGE;
                let rights = load.permissions(offset as u64);
                if rights.execute && rights.write {
                    return Err(8);
                }
                let page = if offset < load.bytes {
                    let mut p = self.budget.page(None)?;
                    let n = PAGE.min(load.bytes - offset);
                    Rc::get_mut(&mut p).unwrap().bytes[..n]
                        .copy_from_slice(&elf[load.offset + offset..load.offset + offset + n]);
                    p
                } else {
                    self.zero.clone()
                };
                self.slots[index] = Some(Slot {
                    rights,
                    page,
                    dirty: false,
                });
            }
        }
        Ok(())
    }
    pub fn start(&mut self, argv: &[String], env: &[String]) -> Result<Cpu> {
        let mut sp = STACK_TOP - 16;
        let mut seed = [0; 16];
        if !random(&mut seed) {
            return Err(5);
        }
        self.write(sp, &seed)?;
        let mut words = vec![argv.len() as u64];
        for list in [argv, env] {
            for arg in list {
                sp = sp.checked_sub(arg.len() as u64 + 1).ok_or(7)?;
                self.write(sp, arg.as_bytes())?;
                words.push(sp);
            }
            words.push(0);
        }
        // musl enters at the interpreter's PC and relocates the executable
        // designated by AT_PHDR/AT_ENTRY. Advertise baseline FP and ASIMD.
        words.extend([
            3,
            self.phdr,
            4,
            56,
            5,
            self.phnum,
            6,
            4096,
            7,
            self.base,
            9,
            self.entry,
            11,
            0,
            12,
            0,
            13,
            0,
            14,
            0,
            16,
            3,
            17,
            100,
            23,
            0,
            25,
            STACK_TOP - 16,
            31,
            words[1],
            0,
            0,
        ]);
        sp = (sp - words.len() as u64 * 8) & !15;
        for (i, word) in words.into_iter().enumerate() {
            self.put(sp + i as u64 * 8, word)?;
        }
        Ok(Cpu::new(self.pc, sp))
    }
    fn map(&mut self, addr: u64, len: u64, rights: Permissions) -> Result<()> {
        for i in range(addr, len)? {
            self.slots[i] = Some(Slot {
                rights,
                page: self.zero.clone(),
                dirty: false,
            })
        }
        Ok(())
    }
    pub fn unmap(&mut self, addr: u64, len: u64) -> Result<u64> {
        for i in range(addr, len)? {
            self.slots[i] = None;
        }
        Ok(0)
    }
    pub fn brk(&mut self, addr: u64) -> u64 {
        if (self.heap_start..LOADER).contains(&addr) {
            let (old, new) = (round(self.brk), round(addr));
            if new > old {
                let _ = self.map(old, new - old, Permissions::RW);
            }
            if new < old {
                let _ = self.unmap(new, old - new);
            }
            self.brk = addr;
        }
        self.brk
    }
    pub fn mmap(
        &mut self,
        addr: u64,
        len: u64,
        prot: u64,
        flags: u64,
        file: Option<&[u8]>,
    ) -> Result<u64> {
        if flags & 3 != 2 {
            return Err(95);
        }
        if prot & 4 != 0 && (file.is_none() || prot & 2 != 0) {
            return Err(13);
        }
        let base = self.allocate(addr, len, flags)?;
        let rights = Permissions {
            read: prot & 3 != 0,
            write: prot & 2 != 0,
            execute: prot & 4 != 0,
        };
        self.map(base, len, Permissions::RW)?;
        if let Some(bytes) = file {
            let n = bytes.len().min(round(len) as usize);
            if let Err(e) = self.write(base, &bytes[..n]) {
                self.unmap(base, len)?;
                return Err(e);
            }
        }
        for i in range(base, len)? {
            let slot = self.slots[i].as_mut().unwrap();
            slot.rights = rights;
            slot.dirty = false;
        }
        Ok(base)
    }
    fn allocate(&self, addr: u64, len: u64, flags: u64) -> Result<u64> {
        if len == 0 || len > STACK_TOP {
            return Err(ENOMEM);
        }
        if flags & 0x10 != 0 {
            if addr < self.heap_start {
                return Err(EINVAL);
            }
            return Ok(addr);
        }
        let mut free = 0;
        let end = (STACK_TOP - STACK_SIZE) as usize / PAGE;
        for (i, slot) in self.slots[..end]
            .iter()
            .enumerate()
            .skip(MMAP_BASE as usize / PAGE)
        {
            if slot.is_none() {
                free += 1
            } else {
                free = 0
            }
            if free * 4096 >= len {
                let base = (i as u64 + 1 - free) * 4096;
                return Ok(base);
            }
        }
        Err(ENOMEM)
    }
    pub fn protect(&mut self, addr: u64, len: u64, prot: u64) -> Result<u64> {
        if prot & 4 != 0 {
            return Err(13);
        }
        for i in range(addr, len)? {
            self.slots[i].as_mut().ok_or(ENOMEM)?.rights = Permissions {
                read: prot & 3 != 0,
                write: prot & 2 != 0,
                execute: false,
            };
        }
        Ok(0)
    }
    #[inline]
    fn slot(&self, addr: u64) -> std::result::Result<&Slot, MemoryError> {
        if addr >= STACK_TOP {
            return Err(MemoryError::Unmapped(addr));
        }
        self.slots[addr as usize / PAGE]
            .as_ref()
            .ok_or(MemoryError::Unmapped(addr))
    }
    pub fn word(&self, addr: u64) -> Result<u64> {
        Ok(u64::from_le_bytes(self.read_array(addr)?))
    }
    pub fn put(&mut self, addr: u64, value: u64) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }
    pub fn u32(&self, addr: u64) -> Result<u32> {
        Ok(u32::from_le_bytes(self.read_array(addr)?))
    }
    pub fn cstr(&self, mut addr: u64) -> Result<String> {
        let mut bytes = Vec::new();
        while bytes.len() < 4096 {
            let slot = self.slot(addr).map_err(|_| EFAULT)?;
            if !slot.rights.read {
                return Err(EFAULT);
            }
            let chunk = &slot.page.bytes[addr as usize % PAGE..];
            if let Some(n) = chunk.iter().position(|&b| b == 0) {
                bytes.extend_from_slice(&chunk[..n]);
                if bytes.len() >= 4096 {
                    return Err(36);
                }
                return String::from_utf8(bytes).map_err(|_| EINVAL);
            }
            bytes.extend_from_slice(chunk);
            addr += chunk.len() as u64;
        }
        Err(36)
    }
    pub fn strings(&self, addr: u64) -> Result<Vec<String>> {
        let mut v = vec![];
        if addr == 0 {
            return Ok(v);
        }
        for i in 0..512 {
            let p = self.word(addr + 8 * i)?;
            if p == 0 {
                return Ok(v);
            }
            v.push(self.cstr(p)?);
        }
        Err(7)
    }
}

impl CpuMemory for Space {
    fn revision(&self) -> u64 {
        self.version
    }
    fn check_translation(&self, addr: u64) -> std::result::Result<(), MemoryError> {
        self.slot(addr).map(|_| ())
    }
    fn check(
        &self,
        mut addr: u64,
        mut len: usize,
        access: Access,
    ) -> std::result::Result<(), MemoryError> {
        while len > 0 {
            if !self.slot(addr)?.rights.allows(access) {
                return Err(MemoryError::Permission(addr, access));
            }
            let n = len.min(PAGE - addr as usize % PAGE);
            len -= n;
            addr += n as u64;
        }
        Ok(())
    }
    #[inline]
    fn fetch_u32(&self, addr: u64) -> std::result::Result<u32, MemoryError> {
        if addr & 3 != 0 {
            return Err(MemoryError::Alignment(addr));
        }
        let slot = self.slot(addr)?;
        if !slot.rights.execute {
            return Err(MemoryError::Permission(addr, Access::Execute));
        }
        let offset = addr as usize % PAGE;
        Ok(u32::from_le_bytes(
            slot.page.bytes[offset..offset + 4].try_into().unwrap(),
        ))
    }
    fn read(&self, mut addr: u64, mut out: &mut [u8]) -> std::result::Result<(), MemoryError> {
        while !out.is_empty() {
            let slot = self.slot(addr)?;
            if !slot.rights.read {
                return Err(MemoryError::Permission(addr, Access::Read));
            }
            let pos = addr as usize % PAGE;
            let n = out.len().min(PAGE - pos);
            out[..n].copy_from_slice(&slot.page.bytes[pos..pos + n]);
            out = &mut out[n..];
            addr += n as u64;
        }
        Ok(())
    }
    fn write(&mut self, mut addr: u64, mut bytes: &[u8]) -> std::result::Result<(), MemoryError> {
        self.check(addr, bytes.len(), Access::Write)?;
        self.version = self.version.wrapping_add(1);
        while !bytes.is_empty() {
            let slot = self.slots[addr as usize / PAGE].as_mut().unwrap();
            let pos = addr as usize % PAGE;
            let n = bytes.len().min(PAGE - pos);
            if Rc::strong_count(&slot.page) > 1 {
                slot.page = self
                    .budget
                    .page(Some(&slot.page))
                    .map_err(|_| MemoryError::Unmapped(addr))?;
            }
            slot.dirty = true;
            Rc::get_mut(&mut slot.page).unwrap().bytes[pos..pos + n].copy_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            addr += n as u64;
        }
        Ok(())
    }
}
