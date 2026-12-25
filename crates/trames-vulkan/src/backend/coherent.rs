// SPDX-License-Identifier: GPL-3.0-or-later
//! HOST_COHERENT shadow mappings at the exposed Vulkan host synchronization
//! boundaries. Pixel presentation remains an independent no-readback path.
use super::*;
#[cfg(test)]
mod bench;
use trames_memory::PAGE_SIZE;
pub(super) mod words;
use words::{download, download_changes, upload};

/// Validated native resource binding, in VkDeviceMemory coordinates. Opaque
/// allocation IDs never reuse a freed allocation's identity in this context.
#[derive(Clone, Copy, Debug)]
pub(super) struct Binding {
    pub memory: u64,
    pub offset: u64,
    pub size: u64,
}
/// Conservative resource intervals, coalesced per allocation. This is only
/// metadata: it owns no guest pointers, native allocations or execution locks.
type Ranges = Vec<(u64, Vec<(u64, u64)>)>;
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Scope(Option<Arc<Ranges>>);
static EMPTY_SCOPE: Ranges = Vec::new();
// Recording-end construction owns the local Vec exclusively: no per-binding
// Arc::make_mut, staging Binding vector or sorted-array copy is needed.
#[derive(Default)]
pub(super) struct Builder(Ranges);
impl Builder {
    pub(super) fn binding(&mut self, binding: Binding) {
        Scope::insert_into(
            &mut self.0,
            binding.memory,
            binding.offset,
            binding.offset + binding.size,
        );
    }
    pub(super) fn finish(self) -> Scope {
        if self.0.is_empty() {
            Scope::default()
        } else {
            Scope(Some(Arc::new(self.0)))
        }
    }
}
impl Scope {
    pub(super) fn map(&self) -> &Ranges {
        self.0.as_deref().unwrap_or(&EMPTY_SCOPE)
    }
    fn map_mut(&mut self) -> &mut Ranges {
        Arc::make_mut(self.0.get_or_insert_with(|| Arc::new(Vec::new())))
    }
    pub(super) fn binding(&mut self, binding: Binding) {
        self.insert(
            binding.memory,
            binding.offset,
            binding.offset + binding.size,
        );
    }

