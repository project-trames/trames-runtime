// SPDX-License-Identifier: GPL-3.0-or-later
//! Process-local GPU VA ownership. Per-reservation transactions protect native
//! range reuse; no host CPU pointer is inferred from a GPU virtual address.
use super::*;
use allocations::{NativeAllocation, RingMap};

struct Ranges {
    extents: BTreeMap<u64, u64>,
    // An address alone cannot identify the underlying buffer after remap.
    // Weak references give every map its own identity without a cycle.
    rings: BTreeMap<u64, Weak<RingMap>>,
}
impl Ranges {
    fn invalidate(&mut self, start: u64, bytes: u64) {
        let end = start.saturating_add(bytes);
        self.rings.retain(|&base, weak| {
            weak.upgrade()
                .is_some_and(|m| base >= end || base.saturating_add(m.bytes) <= start)
        });
    }

    fn has_ring(&self, map: &Arc<RingMap>) -> bool {
        self.rings
            .get(&map.address)
            .is_some_and(|slot| std::ptr::eq(slot.as_ptr(), Arc::as_ptr(map)))
    }
}
struct NativeRange {
    adapter: Arc<NativeAdapter>,
    // Map-created VA is implicitly freed by native allocation destruction.
    // Retain that exact allocation until this VA lease is retired so an old
    // range can never free a new allocation that reused its address.
    _allocation: Option<Arc<dyn Allocation>>,
    ranges: Mutex<Ranges>,
    empty: std::sync::atomic::AtomicBool,
}
fn contains(ranges: &Ranges, address: u64, size: u64) -> bool {
    size != 0
        && address.checked_add(size).is_some_and(|end| {
            ranges
                .extents
                .range(..=address)
                .next_back()
                .is_some_and(|(&base, &length)| {
                    base.checked_add(length).is_some_and(|stop| end <= stop)
                })
        })
}
impl GpuRange for NativeRange {
    fn adapter_luid(&self) -> u64 {
        self.adapter.2
    }
    fn contains(&self, address: u64, size: u64) -> bool {
        contains(&self.ranges.lock().unwrap(), address, size)
    }
    fn empty(&self) -> bool {
        self.empty.load(std::sync::atomic::Ordering::Relaxed)
    }
}
fn free(adapter: u32, base: u64, size: u64) -> Result<u32> {
    let function = api()
        .public
        .get(&Operation::FreeGpuVirtualAddress)
        .ok_or(1u32)?;
    let mut data = [u64::from(adapter), base, size];
    status(unsafe { function(data.as_mut_ptr().cast()) })
}
impl Drop for NativeRange {
    fn drop(&mut self) {
        for (&base, &size) in self.ranges.get_mut().unwrap().extents.iter() {
            if free(self.adapter.0, base, size).is_err() {
                std::mem::forget(self.adapter.clone());
            }
        }
    }
}
fn new_range(
    adapter: Arc<NativeAdapter>,
    address: u64,
    size: u64,
    allocation: Option<Arc<dyn Allocation>>,
) -> Arc<dyn GpuRange> {
    Arc::new(NativeRange {
        adapter,
        _allocation: allocation,
        ranges: Mutex::new(Ranges {
            extents: BTreeMap::from([(address, size)]),
            rings: BTreeMap::new(),
        }),
        empty: std::sync::atomic::AtomicBool::new(false),
    })
}
fn read64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
fn adapter(value: Arc<dyn Adapter>) -> Result<Arc<NativeAdapter>> {
    (value as Arc<dyn Any + Send + Sync>)
        .downcast()
        .map_err(|_| 22)
}
fn queue(value: &dyn PagingQueue) -> Result<&NativePagingQueue> {
    (value as &dyn Any).downcast_ref().ok_or(22)
}
pub(super) fn execute(call: GpuCall) -> Result<GpuResult> {
    let mut buffer = [0u64; 13];
    let data = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), 104) };
    match call {
        GpuCall::Submission(call) => submission::execute(call),
        GpuCall::Reserve(args) => {
            let function = api()
                .public
                .get(&Operation::ReserveGpuVirtualAddress)
                .ok_or(1u32)?;
            api()
                .public
                .get(&Operation::FreeGpuVirtualAddress)
                .ok_or(1u32)?;
            // SDK M2 marks reservation type/protection and paging-queue form
            // obsolete. Translate the public adapter route explicitly.
            if args.kind != 0 || args.protection != 0 {
                return Err(1);
            }
            let adapter = match args.owner {
                GpuOwner::Adapter(value) => adapter(value)?,
                GpuOwner::Queue(value) => queue(&*value)?._device._adapter.clone(),
            };
            put32(data, 0, adapter.0);
            put64(data, 8, args.base);
            put64(data, 16, args.minimum);
            put64(data, 24, args.maximum);
            put64(data, 32, args.size);
            let value = status(unsafe { function(data.as_mut_ptr().cast()) })?;
            let address = read64(data, 56);
            Ok(GpuResult {
                status: value,
                address,
                fence: 0,
                range: Some(new_range(adapter, address, args.size, None)),
            })
        }
        GpuCall::Free {
            ranges,
            adapter: owner,
            base,
            size,
        } => {
            let adapter = adapter(owner)?;
            let selected = ranges
                .iter()
                .rev()
                .find(|r| r.adapter_luid() == adapter.2 && r.contains(base, size))
                .ok_or(22u32)?;
            let range = (&**selected as &dyn Any)
                .downcast_ref::<NativeRange>()
                .ok_or(22u32)?;
            if adapter.2 != range.adapter.2 {
                return Err(22);
            }
            let mut ranges = range.ranges.lock().unwrap();
            if !contains(&ranges, base, size) {
                return Err(22);
            }
            let (&start, &length) = ranges.extents.range(..=base).next_back().unwrap();
            // KMT accepts a shorter free at the reservation base, e.g. the
            // CUDA allocator's aligned usable prefix. Retire the whole lease
            // after success. Never invent a separately freeable suffix.
            if base != start || size > length {
                return Err(1);
            }
            let status = free(adapter.0, base, size)?;
            ranges.invalidate(start, length);
            ranges.extents.remove(&start);
            range.empty.store(
                ranges.extents.is_empty(),
                std::sync::atomic::Ordering::Relaxed,
            );
            Ok(GpuResult {
                status,
                address: 0,
                fence: 0,
                range: None,
            })
        }
        GpuCall::Map(args) => {
            let function = api()
                .public
                .get(&Operation::MapGpuVirtualAddress)
                .ok_or(1u32)?;
            api()
                .public
                .get(&Operation::FreeGpuVirtualAddress)
                .ok_or(1u32)?;
            let queue = queue(&*args.queue)?;
            let allocation = args
                .allocation
                .as_ref()
                .map(|a| {
                    (&**a as &dyn Any)
                        .downcast_ref::<NativeAllocation>()
                        .ok_or(22u32)
                })
                .transpose()?;
            if allocation.is_some_and(|a| a.resource.device.handle != queue._device.handle) {
                return Err(22);
            }
            let bytes = args
                .size_pages
                .checked_mul(4096)
                .filter(|n| *n != 0)
                .ok_or(22u32)?;
            if let Some(a) = allocation {
                if a.size != 0
                    && args
                        .offset_pages
                        .checked_mul(4096)
                        .and_then(|n| n.checked_add(bytes))
                        .is_none_or(|n| n > a.size)
                {
                    return Err(22);
                }
            }
            let selected = if args.base == 0 {
                None
            } else {
                Some(
                    args.ranges
                        .iter()
                        .rev()
                        .find(|r| {
                            r.adapter_luid() == queue._device._adapter.2
                                && r.contains(args.base, bytes)
                        })
                        .ok_or(22u32)?
                        .clone(),
                )
            };
            let existing = selected
                .as_ref()
                .map(|r| {
                    (&**r as &dyn Any)
                        .downcast_ref::<NativeRange>()
                        .ok_or(22u32)
                })
                .transpose()?;
            let held = existing.map(|r| r.ranges.lock().unwrap());
            if args.base != 0
                && existing.zip(held.as_ref()).is_none_or(|(r, book)| {
                    r.adapter.2 != queue._device._adapter.2 || !contains(book, args.base, bytes)
                })
            {
                return Err(22);
            }
            put32(data, 0, queue.handle);
            put64(data, 8, args.base);
            put64(data, 16, args.minimum);
            put64(data, 24, args.maximum);
            put32(data, 32, allocation.map_or(0, |a| a.handle));
            put64(data, 40, args.offset_pages);
            put64(data, 48, args.size_pages);
            put64(data, 56, args.protection);
            put64(data, 64, args.driver_protection);
            let status = status(unsafe { function(data.as_mut_ptr().cast()) })?;
            let address = read64(data, 88);
            let fence = read64(data, 96);
            let range = selected.clone().unwrap_or_else(|| {
                new_range(
                    queue._device._adapter.clone(),
                    address,
                    bytes,
                    args.allocation.clone(),
                )
            });
            // Commit mapping identity before another queue operation can
            // observe this reservation. A fresh lease has not escaped yet.
            let mut state = if let Some(held) = held {
                held
            } else {
                (&*range as &dyn Any)
                    .downcast_ref::<NativeRange>()
                    .unwrap()
                    .ranges
                    .lock()
                    .unwrap()
            };
            state.invalidate(address, bytes);
            if let Some(ring) = allocation
                .and_then(|a| a.resource.buffer.as_ref())
                .and_then(|b| b.ring.as_ref())
            {
                *ring.lock().unwrap() = (args.offset_pages == 0).then(|| {
                    let map = Arc::new(RingMap {
                        range: Arc::downgrade(&range),
                        address,
                        bytes,
                    });
                    state.rings.insert(address, Arc::downgrade(&map));
                    map
                });
            }
            drop(state);
            Ok(GpuResult {
                status,
                address,
                fence,
                range: Some(range),
            })
        }
        GpuCall::Update(args) => update(args, data),
    }
}
pub(super) fn with_ring<T>(
    range: &Arc<dyn GpuRange>,
    mapping: &Arc<RingMap>,
    effect: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let range = (&**range as &dyn Any)
        .downcast_ref::<NativeRange>()
        .ok_or(22u32)?;
    let state = range.ranges.lock().unwrap();
    if !state.has_ring(mapping) || !contains(&state, mapping.address, mapping.bytes) {
        return Err(22);
    }
    effect()
}

