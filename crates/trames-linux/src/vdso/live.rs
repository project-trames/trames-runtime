// SPDX-License-Identifier: GPL-3.0-or-later
//! One read-only guest clock page, refreshed by the original syscall worker.
use super::*;
use alloc::sync::Arc;
use core::time::Duration;
use core::{sync::atomic::AtomicU64, sync::atomic::Ordering};
use trames_memory::{PageBacking, SharedPage};
use trames_shared::sync::Mutex;
use trames_shared::time::Instant;

pub struct Clock {
    mapping: trames_shared::Mapping,
    page: Arc<SharedPage>,
    sample: Arc<dyn Fn() -> TimeBase + Send + Sync>,
    counter: fn() -> Option<(u64, u64)>,
    next_refresh: Mutex<Option<Instant>>,
    identity: u64,
}
impl Clock {
    /// Fork invalidates in-flight and cached entropy in the original shared
    /// clock domain, including a state reused by a signal handler in the child.
    pub fn invalidate_random(&self) {
        // Same fixed, aligned atomic allocation as the clock publication.
        unsafe { &*self.mapping.pointer().cast::<AtomicU64>().add(10) }
            .fetch_add(1, Ordering::Relaxed);
    }
    /// Only refresh an aging page. clock.c rejects samples
    /// older than 250 ms even if the host has slept or its clock has drifted.
    pub(crate) fn refresh_if_due(&self) {
        let Ok(mut next) = self.next_refresh.try_lock() else {
            return;
        };
        let now = Instant::now();
        if next.is_none_or(|deadline| now >= deadline) {
            *next = Some(self.publish(true, now));
        }
    }
    pub fn refresh(&self) {
        let Ok(mut next) = self.next_refresh.try_lock() else {
            return;
        };
        *next = Some(self.publish(true, Instant::now()));
    }
    /// A host Instant can slew relative to the raw counter. Switching between
    /// it and the vDSO would move time backwards even within one calibration.
    /// Use the same sequence, range and integer conversion as clock.c.
    pub(crate) fn elapsed(&self, id: u32) -> Option<Duration> {
        let field = match id {
            1 | 4 | 6 => 4,
            7 => 8,
            _ => return None,
        };
        // SAFETY: the retained, aligned page is written only by publish().
        let cell = |i| unsafe { &*self.mapping.pointer().cast::<AtomicU64>().add(i) };
        let seq = cell(0).load(Ordering::Acquire);
        if seq & 1 != 0 || (field == 8 && cell(1).load(Ordering::Relaxed) == 0) {
            return None;
        }
        let frequency = cell(2).load(Ordering::Relaxed);
        if frequency == 0 {
            return None;
        }
        let (now, hz) = (self.counter)()?;
        let ticks = now.checked_sub(cell(3).load(Ordering::Relaxed))?;
        if hz != frequency || ticks > frequency / 4 {
            return None;
        }
        let sec = cell(field).load(Ordering::Relaxed);
        let ns = cell(field + 1).load(Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::Acquire);
        if seq != cell(0).load(Ordering::Relaxed) {
            return None;
        }
        Duration::from_secs(sec).checked_add(Duration::from_nanos(
            ns + ticks.checked_mul(1_000_000_000)? / frequency,
        ))
    }
    fn publish(&self, preserve_monotonic: bool, start: Instant) -> Instant {
        let mut time = (self.sample)();
        // The initialized shared file is page aligned and permanently retained.
        // Host writes are aligned atomic words; guest AArch64 uses the matching
        // seqlock loads. No Rust references to concurrently mutable bytes exist.
        let cell = |index| unsafe { &*self.mapping.pointer().cast::<AtomicU64>().add(index) };
        let old_frequency = cell(2).load(Ordering::Relaxed);
        let old_counter = cell(3).load(Ordering::Relaxed);
        // Recalibration has a bounded sampling error. At the new counter it
        // must not publish an earlier monotonic value than the previous affine
        // clock. Explicit pause/resume notifications reset that affine clock;
        // their elapsed counter interval is intentionally not charged.
        if preserve_monotonic
            && time.frequency != 0
            && time.frequency == old_frequency
            && time.counter >= old_counter
        {
            let prior = u128::from(cell(4).load(Ordering::Relaxed)) * 1_000_000_000
                + u128::from(cell(5).load(Ordering::Relaxed))
                + u128::from(time.counter - old_counter) * 1_000_000_000
                    / u128::from(old_frequency);
            let current = u128::from(time.seconds) * 1_000_000_000 + u128::from(time.nanos);
            if current < prior {
                time.seconds = (prior / 1_000_000_000) as u64;
                time.nanos = (prior % 1_000_000_000) as u64;
            }
        }
        if (time.boot_seconds, time.boot_nanos) < (time.seconds, time.nanos) {
            time.boot_seconds = time.seconds;
            time.boot_nanos = time.nanos;
        }
        let sequence = cell(0).load(Ordering::Relaxed);
        cell(0).store(sequence.wrapping_add(1), Ordering::Relaxed);
        // Publish the odd sequence before any following data stores.
        core::sync::atomic::fence(Ordering::Release);
        cell(1).store(time.counter_includes_suspend as u64, Ordering::Relaxed);
        cell(11).store(time.getcpu_lsl as u64, Ordering::Relaxed);
        for (index, value) in [
            time.frequency,
            time.counter,
            time.seconds,
            time.nanos,
            time.realtime_seconds,
            time.realtime_nanos,
            time.boot_seconds,
            time.boot_nanos,
        ]
        .into_iter()
        .enumerate()
        {
            cell(index + 2).store(value, Ordering::Relaxed);
        }
        cell(0).store(sequence.wrapping_add(2), Ordering::Release);
        // Leave headroom for the guest expiry and retry a failed calibration
        // soon without making a burst of fallbacks re-sample on every syscall.
        start + Duration::from_millis(if time.frequency == 0 { 1 } else { 200 })
    }
}
impl trames_shared::monotonic::ClockObserver for Clock {
    fn clock_changed(&self) {
        let mut next = self.next_refresh.lock().unwrap();
        *next = Some(self.publish(false, Instant::now()));
    }
}
impl PageBacking for Clock {
    fn linear_mapping(&self) -> bool {
        true
    }
    fn fixed_storage(&self) -> bool {
        true
    }
    fn check(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        if offset > PAGE_SIZE as usize || out.len() > PAGE_SIZE as usize - offset {
            return Err(MemoryError::InvalidRange);
        }
        // Metadata snapshots may race refresh, exactly as guest seqlock reads.
        // The regular shared-page raw byte protocol bounds this to guest bytes.
        let mut copied = 0;
        while copied < out.len() {
            let at = offset + copied;
            let value = unsafe { &*self.mapping.pointer().cast::<AtomicU64>().add(at / 8) }
                .load(Ordering::Relaxed)
                .to_le_bytes();
            let count = (8 - at % 8).min(out.len() - copied);
            out[copied..copied + count].copy_from_slice(&value[at % 8..at % 8 + count]);
            copied += count;
        }
        Ok(())
    }
    fn write(&self, _: usize, _: &[u8]) -> Result<(), MemoryError> {
        Err(MemoryError::BackingIo(13))
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn sync_required(&self) -> bool {
        false
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
    fn version(&self) -> u64 {
        0
    }
    fn writable(&self) -> bool {
        false
    }
    fn private_writable(&self) -> bool {
        false
    }
    fn executable(&self) -> bool {
        false
    }
    fn expandable(&self) -> bool {
        false
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.identity, 0))
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        Some(self.page.clone())
    }
    fn parallel_versioned(&self) -> bool {
        true
    }
    fn parallel_metadata_domain(&self) -> Option<(u64, u64)> {
        // Fork aliases retain one fixed allocation. Atomic clock/entropy words
        // change live bytes without changing its mapping schema or permissions.
        Some((self.identity, 0))
    }
    fn parallel_commit_isolated(&self) -> bool {
        // Unmapping/replacing this page edits only the caller's mm. The host
        // clock writer retains its original allocation and seqlock protocol;
        // unrelated fork peers need no mapping checkpoint or snapshot rebuild.
        true
    }
}

