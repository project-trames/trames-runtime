// SPDX-License-Identifier: GPL-3.0-or-later
//! Lazy, immutable decoded pages, published only on a second host worker.
use super::*;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicU16, Ordering},
    sync::{Arc, Mutex, OnceLock, Weak},
    thread::ThreadId,
};
const SHARE_WORDS: u16 = (PAGE_WORDS / 2) as u16;
#[cfg(feature = "cache-stats")]
mod stats {
    use std::cell::Cell;
    struct Counters([Cell<u64>; 4]);
    impl Drop for Counters {
        fn drop(&mut self) {
            eprintln!(
                "interpreter-shared-code registrations={} foreign={} publications={} adoptions={}",
                self.0[0].get(),
                self.0[1].get(),
                self.0[2].get(),
                self.0[3].get()
            );
        }
    }
    thread_local! { static COUNTERS: Counters = Counters(std::array::from_fn(|_| Cell::new(0))); }
    pub(super) fn note(slot: usize) {
        COUNTERS.with(|c| c.0[slot].set(c.0[slot].get() + 1));
    }
}
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Key {
    physical: (u64, u64, u64),
    options: u8,
}
#[derive(Debug)]
pub(super) struct Ticket {
    key: Key,
    owner: ThreadId,
    reached: AtomicU16,
    pub(super) rows: OnceLock<Arc<DecodedRows>>,
}
impl Ticket {
    fn note_reached(&self, words: u16) {
        if words > self.reached.load(Ordering::Relaxed) {
            // Performance hint only: a racing smaller store can merely delay
            // publication. No RMW or byte-access ordering is needed here.
            self.reached.store(words, Ordering::Relaxed);
        }
    }
}

