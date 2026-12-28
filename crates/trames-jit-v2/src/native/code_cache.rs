// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable RX pages paired with adjacent RW link storage. No executable memfd
//! and no published page ever becomes writable again. Compilation is lock-free;
//! only cold allocation/publication mutates the pool under its object lock.
use std::{
    collections::HashMap,
    ptr::NonNull,
    sync::{
        atomic::{AtomicU32, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, RwLock, Weak,
    },
};

const CHUNK: usize = 1024 * 1024;
const CODE: usize = 768 * 1024;
// Demand-allocated chunks: the prototype's 24 MiB RX capacity is smaller than
// ordinary compiler/browser text even before translation expands instructions.
const LIMIT: usize = 256 * 1024 * 1024;

// An inactive mm may still own translated code. Bound all live code and
// link mappings together, including retired generations pinned by workers.
// Preserve room for one full-size pool on small or unknown hosts.
struct Capacity {
    chunks: usize,
    used: AtomicUsize,
}
impl Capacity {
    const fn new(chunks: usize) -> Self {
        Self {
            chunks,
            used: AtomicUsize::new(0),
        }
    }
    fn host() -> &'static Self {
        static CAPACITY: OnceLock<Capacity> = OnceLock::new();
        CAPACITY.get_or_init(|| {
            let physical = trames_shared::memory::native_source().map_or(0, |read| read().total);
            Self::new((physical / 4).max(LIMIT) / CHUNK)
        })
    }
    fn full(&self) -> bool {
        self.used.load(Ordering::Relaxed) >= self.chunks
    }
    fn reserve(&'static self) -> std::io::Result<Claim> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used < self.chunks).then_some(used + 1)
            })
            .map(|_| Claim(self))
            .map_err(|_| std::io::ErrorKind::WouldBlock.into())
    }
}
struct Claim(&'static Capacity);
impl Drop for Claim {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Chunk {
    base: NonNull<u8>,
    _claim: Claim,
}
// SAFETY: RX bytes are immutable after publication; RW slots are atomics. Pool
// allocation is serialized, and each executing Block retains its Chunk owner.
unsafe impl Send for Chunk {}
unsafe impl Sync for Chunk {}
impl Chunk {
    fn new(granule: usize, claim: Claim) -> std::io::Result<Self> {
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                CHUNK + granule,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        // Explicit alignment also permits testing 16KiB publication geometry
        // on a 4KiB development kernel without claiming a 16KiB MMU test.
        let address = (raw as usize).next_multiple_of(granule);
        let prefix = address - raw as usize;
        unsafe {
            if prefix != 0 {
                libc::munmap(raw, prefix);
            }
            libc::munmap((address + CHUNK) as *mut _, granule - prefix);
        }
        let chunk = Self {
            base: NonNull::new(address as *mut u8).expect("non-null mmap"),
            _claim: claim,
        };
        // Seed one anonymous ancestry while this entire chunk is unpublished.
        // On BTI kernels, first-writing separately split RW pages prevents
        // adjacent RX publications from merging and consumes one VMA per batch.
        // One demanded byte preserves sparse allocation; published pages still
        // transition exactly once to RX|BTI and are never made writable again.
        unsafe { chunk.base.as_ptr().write_volatile(0) };
        Ok(chunk)
    }
    fn seal(&self, offset: usize, len: usize) -> std::io::Result<()> {
        let prot = libc::PROT_READ | libc::PROT_EXEC | bti_protection();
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

// Every block in one publication pins the same immutable recovery table and
// RX range. Drop the table before releasing the containing code chunk.
struct Publication {
    _fixups: Option<trames_memory::FastmemCode>,
    _owner: Arc<Chunk>,
}
pub(super) struct Generation {
    pub id: usize,
    publications: Mutex<Vec<Arc<Publication>>>,
}
impl Default for Generation {
    fn default() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            publications: Mutex::default(),
        }
    }
}
pub struct Block {
    pub generation: Arc<Generation>,
    _publication: Arc<Publication>,
    pub entry: usize,
    pub call_entry: usize,
    pub fallback: bool,
}
pub struct Compiled {
    pub pc: u64,
    pub source: Vec<u32>,
    pub translation: super::emit::Translation,
}
type PageIdentity = trames_memory::InstructionProof;
#[derive(Clone, Default)]
struct CodePage {
    address: u64,
    slot: OnceLock<usize>,
    // Keep raw instruction runs ready for repeated byte validation. An
    // unobserved hardware page must be compared at every cold boundary.
    offsets: Vec<u16>,
    words: Vec<u32>,
    runs: std::sync::OnceLock<Vec<std::ops::Range<usize>>>,
}
impl CodePage {
    fn position(&self, offset: u16, word: u32) -> Result<usize, usize> {
        if self.offsets.last().is_none_or(|&last| last < offset) {
            return Err(self.offsets.len());
        }
        let mut at = self.offsets.partition_point(|&o| o < offset);
        while self.offsets.get(at) == Some(&offset) {
            if self.words[at] == word {
                return Ok(at);
            }
            at += 1;
        }
        Err(at)
    }
    fn insert(&mut self, at: usize, offset: u16, word: u32) {
        self.runs.take();
        self.offsets.insert(at, offset);
        self.words.insert(at, word);
    }
    fn runs(&self) -> impl Iterator<Item = (u16, &[u32])> {
        self.runs
            .get_or_init(|| {
                let mut spans = Vec::new();
                let mut start = 0;
                for end in 1..=self.offsets.len() {
                    // Overlapping, contradictory observations are distinct
                    // comparisons. Never silently replace the earlier source.
                    if end == self.offsets.len() || self.offsets[end] != self.offsets[end - 1] + 4 {
                        spans.push(start..end);
                        start = end;
                    }
                }
                spans
            })
            .iter()
            .map(|range| (self.offsets[range.start], &self.words[range.clone()]))
    }
}
// Each publication clones the root and only the touched leaf chunks.
// Keep the Arc traffic for a small append bounded on both levels.
const SOURCE_CHUNK: usize = 64;
#[derive(Clone, Default)]
struct CodePages {
    chunks: Vec<Arc<Vec<Arc<CodePage>>>>,
    len: usize,
}
impl CodePages {
    fn len(&self) -> usize {
        self.len
    }
    fn get(&self, index: usize) -> Option<&Arc<CodePage>> {
        self.chunks
            .get(index / SOURCE_CHUNK)?
            .get(index % SOURCE_CHUNK)
    }
    fn iter(&self) -> impl Iterator<Item = &Arc<CodePage>> {
        self.chunks.iter().flat_map(|chunk| chunk.iter())
    }
    fn push(&mut self, page: Arc<CodePage>) {
        if self.len.is_multiple_of(SOURCE_CHUNK) {
            self.chunks.push(Arc::new(Vec::with_capacity(SOURCE_CHUNK)));
        }
        Arc::make_mut(self.chunks.last_mut().unwrap()).push(page);
        self.len += 1;
    }
    fn page_mut(&mut self, index: usize) -> &mut CodePage {
        Arc::make_mut(
            &mut Arc::make_mut(&mut self.chunks[index / SOURCE_CHUNK])[index % SOURCE_CHUNK],
        )
    }
}
impl std::ops::Index<usize> for CodePages {
    type Output = Arc<CodePage>;
    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).unwrap()
    }
}
// Publication copies only the root, changed chunks/pages while workers pin
// an older snapshot. Proofs belong to the worker's borrowed memory, never to a
// shared validation lock. Stable page indices preserve proofs across appends.
#[derive(Default)]
pub(super) struct Validation {
    pages: Weak<CodePages>,
    versions: Vec<Weak<CodePage>>,
    proofs: Vec<Option<PageIdentity>>,
    unproven: Vec<usize>,
    revision: usize,
}
impl Validation {
    fn snapshot(&mut self, pages: &Arc<CodePages>) {
        if self.pages.as_ptr() == Arc::as_ptr(pages) {
            return;
        }
        self.proofs.resize(pages.len(), None);
        self.versions.resize_with(pages.len(), Weak::new);
        for (index, page) in pages.iter().enumerate() {
            if self.versions[index].as_ptr() != Arc::as_ptr(page) {
                self.proofs[index] = None;
                self.versions[index] = Arc::downgrade(page);
            }
        }
        self.unproven = self
            .proofs
            .iter()
            .enumerate()
            .filter_map(|(i, proof)| proof.is_none().then_some(i))
            .collect();
        self.pages = Arc::downgrade(pages);
    }
}