    pub(super) fn resources(objects: &[Arc<Object>]) -> Self {
        let mut scope = Self::default();
        for object in objects {
            if let Some(binding) = object.memory_binding.get() {
                scope.insert(
                    binding.memory,
                    binding.offset,
                    binding.offset + binding.size,
                );
            }
        }
        scope
    }
    pub(super) fn writable_resources(objects: &[Arc<Object>]) -> Self {
        let mut scope = Self::default();
        for object in objects {
            if let Some(binding) = object.memory_binding.get() {
                if summary::object_gpu_writable(object) {
                    scope.insert(
                        binding.memory,
                        binding.offset,
                        binding.offset + binding.size,
                    );
                }
            }
        }
        scope
    }
    fn ranges(&self, memory: u64) -> Option<&[(u64, u64)]> {
        let map = self.map();
        let index = map.binary_search_by_key(&memory, |&(key, _)| key).ok()?;
        Some(&map[index].1)
    }
    fn insert_into(map: &mut Ranges, memory: u64, mut start: u64, mut end: u64) {
        if start >= end {
            return;
        }
        let index = if map.last().is_some_and(|&(key, _)| key == memory) {
            map.len() - 1
        } else {
            match map.binary_search_by_key(&memory, |&(key, _)| key) {
                Ok(index) => index,
                Err(index) => {
                    map.insert(index, (memory, Vec::new()));
                    index
                }
            }
        };
        let ranges = &mut map[index].1;
        if let Some(last) = ranges.last_mut() {
            if start >= last.0 {
                if start <= last.1 {
                    last.1 = last.1.max(end);
                } else {
                    ranges.push((start, end));
                }
                return;
            }
        }
        let first = ranges.partition_point(|&(_, hi)| hi < start);
        let mut last = first;
        while last < ranges.len() && ranges[last].0 <= end {
            start = start.min(ranges[last].0);
            end = end.max(ranges[last].1);
            last += 1;
        }
        ranges.splice(first..last, [(start, end)]);
    }
    fn insert(&mut self, memory: u64, start: u64, end: u64) {
        if start < end {
            Self::insert_into(self.map_mut(), memory, start, end);
        }
    }
    pub(super) fn extend(&mut self, other: &Self) {
        if other.0.is_none() {
            return;
        }
        if self.map().is_empty() {
            self.0 = other.0.clone();
            return;
        }
        if self
            .0
            .as_ref()
            .zip(other.0.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
        {
            return;
        }
        for &(memory, ref ranges) in other.map() {
            for &(start, end) in ranges {
                self.insert(memory, start, end);
            }
        }
    }
    pub(super) fn remove(&mut self, memory: u64) {
        if let Some(map) = &mut self.0 {
            let map = Arc::make_mut(map);
            if let Ok(index) = map.binary_search_by_key(&memory, |&(key, _)| key) {
                map.remove(index);
            }
            if map.is_empty() {
                self.0 = None;
            }
        }
    }
    #[cfg(test)]
    pub(super) fn contains(&self, memory: u64) -> bool {
        self.ranges(memory).is_some()
    }
    fn downloaded(&mut self, success: bool, pending: &Self) {
        if !success {
            return;
        }
        if self.0.is_none() {
            return;
        }
        self.map_mut().retain_mut(|(memory, ranges)| {
            let Some(producers) = pending.ranges(*memory) else {
                return false;
            };
            let (mut i, mut j) = (0, 0);
            let mut kept = Vec::new();
            while i < ranges.len() && j < producers.len() {
                let (lo, hi) = ranges[i];
                let (other_lo, other_hi) = producers[j];
                let start = lo.max(other_lo);
                let end = hi.min(other_hi);
                if start < end {
                    kept.push((start, end));
                }
                if hi <= other_hi {
                    i += 1;
                } else {
                    j += 1;
                }
            }
            *ranges = kept;
            !ranges.is_empty()
        });
        if self.map().is_empty() {
            self.0 = None;
        }
    }
}

pub(super) struct CoherentBytes {
    bytes: Vec<u8>,
    // Present only for a supervisor-owned CPU view. The monitor releases
    // its pin with the mapping, independently of the Guest's mm references.
    pin: Option<trames_memory::SharedMapping>,
    budget: crate::Budget,
    words: bool,
    page_skip: bool,
    page_tokens: Vec<Option<(u64, u64, u64)>>,
    token_bytes: u64,
}
impl CoherentBytes {
    pub(super) fn new(size: usize, budget: crate::Budget) -> Result<Self> {
        if !budget.reserve(size as u64) {
            return Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY.into());
        }
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(size).is_err() {
            budget.release(size as u64);
            return Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY.into());
        }
        bytes.resize(size, 0);
        let words = crate::acceleration::enabled();
        let page_skip = crate::acceleration::enabled();
        Ok(Self {
            bytes,
            pin: None,
            budget,
            words,
            page_skip,
            page_tokens: Vec::new(),
            token_bytes: 0,
        })
    }
    pub(super) fn pinned(&self) -> bool {
        self.pin.is_some()
    }
    /// # Safety
    /// The driver mapping at native covers the entire baseline and is
    /// disjoint from the freshly allocated supervisor pages.
    pub(super) unsafe fn initialize_staged(
        &mut self,
        m: &mut impl CpuMemory,
        ram: Option<&dyn crate::transport::GuestRam>,
        a: &[u64; 16],
        native: *const u8,
    ) -> Result<TransferMetrics> {
        let len = self.bytes.len();
        // SAFETY: the native allocation covers the entire mapped subrange.
        unsafe { words::read_native_chunk(native, &mut self.bytes) };
        self.pin = ram.and_then(|ram| {
            if a[8] == 0 || a[5] != 0 {
                return None;
            }
            let (_, span) = crate::transport::map_span(a[2], len as u64, a[4])?;
            let size =
                (span as usize).checked_next_multiple_of(trames_memory::host_mapping_granule())?;
            let pin = ram.pin_buffer(a[8], a[9], size)?;
            (pin.writable() && pin.allocation_offset() == 0 && pin.allocation_len() == size)
                .then_some(pin)
        });
        let mut t = TransferMetrics {
            download_bytes: len as u64,
            ..Default::default()
        };
        if let Some(pin) = &self.pin {
            // SAFETY: the supervisor's fresh pages cover the padding and
            // mapped span. They are installed in the mm only after return.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.bytes.as_ptr(),
                    pin.pointer().add((a[4] % PAGE_SIZE) as usize),
                    len,
                );
            }
            t.direct_bytes = len as u64;
        } else {
            // This full overwrite needs neither a previous CPU snapshot
            // nor a page-by-page reconstruction of the wire reply.
            m.write(a[4], &self.bytes)?;
            t.buffered_bytes = len as u64;
        }
        Ok(t)
    }
    pub(super) fn initialize(&mut self, m: &mut impl CpuMemory, guest: u64) -> Result<()> {
        if self.page_skip && self.page_tokens.is_empty() {
            let count = (guest as usize % PAGE_SIZE as usize + self.bytes.len())
                .div_ceil(PAGE_SIZE as usize);
            let charge = (count * std::mem::size_of::<Option<(u64, u64, u64)>>()) as u64;
            // Optional observation cache never adds an allocation failure to
            // the original mapping operation. No shared-writer counters added.
            if self.budget.reserve(charge) {
                if self.page_tokens.try_reserve_exact(count).is_ok() {
                    self.page_tokens.resize(count, None);
                    self.token_bytes = charge;
                } else {
                    self.budget.release(charge);
                }
            }
        }
        let mut at = 0;
        while at < self.bytes.len() {
            let address = guest + at as u64;
            let n = (self.bytes.len() - at).min((PAGE_SIZE - address % PAGE_SIZE) as usize);
            let index = ((address & !(PAGE_SIZE - 1)) - (guest & !(PAGE_SIZE - 1))) as usize
                / PAGE_SIZE as usize;
            let before = if self.page_tokens.is_empty() {
                None
            } else {
                m.data_page_identity(address)
            };
            m.read(address, &mut self.bytes[at..at + n])?;
            if let Some(slot) = self.page_tokens.get_mut(index) {
                *slot = if before == m.data_page_identity(address) {
                    before
                } else {
                    None
                };
            }
            at += n;
        }
        Ok(())
    }
}
impl Drop for CoherentBytes {
    fn drop(&mut self) {
        self.budget
            .release(self.bytes.len() as u64 + self.token_bytes);
    }
}