pub(super) fn with_range<T>(
    candidates: &[Arc<dyn GpuRange>],
    luid: u64,
    address: u64,
    size: u64,
    effect: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let range = candidates
        .iter()
        .rev()
        .find(|r| r.adapter_luid() == luid && r.contains(address, size))
        .ok_or(22u32)?;
    let range = (&**range as &dyn Any)
        .downcast_ref::<NativeRange>()
        .ok_or(22u32)?;
    let held = range.ranges.lock().unwrap();
    if !contains(&held, address, size) {
        return Err(22);
    }
    effect()
}
fn update(args: GpuUpdate, data: &mut [u8]) -> Result<GpuResult> {
    let function = api()
        .public
        .get(&Operation::UpdateGpuVirtualAddress)
        .ok_or(1u32)?;
    let device = (&*args.device as &dyn Any)
        .downcast_ref::<NativeDevice>()
        .ok_or(22u32)?;
    let context = (&*args.context as &dyn Any)
        .downcast_ref::<NativeContext>()
        .ok_or(22u32)?;
    let fence = (&*args.fence as &dyn Any)
        .downcast_ref::<NativeSynchronization>()
        .ok_or(22u32)?;
    if context._device.handle != device.handle || fence._device.handle != device.handle {
        return Err(22);
    }
    // These transactions can block on native queue pressure. The Runtime submits
    // this pure device job to its existing blocking pool, returning its CPU slot.
    let mut ranges = Vec::new();
    for operation in &args.operations {
        for base in std::iter::once(operation.base)
            .chain((operation.kind == 2).then_some(operation.destination))
        {
            let range = args
                .ranges
                .iter()
                .rev()
                .find(|r| r.adapter_luid() == device._adapter.2 && r.contains(base, operation.size))
                .ok_or(22u32)?;
            ranges.push(
                (&**range as &dyn Any)
                    .downcast_ref::<NativeRange>()
                    .ok_or(22u32)?,
            );
        }
    }
    ranges.sort_by_key(|r| std::ptr::from_ref(*r) as usize);
    ranges.dedup_by_key(|r| std::ptr::from_ref(*r) as usize);
    // Only reservations referenced by this transaction are locked. Revalidate
    // below after acquiring them; another worker may have freed a candidate.
    let mut held: Vec<_> = ranges.iter().map(|r| r.ranges.lock().unwrap()).collect();
    let owned = |base, size| held.iter().any(|r| contains(r, base, size));
    let mut operations = Vec::<[u64; 8]>::with_capacity(args.operations.len());
    for operation in &args.operations {
        if operation.kind > 3
            || !owned(operation.base, operation.size)
            || (operation.kind == 2 && !owned(operation.destination, operation.size))
        {
            return Err(22);
        }
        let mut item = [0u64; 8];
        let bytes = unsafe { std::slice::from_raw_parts_mut(item.as_mut_ptr().cast::<u8>(), 64) };
        put32(bytes, 0, operation.kind);
        put64(bytes, 8, operation.base);
        put64(bytes, 16, operation.size);
        match operation.kind {
            0 | 3 => {
                let allocation = operation.allocation.as_ref().ok_or(22u32)?;
                let allocation = (&**allocation as &dyn Any)
                    .downcast_ref::<NativeAllocation>()
                    .ok_or(22u32)?;
                if allocation.resource.device.handle != device.handle {
                    return Err(22);
                }
                put32(bytes, 24, allocation.handle);
                put64(bytes, 32, operation.allocation_offset);
                put64(bytes, 40, operation.allocation_size);
                if operation.kind == 3 {
                    put64(bytes, 48, operation.protection);
                    put64(bytes, 56, operation.driver_protection);
                }
            }
            1 => put64(bytes, 24, operation.protection),
            2 => put64(bytes, 24, operation.destination),
            _ => unreachable!(),
        }
        operations.push(item);
    }
    put32(data, 0, device.handle);
    put32(data, 4, context.handle);
    put32(data, 8, fence.handle);
    put32(data, 12, operations.len() as u32);
    put64(data, 16, operations.as_ptr() as u64);
    put64(data, 40, args.value);
    put32(data, 48, args.flags);
    let result = status(unsafe { function(data.as_mut_ptr().cast()) })?;
    for op in &args.operations {
        let at = if op.kind == 2 {
            op.destination
        } else {
            op.base
        };
        if let Some(state) = held.iter_mut().find(|state| contains(state, at, op.size)) {
            state.invalidate(at, op.size);
        }
    }
    Ok(GpuResult {
        status: result,
        address: 0,
        fence: args.value,
        range: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_an_overlapping_mapping_revokes_the_old_queue_identity() {
        struct Lease;
        impl GpuRange for Lease {
            fn adapter_luid(&self) -> u64 {
                7
            }
            fn contains(&self, _: u64, _: u64) -> bool {
                true
            }
            fn empty(&self) -> bool {
                false
            }
        }
        let lease: Arc<dyn GpuRange> = Arc::new(Lease);
        let map = |address| {
            Arc::new(RingMap {
                range: Arc::downgrade(&lease),
                address,
                bytes: 0x20000,
            })
        };
        let first = map(0x20000);
        let next = map(0x40000);
        let mut state = Ranges {
            extents: BTreeMap::from([(0, 0x100000)]),
            rings: BTreeMap::from([
                (first.address, Arc::downgrade(&first)),
                (next.address, Arc::downgrade(&next)),
            ]),
        };
        state.invalidate(0x10000, 0x10000);
        assert!(state.has_ring(&first));
        state.invalidate(0x3f000, 0x1000);
        assert!(!state.has_ring(&first));
        assert!(state.has_ring(&next));
        let replacement = map(first.address);
        state
            .rings
            .insert(first.address, Arc::downgrade(&replacement));
        assert!(!state.has_ring(&first));
        assert!(state.has_ring(&replacement));
        state.invalidate(0, 0x100000);
        assert!(state.rings.is_empty());
    }
}