#[derive(Default)]
struct Pool {
    blocks: HashMap<(u64, Vec<u32>), Arc<Block>>,
    tail: Option<Arc<Chunk>>,
    used: usize,
    chunks: usize,
    link_used: usize,
    active: HashMap<u64, Arc<Block>>,
    incoming: HashMap<u64, Vec<(usize, bool)>>,
    generation: Arc<Generation>,
    code_pages: Arc<CodePages>,
    code_page_indices: HashMap<u64, usize>,
}
impl Pool {
    fn record_source(&mut self, mut pc: u64, mut words: &[u32]) {
        use trames_memory::PAGE_SIZE;
        while !words.is_empty() {
            let address = pc & !(PAGE_SIZE - 1);
            let offset = pc - address;
            let n = words.len().min((PAGE_SIZE - offset).div_ceil(4) as usize);
            let index = *self.code_page_indices.entry(address).or_insert_with(|| {
                let index = self.code_pages.len();
                Arc::make_mut(&mut self.code_pages).push(Arc::new(CodePage {
                    address,
                    ..CodePage::default()
                }));
                index
            });
            // Overlapping translations are common. Leave the immutable
            // page (and every worker's proof) intact until a new word.
            let span = words[..n]
                .iter()
                .enumerate()
                .map(|(i, &word)| (offset as u16 + 4 * i as u16, word));
            if !span
                .clone()
                .all(|(at, word)| self.code_pages[index].position(at, word).is_ok())
            {
                let page = Arc::make_mut(&mut self.code_pages).page_mut(index);
                for (at, word) in span {
                    if let Err(pos) = page.position(at, word) {
                        page.insert(pos, at, word);
                    }
                }
            }
            pc = pc.wrapping_add(n as u64 * 4);
            words = &words[n..];
        }
    }
}

#[derive(Default)]
struct Active {
    blocks: HashMap<u64, Arc<Block>>,
    pages: Arc<CodePages>,
}
pub struct Cache {
    // Readers never wait for RX allocation, relocation, source snapshot work
    // or pool destruction. Only final publication takes this short write lock.
    active: RwLock<Active>,
    pool: Mutex<Pool>,
    capacity: &'static Capacity,
    epoch: AtomicUsize,
    granule: usize,
    source_revision: AtomicUsize,
    visits: OnceLock<Box<[AtomicU32]>>,
    #[cfg(test)]
    validations: AtomicUsize,
}

impl Default for Cache {
    fn default() -> Self {
        let pool = Pool::default();
        Self {
            active: RwLock::default(),
            epoch: AtomicUsize::new(pool.generation.id),
            pool: Mutex::new(pool),
            capacity: Capacity::host(),
            granule: trames_memory::host_mapping_granule(),
            source_revision: AtomicUsize::new(1),
            visits: OnceLock::new(),
            #[cfg(test)]
            validations: AtomicUsize::new(0),
        }
    }
}
pub fn aligned_bytes(words: &[u32]) -> usize {
    std::mem::size_of_val(words).div_ceil(16) * 16
}
impl Cache {
    // Keep small programs and short loops eager. Once a cache has had
    // sustained publication activity, a first encounter shouldn't reserve
    // a whole RX granule and translate its speculative successors. Count
    // misses by PC across workers, never instructions or native hits.
    pub(super) fn defer(&self, pc: u64) -> bool {
        const EAGER: usize = 64;
        const PROMOTE: u32 = 32;
        if self.capacity.full() {
            return !self.has_active(pc);
        }
        if self.source_revision.load(Ordering::Relaxed) <= EAGER || self.has_active(pc) {
            return false;
        }
        // 256 KiB per busy cache. Collisions and racing stores affect only
        // when to compile. Even a promoted PC must be fetched and validated
        // anew, so no code or permission state survives in these hints.
        let table = self
            .visits
            .get_or_init(|| (0..1 << 16).map(|_| AtomicU32::new(0)).collect());
        let hash = (pc >> 2).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let slot = &table[(hash >> 48) as usize];
        let tag = hash as u32 & !0xff;
        let old = slot.load(Ordering::Relaxed);
        let count = if old & !0xff == tag { old & 0xff } else { 0 };
        if count >= PROMOTE {
            return false;
        }
        slot.store(tag | (count + 1), Ordering::Relaxed);
        true
    }