// SAFETY for both helpers: native spans the retained mapped VkDeviceMemory
// range, disjoint from guest/baseline storage. Volatile raw accesses do not form
// Rust references to storage the GPU may change. Existing guest region guards
// cover CPU aliases. The guest supplies Vulkan execution dependencies; racing
// writes to the same byte may resolve either way, as on actual coherent memory.
unsafe fn upload_bytes(guest: &[u8], baseline: &mut [u8], native: *mut u8) -> usize {
    let mut changed = 0;
    for (i, (value, previous)) in guest.iter().zip(baseline).enumerate() {
        if value != previous {
            unsafe { native.add(i).write_volatile(*value) };
            *previous = *value;
            changed += 1;
        }
    }
    changed
}
unsafe fn download_bytes(guest: &mut [u8], baseline: &mut [u8], native: *const u8) -> usize {
    let mut changed = 0;
    for (i, (value, previous)) in guest.iter_mut().zip(baseline).enumerate() {
        if value == previous {
            let next = unsafe { native.add(i).read_volatile() };
            if next != *value {
                *value = next;
                changed += 1;
            }
            *previous = next;
        }
        // A host write since the last synchronization remains host-owned. In
        // particular, output readback cannot overwrite a different input range.
    }
    changed
}
// Commit only GPU-changed runs. Copying the complete staged page back would
// overwrite CPU-owned input bytes that may change independently of GPU output.
fn download_changes_bytes(
    guest: &mut [u8],
    baseline: &mut [u8],
    native: *const u8,
    mut write: impl FnMut(usize, &[u8]) -> std::result::Result<(), MemoryError>,
) -> Result<usize> {
    let mut previous = [0; trames_memory::PAGE_SIZE as usize];
    previous[..baseline.len()].copy_from_slice(baseline);
    // SAFETY: caller retains the mapped native range. Guest/baseline are owned
    // staging buffers; the existing volatile GPU-byte rules remain unchanged.
    let count = unsafe { download_bytes(guest, baseline, native) };
    let mut at = 0;
    while at < baseline.len() {
        if baseline[at] == previous[at] {
            at += 1;
            continue;
        }
        let begin = at;
        while at < baseline.len() && baseline[at] != previous[at] {
            at += 1;
        }
        if let Err(error) = write(begin, &guest[begin..at]) {
            // Earlier runs committed. Keep every remaining baseline byte old
            // so a failed guest write cannot silently suppress the next retry.
            let len = baseline.len();
            baseline[begin..].copy_from_slice(&previous[begin..len]);
            return Err(error.into());
        }
    }
    Ok(count)
}
fn synchronize_chunk(
    m: &mut impl CpuMemory,
    guest: u64,
    baseline: &mut [u8],
    native: *mut u8,
    up: bool,
    words: bool,
) -> Result<(usize, bool)> {
    // Ordinary CPU copies already use the shared raw-region access model on
    // hardware. Borrowing a guest &[u8]/&mut [u8] instead revokes stage-two
    // access for each 4 KiB fragment (possibly a much larger retained extent).
    // A bounded owned buffer avoids those revocations without a new permission,
    // aliasing or synchronization policy. Whole-map preflight remains above.
    let mut bytes = [0; trames_memory::PAGE_SIZE as usize];
    let bytes = &mut bytes[..baseline.len()];
    if let Err(error) = m.read(guest, bytes) {
        if up {
            return Err(error.into());
        }
        // The old write-chunk contract can read/modify a write-only mapping.
        // Retain that original checked path rather than adding read permission.
        return Ok(m.cpu_write_chunk(guest, baseline.len(), |bytes| unsafe {
            if words {
                download(bytes, baseline, native)
            } else {
                download_bytes(bytes, baseline, native)
            }
        })?);
    }
    let count = merge_chunk(bytes, baseline, native, up, words, |offset, bytes| {
        m.write(guest + offset as u64, bytes)
    })?;
    Ok((count, false))
}