pub fn bind(
    memory: &mut Memory,
    base: u64,
    sample: Arc<dyn Fn() -> TimeBase + Send + Sync>,
) -> Result<Option<Arc<Clock>>, MemoryError> {
    bind_with_counter(memory, base, sample, || None)
}
pub fn bind_with_counter(
    memory: &mut Memory,
    base: u64,
    sample: Arc<dyn Fn() -> TimeBase + Send + Sync>,
    counter: fn() -> Option<(u64, u64)>,
) -> Result<Option<Arc<Clock>>, MemoryError> {
    let address = base.checked_add(DATA).ok_or(MemoryError::InvalidRange)?;
    if memory.read_array::<8>(address + 96).ok() != Some(MAGIC) {
        return Ok(None);
    }
    let file =
        trames_memory::anonymous_file(Default::default()).map_err(|_| MemoryError::BackingIo(5))?;
    file.set_len(PAGE_SIZE as usize)
        .map_err(|_| MemoryError::BackingIo(5))?;
    let mapping = file
        .map(0, PAGE_SIZE as usize)
        .map_err(|_| MemoryError::BackingIo(5))?;
    // SAFETY: only this retained SharedFile owns its fixed physical geometry;
    // the host writer uses atomic metadata and the guest mapping is read-only.
    let page = unsafe { SharedPage::from_file_mapping(mapping.clone()) };
    // A nonzero entropy generation is published before any guest can run.
    unsafe { &*mapping.pointer().cast::<AtomicU64>().add(10) }.store(1, Ordering::Relaxed);
    unsafe { core::ptr::copy_nonoverlapping(MAGIC.as_ptr(), mapping.pointer().add(96), 8) };
    let clock = Arc::new(Clock {
        mapping,
        page,
        sample,
        counter,
        next_refresh: Mutex::new(None),
        identity: trames_memory::new_backing_identity(),
    });
    clock.refresh();
    memory.map_linear(
        address,
        PAGE_SIZE,
        clock.clone(),
        true,
        Permissions::R,
        true,
    )?;
    memory.identify_vdso(base);
    Ok(Some(clock))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn syscall_uses_the_published_counter_and_rejects_stale_samples() {
        let mut memory = Memory::default();
        let base = install(&mut memory).unwrap();
        let source = Arc::new(Mutex::new(TimeBase {
            counter_includes_suspend: true,
            frequency: 100,
            counter: 100,
            seconds: 3,
            nanos: 900_000_000,
            ..Default::default()
        }));
        let sample = source.clone();
        let clock = bind_with_counter(
            &mut memory,
            base,
            Arc::new(move || *sample.lock().unwrap()),
            || Some((125, 100)),
        )
        .unwrap()
        .unwrap();
        for id in [1, 4, 6, 7] {
            assert_eq!(clock.elapsed(id), Some(Duration::from_millis(4150)));
        }
        assert_eq!(clock.elapsed(0), None);
        source.lock().unwrap().counter = 99;
        clock.refresh();
        assert_eq!(clock.elapsed(1), None);
        source.lock().unwrap().counter = 126;
        clock.refresh();
        assert_eq!(clock.elapsed(1), None);
        source.lock().unwrap().frequency = 0;
        clock.refresh();
        assert_eq!(clock.elapsed(1), None);
    }

    #[test]
    fn time_syscalls_reuse_calibration_but_resume_and_expiry_resample() {
        let mut memory = Memory::default();
        let base = install(&mut memory).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let count = calls.clone();
        let clock = bind(
            &mut memory,
            base,
            Arc::new(move || TimeBase {
                frequency: 10_000_000,
                counter: count.fetch_add(1, Ordering::Relaxed),
                ..TimeBase::default()
            }),
        )
        .unwrap()
        .unwrap();
        let now = Instant::now();
        let deadline = clock.next_refresh.lock().unwrap().unwrap();
        assert!(deadline <= now + Duration::from_millis(200));
        *clock.next_refresh.lock().unwrap() = Some(now + Duration::from_secs(60));
        for _ in 0..1000 {
            clock.refresh_if_due();
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        *clock.next_refresh.lock().unwrap() = Some(now);
        clock.refresh_if_due();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        clock.refresh();
        trames_shared::monotonic::ClockObserver::clock_changed(&*clock);
        assert_eq!(calls.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn normal_refresh_cannot_rewind_monotonic_but_pause_observer_can_rebase() {
        let mut memory = Memory::default();
        let base = install(&mut memory).unwrap();
        let source = Arc::new(Mutex::new(TimeBase {
            frequency: 10_000_000,
            counter: 100,
            seconds: 5,
            ..TimeBase::default()
        }));
        let samples = source.clone();
        let clock = bind(
            &mut memory,
            base,
            Arc::new(move || *samples.lock().unwrap()),
        )
        .unwrap()
        .unwrap();
        {
            let mut sample = source.lock().unwrap();
            sample.counter = 200;
            sample.seconds = 4;
        }
        clock.refresh();
        assert_eq!(
            memory.read_array::<8>(base + DATA + 32).unwrap(),
            5u64.to_le_bytes()
        );
        assert_eq!(
            memory.read_array::<8>(base + DATA + 40).unwrap(),
            10_000u64.to_le_bytes()
        );
        {
            let mut sample = source.lock().unwrap();
            sample.counter = 300;
            sample.seconds = 2;
        }
        trames_shared::monotonic::ClockObserver::clock_changed(&*clock);
        assert_eq!(
            memory.read_array::<8>(base + DATA + 32).unwrap(),
            2u64.to_le_bytes()
        );
        assert_eq!(
            memory.read_array::<8>(base + DATA + 40).unwrap(),
            0u64.to_le_bytes()
        );
    }
    #[test]
    fn forked_clock_aliases_keep_independent_mapping_commit_scopes() {
        use trames_memory::{parallel::Registry, CpuMemory};
        let mut parent = Memory::default();
        let base = install(&mut parent).unwrap();
        let wall = Arc::new(AtomicU64::new(17));
        let source = wall.clone();
        let clock = bind(
            &mut parent,
            base,
            Arc::new(move || TimeBase {
                realtime_seconds: source.load(Ordering::Relaxed),
                ..TimeBase::default()
            }),
        )
        .unwrap()
        .unwrap();
        let mut child = parent.clone();
        let mut registry = Registry::default();
        let parent_view = parent.parallel_view(&mut registry).unwrap();
        let child_view = child.parallel_view(&mut registry).unwrap();
        assert!(
            parent_view.commit_domains().is_empty(),
            "a fixed read-only clock must not couple fork peers' VM operations"
        );
        assert!(child_view.commit_domains().is_empty());
        wall.store(29, Ordering::Relaxed);
        clock.refresh();
        for view in [&parent_view, &child_view] {
            assert_eq!(
                view.read_array::<8>(base + DATA + 48),
                Ok(29u64.to_le_bytes())
            );
            assert!(view
                .check(base + DATA, 1, trames_memory::Access::Write)
                .is_err());
        }
        drop(parent_view);
        parent.publish_joined().unwrap();
        parent.unmap(base + DATA, PAGE_SIZE).unwrap();
        parent.map(base + DATA, PAGE_SIZE, Permissions::RW).unwrap();
        parent.write(base + DATA, &[0xa7; 64]).unwrap();
        wall.store(31, Ordering::Relaxed);
        clock.refresh();
        assert_eq!(
            child_view.read_array::<8>(base + DATA + 48),
            Ok(31u64.to_le_bytes())
        );
        assert_eq!(parent.read_array::<64>(base + DATA), Ok([0xa7; 64]));
    }
    #[test]
    fn fork_aliases_observe_refresh_without_writable_guest_pages_or_rebinding() {
        let mut memory = Memory::default();
        let base = install(&mut memory).unwrap();
        let wall = Arc::new(AtomicU64::new(17));
        let source = wall.clone();
        let clock = bind(
            &mut memory,
            base,
            Arc::new(move || TimeBase {
                counter_includes_suspend: true,
                frequency: 24_000_000,
                realtime_seconds: source.load(Ordering::Relaxed),
                ..TimeBase::default()
            }),
        )
        .unwrap()
        .unwrap();
        let fork = memory.clone();
        clock.invalidate_random();
        for mm in [&memory, &fork] {
            assert_eq!(
                mm.read_array::<8>(base + DATA + 80).unwrap(),
                2u64.to_le_bytes()
            );
        }
        wall.store(29, Ordering::Relaxed);
        clock.refresh();
        for mm in [&memory, &fork] {
            assert_eq!(
                mm.read_array::<8>(base + DATA + 48).unwrap(),
                29u64.to_le_bytes()
            );
            assert!(mm
                .check(base + DATA, 1, trames_memory::Access::Write)
                .is_err());
        }
        memory.unmap(base, 2 * PAGE_SIZE).unwrap();
        memory.map(base, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(base + DATA, &[0xa7; 64]).unwrap();
        wall.store(31, Ordering::Relaxed);
        clock.refresh();
        assert_eq!(memory.read_array::<64>(base + DATA).unwrap(), [0xa7; 64]);
        assert_eq!(
            fork.read_array::<8>(base + DATA + 48).unwrap(),
            31u64.to_le_bytes()
        );
    }
}
