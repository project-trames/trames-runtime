// SPDX-License-Identifier: GPL-3.0-or-later
//! A publisher must not turn an unrelated hardware mm into a file scanner.
use std::sync::{
    atomic::{AtomicU64, Ordering::Relaxed},
    Arc,
};
use trames_memory::{Memory, MemoryError, PageBacking, Permissions, PAGE_SIZE};
use trames_shared::ChangeSource;

struct Source {
    id: u64,
    events: Arc<ChangeSource>,
    offset: u64,
    generation: AtomicU64,
    visits: AtomicU64,
}
impl Source {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            id: trames_memory::new_backing_identity(),
            events: Default::default(),
            offset: 0,
            generation: AtomicU64::new(0),
            visits: AtomicU64::new(0),
        })
    }
    fn replace(&self) {
        self.generation.fetch_add(1, Relaxed);
        self.events.notify();
        trames_memory::backing_changed();
    }
}
impl PageBacking for Source {
    fn mapping_events(&self) -> Option<(u64, &ChangeSource)> {
        self.visits.fetch_add(1, Relaxed);
        Some((self.id, &self.events))
    }
    fn parallel_domain_offset(&self) -> Option<u64> {
        Some(self.offset)
    }
    fn parallel_commit_isolated(&self) -> bool {
        true
    }
    fn check(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn read(&self, _: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        out.fill(0);
        Ok(())
    }
    fn write(&self, _: usize, _: &[u8]) -> Result<(), MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn version(&self) -> u64 {
        self.generation.load(Relaxed)
    }
    fn writable(&self) -> bool {
        false
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
}

#[test]
fn unrelated_sources_stay_cold_and_detached_aliases_ignore_late_events() {
    let mut memory = Memory::default();
    let files: Vec<_> = (0..1024).map(|_| Source::new()).collect();
    let mut pages: Vec<Arc<dyn PageBacking>> = files.iter().map(|s| s.clone() as _).collect();
    pages.push(files[0].clone());
    memory
        .map_backed(PAGE_SIZE, pages, false, Permissions::R, false)
        .unwrap();
    let attach = |mm: &mut Memory| mm.task_memory().unwrap().mm().hardware_generation();
    let first = attach(&mut memory);
    for file in &files {
        file.visits.store(0, Relaxed);
    }
    Source::new().replace();
    assert_eq!(attach(&mut memory), first);
    assert!(files.iter().all(|file| file.visits.load(Relaxed) == 0));
    files[0].replace();
    let task = memory.task_memory().unwrap();
    assert_eq!(
        task.mm()
            .hardware_mapping_changes(first)
            .unwrap()
            .collect::<Vec<_>>(),
        [PAGE_SIZE, 1025 * PAGE_SIZE]
    );
    // Even the changed provider is never queried after registration.
    assert_eq!(files[0].visits.load(Relaxed), 0);
    assert!(files[1..].iter().all(|file| file.visits.load(Relaxed) == 0));
    drop(task);
    memory.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
    memory.unmap(1025 * PAGE_SIZE, PAGE_SIZE).unwrap();
    // Reusing the same address must not inherit an old source subscription.
    memory
        .map_backed(
            PAGE_SIZE,
            vec![files[1].clone()],
            false,
            Permissions::R,
            false,
        )
        .unwrap();
    let retired = attach(&mut memory);
    files[0].replace();
    assert_eq!(attach(&mut memory), retired);
    files[1].replace();
    assert_ne!(attach(&mut memory), retired);
}

#[test]
fn consecutive_offsets_of_one_source_do_not_acknowledge_each_other() {
    let mut m = Memory::unprojected(1 << 24);
    let first = Source::new();
    let second = Arc::new(Source {
        id: first.id,
        events: first.events.clone(),
        offset: PAGE_SIZE,
        visits: AtomicU64::new(0),
        generation: AtomicU64::new(0),
    });
    m.map_backed(
        PAGE_SIZE,
        vec![first.clone(), second],
        false,
        Permissions::R,
        false,
    )
    .unwrap();
    let mut generation = m.task_memory().unwrap().mm().hardware_generation();
    // Both changes can observe the same final metadata generation when
    // the later mutation races the first drain.
    for (start, expected) in [(0, PAGE_SIZE), (PAGE_SIZE, 2 * PAGE_SIZE)] {
        first.events.notify_range(start..start + 1);
        let task = m.task_memory().unwrap();
        assert_eq!(
            task.mm()
                .hardware_mapping_changes(generation)
                .unwrap()
                .collect::<Vec<_>>(),
            [expected]
        );
        generation = task.mm().hardware_generation();
    }
}