fn merge_chunk(
    bytes: &mut [u8],
    baseline: &mut [u8],
    native: *mut u8,
    up: bool,
    words: bool,
    write: impl FnMut(usize, &[u8]) -> std::result::Result<(), MemoryError>,
) -> Result<usize> {
    Ok(if up {
        // SAFETY: native is retained by Mapping and disjoint from owned bytes.
        unsafe {
            if words {
                upload(bytes, baseline, native)
            } else {
                upload_bytes(bytes, baseline, native)
            }
        }
    } else if words {
        download_changes(bytes, baseline, native, write)?
    } else {
        download_changes_bytes(bytes, baseline, native, write)?
    })
}
pub(super) fn synchronize(
    map: &mut Mapping,
    m: &mut impl CpuMemory,
    offset: u64,
    len: u64,
    up: bool,
) -> Result<TransferMetrics> {
    let Some(coherent) = &mut map.coherent else {
        return Ok(TransferMetrics::default());
    };
    let start = (offset - map.offset) as usize;
    let len = len as usize;
    let guest = map.guest + start as u64;
    if !coherent.pinned() {
        m.check(guest, len, if up { Access::Read } else { Access::Write })?;
    }
    let native = (map.memory.mapped.get() as *mut u8).wrapping_add(offset as usize);
    let mut at = 0;
    let mut metrics = TransferMetrics {
        coherent_ranges: 1,
        coherent_upload_scanned_bytes: 0,
        coherent_download_scanned_bytes: 0,
        ..Default::default()
    };
    while at < len {
        let address = guest + at as u64;
        let n = (len - at)
            .min((trames_memory::PAGE_SIZE - address % trames_memory::PAGE_SIZE) as usize);
        let tracking = !coherent.page_tokens.is_empty();
        let page_index = if tracking {
            ((address & !(PAGE_SIZE - 1)) - (map.guest & !(PAGE_SIZE - 1))) as usize
                / PAGE_SIZE as usize
        } else {
            0
        };
        let complete_fragment = tracking && {
            let begin = (address & !(PAGE_SIZE - 1)).max(map.guest);
            let end = ((address & !(PAGE_SIZE - 1)) + PAGE_SIZE).min(map.guest + map.size);
            address == begin && n as u64 == end - begin
        };
        let token = if up && complete_fragment {
            m.data_page_identity(address)
        } else {
            None
        };
        if up && token.is_some() && coherent.page_tokens[page_index] == token {
            at += n;
            continue;
        }
        if up {
            metrics.coherent_upload_scanned_bytes += n as u64;
        } else {
            metrics.coherent_download_scanned_bytes += n as u64;
        }
        let baseline = &mut coherent.bytes[start + at..start + at + n];
        let ptr = native.wrapping_add(at);
        let (count, direct) = if let Some(pin) = &coherent.pin {
            let offset = (map.guest % PAGE_SIZE) as usize + start + at;
            let view = pin.pointer().wrapping_add(offset);
            let mut scratch = [0; PAGE_SIZE as usize];
            let bytes = &mut scratch[..n];
            // SAFETY: the map's pin covers its padding and entire logical
            // range. Guest hardware can access it concurrently. Use only
            // raw transfers, never a Rust slice into live Guest memory.
            unsafe { std::ptr::copy_nonoverlapping(view, bytes.as_mut_ptr(), n) };
            let count = merge_chunk(bytes, baseline, ptr, up, coherent.words, |i, changed| {
                // SAFETY: the merge emits only GPU-owned runs in this chunk.
                unsafe {
                    std::ptr::copy_nonoverlapping(changed.as_ptr(), view.add(i), changed.len())
                };
                Ok(())
            })?;
            (count, true)
        } else {
            synchronize_chunk(m, address, baseline, ptr, up, coherent.words)?
        };
        if let Some(slot) = coherent.page_tokens.get_mut(page_index) {
            // Partial upload cannot certify untouched bytes in this fragment.
            // Readback can preserve unsent CPU inputs, so it never marks clean.
            *slot = if up && complete_fragment && token == m.data_page_identity(address) {
                token
            } else {
                None
            };
        }
        if up {
            metrics.upload_bytes += count as u64;
        } else {
            metrics.download_bytes += count as u64;
        }
        if direct {
            metrics.direct_bytes += count as u64;
        } else {
            metrics.buffered_bytes += count as u64;
        }
        at += n;
    }
    Ok(metrics)
}
impl Mapping {
    pub(super) fn intersection(&self, start: u64, end: u64) -> Option<(u64, u64)> {
        let start = start.max(self.offset);
        let end = end.min(self.offset + self.size);
        (start < end).then(|| (start, end - start))
    }
}
impl Backend {
    pub(super) fn record_transfer(&mut self, t: TransferMetrics) {
        self.transfers.merge(t);
    }
    /// Inspect only the mapping intersections actually reachable by submitted
    /// commands. Buffer/image/view/descriptor dependencies are captured before
    /// queue submission, including descriptor contents updated after recording.
    pub(super) fn coherent_sync_scope(
        &mut self,
        m: &mut impl CpuMemory,
        scope: &Scope,
        up: bool,
    ) -> Result<()> {
        self.transfers.coherent_syncs += 1;
        if self.shadow_mappings == 0 {
            return Ok(());
        }
        for &(memory, ref ranges) in scope.map() {
            for &(start, end) in ranges {
                let Some(map) = self.mappings.get_mut(&memory) else {
                    continue;
                };
                let Some((start, len)) = map.intersection(start, end) else {
                    continue;
                };
                let t = synchronize(map, m, start, len, up)?;
                self.record_transfer(t);
            }
        }
        Ok(())
    }
    /// Keep touched coherent ranges until a successful host readback. Producers
    /// still in flight keep their ranges dirty even if an earlier wait succeeds.
    /// A synchronous original-image host access has no in-flight producer.
    /// Synchronize only that image's mapped binding, without observing unrelated
    /// submissions or adding a queue/device wait. Direct imports need only the
    /// existing external-write revision notification.
    pub(super) fn coherent_host_image(
        &mut self,
        m: &mut impl CpuMemory,
        image: &Arc<Object>,
        up: bool,
    ) -> Result<()> {
        if self.mappings.is_empty() || image.memory_binding.get().is_none() {
            return Ok(());
        }
        let scope = Scope::resources(std::slice::from_ref(image));
        if !up {
            let mut external = false;
            for memory in scope.map().iter().map(|(memory, _)| memory) {
                if let Some(map) = self.mappings.get(memory).filter(|map| map.direct) {
                    if let Some(allocation) = map.memory.host_allocation.borrow().as_ref() {
                        allocation.revision.fetch_add(1, Ordering::Relaxed);
                        external = true;
                    }
                }
            }
            if external {
                trames_memory::external_memory_changed();
            }
        }
        self.coherent_sync_scope(m, &scope, up)
    }
    pub(super) fn coherent_submitted(&mut self, scope: &Scope) {
        for &(memory, ref ranges) in scope.map() {
            if let Some(map) = self
                .mappings
                .get(&memory)
                .filter(|m| m.coherent.is_some() || m.direct)
            {
                for &(start, end) in ranges {
                    self.coherent_pending.insert(
                        memory,
                        start.max(map.offset),
                        end.min(map.offset + map.size),
                    );
                }
            }
        }
    }
    pub(super) fn coherent_mapped(&mut self, memory: u64) {
        self.coherent_pending.remove(memory);
        // A mapping may be established after GPU work has already been queued.
        // Its initial copy cannot stand in for those producers' later writes.
        let mut scope = Scope::default();
        for submission in &self.submissions {
            if let Some(ranges) = submission.write_scope.ranges(memory) {
                for &(start, end) in ranges {
                    scope.insert(memory, start, end);
                }
            }
        }
        self.coherent_submitted(&scope);
    }
    /// Read under the same graph lease as CALL or POLL. Every overlapping
    /// producer remains in coherent_pending until its final merge succeeds.
    pub(crate) fn clean_device(&self) -> u64 {
        if self.device_id != 0 && self.coherent_pending.map().is_empty() {
            self.device_id
        } else {
            u64::MAX
        }
    }
    pub(super) fn coherent_download(&mut self, m: &mut impl CpuMemory) -> Result<()> {
        let mut scope = std::mem::take(&mut self.coherent_pending);
        let mut external = false;
        for memory in scope.map().iter().map(|(memory, _)| memory) {
            if let Some(map) = self.mappings.get(memory).filter(|map| map.direct) {
                if let Some(allocation) = map.memory.host_allocation.borrow().as_ref() {
                    allocation.revision.fetch_add(1, Ordering::Relaxed);
                    external = true;
                }
            }
        }
        if external {
            trames_memory::external_memory_changed();
        }
        let result = self.coherent_sync_scope(m, &scope, false);
        scope.downloaded(result.is_ok(), &self.coherent_writers());
        // On failure, earlier baseline runs may already have committed. Retain
        // every outstanding interval so the remaining bytes can be retried.
        self.coherent_pending.extend(&scope);
        result
    }
    pub(super) fn coherent_producers(&self) -> Scope {
        let mut scope = Scope::default();
        for submission in &self.submissions {
            if !submission.commands_complete {
                scope.extend(&submission.coherent_scope);
            }
        }
        scope
    }
    pub(super) fn coherent_writers(&self) -> Scope {
        let mut scope = Scope::default();
        for submission in &self.submissions {
            if !submission.commands_complete {
                scope.extend(&submission.write_scope);
            }
        }
        scope
    }
    pub(super) fn coherent_signal(&mut self, m: &mut impl CpuMemory) -> Result<()> {
        self.coherent_sync_scope(m, &self.coherent_producers(), true)
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn recording_builder_preserves_shuffled_interval_union() {
        let mut expected = [[false; 160]; 16];
        let mut builder = Builder::default();
        let mut random = 13u64;
        for _ in 0..256 {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let memory = ((random >> 32) % 16) as usize;
            let offset = ((random >> 8) % 128) as usize;
            let size = (random % 32 + 1) as usize;
            expected[memory][offset..offset + size].fill(true);
            builder.binding(Binding {
                memory: memory as u64 + 1,
                offset: offset as u64,
                size: size as u64,
            });
        }
        let scope = builder.finish();
        assert!(scope.map().windows(2).all(|pair| pair[0].0 < pair[1].0));
        for (memory, bytes) in expected.iter().enumerate() {
            let ranges = scope.ranges(memory as u64 + 1).unwrap_or_default();
            assert!(ranges.windows(2).all(|pair| pair[0].1 < pair[1].0));
            for (offset, expected) in bytes.iter().enumerate() {
                assert_eq!(
                    ranges
                        .iter()
                        .any(|&(start, end)| start <= offset as u64 && (offset as u64) < end),
                    *expected
                );
            }
        }
    }

    use super::*;
    #[test]
    fn binding_ranges_coalesce_aliases_without_joining_unrelated_allocations() {
        let mut scope = Scope::default();
        scope.insert(7, 4096, 8192);
        scope.insert(7, 12288, 16384);
        scope.insert(7, 7168, 12288);
        scope.insert(8, 0, 4096);
        scope.insert(7, 20000, 20000);
        assert_eq!(scope.ranges(7).unwrap(), [(4096, 16384)]);
        assert_eq!(scope.ranges(8).unwrap(), [(0, 4096)]);
        scope.remove(7);
        assert!(!scope.contains(7) && scope.contains(8));
    }
    #[test]
    fn readback_keeps_inflight_producers_and_failure_retries_without_pinning_resources() {
        let mut scope = Scope::default();
        scope.insert(7, 1024, 4096);
        scope.insert(8, 4096, 8192);
        let original = scope.clone();
        scope.downloaded(false, &Scope::default());
        assert_eq!(scope, original);
        let mut producer = Scope::default();
        producer.insert(7, 2048, 3072);
        scope.downloaded(true, &producer);
        assert_eq!(scope.ranges(7).unwrap(), [(2048, 3072)]);
        assert!(!scope.contains(8));
        // A later write by allocation 7 must still be considered on the next
        // successful wait; only completion of its last producer retires it.
        scope.insert(7, 3072, 4096);
        assert_eq!(scope.ranges(7).unwrap(), [(2048, 4096)]);
        scope.downloaded(true, &Scope::default());
        assert_eq!(scope, Scope::default());
    }
    #[test]
    fn independent_cpu_inputs_and_gpu_outputs_do_not_overwrite_each_other() {
        let mut guest = [0u8; 16];
        let mut native = guest;
        let mut baseline = guest;
        guest[1..4].copy_from_slice(b"cpu");
        native[10..13].copy_from_slice(b"gpu");
        unsafe {
            assert_eq!(upload(&guest, &mut baseline, native.as_mut_ptr()), 3);
            assert_eq!(download(&mut guest, &mut baseline, native.as_ptr()), 3);
        }
        assert_eq!(&guest[1..4], b"cpu");
        assert_eq!(&guest[10..13], b"gpu");
        assert_eq!(guest, native);
        assert_eq!(guest, baseline);
        guest[0] = 7;
        native[15] = 9;
        unsafe {
            download(&mut guest, &mut baseline, native.as_ptr());
        }
        assert_eq!(guest[0], 7);
        assert_eq!(guest[15], 9);
        unsafe {
            upload(&guest, &mut baseline, native.as_mut_ptr());
        }
        assert_eq!(guest, native);
        assert_eq!(guest, baseline);
    }
    #[test]
    fn hardware_coherent_transfers_use_cpu_bytes_without_revoking_hardware() {
        use std::{cell::UnsafeCell, sync::atomic::AtomicUsize};
        use trames_memory::{HardwareStorage, Permissions, PAGE_SIZE};
        struct Storage {
            bytes: Box<UnsafeCell<[u8; PAGE_SIZE as usize]>>,
            borrows: AtomicUsize,
        }
        // SAFETY: one test thread owns the view and its root. Guest byte access
        // uses the page's existing raw region protocol; there are no HV actors.
        unsafe impl Sync for Storage {}
        unsafe impl HardwareStorage for Storage {
            fn pointer(&self) -> *mut u8 {
                self.bytes.get().cast()
            }
            fn physical_address(&self) -> u64 {
                0
            }
            fn begin_host_access(&self) {
                self.borrows.fetch_add(1, Ordering::Relaxed);
            }
            fn end_host_access(&self) {}
        }
        let storage = Arc::new(Storage {
            bytes: Box::new(UnsafeCell::new([0; PAGE_SIZE as usize])),
            borrows: AtomicUsize::new(0),
        });
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();

        let mut view = memory.task_memory().unwrap();
        // SAFETY: the test owns the mm and retains the storage until
        // every byte loan and alias is dropped.
        unsafe {
            view.mm()
                .hosted_root()
                .resolve_hosted(
                    &view.fault(),
                    0x1000,
                    Access::Write,
                    |_| Ok(storage.clone()),
                    |_| panic!("anonymous page"),
                )
                .unwrap();
        }
        let mut baseline = [0; 64];
        let mut native = [0; 64];
        view.write(0x1001, b"cpu").unwrap();
        let (count, _) = synchronize_chunk(
            &mut view,
            0x1000,
            &mut baseline,
            native.as_mut_ptr(),
            true,
            true,
        )
        .unwrap();
        assert_eq!(count, 3);
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
        native[10..13].copy_from_slice(b"gpu");
        let (count, _) = synchronize_chunk(
            &mut view,
            0x1000,
            &mut baseline,
            native.as_mut_ptr(),
            false,
            true,
        )
        .unwrap();
        assert_eq!(count, 3);
        let mut guest = [0; 64];
        view.read(0x1000, &mut guest).unwrap();
        assert_eq!(guest, native);
        view.write(0x1000, &[9]).unwrap();
        native[63] = 7;
        assert_eq!(
            synchronize_chunk(
                &mut view,
                0x1000,
                &mut baseline,
                native.as_mut_ptr(),
                false,
                true
            )
            .unwrap()
            .0,
            1
        );
        view.read(0x1000, &mut guest).unwrap();
        assert_eq!((guest[0], guest[63]), (9, 7));
        assert_eq!(storage.borrows.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn staged_download_preserves_independent_inputs_and_failed_write_baselines() {
        let mut baseline = [0; 16];
        let mut guest = baseline;
        let mut native = baseline;
        let mut stored = baseline;
        guest[2] = 9; // CPU input is not part of either GPU output run.
        stored[2] = 9;
        native[0] = 1;
        native[8] = 2;
        let result = download_changes(&mut guest, &mut baseline, native.as_ptr(), |at, bytes| {
            if at == 8 {
                return Err(MemoryError::Unmapped(0x1008));
            }
            stored[at..at + bytes.len()].copy_from_slice(bytes);
            Ok(())
        });
        assert!(matches!(
            result,
            Err(Failure::Memory(MemoryError::Unmapped(0x1008)))
        ));
        assert_eq!((stored[0], stored[2], stored[8]), (1, 9, 0));
        assert_eq!((baseline[0], baseline[2], baseline[8]), (1, 0, 0));
        guest = stored;
        let count = download_changes(&mut guest, &mut baseline, native.as_ptr(), |at, bytes| {
            stored[at..at + bytes.len()].copy_from_slice(bytes);
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!((stored[0], stored[2], stored[8]), (1, 9, 2));
    }
    #[test]
    fn write_only_mapping_keeps_original_checked_download() {
        let mut memory = Memory::default();
        memory
            .map(
                0x1000,
                trames_memory::PAGE_SIZE,
                trames_memory::Permissions {
                    read: false,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        let mut baseline = [0; 16];
        let mut native = [7; 16];
        assert_eq!(
            synchronize_chunk(
                &mut memory,
                0x1000,
                &mut baseline,
                native.as_mut_ptr(),
                false,
                true,
            )
            .unwrap()
            .0,
            16
        );
        memory
            .protect(
                0x1000,
                trames_memory::PAGE_SIZE,
                trames_memory::Permissions::RW,
            )
            .unwrap();
        assert_eq!(memory.read_array::<16>(0x1000).unwrap(), native);
    }
    #[test]
    fn coherent_tracking_is_charged_and_released_with_the_mapping() {
        let budget = crate::Budget::default();
        let mut bytes = CoherentBytes::new(4096, budget.clone()).unwrap();
        bytes.page_skip = true;
        assert_eq!(budget.used(), 4096);
        let mut memory = Memory::default();
        memory
            .map(0x1000, PAGE_SIZE, trames_memory::Permissions::RW)
            .unwrap();
        bytes.initialize(&mut memory, 0x1000).unwrap();
        let tokens = std::mem::size_of::<Option<(u64, u64, u64)>>();
        assert_eq!(bytes.page_tokens.len(), 1);
        assert_eq!(budget.used(), 4096 + tokens as u64);
        eprintln!(
            "coherent metadata: state={} token={} charged={}",
            std::mem::size_of::<CoherentBytes>(),
            tokens,
            budget.used()
        );
        drop(bytes);
        assert_eq!(budget.used(), 0);
        let limited = crate::Budget::for_guest_memory(4096);
        let mut bounded = CoherentBytes::new(4096, limited.clone()).unwrap();
        bounded.page_skip = true;
        bounded.initialize(&mut memory, 0x1000).unwrap();
        assert!(bounded.page_tokens.is_empty());
        assert_eq!(limited.used(), 4096);
        drop(bounded);
        assert_eq!(limited.used(), 0);
        let mut view = memory.parallel_view(&mut Default::default()).unwrap();
        let mut bytes = CoherentBytes::new(4096, budget.clone()).unwrap();
        bytes.page_skip = true;
        bytes.initialize(&mut view, 0x1000).unwrap();
        assert_eq!(bytes.page_tokens.len(), 1);
        assert_eq!(budget.used(), 4096 + tokens as u64);
        drop(bytes);
        assert_eq!(budget.used(), 0);
    }
}

#[cfg(test)]
mod scope_snapshots {
    use super::*;
    #[test]
    fn captured_intervals_share_then_detach_and_keep_the_original_submission_ranges() {
        let mut original = Scope::default();
        original.insert(7, 0, 64);
        let snapshot = original.clone();
        assert!(Arc::ptr_eq(
            original.0.as_ref().unwrap(),
            snapshot.0.as_ref().unwrap()
        ));
        original.insert(7, 64, 128);
        original.insert(8, 0, 16);
        assert_eq!(snapshot.ranges(7).unwrap(), [(0, 64)]);
        assert!(!snapshot.ranges(8).is_some());
        let mut pending = snapshot.clone();
        pending.remove(7);
        assert_eq!(pending, Scope::default());
        assert_eq!(snapshot.ranges(7).unwrap(), [(0, 64)]);
        let mut download = original.clone();
        download.downloaded(true, &Scope::default());
        assert_eq!(download, Scope::default());
        assert_eq!(original.ranges(7).unwrap(), [(0, 128)]);
    }
}