fn ticket(key: Key) -> Arc<Ticket> {
    static DIRECTORY: OnceLock<Mutex<HashMap<Key, Weak<Ticket>>>> = OnceLock::new();
    let mut directory = DIRECTORY.get_or_init(Default::default).lock().unwrap();
    if let Some(ticket) = directory.get(&key).and_then(Weak::upgrade) {
        return ticket;
    }
    // Weak membership only: it retains neither code bytes nor sleeping VMs.
    if directory.len() >= SLOTS * 4 {
        directory.retain(|_, value| value.strong_count() != 0);
        if directory.len() >= SLOTS * 4 {
            if let Some(key) = directory.keys().next().copied() {
                directory.remove(&key);
            }
        }
    }
    let ticket = Arc::new(Ticket {
        key,
        owner: std::thread::current().id(),
        reached: AtomicU16::new(0),
        rows: OnceLock::new(),
    });
    directory.insert(key, Arc::downgrade(&ticket));
    ticket
}
impl CodePage {
    pub(super) fn request_sharing(
        &mut self,
        memory: &impl CpuMemory,
        stats: &mut super::super::DecodeStats,
        decoded: bool,
    ) {
        if self.sharing_disabled || matches!(self.rows, CodeRows::Shared(_)) {
            return;
        }
        // An already registered local worker needs no physical lookup/lock.
        if let Some(ticket) = &self.sharing {
            if decoded {
                ticket.note_reached(self.decoded_words);
            }
            if ticket.rows.get().is_some() || ticket.owner == std::thread::current().id() {
                return;
            }
            if ticket.reached.load(Ordering::Relaxed) < SHARE_WORDS {
                return;
            }
        }
        let Some(physical) = memory.instruction_sharing_identity(self.base) else {
            self.sharing_disabled |= decoded;
            return;
        };
        let key = Key {
            physical,
            options: self.fast_memory as u8
                | ((self.extensions as u8) << 1)
                | ((self.fusion as u8) << 2),
        };
        if self.sharing.as_ref().is_none_or(|value| value.key != key) {
            self.sharing = Some(ticket(key));
            #[cfg(feature = "cache-stats")]
            {
                stats::note(0);
                if self.sharing.as_ref().unwrap().owner != std::thread::current().id() {
                    stats::note(1);
                }
            }
        }
        let ticket = self.sharing.as_ref().unwrap();
        ticket.note_reached(self.decoded_words);
        if ticket.reached.load(Ordering::Relaxed) < SHARE_WORDS
            || ticket.owner == std::thread::current().id()
            || ticket.rows.get().is_some()
        {
            return;
        }
        // Build outside directory custody. Contending cold builders may race;
        // OnceLock publishes one immutable winner, without a CPU service thread.
        let mut words = [0; PAGE_WORDS];
        if memory.fetch_instruction_words(self.base, &mut words).ok() != Some(PAGE_WORDS)
            || memory.instruction_sharing_identity(self.base) != Some(physical)
        {
            return;
        }
        let mut page = CodePage {
            base: self.base,
            identity: self.identity,
            checked: self.checked,
            generation: 1,
            decoded_words: 0,
            fast_memory: self.fast_memory,
            extensions: self.extensions,
            fusion: self.fusion,
            rows: CodeRows::Local(DecodedRows::empty(1)),
            sharing: None,
            sharing_disabled: false,
        };
        let mut previous = None;
        for (slot, word) in words.into_iter().enumerate() {
            let instruction = if self.extensions {
                extensions::decode(word)
            } else {
                Instruction::decode(word)
            };
            let instruction = if self.fast_memory {
                instruction
            } else {
                instruction.checked_memory()
            };
            page.install_word(slot, word, instruction, previous);
            previous = Some(instruction);
        }
        stats.instructions += PAGE_WORDS as u64;
        let CodeRows::Local(rows) = page.rows else {
            unreachable!()
        };
        let published = ticket.rows.set(Arc::new(rows)).is_ok();
        #[cfg(feature = "cache-stats")]
        if published {
            stats::note(2);
        }
        let _ = published;
    }
    // Only at a page/trace boundary; no pointer into local rows can remain live.
    pub(super) fn adopt_shared(&mut self) -> bool {
        if matches!(self.rows, CodeRows::Shared(_)) {
            return false;
        }
        let Some(rows) = self.sharing.as_ref().and_then(|ticket| ticket.rows.get()) else {
            return false;
        };
        self.rows = CodeRows::Shared(rows.clone());
        self.generation = 1;
        self.decoded_words = PAGE_WORDS as u16;
        #[cfg(feature = "cache-stats")]
        stats::note(3);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use trames_engine::Cpu as _;
    use trames_memory::{Memory, MemoryError, PageBacking, Permissions, SharedPage};
    struct Source {
        bytes: Arc<SharedPage>,
        key: u64,
    }
    impl PageBacking for Source {
        fn check(&self, _: u64) -> Result<(), MemoryError> {
            Ok(())
        }
        fn read(&self, at: usize, out: &mut [u8]) -> Result<(), MemoryError> {
            self.bytes.copy_read(at, out);
            Ok(())
        }
        fn write(&self, at: usize, bytes: &[u8]) -> Result<(), MemoryError> {
            self.bytes.copy_write(at, bytes);
            Ok(())
        }
        fn sync(&self) -> Result<(), MemoryError> {
            Ok(())
        }
        fn version(&self) -> u64 {
            0
        }
        fn writable(&self) -> bool {
            true
        }
        fn shared_page(&self) -> Option<Arc<SharedPage>> {
            Some(self.bytes.clone())
        }
        fn cpu_borrow_safe(&self) -> bool {
            true
        }
        fn parallel_key(&self) -> Option<(u64, u64)> {
            Some((self.key, 0))
        }
        fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
            Err(MemoryError::InvalidRange)
        }
    }
    fn code() -> Arc<Source> {
        let mut bytes = [0; PAGE_SIZE as usize];
        // Reach half a page before ADRP/ADD/BR/SVC. Relative operands must
        // still use each worker's actual VA after zero-copy publication.
        for n in 0..SHARE_WORDS as usize {
            bytes[n * 4..n * 4 + 4].copy_from_slice(&0xd503201fu32.to_le_bytes());
        }
        for (n, word) in [0x90000000u32, 0x91203000, 0xd61f0000, 0xd4000001]
            .into_iter()
            .enumerate()
        {
            let at = (SHARE_WORDS as usize + n) * 4;
            bytes[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        Arc::new(Source {
            bytes: Arc::new(SharedPage::new(bytes)),
            key: trames_memory::new_backing_identity(),
        })
    }
    fn mapped(source: Arc<Source>, base: u64) -> Memory {
        let mut memory = Memory::default();
        memory
            .map_backed(base, vec![source], true, Permissions::RX, false)
            .unwrap();
        memory
    }
    fn execute(view: &mut trames_memory::parallel::View, engine: &mut crate::Engine, base: u64) {
        let mut cpu = Cpu::new(base, 0);
        assert!(matches!(
            cpu.run_scheduled(engine, view, 4096, false),
            SliceOutcome::Syscall { instructions: 516 }
        ));
        assert_eq!(cpu.x(0), base + 2060);
        assert_eq!(cpu.pc, base + 2064);
    }
    fn rows(engine: &crate::Engine) -> Arc<DecodedRows> {
        engine
            .decoded
            .slots
            .iter()
            .flatten()
            .find_map(|page| match &page.rows {
                CodeRows::Shared(rows) => Some(rows.clone()),
                _ => None,
            })
            .expect("foreign workers adopted shared rows")
    }
    #[test]
    fn second_host_worker_publishes_zero_copy_rows_across_virtual_addresses_and_mms() {
        let source = code();
        let mut m1 = mapped(source.clone(), 0x1000);
        let mut m2 = mapped(source.clone(), 0x5000);
        let mut a = m1.parallel_view(&mut Default::default()).unwrap();
        let mut b = m2.parallel_view(&mut Default::default()).unwrap();
        let barrier = Barrier::new(2);
        let (tx, rx) = std::sync::mpsc::channel();
        let (mut first, second) = std::thread::scope(|scope| {
            let barrier = &barrier;
            let one = scope.spawn(|| {
                let mut engine = crate::Engine::default();
                execute(&mut a, &mut engine, 0x1000);
                assert!(engine
                    .decoded
                    .slots
                    .iter()
                    .flatten()
                    .all(|p| matches!(p.rows, CodeRows::Local(_))));
                tx.send(()).unwrap();
                barrier.wait();
                execute(&mut a, &mut engine, 0x1000);
                engine
            });
            let two = scope.spawn(move || {
                rx.recv().unwrap();
                let mut engine = crate::Engine::default();
                execute(&mut b, &mut engine, 0x5000);
                let rows = rows(&engine);
                barrier.wait();
                (engine, rows)
            });
            (one.join().unwrap(), two.join().unwrap())
        });
        assert!(Arc::ptr_eq(&rows(&first), &second.1));
        assert!(Arc::ptr_eq(&rows(&second.0), &second.1));
        drop(a);
        // The original mapping/code epoch must detach previously shared rows.
        m1.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        source.bytes.copy_write(2060, &0xd4000021u32.to_le_bytes());
        m1.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut a = m1.parallel_view(&mut Default::default()).unwrap();
        execute(&mut a, &mut first, 0x1000);
        let page = first
            .decoded
            .slots
            .iter()
            .flatten()
            .find(|p| p.base == 0x1000)
            .unwrap();
        assert_eq!(page.words[515], 0xd4000021);
        assert!(matches!(page.rows, CodeRows::Local(_)));
        drop(a);
        m1.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        let mut a = m1.parallel_view(&mut Default::default()).unwrap();
        let mut cpu = Cpu::new(0x1000, 0);
        assert!(matches!(
            cpu.run_scheduled(&mut first, &mut a, 4096, false),
            SliceOutcome::Fault { .. }
        ));
    }
    #[test]
    fn writable_epoch_cannot_reuse_a_readonly_publication_after_code_changes() {
        let base = 0x1000;
        let mut memory = Memory::default();
        memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        let mut image = [0; PAGE_SIZE as usize];
        code().bytes.copy_read(0, &mut image);
        memory.write(base, &image).unwrap();
        memory.protect(base, PAGE_SIZE, Permissions::RX).unwrap();
        let mut registry = Default::default();
        let mut a = memory.parallel_view(&mut registry).unwrap();
        let mut b = a.clone();
        let mut first = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut engine = crate::Engine::default();
                    execute(&mut a, &mut engine, base);
                    engine
                })
                .join()
                .unwrap()
        });
        let second = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut engine = crate::Engine::default();
                    execute(&mut b, &mut engine, base);
                    rows(&engine);
                    engine
                })
                .join()
                .unwrap()
        });
        let physical = a.instruction_sharing_identity(base).unwrap();
        drop(a);
        drop(b);
        memory.commit_parallel().unwrap();
        memory.protect(base, PAGE_SIZE, Permissions::RW).unwrap();
        let mut writer = memory.parallel_view(&mut registry).unwrap();
        writer
            .write_array(base + 3072, 0xd4000001u32.to_le_bytes())
            .unwrap();
        drop(writer);
        memory.commit_parallel().unwrap();
        memory.protect(base, PAGE_SIZE, Permissions::RX).unwrap();
        let mut reader = memory.parallel_view(&mut registry).unwrap();
        assert_ne!(reader.instruction_sharing_identity(base), Some(physical));
        let mut cpu = Cpu::new(base + 3072, 0);
        assert!(matches!(
            cpu.run_scheduled(&mut first, &mut reader, 4096, false),
            SliceOutcome::Syscall { instructions: 1 }
        ));
        drop(second);
    }
    #[test]
    fn physical_revisions_and_decode_options_use_distinct_publications() {
        let physical = (trames_memory::new_backing_identity(), 0, 0);
        let original = ticket(Key {
            physical,
            options: 0,
        });
        for options in 1..8 {
            assert!(!Arc::ptr_eq(&original, &ticket(Key { physical, options })));
        }
        assert!(!Arc::ptr_eq(
            &original,
            &ticket(Key {
                physical: (physical.0, 0, 1),
                options: 0
            })
        ));
        assert!(Arc::ptr_eq(&original, &ticket(original.key)));
    }
    #[test]
    fn multiple_engines_on_one_host_thread_keep_private_lazy_rows() {
        let source = code();
        let mut m = mapped(source, 0x1000);
        let mut a = m.parallel_view(&mut Default::default()).unwrap();
        let mut b = a.clone();
        let mut first = crate::Engine::default();
        let mut second = crate::Engine::default();
        execute(&mut a, &mut first, 0x1000);
        execute(&mut b, &mut second, 0x1000);
        for engine in [&first, &second] {
            assert!(engine
                .decoded
                .slots
                .iter()
                .flatten()
                .all(|p| matches!(p.rows, CodeRows::Local(_))));
        }
    }
    #[test]
    fn a_second_thread_on_a_cold_page_keeps_lazy_decoding() {
        let source = code();
        source.bytes.copy_write(0, &0xd4000001u32.to_le_bytes());
        let mut m1 = mapped(source.clone(), 0x1000);
        let mut m2 = mapped(source, 0x5000);
        let mut a = m1.parallel_view(&mut Default::default()).unwrap();
        let mut b = m2.parallel_view(&mut Default::default()).unwrap();
        let barrier = Barrier::new(2);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let one = scope.spawn(|| {
                let mut engine = crate::Engine::default();
                let mut cpu = Cpu::new(0x1000, 0);
                assert!(matches!(
                    cpu.run_scheduled(&mut engine, &mut a, 4096, false),
                    SliceOutcome::Syscall { instructions: 1 }
                ));
                tx.send(()).unwrap();
                barrier.wait();
                assert!(engine
                    .decoded
                    .slots
                    .iter()
                    .flatten()
                    .all(|p| matches!(p.rows, CodeRows::Local(_))));
                assert!(engine.decoded.stats.instructions < SHARE_WORDS as u64);
            });
            let barrier = &barrier;
            let two = scope.spawn(move || {
                rx.recv().unwrap();
                let mut engine = crate::Engine::default();
                let mut cpu = Cpu::new(0x5000, 0);
                assert!(matches!(
                    cpu.run_scheduled(&mut engine, &mut b, 4096, false),
                    SliceOutcome::Syscall { instructions: 1 }
                ));
                assert!(engine
                    .decoded
                    .slots
                    .iter()
                    .flatten()
                    .all(|p| matches!(p.rows, CodeRows::Local(_))));
                assert!(engine.decoded.stats.instructions < SHARE_WORDS as u64);
                barrier.wait();
            });
            one.join().unwrap();
            two.join().unwrap();
        });
    }
    #[test]
    fn cold_shared_adoption_settles_old_trace_pointers_and_exact_or_cooperative_credit() {
        for (budget, cooperative) in [
            (1, true),
            (1023, false),
            (1024, false),
            (1025, false),
            (4096, false),
        ] {
            let mut memory = Memory::default();
            memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            for slot in 0..PAGE_WORDS {
                memory
                    .write_array(
                        0x1000 + slot as u64 * 4,
                        if slot == 1023 {
                            0xd4000001u32
                        } else {
                            0xd503201fu32
                        }
                        .to_le_bytes(),
                    )
                    .unwrap();
            }
            memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            let mut view = memory.parallel_view(&mut Default::default()).unwrap();
            let mut cache = Cache::default();
            cache.slots.resize_with(SLOTS, || None);
            cache.recent.resize(SETS, 0);
            let (page, stats) = cache.page(&view, 0x1000, false, true, true).unwrap();
            page.generation = 7;
            page.instructions[PAGE_WORDS] = CompactInst::sentinel(7);
            page.decode_slot(&view, 0, 0x1000, stats).unwrap();
            let mut published = DecodedRows::empty(1);
            for slot in 0..PAGE_WORDS {
                let word = if slot == 1023 { 0xd4000001 } else { 0xd503201f };
                published.words[slot] = word;
                published.instructions[slot] = CompactInst::pack(Instruction::decode(word), 1);
            }
            assert!(page
                .sharing
                .as_ref()
                .unwrap()
                .rows
                .set(Arc::new(published))
                .is_ok());
            let page = std::ptr::from_mut(page);
            let mut cpu = Cpu::new(0x1000, 0);
            let result = dispatch::run(
                &mut cpu,
                &mut view,
                page,
                &mut cache,
                (budget, 0),
                None,
                cooperative,
            );
            match result {
                dispatch::TailExit::Stop(SliceOutcome::Yield { instructions })
                    if budget == 1023 =>
                {
                    assert_eq!(instructions, 1023);
                    assert_eq!(cpu.pc, 0x1ffc);
                }
                dispatch::TailExit::Stop(SliceOutcome::Syscall { instructions }) => {
                    assert_eq!(instructions, 1024);
                    assert_eq!(cpu.pc, 0x2000);
                }
                _ => panic!("unexpected shared credit outcome"),
            }
        }
    }
    #[test]
    fn page_prefetch_decoder_is_total_for_unreached_literal_words() {
        let mut word = 0x12345678u32;
        for _ in 0..262144 {
            word ^= word << 13;
            word ^= word >> 17;
            word ^= word << 5;
            let instruction = extensions::decode(word);
            let row = CompactInst::pack(instruction, 1);
            let _ = row.expand_cold(word);
        }
    }
}