    pub fn reset(&self) {
        let mut pool = self.pool.lock().unwrap();
        *pool = Pool::default();
        let mut active = self.active.write().unwrap();
        let retired = std::mem::take(&mut *active);
        self.source_revision.fetch_add(1, Ordering::Release);
        drop(active);
        drop(retired);
        self.epoch.store(pool.generation.id, Ordering::Release);
    }
    pub fn epoch(&self) -> usize {
        self.epoch.load(Ordering::Acquire)
    }
    #[cfg(test)]
    pub fn generation(&self) -> Arc<Generation> {
        self.pool.lock().unwrap().generation.clone()
    }
    pub fn has_active(&self, pc: u64) -> bool {
        self.active.read().unwrap().blocks.contains_key(&pc)
    }
    pub fn active(&self, pc: u64) -> Option<Arc<Block>> {
        self.active.read().unwrap().blocks.get(&pc).cloned()
    }
    // Only called at a provider boundary after projections retire. An immutable
    // instruction scope then keeps these bytes valid for the whole native chain.
    pub fn validate(
        &self,
        memory: &impl trames_memory::CpuMemory,
        validation: &mut Validation,
    ) -> bool {
        #[cfg(test)]
        self.validations.fetch_add(1, Ordering::Relaxed);
        // Do not hold the publication mutex across page lookup/host borrows.
        // Peers may validate the same immutable source concurrently, and cache
        // hits/publication need only their existing short metadata lock.
        let active = self.active.read().unwrap();
        let revision = self.source_revision.load(Ordering::Acquire);
        let pages = active.pages.clone();
        drop(active);
        validation.snapshot(&pages);
        for (code, proof) in pages.iter().zip(&mut validation.proofs) {
            if !Self::validate_page(memory, code, proof) {
                return false;
            }
        }
        validation.unproven = validation
            .proofs
            .iter()
            .enumerate()
            .filter_map(|(i, proof)| proof.is_none().then_some(i))
            .collect();
        validation.revision = revision;
        true
    }
    /// Stable numeric epochs already cover proven sources. Check only genuinely
    /// unobserved hardware code, plus newly published/changed source records.
    pub fn validate_unproven(
        &self,
        memory: &impl trames_memory::CpuMemory,
        validation: &mut Validation,
    ) -> bool {
        let revision = self.source_revision.load(Ordering::Acquire);
        if validation.revision == revision && validation.unproven.is_empty() {
            return true;
        }
        let active = self.active.read().unwrap();
        let revision = self.source_revision.load(Ordering::Acquire);
        let pages = active.pages.clone();
        drop(active);
        validation.snapshot(&pages);
        for &index in &validation.unproven {
            if !Self::validate_page(memory, &pages[index], &mut validation.proofs[index]) {
                return false;
            }
        }
        validation
            .unproven
            .retain(|&index| validation.proofs[index].is_none());
        validation.revision = revision;
        true
    }
    fn validate_page(
        memory: &impl trames_memory::CpuMemory,
        code: &CodePage,
        proof: &mut Option<PageIdentity>,
    ) -> bool {
        let page = code.address;
        let mut slot = code.slot.get().copied();
        let observed = memory.instruction_proof(page, &mut slot);
        if let Some(index) = slot {
            code.slot.get_or_init(|| index);
        }
        if proof.is_some() && observed == *proof {
            return true;
        }
        // A changed/lost optional identity is not itself changed code.
        // Storage migration or alias admission can withdraw this proof;
        // compare the original words before retiring the whole generation.
        // A new page has no proof yet. Custom/raw hardware providers may
        // retain this byte path for their entire lifetime.
        for (offset, words) in code.runs() {
            if memory
                .instruction_words_equal(page.wrapping_add(offset as u64), words)
                .ok()
                != Some(true)
            {
                return false;
            }
        }
        *proof = observed;
        true
    }
    #[cfg(test)]
    pub fn validation_calls(&self) -> usize {
        self.validations.load(Ordering::Relaxed)
    }
    pub fn publication_size(&self, first: &[u32]) -> usize {
        aligned_bytes(first).div_ceil(self.granule) * self.granule
    }
    pub fn get(&self, pc: u64, source: &[u32]) -> Option<Arc<Block>> {
        self.pool
            .lock()
            .unwrap()
            .blocks
            .get(&(pc, source.to_vec()))
            .cloned()
    }
    /// Compile outside the lock, pack the entire cold batch while unpublished,
    /// then expose all entries together. Never append to a published RX page.
    #[cfg(test)]
    pub fn publish_batch(&self, compiled: Vec<Compiled>) -> std::io::Result<Arc<Block>> {
        self.publish(compiled, None)
    }
    pub fn publish_generation(
        &self,
        compiled: Vec<Compiled>,
        generation: usize,
    ) -> std::io::Result<Arc<Block>> {
        self.publish(compiled, Some(generation))
    }
    fn publish(
        &self,
        compiled: Vec<Compiled>,
        generation: Option<usize>,
    ) -> std::io::Result<Arc<Block>> {
        let first = compiled
            .first()
            .ok_or_else(|| std::io::Error::other("empty JIT batch"))?;
        let first_key = (first.pc, first.source.clone());
        let mut pool = self.pool.lock().unwrap();
        if generation.is_some_and(|old| old != pool.generation.id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "JIT generation changed during compilation",
            ));
        }
        if let Some(block) = pool.blocks.get(&first_key) {
            return Ok(block.clone());
        }
        // Another worker may have published a speculative successor.
        // Query its exact source without allocating a fresh Vec per block.
        let mut compiled = compiled;
        compiled.retain_mut(|b| {
            let key = (b.pc, std::mem::take(&mut b.source));
            let present = pool.blocks.contains_key(&key);
            b.source = key.1;
            !present
        });
        let bytes = compiled
            .iter()
            .map(|b| aligned_bytes(&b.translation.words))
            .sum::<usize>();
        let len = bytes.div_ceil(self.granule) * self.granule;
        if len == 0 || len > CODE {
            return Err(std::io::Error::other("JIT batch exceeds code area"));
        }
        let link_bytes = compiled
            .iter()
            .map(|b| b.translation.links.len() * 8)
            .sum::<usize>();
        if link_bytes > CHUNK - CODE {
            return Err(std::io::Error::other("JIT batch exceeds link area"));
        }
        if pool.tail.is_none()
            || pool.used + len > CODE
            || pool.link_used + link_bytes > CHUNK - CODE
        {
            if pool.chunks * CHUNK >= LIMIT {
                // Active entries still pin their old publication/epoch.
                *pool = Pool::default();
                let retired = std::mem::take(&mut *self.active.write().unwrap());
                drop(retired);
                self.epoch.store(pool.generation.id, Ordering::Release);
            }
            pool.tail = Some(Arc::new(Chunk::new(
                self.granule,
                self.capacity.reserve()?,
            )?));
            pool.used = 0;
            pool.link_used = 0;
            pool.chunks += 1;
        }
        let chunk = pool.tail.as_ref().unwrap().clone();
        // A new chunk is RW. This monotonic, granule-aligned cursor
        // consumes a fresh range even on failure. Only seal it, never
        // change permissions on an already published range.
        let offset = pool.used;
        pool.used += len;
        let target = unsafe { chunk.base.as_ptr().add(offset) };
        let mut cursor = 0;
        let mut entries = Vec::with_capacity(compiled.len());
        let mut faults = Vec::new();
        let mut links = Vec::new();
        let mut local = HashMap::with_capacity(compiled.len());
        // Keep adjacent hot paths together in the sealed publication.
        // The shortest cross-section edge (TB[N]Z) spans +/-32 KiB.
        // Larger or single-block publications keep their original layout.
        let size: usize = compiled
            .iter()
            .map(|b| {
                let t = &b.translation;
                let cut = t.cold.start.unwrap_or(t.words.len());
                aligned_bytes(&t.words[..cut]) + (t.words.len() - cut) * 4
            })
            .sum();
        let pack = compiled.len() > 1 && size <= len.min(32 * 1024);
        let bytes = if pack { size } else { bytes };
        let cut = |t: &super::emit::Translation| {
            if pack {
                t.cold.start.unwrap_or(t.words.len())
            } else {
                t.words.len()
            }
        };
        // SAFETY: this disjoint RW slice of the zeroed anonymous mapping
        // has never been published. The pool lock owns it until sealing.
        // The separate link slots begin beyond the whole CODE area.
        let output = unsafe { std::slice::from_raw_parts_mut(target.cast::<u32>(), bytes / 4) };
        let mut at = 0;
        for block in &compiled {
            let start = target as usize + at;
            local.insert(block.pc, (start + block.translation.body, start));
            at += aligned_bytes(&block.translation.words[..cut(&block.translation)]);
        }
        let mut suffix = at;
        for block in compiled {
            let mut translation = block.translation;
            let split = cut(&translation);
            let step = aligned_bytes(&translation.words[..split]);
            let gap = suffix - cursor - split * 4;
            // Link and fault offsets are bytes relative to the original
            // contiguous trace, including any cold load or resume label.
            let place = |offset: usize| cursor + offset + if offset >= split * 4 { gap } else { 0 };
            if pack {
                translation.cold.relocate(&mut translation.words, gap / 4);
            }
            for link in &translation.links {
                // The hot branch of a side exit already points to its cold
                // LDR/BR pair. Only a terminal inline condition needs an
                // inverted predicate when its target is unresolved or far.
                let inline = link.condition.filter(|&(at, _, _)| at == link.load);
                let resolved = local.get(&link.target).copied().or_else(|| {
                    pool.active
                        .get(&link.target)
                        .map(|b| (b.entry, b.call_entry))
                });
                if let Some((entry, call_entry)) = resolved {
                    let entry = if link.target == block.pc && !link.call {
                        translation
                            .loop_entry
                            .map_or(entry, |hot| target as usize + cursor + hot)
                    } else {
                        entry
                    };

                    let at = link.load + usize::from(link.call);
                    let normal = (at, if link.call { 0x94000000 } else { 0x14000000 }, 26);
                    let (branch, template, bits) = link.condition.unwrap_or(normal);
                    let dest = if link.call { call_entry } else { entry };
                    let delta = dest as i64 - (target as usize + place(branch * 4)) as i64;
                    if delta % 4 == 0
                        && (-(1i64 << (bits + 1))..(1i64 << (bits + 1))).contains(&delta)
                    {
                        let count = if inline.is_some() { 3 } else { 2 };
                        translation.words[link.load..link.load + count].fill(0xd503201f);
                        translation.words[branch] = template
                            | (((delta / 4) as u32 & ((1 << bits) - 1))
                                << if bits == 26 { 0 } else { 5 });
                        continue;
                    }
                }
                let slot = unsafe { chunk.base.as_ptr().add(CODE + pool.link_used) } as usize;
                pool.link_used += 8;
                let load = link.load + usize::from(inline.is_some());
                if let Some((_, template, _)) = inline {
                    // Unresolved/out-of-range conditional edge: invert the
                    // original condition over its LDR/BR pair. CB/TB use bit24.
                    let inverse = template
                        ^ if template & 0xff000010 == 0x54000000 {
                            1
                        } else {
                            1 << 24
                        };
                    translation.words[link.load] = if template & 0xff00001e == 0x5400000e {
                        0xd503201f // AL and NV both mean always, not inverse predicates.
                    } else {
                        inverse | (3 << 5)
                    };
                    translation.words[load + 1] = 0xd61f0220;
                }
                let mut relocation = super::asm::Assembler::new();
                relocation.literal(
                    super::asm::reg(17),
                    slot as i64 - (target as usize + place(load * 4)) as i64,
                );
                translation.words[load] = relocation.words[0];
                // Fresh slots and all immediate relocations are written before
                // RX publication. No executable byte is patched afterwards.
                unsafe {
                    let entry = resolved.map_or(
                        target as usize + place(link.miss),
                        |(entry, call_entry)| {
                            if link.call {
                                call_entry
                            } else {
                                entry
                            }
                        },
                    );
                    (slot as *mut AtomicUsize).write(AtomicUsize::new(entry));
                }
                links.push((link.target, slot, link.call));
            }
            let fallback = translation.translated == 0;
            let block_bytes = std::mem::size_of_val(translation.words.as_slice());
            #[cfg(feature = "profile-fallbacks")]
            {
                use std::io::Write;
                let _ = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(format!("/tmp/perf-{}.map", std::process::id()))
                    .and_then(|mut file| {
                        writeln!(
                            file,
                            "{:x} {:x} jit2_{:x}",
                            target as usize + cursor,
                            split * 4,
                            block.pc
                        )?;
                        if block_bytes > split * 4 {
                            writeln!(
                                file,
                                "{:x} {:x} jit2_{:x}_cold",
                                target as usize + suffix,
                                block_bytes - split * 4,
                                block.pc
                            )?;
                        }
                        Ok(())
                    });
            }
            // The two cursors cover disjoint parts of the fresh RW range.
            // No entry is visible until both parts and the fixups are ready.
            let (body, cold) = translation.words.split_at(split);
            output[cursor / 4..][..body.len()].copy_from_slice(body);
            output[suffix / 4..][..cold.len()].copy_from_slice(cold);
            for site in translation.faults {
                faults.push(trames_memory::FastmemFault {
                    instruction: place(site.instruction as usize) as u32,
                    recovery: place(site.recovery as usize) as u32,
                });
            }
            entries.push((
                // Successor fetches reserve 80 words, including for tiny
                // blocks. Retain only the actual source in long-lived keys.
                (block.pc, block.source.into_boxed_slice().into_vec()),
                target as usize + cursor + translation.body,
                target as usize + cursor,
                fallback,
            ));
            cursor += step;
            suffix += block_bytes - split * 4;
        }
        if pack {
            debug_assert_eq!(suffix, bytes);
            // Cross-page vector probes can themselves fault in the cold part.
            faults.sort_unstable_by_key(|site| site.instruction);
        }
        unsafe {
            clean_data(target as usize, bytes);
        }
        chunk.seal(offset, len)?;
        unsafe {
            invalidate_instruction(target as usize, bytes);
        }
        let fixups = if faults.is_empty() {
            None
        } else {
            // SAFETY: the whole publication owns disjoint host pages. Every
            // native entry pins Publication, including all same-page blocks.
            Some(unsafe { trames_memory::FastmemCode::register(target as usize, len, &faults) }?)
        };
        let publication = Arc::new(Publication {
            _fixups: fixups,
            _owner: chunk,
        });
        pool.generation
            .publications
            .lock()
            .unwrap()
            .push(publication.clone());
        let mut new_targets = Vec::with_capacity(entries.len());
        for (key, entry, call_entry, fallback) in entries {
            let block = Arc::new(Block {
                generation: pool.generation.clone(),
                _publication: publication.clone(),
                entry,
                call_entry,
                fallback,
            });
            pool.record_source(key.0, &key.1);
            new_targets.push(key.0);
            pool.active.insert(key.0, block.clone());
            pool.blocks.insert(key, block);
        }
        for (pc, slot, call) in links {
            pool.incoming.entry(pc).or_default().push((slot, call));
        }
        // Fresh slots already resolve old targets. Only targets published in
        // this batch can make earlier miss slots linkable; do not rescan and
        // rewrite every historical edge on each append.
        for &pc in &new_targets {
            let block = &pool.active[&pc];
            if let Some(incoming) = pool.incoming.get(&pc) {
                for &(slot, call) in incoming {
                    unsafe { &*(slot as *const AtomicUsize) }.store(
                        if call { block.call_entry } else { block.entry },
                        Ordering::Release,
                    );
                }
            }
        }
        let mut active = self.active.write().unwrap();
        for &pc in &new_targets {
            active.blocks.insert(pc, pool.active[&pc].clone());
        }
        active.pages = pool.code_pages.clone();
        self.source_revision.fetch_add(1, Ordering::Release);
        drop(active);
        Ok(pool.blocks[&first_key].clone())
    }
}
fn bti_protection() -> i32 {
    // Linux/Android arm64 UAPI: HWCAP2_BTI=1<<17, PROT_BTI=0x10.
    // libc's musl declarations do not expose both constants. This process-wide
    // capability query never appears in generated code or ordinary accesses.
    static PROTECTION: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *PROTECTION.get_or_init(|| {
        if unsafe { libc::getauxval(libc::AT_HWCAP2) } & (1 << 17) != 0 {
            0x10
        } else {
            0
        }
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bti_publication_pages_coalesce_and_remain_rx() {
        let host = trames_memory::host_mapping_granule();
        for granule in [host, 16384].into_iter().filter(|&g| g >= host) {
            let cache = Cache {
                granule,
                ..Cache::default()
            };
            let mut retained = Vec::new();
            for id in 1..=CODE / granule {
                retained.push(cache.publish_batch(vec![sample(id as u64, false)]).unwrap());
            }
            let pool = cache.pool.lock().unwrap();
            assert_eq!(pool.chunks, 1);
            assert_eq!(pool.used, CODE);
            let start = pool.tail.as_ref().unwrap().base.as_ptr() as usize;
            let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
            let code: Vec<_> = maps
                .lines()
                .filter(|line| {
                    let (lo, hi) = line
                        .split_whitespace()
                        .next()
                        .unwrap()
                        .split_once('-')
                        .unwrap();
                    let lo = usize::from_str_radix(lo, 16).unwrap();
                    let hi = usize::from_str_radix(hi, 16).unwrap();
                    lo < start + CODE && hi > start
                })
                .collect();
            assert_eq!(code.len(), 1, "granule={granule}; BTI={}", bti_protection());
            assert_eq!(code[0].split_whitespace().nth(1), Some("r-xp"));
            assert_rx(retained.first().unwrap().entry);
            assert_rx(retained.last().unwrap().entry);
        }
    }
    #[test]
    fn repeated_successors_leave_the_old_rx_page_and_exact_keys_intact() {
        let cache = Cache::default();
        let old = cache.publish_batch(vec![sample(1, true)]).unwrap();
        let fresh = cache
            .publish_batch(vec![sample(2, false), sample(1, true), sample(3, false)])
            .unwrap();
        assert_eq!(cache.pool.lock().unwrap().used, 2 * cache.granule);
        assert_eq!(fresh.entry, old.entry + cache.granule);
        assert_eq!(cache.get(4, &[1]).unwrap().entry, old.entry);
        assert!(cache.get(4, &[2]).is_none());
        assert_eq!(cache.get(12, &[3]).unwrap().entry, fresh.entry + 16);
        assert_eq!(
            cache.publish_batch(vec![sample(2, false)]).unwrap().entry,
            fresh.entry
        );
        assert_rx(old.entry);
        assert_rx(fresh.entry);
    }
    #[test]
    fn active_readers_do_not_acquire_the_publication_pool() {
        let cache = Cache::default();
        let block = cache.publish_batch(vec![sample(1, false)]).unwrap();
        let _pool = cache.pool.lock().unwrap();
        assert_eq!(cache.active(4).map(|b| b.entry), Some(block.entry));
    }
    #[test]
    fn appending_preserves_generation_but_pool_rotation_replaces_it() {
        let cache = Cache::default();
        cache.publish_batch(vec![sample(1, false)]).unwrap();
        let old = cache.generation();
        cache.publish_batch(vec![sample(2, false)]).unwrap();
        assert!(Arc::ptr_eq(&old, &cache.generation()));
        {
            let mut pool = cache.pool.lock().unwrap();
            pool.chunks = LIMIT / CHUNK;
            pool.used = CODE;
        }
        cache.publish_batch(vec![sample(3, false)]).unwrap();
        assert!(!Arc::ptr_eq(&old, &cache.generation()));
    }
    #[test]
    fn nearby_side_exit_is_one_direct_conditional_branch() {
        let cache = Cache::default();
        let block = |pc, source: Vec<u32>| Compiled {
            pc,
            translation: super::super::emit::compile_execution(pc, &source, true, true),
            source,
        };
        let source = block(0x1000, vec![0x36008000, 0xd4000001]);
        let side = source
            .translation
            .links
            .iter()
            .find(|l| l.target == 0x2000)
            .unwrap();
        let (branch, _, bits) = side.condition.unwrap();
        assert!(branch < side.load);
        assert_eq!(bits, 14);
        let offset = branch * 4 - source.translation.body;
        let first = cache
            .publish_batch(vec![source, block(0x2000, vec![0xd4000001])])
            .unwrap();
        let from = first.entry + offset;
        let word = unsafe { *(from as *const u32) };
        assert_eq!(word & !0x7ffe0, 0x36000000);
        let delta = super::super::emit::sign((word >> 5) & 0x3fff, 14) * 4;
        assert_eq!(
            from.wrapping_add_signed(delta as isize),
            cache.active(0x2000).unwrap().entry
        );
    }
    #[test]
    fn self_edge_is_immediate_and_memory_loop_skips_only_its_proved_preheader() {
        let source = vec![0xf9400022, 0x91000442, 0xf9000022, 0xf1000400, 0x54ffff81];
        let translation = super::super::emit::compile_execution(0x1000, &source, true, true);
        let hot = translation.loop_entry.expect("carried x1 base");
        let body = translation.body;
        let branch = translation
            .links
            .iter()
            .find(|l| l.target == 0x1000)
            .unwrap()
            .load;
        let cache = Cache::default();
        let block = cache
            .publish_batch(vec![Compiled {
                pc: 0x1000,
                source,
                translation,
            }])
            .unwrap();
        let start = block.entry - body;
        let word = unsafe { *((start + branch * 4) as *const u32) };
        assert_eq!(word & 0xff00001f, 0x54000001);
        let delta = super::super::emit::sign((word >> 5) & 0x7ffff, 19) * 4;
        assert_eq!(
            (start + branch * 4).wrapping_add_signed(delta as isize),
            start + hot
        );
        let pointer = super::super::emit::compile_execution(
            0x2000,
            &[0xf9400000, 0xf1000421, 0x54ffffc1],
            true,
            true,
        );
        assert!(
            pointer.loop_entry.is_none(),
            "loaded pointer changes its own base"
        );
    }
    fn sample(id: u64, fault: bool) -> Compiled {
        let value = (id & 65535) as u32;
        let words = if fault {
            // BTI jc; LDR x0,[x0]; RET; fault recovery: MOVZ x0,#value; RET.
            vec![
                0xd50324df,
                0xf9400000,
                0xd65f03c0,
                0xd2800000 | (value << 5),
                0xd65f03c0,
            ]
        } else {
            vec![0xd50324df, 0xd2800000 | (value << 5), 0xd65f03c0]
        };
        Compiled {
            pc: id * 4,
            source: vec![value],
            translation: super::super::emit::Translation {
                cold: Default::default(),
                words,
                faults: if fault {
                    vec![trames_memory::FastmemFault {
                        instruction: 4,
                        recovery: 12,
                    }]
                } else {
                    vec![]
                },
                successors: vec![],
                translated: 1,
                links: vec![],
                body: 0,
                loop_entry: None,
            },
        }
    }
    #[test]
    fn exhausted_capacity_runs_checked_then_retries_publication_after_release() {
        use trames_engine::{Cpu as _, SliceOutcome};
        use trames_execution::Registers;
        use trames_memory::{Memory, Permissions, PAGE_SIZE};

        static ONE: Capacity = Capacity::new(1);
        let busy = ONE.reserve().unwrap();
        let mut memory = Memory::default();
        memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write_array(0x10000, 0x91000400u32.to_le_bytes())
            .unwrap();
        memory
            .write_array(0x10004, 0xd4000001u32.to_le_bytes())
            .unwrap();
        memory.protect(0x10000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut cpu = crate::Cpu::new(0x10000, 0x20000);
        let mut engine = crate::Engine::default();
        engine.native.cache = Arc::new(Cache {
            capacity: &ONE,
            ..Default::default()
        });
        engine.set_statistics(true);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut memory, 2),
            SliceOutcome::Syscall { instructions: 2 }
        ));
        assert_eq!(cpu.x(0), 1);
        assert_eq!(engine.stats.native_entries, 0);
        assert!(!engine.native.cache.has_active(0x10000));
        drop(busy);
        cpu.set_pc(0x10000);
        assert!(matches!(
            cpu.run_cooperative(&mut engine, &mut memory, 2),
            SliceOutcome::Syscall { instructions: 2 }
        ));
        assert_eq!(cpu.x(0), 2);
        assert!(engine.stats.native_entries > 0);
        assert!(engine.native.cache.has_active(0x10000));
        drop(engine);
        assert!(!ONE.full());
    }

    #[test]
    fn shared_capacity_counts_a_retired_chunk_until_the_last_native_user_leaves() {
        static ONE: Capacity = Capacity::new(1);
        let cache = || Cache {
            capacity: &ONE,
            ..Default::default()
        };
        let a = cache();
        let b = cache();
        let first = a.publish_batch(vec![sample(1, false)]).unwrap();
        assert!(!a.defer(4));
        assert!(b.defer(8));
        a.reset();
        assert_eq!(
            b.publish_batch(vec![sample(2, false)])
                .err()
                .unwrap()
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(!b.has_active(8));
        drop(first);
        assert!(!b.defer(8));
        b.publish_batch(vec![sample(2, false)]).unwrap();
        b.reset();
        assert!(!ONE.full());
    }

    #[test]
    fn only_unpublished_targets_in_busy_caches_defer_translation() {
        let cache = Cache::default();
        assert!(!cache.defer(0x1000));
        assert!(cache.visits.get().is_none());
        for id in 1..=64 {
            cache.publish_batch(vec![sample(id, false)]).unwrap();
        }
        assert!(!cache.defer(4));
        for _ in 0..32 {
            assert!(cache.defer(0x1000));
        }
        assert!(!cache.defer(0x1000));
        assert!(cache.defer(0x1004));
        cache
            .publish_batch(vec![sample(0x1004 / 4, false)])
            .unwrap();
        assert!(!cache.defer(0x1004));
        cache.reset();
        assert!(cache.active(0x1004).is_none());
    }

    #[test]
    fn overlapping_sources_keep_unchanged_page_snapshots_and_conflicting_words() {
        let mut pool = Pool::default();
        for (pc, words) in [(0x1ff8, &[1, 2, 3, 4][..]), (0x200c, &[6][..])] {
            pool.record_source(pc, words);
        }
        let old = pool.code_pages.clone();
        pool.record_source(0x1ffc, &[2, 3, 4]);
        assert!(Arc::ptr_eq(&old, &pool.code_pages));
        pool.record_source(0x1ff8, &[1, 2, 7, 4, 5, 6, 8]);
        assert!(Arc::ptr_eq(&old[0], &pool.code_pages[0]));
        assert_eq!(old[1].words, [3, 4, 6]);
        assert_eq!(pool.code_pages[1].offsets, [0, 0, 4, 8, 12, 16]);
        assert_eq!(pool.code_pages[1].words, [3, 7, 4, 5, 6, 8]);
        let current = pool.code_pages.clone();
        pool.record_source(0x2000, &[7, 4, 5, 6, 8]);
        assert!(Arc::ptr_eq(&current, &pool.code_pages));
        pool.record_source(u64::MAX - 3, &[1, 2, 3]);
        assert_eq!(pool.code_pages[pool.code_page_indices[&0]].words, [2, 3]);
    }

    #[test]
    fn page_runs_preserve_gaps_conflicts_and_published_snapshots() {
        let mut page = CodePage::default();
        let record = |page: &mut CodePage, offset, word| {
            if let Err(at) = page.position(offset, word) {
                page.insert(at, offset, word);
            }
        };
        let runs = |page: &CodePage| {
            page.runs()
                .map(|(at, data)| (at, data.to_vec()))
                .collect::<Vec<_>>()
        };
        record(&mut page, 12, 4);
        record(&mut page, 0, 1);
        record(&mut page, 4, 2);
        record(&mut page, 4, 2);
        assert_eq!(runs(&page), [(0, vec![1, 2]), (12, vec![4])]);
        let old = page.clone();
        record(&mut page, 8, 3);
        assert_eq!(runs(&page), [(0, vec![1, 2, 3, 4])]);
        assert_eq!(runs(&old), [(0, vec![1, 2]), (12, vec![4])]);
        record(&mut page, 4, 7);
        record(&mut page, 4, 2);
        assert_eq!(runs(&page), [(0, vec![1, 2]), (4, vec![7, 3, 4])]);
    }
    #[test]
    fn unproved_code_pages_validate_overlapping_sources_and_page_crossings() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let mut memory = Memory::default();
        memory
            .map(
                0x1000,
                PAGE_SIZE * 2,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .unwrap();
        let nop = 0xd503201fu32;
        memory.write_array(0x1ffc, nop.to_le_bytes()).unwrap();
        memory.write_array(0x2000, nop.to_le_bytes()).unwrap();
        let cache = Cache::default();
        let mut validation = Validation::default();
        for (pc, source) in [(0x1ffc, vec![nop, nop]), (0x2000, vec![nop])] {
            cache
                .publish_batch(vec![Compiled {
                    pc,
                    translation: super::super::emit::compile_mode(pc, &source, true),
                    source,
                }])
                .unwrap();
        }
        assert!(cache.validate(&memory, &mut validation));
        assert!(cache.validate(&memory, &mut validation));
        {
            let pool = cache.pool.lock().unwrap();
            assert!(validation.proofs.iter().all(Option::is_none));
            assert_eq!(
                pool.code_pages[pool.code_page_indices[&0x2000]].words.len(),
                1
            );
        }
        memory
            .write_array(0x2000, 0xd4000001u32.to_le_bytes())
            .unwrap();
        assert!(!cache.validate(&memory, &mut validation));
    }
    #[test]
    fn far_conditional_slots_link_old_and_new_targets_in_one_native_entry() {
        use trames_engine::{Cpu as Backend, SliceOutcome};
        use trames_execution::Registers;
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let source = [
            (0x1000, vec![0x36008000u32, 0xd4000001]),
            (0x2000, vec![0xd2800540u32, 0xd4000001]),
        ];
        for target_first in [false, true] {
            let mut memory = Memory::default();
            for (pc, words) in &source {
                memory.map(*pc, PAGE_SIZE, Permissions::RW).unwrap();
                for (i, word) in words.iter().enumerate() {
                    memory
                        .write_array(pc + i as u64 * 4, word.to_le_bytes())
                        .unwrap();
                }
                memory.protect(*pc, PAGE_SIZE, Permissions::RX).unwrap();
            }
            let cache = Arc::new(Cache::default());
            for (i, index) in if target_first { [1, 0] } else { [0, 1] }
                .into_iter()
                .enumerate()
            {
                if i != 0 {
                    cache.pool.lock().unwrap().used = CODE;
                }
                let (pc, words) = &source[index];
                cache
                    .publish_batch(vec![Compiled {
                        pc: *pc,
                        source: words.clone(),
                        translation: super::super::emit::compile_execution(*pc, words, true, true),
                    }])
                    .unwrap();
            }
            assert!(
                cache
                    .active(0x1000)
                    .unwrap()
                    .entry
                    .abs_diff(cache.active(0x2000).unwrap().entry)
                    > 32768
            );
            let mut engine = crate::Engine::default();
            engine.set_statistics(true);
            engine.native.cache = cache;
            engine.native.fast = true;
            engine.native.linked = true;
            let mut cpu = crate::Cpu::new(0x1000, 0x9000);
            assert!(matches!(
                cpu.run_cooperative(&mut engine, &mut memory, u64::MAX),
                SliceOutcome::Syscall { .. }
            ));
            assert_eq!(cpu.x(0), 42);
            assert_eq!(
                engine.stats.native_entries, 1,
                "literal slot must not return to Rust"
            );
        }
    }
    #[test]
    fn code_proof_loss_after_storage_migration_rechecks_bytes_without_invalidating() {
        use trames_memory::{Access, CpuMemory, FastmemAllocator, Memory, Permissions, PAGE_SIZE};
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let source = vec![0x91000400u32, 0xd4000001];
        for (i, word) in source.iter().enumerate() {
            memory
                .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_fastmem();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.enable_fastmem();
        let cache = Cache::default();
        let mut validation = Validation::default();
        cache
            .publish_batch(vec![Compiled {
                pc: 0x1000,
                translation: super::super::emit::compile_mode(0x1000, &source, true),
                source,
            }])
            .unwrap();
        assert!(cache.validate(&view, &mut validation));
        assert!(validation.proofs[0].is_some());
        let allocation = FastmemAllocator::default().allocate(0).unwrap();
        let (storage, _) = unsafe {
            view.export_hardware_page(0x1000, Access::Read, |bytes| Ok(allocation.page(0, bytes)))
        }
        .unwrap();
        assert!(view.instruction_sharing_identity(0x1000).is_none());
        assert!(
            cache.validate(&view, &mut validation),
            "unchanged instructions survive proof loss"
        );
        assert!(cache.validate(&view, &mut validation));
        storage.begin_host_access();
        unsafe {
            storage.pointer().cast::<u32>().write(0x91000800);
        }
        storage.end_host_access();
        assert!(
            !cache.validate(&view, &mut validation),
            "raw hardware storage still requires byte checks"
        );
    }
    #[test]
    fn code_page_proofs_reject_rewrites_and_execute_permission_changes() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write_array(0x1000, 0xd4000001u32.to_le_bytes())
            .unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let cache = Cache::default();
        let mut validation = Validation::default();
        cache
            .publish_batch(vec![Compiled {
                pc: 0x1000,
                source: vec![0xd4000001],
                translation: super::super::emit::compile_mode(0x1000, &[0xd4000001], true),
            }])
            .unwrap();
        assert!(cache.validate(&memory, &mut validation)); // byte proof established
        assert!(cache.validate(&memory, &mut validation)); // identity-only revalidation
        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert!(!cache.validate(&memory, &mut validation));
        memory.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .write_array(0x1000, 0xd503201fu32.to_le_bytes())
            .unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        assert!(!cache.validate(&memory, &mut validation));
    }
    #[test]
    fn concurrent_validation_keeps_publication_and_peer_reads_unlocked() {
        use std::sync::mpsc;
        use std::time::Duration;
        use trames_memory::{Access, CpuMemory, Memory, MemoryError, Permissions, PAGE_SIZE};
        struct Paused {
            memory: Memory,
            entered: mpsc::Sender<()>,
            resume: mpsc::Receiver<()>,
        }
        impl CpuMemory for Paused {
            fn mapped_at_or_after(&self, a: u64) -> bool {
                self.memory.mapped_at_or_after(a)
            }
            fn read(&self, a: u64, out: &mut [u8]) -> Result<(), MemoryError> {
                self.memory.read(a, out)
            }
            fn write(&mut self, a: u64, bytes: &[u8]) -> Result<(), MemoryError> {
                self.memory.write(a, bytes)
            }
            fn check(&self, a: u64, len: usize, access: Access) -> Result<(), MemoryError> {
                self.memory.check(a, len, access)
            }
            fn check_translation(&self, a: u64) -> Result<(), MemoryError> {
                self.memory.check_translation(a)
            }
            fn fetch_u32(&self, a: u64) -> Result<u32, MemoryError> {
                self.memory.fetch_u32(a)
            }
            fn instruction_identity(&self) -> (u64, u64, u64) {
                self.memory.instruction_identity()
            }
            fn instruction_page_identity(&self, a: u64) -> Result<(u64, u64, u64), MemoryError> {
                self.memory.instruction_page_identity(a)
            }
            fn instruction_words_equal(&self, a: u64, words: &[u32]) -> Result<bool, MemoryError> {
                self.entered.send(()).unwrap();
                self.resume.recv().unwrap();
                self.memory.instruction_words_equal(a, words)
            }
            fn atomic_update<T>(
                &mut self,
                a: u64,
                len: usize,
                update: impl FnOnce(&mut [u8]) -> (T, bool),
            ) -> Result<T, MemoryError> {
                self.memory.atomic_update(a, len, update)
            }
            fn exclusive_read(&mut self, a: u64, out: &mut [u8]) -> Result<u128, MemoryError> {
                self.memory.exclusive_read(a, out)
            }
            fn exclusive_write(
                &mut self,
                a: u64,
                bytes: &[u8],
                token: Option<u128>,
            ) -> Result<bool, MemoryError> {
                self.memory.exclusive_write(a, bytes, token)
            }
        }
        let cache = Cache::default();
        cache.publish_batch(vec![sample(1024, false)]).unwrap();
        std::thread::scope(|scope| {
            let (entered, arrivals) = mpsc::channel();
            let mut releases = Vec::new();
            let mut workers = Vec::new();
            for _ in 0..2 {
                let (release, resume) = mpsc::channel();
                releases.push(release);
                let entered = entered.clone();
                let cache = &cache;
                workers.push(scope.spawn(move || {
                    let mut memory = Memory::default();
                    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
                    memory.write_array(0x1000, 1024u32.to_le_bytes()).unwrap();
                    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
                    let memory = Paused {
                        memory,
                        entered,
                        resume,
                    };
                    cache.validate(&memory, &mut Validation::default())
                }));
            }
            let first = arrivals.recv_timeout(Duration::from_secs(2)).is_ok();
            let second = arrivals.recv_timeout(Duration::from_secs(2)).is_ok();
            let publication_unlocked = cache.pool.try_lock().is_ok();
            if publication_unlocked {
                // Both validators retain their old immutable page across an
                // append to that same page and a complete generation reset.
                cache.publish_batch(vec![sample(1025, false)]).unwrap();
                cache.reset();
            }
            for release in releases {
                release.send(()).unwrap();
            }
            for worker in workers {
                assert!(worker.join().unwrap());
            }
            assert!(
                first && second,
                "peer validation must progress independently"
            );
            assert!(
                publication_unlocked,
                "page reads must not own the pool lock"
            );
        });
    }
    #[test]
    fn appended_source_rearms_only_its_changed_worker_page_proof() {
        use trames_memory::{Memory, Permissions, PAGE_SIZE};
        let count = SOURCE_CHUNK + 1;
        let mut memory = Memory::default();
        memory
            .map(0x1000, PAGE_SIZE * count as u64, Permissions::RW)
            .unwrap();
        for page in 0..count {
            let address = 0x1000 + page as u64 * PAGE_SIZE;
            let word = ((address / 4) & 65535) as u32;
            memory.write_array(address, word.to_le_bytes()).unwrap();
        }
        memory
            .protect(0x1000, PAGE_SIZE * count as u64, Permissions::RX)
            .unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        let view = memory.parallel_view(&mut registry).unwrap();
        let cache = Cache::default();
        cache
            .publish_batch(
                (0..count)
                    .map(|page| sample(1024 + page as u64 * PAGE_SIZE / 4, false))
                    .collect(),
            )
            .unwrap();
        let mut validation = Validation::default();
        assert!(cache.validate(&view, &mut validation));
        let pages = validation.pages.upgrade().unwrap();
        assert!(validation.proofs.iter().all(Option::is_some));
        cache.publish_batch(vec![sample(1025, false)]).unwrap();
        assert_eq!(Arc::as_ptr(&pages), validation.pages.as_ptr());
        // The page's optional identity still matches its earlier proof. Its
        // newly compiled source differs, so reusing that proof would miss it.
        assert!(!cache.validate(&view, &mut validation));
        let current = validation.pages.upgrade().unwrap();
        assert!(!Arc::ptr_eq(&pages[0], &current[0]));
        assert!(Arc::ptr_eq(&pages[1], &current[1]));
        assert!(!Arc::ptr_eq(&pages.chunks[0], &current.chunks[0]));
        assert!(Arc::ptr_eq(&pages.chunks[1], &current.chunks[1]));
        assert!(validation.proofs[0].is_none());
        assert!(validation.proofs[1].is_some());
        assert!(validation.proofs[SOURCE_CHUNK].is_some());
        cache.reset();
        cache.publish_batch(vec![sample(2048, false)]).unwrap();
        assert!(cache.validate(&view, &mut validation));
        assert_eq!(validation.proofs.len(), 1);
        assert_eq!(validation.pages.upgrade().unwrap()[0].address, 0x2000);
    }
    #[test]
    fn code_working_sets_above_prototype_limit_keep_their_entries_and_generation() {
        let cache = Cache::default();
        let generation = cache.epoch();
        for id in 1..=40 {
            let mut block = sample(id, false);
            block.translation.words.resize(CODE / 4, 0xd503201f);
            cache.publish_batch(vec![block]).unwrap();
        }
        assert_eq!(cache.pool.lock().unwrap().chunks, 40);
        assert_eq!(cache.epoch(), generation);
        assert!(cache.active(4).is_some(), "early code must remain reusable");
        assert!(cache.active(160).is_some());
    }
    fn assert_rx(entry: usize) {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let row = maps
            .lines()
            .find(|line| {
                let range = line.split_whitespace().next().unwrap();
                let (start, end) = range.split_once('-').unwrap();
                (usize::from_str_radix(start, 16).unwrap()..usize::from_str_radix(end, 16).unwrap())
                    .contains(&entry)
            })
            .unwrap();
        assert_eq!(row.split_whitespace().nth(1), Some("r-xp"), "{row}");
    }
    #[test]
    fn packed_sixteen_k_publications_exceed_old_capacity_and_keep_live_pages_rx() {
        let cache = Cache {
            granule: 16384,
            ..Cache::default()
        };
        let mut retained = Vec::new();
        // 4,352 memory-bearing blocks exceed both old 1,536-block cache and
        // old 4,096-block recovery ceilings. Each 16KiB publication packs 128.
        for batch in 0..34 {
            let first = batch * 128 + 1;
            retained.push(
                cache
                    .publish_batch((first..first + 128).map(|id| sample(id, true)).collect())
                    .unwrap(),
            );
        }
        let pool = cache.pool.lock().unwrap();
        assert_eq!(pool.blocks.len(), 4352);
        assert_eq!(pool.chunks, 1);
        assert_eq!(pool.used, 34 * 16384);
        drop(pool);
        assert_rx(retained[0].entry);
        // Epoch/cache retirement cannot unmap code still pinned by a caller.
        *cache.pool.lock().unwrap() = Pool::default();
        let arena = trames_memory::FastmemReservation::new(33).unwrap();
        for (batch, block) in retained.iter().enumerate() {
            let call: unsafe extern "C" fn(usize) -> u64 =
                unsafe { std::mem::transmute(block.entry) };
            let value = unsafe { call(arena.base()) };
            assert_eq!(value, (batch * 128 + 1) as u64);
            assert_rx(block.entry);
        }
    }
    #[test]
    fn every_same_page_block_recovers_to_its_own_stub() {
        let cache = Cache::default();
        let first = cache
            .publish_batch((1..=32).map(|id| sample(id, true)).collect())
            .unwrap();
        let arena = trames_memory::FastmemReservation::new(33).unwrap();
        for id in 1..=32 {
            let block = cache.get(id * 4, &[id as u32]).unwrap();
            assert!(Arc::ptr_eq(&first._publication, &block._publication));
            let call: unsafe extern "C" fn(usize) -> u64 =
                unsafe { std::mem::transmute(block.entry) };
            assert_eq!(unsafe { call(arena.base()) }, id);
        }
    }
    #[test]
    fn bti_rejects_nonlanding_child() {
        if std::env::var_os("TRAMES_JIT2_BTI_NEGATIVE").is_none() {
            return;
        }
        unsafe {
            libc::setrlimit(
                libc::RLIMIT_CORE,
                &libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                },
            );
        }
        let cache = Cache::default();
        let mut compiled = sample(17, false);
        compiled.translation.words[0] = 0xd503201f; // deliberately omit BTI
        let block = cache.publish_batch(vec![compiled]).unwrap();
        let call: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(block.entry) };
        unsafe {
            call();
        }
        panic!("guarded indirect entry accepted a missing BTI pad");
    }
    #[test]
    fn guarded_code_rejects_a_missing_bti_pad_when_supported() {
        if bti_protection() == 0 {
            eprintln!("host does not advertise BTI; enforcement test skipped");
            return;
        }
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "native::code_cache::tests::bti_rejects_nonlanding_child",
            ])
            .env("TRAMES_JIT2_BTI_NEGATIVE", "1")
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(libc::SIGILL));
    }
}
