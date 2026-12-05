// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable RX pages paired with adjacent RW link storage. No executable memfd
//! and no published page ever becomes writable again. Compilation is lock-free;
//! only cold allocation/publication mutates the pool under its object lock.
use std::{
    collections::HashMap,
    ptr::NonNull,
    sync::{Arc, Mutex},
};

const CHUNK: usize = 1024 * 1024;
const CODE: usize = 768 * 1024;
const LIMIT: usize = 32 * 1024 * 1024;

struct Chunk {
    base: NonNull<u8>,
}
// SAFETY: RX bytes are immutable after publication; RW slots are atomics. Pool
// allocation is serialized, and each executing Block retains its Chunk owner.
unsafe impl Send for Chunk {}
unsafe impl Sync for Chunk {}
impl Chunk {
    fn new() -> std::io::Result<Self> {
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                CHUNK,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        let chunk = Self {
            base: NonNull::new(raw.cast()).expect("non-null mmap"),
        };
        chunk.protect(CODE, CHUNK - CODE, libc::PROT_READ | libc::PROT_WRITE)?;
        Ok(chunk)
    }
    fn protect(&self, offset: usize, len: usize, prot: i32) -> std::io::Result<()> {
        if unsafe { libc::mprotect(self.base.as_ptr().add(offset).cast(), len, prot) } != 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
impl Drop for Chunk {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), CHUNK);
        }
    }
}

pub struct Block {
    _fixups: Option<trames_memory::FastmemCode>,
    _owner: Arc<Chunk>,
    pub entry: usize,
}
#[derive(Default)]
struct Pool {
    blocks: HashMap<(u64, Vec<u32>), Arc<Block>>,
    tail: Option<Arc<Chunk>>,
    used: usize,
    chunks: usize,
}
#[derive(Default)]
pub struct Cache(Mutex<Pool>);
impl Cache {
    pub fn get(&self, pc: u64, source: &[u32]) -> Option<Arc<Block>> {
        self.0
            .lock()
            .unwrap()
            .blocks
            .get(&(pc, source.to_vec()))
            .cloned()
    }
    pub fn publish(
        &self,
        pc: u64,
        source: Vec<u32>,
        words: &[u32],
        faults: &[trames_memory::FastmemFault],
    ) -> std::io::Result<Arc<Block>> {
        let granule = trames_memory::host_mapping_granule();
        let bytes = std::mem::size_of_val(words);
        let len = bytes.div_ceil(granule) * granule;
        if len == 0 || len > CODE {
            return Err(std::io::Error::other("JIT block exceeds code area"));
        }
        let mut pool = self.0.lock().unwrap();
        if let Some(block) = pool.blocks.get(&(pc, source.clone())) {
            return Ok(block.clone());
        }
        if pool.tail.is_none() || pool.used + len > CODE {
            if pool.chunks * CHUNK >= LIMIT {
                // Readers retain old pages until their native entry ends.
                *pool = Pool::default();
            }
            pool.tail = Some(Arc::new(Chunk::new()?));
            pool.used = 0;
            pool.chunks += 1;
        }
        let chunk = pool.tail.as_ref().unwrap().clone();
        let offset = pool.used;
        // Consume this unpublished page even on publication failure. It is
        // never reused underneath a retained or partially initialized block.
        pool.used += len;
        chunk.protect(offset, len, libc::PROT_READ | libc::PROT_WRITE)?;
        let target = unsafe { chunk.base.as_ptr().add(offset) };
        unsafe {
            std::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), target, bytes);
        }
        unsafe {
            clean_data(target as usize, bytes);
        }
        chunk.protect(offset, len, libc::PROT_READ | libc::PROT_EXEC)?;
        unsafe {
            invalidate_instruction(target as usize, bytes);
        }
        let fixups = if faults.is_empty() {
            None
        } else {
            // SAFETY: a whole previously unused page belongs only to this
            // block. Every execution retains its Arc; token drops before RX.
            Some(unsafe { trames_memory::FastmemCode::register(target as usize, len, faults) }?)
        };
        let block = Arc::new(Block {
            _fixups: fixups,
            _owner: chunk,
            entry: target as usize,
        });
        pool.blocks.insert((pc, source), block.clone());
        Ok(block)
    }
}

// Cache geometry is read from CTR_EL0, not assumed to be 64B. Barriers are
// confined to code publication; ordinary guest data accesses add none.
unsafe fn clean_data(start: usize, len: usize) {
    let ctr: u64;
    unsafe {
        std::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
    }
    let line = 4 << ((ctr >> 16) & 15);
    for address in ((start & !(line - 1))..start + len).step_by(line) {
        unsafe {
            std::arch::asm!("dc cvau, {}", in(reg) address, options(nostack, preserves_flags));
        }
    }
    unsafe {
        std::arch::asm!("dsb ish", options(nostack, preserves_flags));
    }
}
unsafe fn invalidate_instruction(start: usize, len: usize) {
    let ctr: u64;
    unsafe {
        std::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
    }
    let line = 4 << (ctr & 15);
    for address in ((start & !(line - 1))..start + len).step_by(line) {
        unsafe {
            std::arch::asm!("ic ivau, {}", in(reg) address, options(nostack, preserves_flags));
        }
    }
    unsafe {
        std::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
}
