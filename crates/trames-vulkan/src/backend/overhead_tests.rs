// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-platform original driver checks; run explicitly with a native driver.
use super::*;
use trames_memory::{Memory, Permissions};
const AT: u64 = 0x1000;
const OUT: u64 = 0x2000;
fn invoke(b: &mut Backend, m: &mut Memory, op: u64, args: &[u64]) -> Invocation {
    let mut packet = [0; 128];
    for (i, a) in args.iter().enumerate() {
        packet[i * 8..i * 8 + 8].copy_from_slice(&a.to_le_bytes());
    }
    m.write(AT, &packet).unwrap();
    b.invoke(m, op, AT, 128).unwrap()
}
fn ok(b: &mut Backend, m: &mut Memory, op: u64, args: &[u64]) {
    assert_eq!(invoke(b, m, op, args), Invocation::Complete(0));
}
fn word(m: &Memory) -> u64 {
    m.read_u64(OUT).unwrap()
}
fn setup() -> (Backend, Memory, u64) {
    setup_with(Backend::new())
}
fn setup_with(mut b: Backend) -> (Backend, Memory, u64) {
    let mut m = Memory::default();
    m.map(AT, 0x4000, Permissions::RW).unwrap();
    ok(&mut b, &mut m, 1, &[OUT, 0]);
    let instance = word(&m);
    m.write_array(0x2100, 1u32.to_le_bytes()).unwrap();
    ok(&mut b, &mut m, 3, &[instance, 0x2100, OUT]);
    let physical = word(&m);
    ok(&mut b, &mut m, 6, &[physical, 0x2100, 0x2200]);
    let family = (0..read32(&m, 0x2100).unwrap())
        .find(|i| read32(&m, 0x2200 + u64::from(*i) * 24).unwrap() & 2 != 0)
        .unwrap();
    ok(
        &mut b,
        &mut m,
        8,
        &[physical, u64::from(family), OUT, 0, 0, 0],
    );
    (b, m, 0)
}

#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_batched_fence_reset_preflights_all_handles_and_keeps_legacy_wire() {
    let (mut b, mut m, _) = setup();
    let device = b.device_id;
    eprintln!("cache bytes: Physical={} Device={} NativeCommands={} wire={} queues={} imports={} formats={}", std::mem::size_of::<properties::Physical>(),std::mem::size_of::<Device>(),std::mem::size_of::<graphics::NativeCommands>(),b.device.as_ref().unwrap().properties.words.len()*8,b.device.as_ref().unwrap().properties.queues.len()*std::mem::size_of::<vk::QueueFamilyProperties>(),256*8,185*std::mem::size_of::<std::sync::OnceLock<vk::FormatProperties>>());
    let mut ids = Vec::new();
    for _ in 0..8 {
        ok(&mut b, &mut m, 48, &[device, 1, OUT]);
        ids.push(word(&m));
    }
    for (i, id) in ids.iter().enumerate() {
        m.write_array(0x4000 + i as u64 * 8, id.to_le_bytes())
            .unwrap();
    }
    m.write_array(0x4038, u64::MAX.to_le_bytes()).unwrap();
    assert_ne!(
        invoke(&mut b, &mut m, 50, &[device, 0x4000, 8]),
        Invocation::Complete(0)
    );
    for id in &ids {
        assert!(Backend::fence_ready(&b.object(*id, Kind::Fence).unwrap()).unwrap());
    }
    m.write_array(0x4038, ids[7].to_le_bytes()).unwrap();
    ok(&mut b, &mut m, 50, &[device, 0x4000, 8]);
    for id in &ids {
        assert!(!Backend::fence_ready(&b.object(*id, Kind::Fence).unwrap()).unwrap());
    }
    ok(&mut b, &mut m, 50, &[device, ids[0], 0]);
    let fence = b.object(ids[0], Kind::Fence).unwrap();
    fence.pending_submissions.set(1);
    assert_ne!(
        invoke(&mut b, &mut m, 50, &[device, ids[0], 0]),
        Invocation::Complete(0)
    );
    fence.pending_submissions.set(0);
    let dev = b.device.as_ref().unwrap();
    assert!(Arc::ptr_eq(
        &dev.properties,
        &dev.instance.physical_properties(b.physical)
    ));
    let format = vk::Format::R8G8B8A8_UNORM;
    let cached = dev.format_properties(format);
    let direct = unsafe {
        dev.instance
            .native
            .get_physical_device_format_properties(b.physical, format)
    };
    assert_eq!(cached.linear_tiling_features, direct.linear_tiling_features);
    assert_eq!(
        cached.optimal_tiling_features,
        direct.optimal_tiling_features
    );
    assert_eq!(cached.buffer_features, direct.buffer_features);
    for key in [0, 257, 0, 257] {
        assert_eq!(
            dev.properties
                .importable(vk::BufferUsageFlags::from_raw(key), || key != 0),
            key != 0
        );
        assert_eq!(
            dev.properties
                .importable(vk::BufferUsageFlags::from_raw(key), || panic!(
                    "immutable query repeated"
                )),
            key != 0
        );
    }
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..10_000 {
                    for key in [0, 257] {
                        assert_eq!(
                            dev.properties
                                .importable(vk::BufferUsageFlags::from_raw(key), || key != 0),
                            key != 0
                        );
                    }
                }
            });
        }
    });
    assert_eq!(
        dev.limits.max_image_dimension2_d,
        unsafe {
            dev.instance
                .native
                .get_physical_device_properties(b.physical)
        }
        .limits
        .max_image_dimension2_d
    );
}

fn host_buffer_memory(
    b: &mut Backend,
    m: &mut Memory,
    size: u64,
    dedicated: bool,
) -> (u64, u64, u64) {
    let dev = b.device_id;
    ok(b, m, 11, &[dev, size, 3, OUT]);
    let buffer = word(m);
    ok(b, m, 13, &[dev, buffer, OUT]);
    let required = word(m);
    let bits = read32(m, OUT + 16).unwrap();
    let properties = b.device.as_ref().unwrap().memory_properties;
    let ty = (0..properties.memory_type_count)
        .find(|i| {
            bits & (1 << i) != 0
                && properties.memory_types[*i as usize]
                    .property_flags
                    .contains(
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )
        })
        .unwrap();
    ok(
        b,
        m,
        14,
        &[
            dev,
            required,
            u64::from(ty),
            OUT,
            0,
            u64::from(dedicated),
            if dedicated { buffer } else { 0 },
        ],
    );
    let memory = word(m);
    ok(b, m, 16, &[dev, buffer, memory, 0]);
    (buffer, memory, required)
}
#[test]
#[ignore = "requires a native Vulkan host pointer import driver"]
#[cfg(not(windows))]
fn hardware_dedicated_small_buffers_import_complete_granules_without_native_dedicated_info() {
    let (mut b, mut m, _) = setup();
    assert_ne!(b.device.as_ref().unwrap().host_alignment, 0);
    for size in [4096, 8192, 12288, 16384, 20480] {
        let (buffer, memory, required) = host_buffer_memory(&mut b, &mut m, size, true);
        assert!(b.object(buffer, Kind::Buffer).unwrap().host_import.get());
        let object = b.object(memory, Kind::Memory).unwrap();
        let allocation = object
            .host_allocation
            .borrow()
            .clone()
            .expect("host import path");
        assert_eq!(object.size, required);
        assert!(allocation.len() as u64 >= required);
        assert!(allocation
            .len()
            .is_multiple_of(trames_memory::host_mapping_granule()));
        m.map(0x10000, required, Permissions::RW).unwrap();
        let dev = b.device_id;
        ok(
            &mut b,
            &mut m,
            17,
            &[dev, memory, 0, required, 0x10000, shared_memory::MAP_SHARED],
        );
        assert!(b.mappings[&memory].direct);
        assert!(b.mappings[&memory].coherent.is_none());
        assert_eq!(b.shadow_mappings, 0);
        m.write_array(0x10000, 0x1234_5678u64.to_le_bytes())
            .unwrap();
        assert_eq!(
            unsafe { allocation.pointer().cast::<u64>().read_volatile() },
            0x1234_5678
        );
        ok(&mut b, &mut m, 18, &[dev, memory]);
        // Native padding does not enlarge the guest logical mapping contract.
        let result = invoke(
            &mut b,
            &mut m,
            17,
            &[
                dev,
                memory,
                0,
                required + 1,
                0x10000,
                shared_memory::MAP_SHARED,
            ],
        );
        assert_ne!(result, Invocation::Complete(0));
        ok(&mut b, &mut m, 12, &[dev, buffer]);
        ok(&mut b, &mut m, 15, &[dev, memory]);
        m.unmap(0x10000, required).unwrap();
    }
}
#[test]
#[ignore = "requires a native Vulkan coherent-memory driver"]
fn hardware_shadow_clean_tokens_preserve_partial_upload_and_unsent_cpu_inputs() {
    let page_skip = crate::acceleration::enabled();
    let (mut b, mut m, _) = setup();
    let (buffer, memory, required) = host_buffer_memory(&mut b, &mut m, 4096, false);
    let dev = b.device_id;
    m.map(0x10000, required, Permissions::RW).unwrap();
    ok(&mut b, &mut m, 17, &[dev, memory, 0, required, 0x10000, 0]);
    assert_eq!(b.shadow_mappings, 1);
    let scope = coherent::Scope::resources(&[b.object(buffer, Kind::Buffer).unwrap()]);
    let before = b.transfers.coherent_upload_scanned_bytes;
    b.coherent_sync_scope(&mut m, &scope, true).unwrap();
    assert_eq!(
        b.transfers.coherent_upload_scanned_bytes,
        before + if page_skip { 0 } else { 4096 }
    );
    m.write(0x1000a, &[11]).unwrap();
    m.write(0x107d0, &[22]).unwrap();
    let map = b.mappings.get_mut(&memory).unwrap();
    coherent::synchronize(map, &mut m, 0, 64, true).unwrap();
    b.coherent_sync_scope(&mut m, &scope, true).unwrap();
    let native = b.object(memory, Kind::Memory).unwrap().mapped.get() as *mut u8;
    assert_eq!(unsafe { native.add(2000).read_volatile() }, 22);
    let before = b.transfers.coherent_upload_scanned_bytes;
    b.coherent_sync_scope(&mut m, &scope, true).unwrap();
    assert_eq!(
        b.transfers.coherent_upload_scanned_bytes,
        before + if page_skip { 0 } else { 4096 }
    );
    m.write(0x10032, &[99]).unwrap();
    unsafe {
        native.add(80).write_volatile(66);
    }
    b.coherent_sync_scope(&mut m, &scope, false).unwrap();
    assert_eq!(m.read_array::<1>(0x10032).unwrap(), [99]);
    assert_eq!(m.read_array::<1>(0x10050).unwrap(), [66]);
    b.coherent_sync_scope(&mut m, &scope, true).unwrap();
    assert_eq!(unsafe { native.add(50).read_volatile() }, 99);
    // A partial first guest page has its own complete mapped fragment.
    ok(&mut b, &mut m, 18, &[dev, memory]);
    ok(
        &mut b,
        &mut m,
        17,
        &[dev, memory, 3, required - 3, 0x10003, 0],
    );
    let before = b.transfers.coherent_upload_scanned_bytes;
    b.coherent_sync_scope(&mut m, &scope, true).unwrap();
    assert_eq!(
        b.transfers.coherent_upload_scanned_bytes,
        before + if page_skip { 0 } else { 4093 }
    );
    let value = m.read_array::<1>(0x10004).unwrap()[0] ^ 0x55;
    m.write(0x10004, &[value]).unwrap();
    b.coherent_sync_scope(&mut m, &scope, true).unwrap();
    let native = b.object(memory, Kind::Memory).unwrap().mapped.get() as *mut u8;
    assert_eq!(unsafe { native.add(4).read_volatile() }, value);
    assert!(trames_memory::CpuMemory::data_page_identity(&mut m, 0x10001).is_some());
    let mut view = m.parallel_view(&mut Default::default()).unwrap();
    assert!(trames_memory::CpuMemory::data_page_identity(&mut view, 0x10000).is_some());
    view.write_array(AT, 0x2345u64.to_le_bytes()).unwrap();
    unsafe {
        native.add(128).write_volatile(0xe3);
    }
    let before = b.transfers.coherent_upload_scanned_bytes;
    b.coherent_sync_scope(&mut view, &scope, true).unwrap();
    assert_eq!(
        b.transfers.coherent_upload_scanned_bytes,
        before + if page_skip { 0 } else { 4093 }
    );
    assert_eq!(unsafe { native.add(128).read_volatile() }, 0xe3);
    view.write_array(0x10081, [0xa7]).unwrap();
    b.coherent_sync_scope(&mut view, &scope, true).unwrap();
    assert_eq!(unsafe { native.add(128).read_volatile() }, 0xe3);
    assert_eq!(unsafe { native.add(129).read_volatile() }, 0xa7);
    b.coherent_sync_scope(&mut view, &scope, false).unwrap();
    assert_eq!(view.read_array::<2>(0x10080).unwrap(), [0xe3, 0xa7]);
    drop(view);
    m.publish_joined().unwrap();
    ok(&mut b, &mut m, 18, &[dev, memory]);
    assert_eq!(b.shadow_mappings, 0);
}

fn wire(m: &mut Memory, at: u64, data: &[u64]) {
    for (i, value) in data.iter().enumerate() {
        m.write_array(at + i as u64 * 8, value.to_le_bytes())
            .unwrap();
    }
}
fn descriptor_fixture(
    b: &mut Backend,
    m: &mut Memory,
    ty: u64,
    count: u64,
    immutable: u64,
) -> (u64, u64, u64) {
    let dev = b.device_id;
    wire(m, 0x3000, &[0, ty, count, 32, 0, immutable]);
    ok(b, m, 23, &[dev, 0x3000, 1, OUT, 0, 6]);
    let layout = word(m);
    wire(m, 0x3000, &[ty, count * 8]);
    ok(b, m, 29, &[dev, 0x3000, 1, 8, 1, OUT]);
    let pool = word(m);
    wire(m, 0x3000, &[layout, layout, layout]);
    ok(b, m, 31, &[dev, pool, 0x3000, 3, 0x3100, 0]);
    (layout, pool, m.read_u64(0x3100).unwrap())
}

#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_interleaved_pool_indices_track_live_recordings_and_stale_children() {
    let (mut b, mut m, _) = setup();
    let dev = b.device_id;
    let family = b.family as u64;
    let (layout, pool, set) = descriptor_fixture(&mut b, &mut m, 6, 1, 0);
    wire(&mut m, 0x3000, &[layout]);
    ok(&mut b, &mut m, 25, &[dev, 0x3000, 1, 0, 0, OUT]);
    let pipeline = word(&m);
    let mut pools = Vec::new();
    let mut commands = Vec::new();
    for _ in 0..2 {
        ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
        let cp = word(&m);
        pools.push(cp);
        ok(&mut b, &mut m, 36, &[dev, cp, OUT, 0]);
        commands.push(word(&m));
    }
    let ds_pool = b.object(pool, Kind::DescriptorPool).unwrap();
    for round in 0..128 {
        wire(&mut m, 0x3200, &[set]);
        for &command in &commands {
            ok(&mut b, &mut m, 38, &[dev, command, 0]);
        }
        for _ in 0..8 {
            for i in [0, 1, 0] {
                ok(
                    &mut b,
                    &mut m,
                    42,
                    &[dev, commands[i], pipeline, 0, 0x3200, 1, 0, 0, 0],
                );
            }
        }
        for &command in &commands {
            let c = b.object(command, Kind::CommandBuffer).unwrap();
            assert_eq!(
                c.deps.borrow().len(),
                if ds_pool.pool.is_some() { 4 } else { 3 }
            );
        }
        assert_eq!(b.descriptor_recordings(&ds_pool).len(), 2);
        let c = b.object(commands[0], Kind::CommandBuffer).unwrap();
        if round == 0 {
            c.state.set(3);
            assert_ne!(
                invoke(&mut b, &mut m, 129, &[dev, pool, 0]),
                Invocation::Complete(0)
            );
            assert!(b.object(set, Kind::DescriptorSet).is_ok());
            c.state.set(1);
        }
        ok(&mut b, &mut m, 53, &[dev, pools[0], 0]);
        assert_eq!(b.descriptor_recordings(&ds_pool).len(), 1);
        assert_eq!(
            b.object(commands[1], Kind::CommandBuffer)
                .unwrap()
                .state
                .get(),
            1
        );
        ok(&mut b, &mut m, 40, &[dev, commands[1], 0]);
        assert!(b.descriptor_recordings(&ds_pool).is_empty());
    }
    for &command in &commands {
        ok(&mut b, &mut m, 38, &[dev, command, 0]);
        ok(
            &mut b,
            &mut m,
            42,
            &[dev, command, pipeline, 0, 0x3200, 1, 0, 0, 0],
        );
    }
    let sets = [
        m.read_u64(0x3100).unwrap(),
        m.read_u64(0x3108).unwrap(),
        m.read_u64(0x3110).unwrap(),
    ];
    // Remove the middle child, then its moved sibling: both index repairs matter.
    wire(&mut m, 0x3300, &[sets[1]]);
    ok(&mut b, &mut m, 32, &[dev, pool, 0x3300, 1]);
    wire(&mut m, 0x3300, &[sets[2]]);
    ok(&mut b, &mut m, 32, &[dev, pool, 0x3300, 1]);
    ok(&mut b, &mut m, 129, &[dev, pool, 0]);
    for &command in &commands {
        assert_eq!(
            b.object(command, Kind::CommandBuffer).unwrap().state.get(),
            4
        );
    }
    assert!(b.descriptor_recordings(&ds_pool).is_empty());
    for id in sets {
        assert!(b.object(id, Kind::DescriptorSet).is_err());
    }
    assert!(b.pool_children(&ds_pool, Kind::DescriptorSet).is_empty());
    wire(&mut m, 0x3000, &[layout]);
    ok(&mut b, &mut m, 31, &[dev, pool, 0x3000, 1, OUT, 0]);
    let replacement = word(&m);
    assert!(!sets.contains(&replacement));
    for (i, &command) in commands.iter().enumerate() {
        ok(&mut b, &mut m, 37, &[dev, pools[i], command]);
    }
}

thread_local! {
    static UPDATE_NATIVE: Cell<Option<vk::PFN_vkUpdateDescriptorSets>> = const { Cell::new(None) };
    static UPDATE_CALLS: Cell<usize> = const { Cell::new(0) };
}
unsafe extern "system" fn count_descriptor_updates(
    device: vk::Device,
    writes: u32,
    write: *const vk::WriteDescriptorSet<'_>,
    copies: u32,
    copy: *const vk::CopyDescriptorSet<'_>,
) {
    UPDATE_CALLS.with(|c| c.set(c.get() + 1));
    UPDATE_NATIVE.with(|f| unsafe { f.get().unwrap()(device, writes, write, copies, copy) });
}
fn count_updates(b: &mut Backend) {
    let device = Arc::get_mut(b.device.as_mut().unwrap()).unwrap();
    UPDATE_NATIVE.with(|f| f.set(Some(device.native.fp_v1_0().update_descriptor_sets)));
    let handle = device.native.handle();
    device.native = unsafe {
        ash::Device::load_with(
            |name| {
                if name == c"vkUpdateDescriptorSets" {
                    count_descriptor_updates as *const () as *const std::ffi::c_void
                } else {
                    device
                        .instance
                        .native
                        .get_device_proc_addr(handle, name.as_ptr())
                        .map_or(std::ptr::null(), |f| {
                            f as *const () as *const std::ffi::c_void
                        })
                }
            },
            handle,
        )
    };
}
#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_descriptor_batch_calls_driver_once_and_copies_staged_immutable_samplers() {
    let (mut b, mut m, _) = setup();
    let dev = b.device_id;
    count_updates(&mut b);
    let device = b.device.as_ref().unwrap().clone();
    let raw = unsafe {
        device
            .native
            .create_sampler(&vk::SamplerCreateInfo::default(), None)
    }
    .unwrap();
    let sampler = b.put(Kind::Sampler, raw.as_raw(), Vec::new(), 0, 0);
    wire(&mut m, 0x3400, &[sampler]);
    let (immutable_layout, source_pool, source) = descriptor_fixture(&mut b, &mut m, 0, 1, 0x3400);
    let (_layout, _pool, destination) = descriptor_fixture(&mut b, &mut m, 0, 128, 0);
    m.map(0x5000, 0x4000, Permissions::RW).unwrap();
    let mut records = Vec::new();
    for index in 0..96u64 {
        wire(&mut m, 0x4000 + index * 24, &[sampler, 0, 0]);
        records.push([33, dev, destination, 0, index, 1, 0, 0x4000 + index * 24, 0]);
    }
    records.push([216, dev, source, 0, 0, destination, 0, 96, 1]);
    records.push([216, dev, destination, 0, 96, destination, 0, 97, 1]);
    records.push([216, dev, destination, 0, 0, destination, 0, 98, 1]);
    records.push([216, dev, destination, 0, 98, destination, 0, 99, 1]);
    for (i, row) in records.iter().enumerate() {
        wire(&mut m, 0x5000 + i as u64 * 72, row);
    }
    UPDATE_CALLS.with(|c| c.set(0));
    ok(&mut b, &mut m, 250, &[dev, 0x5000, records.len() as u64]);
    let rollback = !crate::acceleration::enabled();
    UPDATE_CALLS.with(|c| assert_eq!(c.get(), if rollback { 100 } else { 1 }));
    let dst = b.object(destination, Kind::DescriptorSet).unwrap();
    for index in 0..100 {
        assert_eq!(
            dst.descriptors().borrow().get((0, index)).unwrap()[0]
                .as_ref()
                .unwrap()
                .raw,
            raw.as_raw()
        );
    }
    let held = Arc::downgrade(&b.object(sampler, Kind::Sampler).unwrap());
    ok(&mut b, &mut m, 93, &[dev, sampler]);
    ok(&mut b, &mut m, 30, &[dev, source_pool]);
    ok(&mut b, &mut m, 24, &[dev, immutable_layout]);
    assert!(
        held.upgrade().is_some(),
        "mutable copy owns the immutable source sampler"
    );
    assert_eq!(dst.descriptors().borrow().resources().count(), 100);
    // Emptying a page removes it from iteration, retaining its allocation for
    // reuse. Removing the first of two pages repairs the dense active index.
    let mut slots = dst.descriptors().borrow_mut();
    let retained = slots.get((0, 97)).unwrap().clone();
    for index in 0..64 {
        slots.put((0, index), [None, None], None);
    }
    assert_eq!(slots.resources().count(), 36);
    for index in 64..100 {
        slots.put((0, index), [None, None], None);
    }
    assert_eq!(slots.resources().count(), 0);
    for index in [127, 0, 64] {
        slots.put((0, index), retained.clone(), None);
    }
    assert_eq!(slots.resources().count(), 3);
    slots.put((0, 127), [None, None], None);
    assert_eq!(slots.resources().count(), 2);
}

// PHASE2_MANUAL_BENCH_BEGIN
#[test]
#[ignore = "manual isolated timing; requires a native Vulkan driver"]
fn phase2_overhead_manual() {
    use std::{hint::black_box, time::Instant};
    let (mut b, mut m, _) = setup();
    let dev = b.device_id;
    let family = b.family as u64;
    let mut ids = Vec::new();
    for _ in 0..4096 {
        ok(&mut b, &mut m, 48, &[dev, 0, OUT]);
        ids.push(word(&m));
    }
    let mut commands = Vec::new();
    ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
    let cp = word(&m);
    for _ in 0..2 {
        ok(&mut b, &mut m, 36, &[dev, cp, OUT, 0]);
        commands.push(b.object(word(&m), Kind::CommandBuffer).unwrap());
    }
    let resources: Vec<_> = ids
        .iter()
        .map(|id| b.object(*id, Kind::Fence).unwrap())
        .collect();
    for resource in &resources {
        for i in [0, 1, 0] {
            commands[i].retain(resource.clone());
        }
    }
    let start = Instant::now();
    for i in 0..2_000_000usize {
        black_box(
            b.object(
                black_box(ids[(i.wrapping_mul(2654435761)) & 4095]),
                Kind::Fence,
            )
            .unwrap(),
        );
    }
    let lookup = start.elapsed().as_nanos() as f64 / 2_000_000.;
    let start = Instant::now();
    for i in 0..100_000usize {
        for cmd in [0, 1, 0] {
            black_box(commands[cmd].retain(black_box(resources[i & 4095].clone())));
        }
    }
    let retain = start.elapsed().as_nanos() as f64 / 300_000.;
    for c in &commands {
        c.deps.borrow_mut().truncate(1);
    }
    let (layout, _pool, set) = descriptor_fixture(&mut b, &mut m, 0, 32, 0);
    wire(&mut m, 0x3000, &[layout]);
    ok(&mut b, &mut m, 25, &[dev, 0x3000, 1, 0, 0, OUT]);
    let pipeline = word(&m);
    ok(&mut b, &mut m, 36, &[dev, cp, OUT, 0]);
    let command = word(&m);
    ok(&mut b, &mut m, 38, &[dev, command, 0]);
    wire(&mut m, 0x3200, &[set]);
    let mut bind = [0; 16];
    bind[..9].copy_from_slice(&[dev, command, pipeline, 0, 0x3200, 1, 0, 0, 0]);
    b.device_call(&mut m, 42, bind).unwrap();
    let start = Instant::now();
    for _ in 0..30_000 {
        b.device_call(&mut m, 42, black_box(bind)).unwrap();
    }
    let bind_ns = start.elapsed().as_nanos() as f64 / 30_000.;
    let raw = unsafe {
        b.device
            .as_ref()
            .unwrap()
            .native
            .create_sampler(&vk::SamplerCreateInfo::default(), None)
    }
    .unwrap();
    let sampler = b.put(Kind::Sampler, raw.as_raw(), Vec::new(), 0, 0);
    for i in 0..32u64 {
        wire(&mut m, 0x4000 + i * 24, &[sampler, 0, 0]);
        wire(
            &mut m,
            0x2200 + i * 72,
            &[33, dev, set, 0, i, 1, 0, 0x4000 + i * 24, 0],
        );
    }
    let mut batch = [0; 16];
    batch[..3].copy_from_slice(&[dev, 0x2200, 32]);
    b.descriptor_batch(&mut m, batch).unwrap();
    let start = Instant::now();
    for _ in 0..2_000 {
        b.descriptor_batch(&mut m, black_box(batch)).unwrap();
    }
    let batch_ns = start.elapsed().as_nanos() as f64 / 2_000.;
    eprintln!("PHASE2_METRICS {{\"lookup_ns\":{lookup},\"retain_interleaved_ns\":{retain},\"bind_ns\":{bind_ns},\"batch32_ns\":{batch_ns},\"object_bytes\":{},\"backend_bytes\":{}}}",std::mem::size_of::<Object>(),std::mem::size_of::<Backend>());
}
// PHASE2_MANUAL_BENCH_END

#[test]
fn compact_envelopes_read_only_present_arguments_and_reject_misaligned_sizes() {
    let mut b = Backend::new();
    let mut m = Memory::default();
    m.map(0x1000, 4096, Permissions::RW).unwrap();
    m.write_array(0x1ff8, 0x1100u64.to_le_bytes()).unwrap();
    assert_eq!(
        b.invoke(&mut m, 79, 0x1ff8, 8).unwrap(),
        Invocation::Complete(0)
    );
    for size in [1, 7, 15, 127, 129, 136, u64::MAX] {
        assert!(matches!(b.invoke(&mut m,1,0,size),Ok(Invocation::Complete(value)) if value!=0));
    }
    assert!(matches!(b.invoke(&mut m,999,u64::MAX,0),Ok(Invocation::Complete(value)) if value!=0));
    assert!(b.instance.is_none());
}

#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_command_tape_snapshots_preflight_merges_end_and_preserves_gpu_bytes() {
    let (mut b, mut m, _) = setup();
    let dev = b.device_id;
    let family = b.family as u64;
    let queue = b.queue_id;
    let (buffer, memory, _) = host_buffer_memory(&mut b, &mut m, 64, false);
    ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
    let pool = word(&m);
    ok(&mut b, &mut m, 36, &[dev, pool, OUT, 0]);
    let command = word(&m);
    ok(&mut b, &mut m, 38, &[dev, command, 0]);
    let header = |op: u64, argc: u64, words: u64| op | (argc << 16) | (words << 32);
    let mut tape = vec![
        header(213, 6, 8),
        dev,
        command,
        buffer,
        0,
        4,
        56,
        0x55667788,
        header(46, 6, 7),
        dev,
        command,
        buffer,
        4,
        4,
        0x11223344,
        header(44, 10, 11),
        dev,
        command,
        vk::PipelineStageFlags::TRANSFER.as_raw() as u64,
        vk::PipelineStageFlags::HOST.as_raw() as u64,
        vk::AccessFlags::TRANSFER_WRITE.as_raw() as u64,
        vk::AccessFlags::HOST_READ.as_raw() as u64,
        0,
        0,
        12,
        0,
        header(39, 2, 3),
        dev,
        command,
    ];
    let mut bad = tape.clone();
    let last = bad.len() - 3;
    bad[last] = header(1, 2, 3);
    wire(&mut m, 0x3000, &bad);
    assert_ne!(
        invoke(
            &mut b,
            &mut m,
            277,
            &[dev, command, 0x3000, tape.len() as u64]
        ),
        Invocation::Complete(0)
    );
    assert_eq!(
        b.object(command, Kind::CommandBuffer)
            .unwrap()
            .deps
            .borrow()
            .len(),
        1
    );
    let scratch = b.command_tape.as_ptr();
    wire(&mut m, 0x3000, &tape);
    m.protect(0x3000, 4096, Permissions::NONE).unwrap();
    let mut args = [0; 16];
    args[..4].copy_from_slice(&[dev, command, 0x3000, tape.len() as u64]);
    assert!(b.invoke_graph(&mut m, 277, args).is_err());
    assert_eq!(
        b.object(command, Kind::CommandBuffer)
            .unwrap()
            .deps
            .borrow()
            .len(),
        1
    );
    m.protect(0x3000, 4096, Permissions::RW).unwrap();
    // A bad later payload is a packet error, never a guest checkpoint/replay.
    bad = tape.clone();
    bad[8] = header(213, 6, 7);
    bad[13] = 4;
    bad[14] = u64::MAX;
    wire(&mut m, 0x3000, &bad);
    assert!(matches!(b.invoke_graph(&mut m,277,args),Ok(Invocation::Complete(value)) if value!=0));
    assert!(
        b.object(command, Kind::CommandBuffer)
            .unwrap()
            .deps
            .borrow()
            .len()
            > 1
    );
    ok(&mut b, &mut m, 40, &[dev, command, 0]);
    ok(&mut b, &mut m, 38, &[dev, command, 0]);
    wire(&mut m, 0x3000, &tape);
    ok(&mut b, &mut m, 277, &args[..4]);
    assert_eq!(
        b.object(command, Kind::CommandBuffer).unwrap().state.get(),
        2
    );
    assert_eq!(
        b.command_tape.as_ptr(),
        scratch,
        "owned snapshot allocation survives faults/reset"
    );
    // Caller storage may change after publication; the driver recorded its bytes.
    tape.fill(0);
    wire(&mut m, 0x3000, &tape);
    ok(&mut b, &mut m, 48, &[dev, 0, OUT]);
    let fence = word(&m);
    wire(&mut m, 0x4000, &[command]);
    wire(&mut m, 0x4100, &[0, 0, 0, 0x4000, 1, 0, 0]);
    ok(&mut b, &mut m, 56, &[dev, queue, 0x4100, 1, fence]);
    let began = std::time::Instant::now();
    while invoke(&mut b, &mut m, 51, &[dev, fence]) != Invocation::Complete(0) {
        assert!(began.elapsed() < std::time::Duration::from_secs(10));
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    m.map(0x6000, 4096, Permissions::RW).unwrap();
    ok(&mut b, &mut m, 17, &[dev, memory, 0, 8, 0x6000]);
    assert_eq!(m.read_u64(0x6000).unwrap(), 0x1122334455667788);
    ok(&mut b, &mut m, 18, &[dev, memory]);
}

thread_local! {
    static FENCE_CREATE:Cell<Option<vk::PFN_vkCreateFence>>=const{Cell::new(None)};
    static FENCE_RESET:Cell<Option<vk::PFN_vkResetFences>>=const{Cell::new(None)};
    static FENCE_DESTROY:Cell<Option<vk::PFN_vkDestroyFence>>=const{Cell::new(None)};
    static FENCE_STATUS:Cell<Option<vk::PFN_vkGetFenceStatus>>=const{Cell::new(None)};
    static FENCE_COUNTS:Cell<(usize,usize,usize)>=const{Cell::new((0,0,0))};
    static FENCE_NOT_READY:Cell<bool>=const{Cell::new(false)};
}
unsafe extern "system" fn fence_create(
    device: vk::Device,
    info: *const vk::FenceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Fence,
) -> vk::Result {
    FENCE_COUNTS.with(|c| {
        let (a, b, d) = c.get();
        c.set((a + 1, b, d));
    });
    FENCE_CREATE.with(|f| unsafe { f.get().unwrap()(device, info, allocator, out) })
}
unsafe extern "system" fn fence_reset(
    device: vk::Device,
    count: u32,
    fences: *const vk::Fence,
) -> vk::Result {
    FENCE_COUNTS.with(|c| {
        let (a, b, d) = c.get();
        c.set((a, b + 1, d));
    });
    FENCE_RESET.with(|f| unsafe { f.get().unwrap()(device, count, fences) })
}
unsafe extern "system" fn fence_destroy(
    device: vk::Device,
    fence: vk::Fence,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    FENCE_COUNTS.with(|c| {
        let (a, b, d) = c.get();
        c.set((a, b, d + 1));
    });
    FENCE_DESTROY.with(|f| unsafe { f.get().unwrap()(device, fence, allocator) })
}
unsafe extern "system" fn fence_status(device: vk::Device, fence: vk::Fence) -> vk::Result {
    if FENCE_NOT_READY.with(Cell::get) {
        return vk::Result::NOT_READY;
    }
    FENCE_STATUS.with(|f| unsafe { f.get().unwrap()(device, fence) })
}
fn observe_fence_calls(b: &mut Backend) {
    let device = Arc::get_mut(b.device.as_mut().unwrap()).unwrap();
    let api = device.native.fp_v1_0();
    FENCE_CREATE.with(|f| f.set(Some(api.create_fence)));
    FENCE_RESET.with(|f| f.set(Some(api.reset_fences)));
    FENCE_DESTROY.with(|f| f.set(Some(api.destroy_fence)));
    FENCE_STATUS.with(|f| f.set(Some(api.get_fence_status)));
    FENCE_COUNTS.with(|c| c.set((0, 0, 0)));
    FENCE_NOT_READY.with(|c| c.set(false));
    let handle = device.native.handle();
    device.native = unsafe {
        ash::Device::load_with(
            |name| match name.to_bytes() {
                b"vkCreateFence" => fence_create as *const () as *const std::ffi::c_void,
                b"vkResetFences" => fence_reset as *const () as *const std::ffi::c_void,
                b"vkDestroyFence" => fence_destroy as *const () as *const std::ffi::c_void,
                b"vkGetFenceStatus" => fence_status as *const () as *const std::ffi::c_void,
                _ => device
                    .instance
                    .native
                    .get_device_proc_addr(handle, name.as_ptr())
                    .map_or(std::ptr::null(), |f| {
                        f as *const () as *const std::ffi::c_void
                    }),
            },
            handle,
        )
    };
}
#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_private_fence_pool_resets_completed_queue_fences_without_recreating() {
    let (mut b, mut m, _) = setup();
    observe_fence_calls(&mut b);
    let dev = b.device_id;
    let queue = b.queue_id;
    for _ in 0..32 {
        ok(&mut b, &mut m, 56, &[dev, queue, 0, 0, 0]);
        let raw = b.submissions.last().unwrap().fence.raw;
        unsafe {
            b.device.as_ref().unwrap().native.wait_for_fences(
                &[vk::Fence::from_raw(raw)],
                true,
                10_000_000_000,
            )
        }
        .unwrap();
        b.collect();
        assert!(b.submissions.is_empty());
    }
    let expected = if b.fence_pool {
        (1, 31, 0)
    } else {
        (32, 0, 32)
    };
    FENCE_COUNTS.with(|c| assert_eq!(c.get(), expected));
    assert_eq!(b.free_private_fences.len(), usize::from(b.fence_pool));
}
#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_logical_completion_keeps_static_snapshot_until_physical_fence_retirement() {
    let (mut b, mut m, _) = setup();
    observe_fence_calls(&mut b);
    let dev = b.device_id;
    let queue = b.queue_id;
    let family = b.family as u64;
    let (buffer, memory, _) = host_buffer_memory(&mut b, &mut m, 64, false);
    let weak = Arc::downgrade(&b.object(buffer, Kind::Buffer).unwrap());
    ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
    let pool = word(&m);
    ok(&mut b, &mut m, 36, &[dev, pool, OUT, 0]);
    let command = word(&m);
    ok(&mut b, &mut m, 38, &[dev, command, 0]);
    ok(
        &mut b,
        &mut m,
        46,
        &[dev, command, buffer, 0, 64, 0x12345678],
    );
    ok(&mut b, &mut m, 39, &[dev, command]);
    wire(&mut m, 0x4000, &[command]);
    wire(&mut m, 0x4100, &[0, 0, 0, 0x4000, 1, 0, 0]);
    ok(&mut b, &mut m, 56, &[dev, queue, 0x4100, 1, 0]);
    let raw = b.submissions[0].fence.raw;
    unsafe {
        b.device.as_ref().unwrap().native.wait_for_fences(
            &[vk::Fence::from_raw(raw)],
            true,
            10_000_000_000,
        )
    }
    .unwrap();
    FENCE_NOT_READY.with(|c| c.set(true));
    b.submissions[0].complete_commands(); // Same transition as a proven final timeline signal.
    b.collect();
    assert_eq!(b.submissions.len(), 1);
    assert!(b.free_private_fences.is_empty());
    ok(&mut b, &mut m, 40, &[dev, command, 0]);
    ok(&mut b, &mut m, 12, &[dev, buffer]);
    ok(&mut b, &mut m, 15, &[dev, memory]);
    assert!(
        weak.upgrade().is_some(),
        "frozen roots outlive reset and logical handle retirement"
    );
    FENCE_NOT_READY.with(|c| c.set(false));
    b.collect();
    assert!(b.submissions.is_empty());
    assert!(
        weak.upgrade().is_none(),
        "physical completion releases the old snapshot"
    );
}
#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_descriptor_snapshot_keys_do_not_pin_stale_resources_and_reuse_unchanged_slots() {
    let (mut b, mut m, _) = setup();
    if !b.summaries {
        return;
    }
    let dev = b.device_id;
    let family = b.family as u64;
    let (layout, _pool, set) = descriptor_fixture(&mut b, &mut m, 0, 1, 0);
    let mut samplers = Vec::new();
    for _ in 0..2 {
        let raw = unsafe {
            b.device
                .as_ref()
                .unwrap()
                .native
                .create_sampler(&vk::SamplerCreateInfo::default(), None)
        }
        .unwrap();
        samplers.push(b.put(Kind::Sampler, raw.as_raw(), Vec::new(), 0, 0));
    }
    wire(&mut m, 0x4000, &[samplers[0], 0, 0]);
    ok(&mut b, &mut m, 33, &[dev, set, 0, 0, 1, 0, 0x4000]);
    wire(&mut m, 0x3000, &[layout]);
    ok(&mut b, &mut m, 25, &[dev, 0x3000, 1, 0, 0, OUT]);
    let pipeline = word(&m);
    ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
    let cp = word(&m);
    ok(&mut b, &mut m, 36, &[dev, cp, OUT, 0]);
    let command = word(&m);
    ok(&mut b, &mut m, 38, &[dev, command, 0]);
    wire(&mut m, 0x3200, &[set]);
    ok(
        &mut b,
        &mut m,
        42,
        &[dev, command, pipeline, 0, 0x3200, 1, 0, 0, 0],
    );
    ok(&mut b, &mut m, 39, &[dev, command]);
    let (_, _, _, _, holds) =
        summary::Capture::new(vec![b.object(command, Kind::CommandBuffer).unwrap()]).into_parts();
    let snapshot = Arc::downgrade(
        &b.object(set, Kind::DescriptorSet)
            .unwrap()
            .descriptors()
            .borrow_mut()
            .snapshot(),
    );
    ok(&mut b, &mut m, 33, &[dev, set, 0, 0, 1, 0, 0x4000]);
    assert!(b
        .object(set, Kind::DescriptorSet)
        .unwrap()
        .descriptors()
        .borrow()
        .snapshot_matches(&snapshot));
    let old = Arc::downgrade(&b.object(samplers[0], Kind::Sampler).unwrap());
    wire(&mut m, 0x4000, &[samplers[1], 0, 0]);
    ok(&mut b, &mut m, 33, &[dev, set, 0, 0, 1, 0, 0x4000]);
    ok(&mut b, &mut m, 93, &[dev, samplers[0]]);
    assert!(old.upgrade().is_some());
    drop(holds);
    assert!(
        old.upgrade().is_none(),
        "memoized scope keys must not keep stale sampler allocations alive"
    );
}

#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_rebegin_replaces_deferred_scope_but_keeps_captured_resources_alive() {
    let (mut b, mut m, _) = setup();
    if !b.summaries {
        return;
    }
    let dev = b.device_id;
    let family = b.family as u64;
    let (first, first_memory, _) = host_buffer_memory(&mut b, &mut m, 64, false);
    let (second, second_memory, _) = host_buffer_memory(&mut b, &mut m, 64, false);
    let weak = Arc::downgrade(&b.object(first, Kind::Buffer).unwrap());
    ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
    let pool = word(&m);
    ok(&mut b, &mut m, 36, &[dev, pool, OUT, 0]);
    let id = word(&m);
    let command = b.object(id, Kind::CommandBuffer).unwrap();
    ok(&mut b, &mut m, 38, &[dev, id, 0]);
    command.retain(b.object(first, Kind::Buffer).unwrap());
    ok(&mut b, &mut m, 39, &[dev, id]);
    let old = summary::Capture::new(vec![command.clone()]);
    assert!(old.scope.contains(first_memory));
    assert!(!old.scope.contains(second_memory));
    // Begin implicitly replaces an executable recording, without explicit Reset.
    ok(&mut b, &mut m, 38, &[dev, id, 0]);
    command.retain(b.object(second, Kind::Buffer).unwrap());
    ok(&mut b, &mut m, 39, &[dev, id]);
    let next = summary::Capture::new(vec![command]);
    assert!(!next.scope.contains(first_memory));
    assert!(next.scope.contains(second_memory));
    assert!(old.scope.contains(first_memory));
    ok(&mut b, &mut m, 12, &[dev, first]);
    ok(&mut b, &mut m, 15, &[dev, first_memory]);
    assert!(weak.upgrade().is_some());
    drop(old);
    assert!(weak.upgrade().is_none());
}

// PHASE4_MANUAL_BENCH_BEGIN
#[test]
#[ignore = "manual isolated actual-submit metadata timing"]
fn phase4_submit_costs_manual() {
    use std::time::Instant;
    for count in [0usize, 256, 1024] {
        let (mut b, mut m, _) = setup();
        let dev = b.device_id;
        let family = b.family as u64;
        let queue = b.queue;
        let mut buffers = Vec::new();
        let (mut stride, mut required, mut bits) = (0, 0, 0u32);
        for i in 0..count {
            ok(&mut b, &mut m, 11, &[dev, 64, 2, OUT]);
            buffers.push(word(&m));
            if i == 0 {
                ok(&mut b, &mut m, 13, &[dev, buffers[0], OUT]);
                required = word(&m);
                let alignment = m.read_u64(OUT + 8).unwrap().max(1);
                stride = required.div_ceil(alignment) * alignment;
                bits = read32(&m, OUT + 16).unwrap();
            }
        }
        if count != 0 {
            let props = b.device.as_ref().unwrap().memory_properties;
            let ty = (0..props.memory_type_count)
                .find(|i| {
                    bits & (1 << i) != 0
                        && props.memory_types[*i as usize].property_flags.contains(
                            vk::MemoryPropertyFlags::HOST_VISIBLE
                                | vk::MemoryPropertyFlags::HOST_COHERENT,
                        )
                })
                .unwrap();
            ok(
                &mut b,
                &mut m,
                14,
                &[
                    dev,
                    stride * (count as u64 - 1) + required,
                    u64::from(ty),
                    OUT,
                ],
            );
            let memory = word(&m);
            for (i, buffer) in buffers.iter().enumerate() {
                ok(
                    &mut b,
                    &mut m,
                    16,
                    &[dev, *buffer, memory, stride * i as u64],
                );
            }
        }
        ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
        let pool = word(&m);
        ok(&mut b, &mut m, 36, &[dev, pool, OUT, 0]);
        let id = word(&m);
        ok(&mut b, &mut m, 38, &[dev, id, 0]);
        let command = b.object(id, Kind::CommandBuffer).unwrap();
        // Isolate retained dependency/scope cost. The native buffer is empty;
        // these real bound buffers model the recorded root set, without timing
        // GPU bandwidth or shader execution alongside host submission metadata.
        let record_start = Instant::now();
        for buffer in buffers {
            command.retain(b.object(buffer, Kind::Buffer).unwrap());
        }
        let record_ns = record_start.elapsed().as_nanos();
        let finalize_start = Instant::now();
        ok(&mut b, &mut m, 39, &[dev, id]);
        let finalize_ns = finalize_start.elapsed().as_nanos();
        let record_total_ns = record_start.elapsed().as_nanos();
        let native = b.device.as_ref().unwrap().clone();
        let raw = [vk::CommandBuffer::from_raw(command.raw)];
        let infos = [vk::SubmitInfo::default().command_buffers(&raw)];
        let (mut submitted_ns, mut total_ns) = (0u128, 0u128);
        for iteration in 0..103 {
            let began = Instant::now();
            let resources = SubmitResources {
                commands: vec![command.clone()],
                semaphores: Vec::new(),
                states: BTreeMap::new(),
                timeline_completion: Vec::new(),
            };
            b.submit_native(&mut m, 0, native.clone(), resources, |fence| unsafe {
                native.with_queue(queue, || native.native.queue_submit(queue, &infos, fence))
            })
            .unwrap();
            let submit_ns = began.elapsed().as_nanos();
            let fence = b.submissions.last().unwrap().fence.raw;
            unsafe {
                native
                    .native
                    .wait_for_fences(&[vk::Fence::from_raw(fence)], true, 10_000_000_000)
            }
            .unwrap();
            b.collect();
            assert!(b.submissions.is_empty());
            if iteration >= 3 {
                submitted_ns += submit_ns;
                total_ns += began.elapsed().as_nanos();
            }
        }
        eprintln!("PHASE4_METRICS {{\"roots\":{count},\"record_ns\":{record_ns},\"finalize_ns\":{finalize_ns},\"record_total_ns\":{record_total_ns},\"submit_ns\":{},\"roundtrip_ns\":{},\"object_bytes\":{},\"backend_bytes\":{},\"submission_bytes\":{}}}",submitted_ns as f64/100.,total_ns as f64/100.,std::mem::size_of::<Object>(),std::mem::size_of::<Backend>(),std::mem::size_of::<Submission>());
    }
}
// PHASE4_MANUAL_BENCH_END

#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_pool_tapes_retain_one_shared_buffer_after_id_removal() {
    for use_tape in [true, false] {
        pool_shared_buffer(use_tape);
    }
}
#[test]
#[ignore = "requires a native Vulkan driver"]
fn hardware_parallel_pools_share_descriptor_interests_and_release_them_on_reset() {
    let (mut b, mut m, _) = setup();
    let dev = b.device_id;
    let family = b.family as u64;
    let (layout, pool, set) = descriptor_fixture(&mut b, &mut m, 6, 1, 0);
    wire(&mut m, 0x3000, &[layout]);
    ok(&mut b, &mut m, 25, &[dev, 0x3000, 1, 0, 0, OUT]);
    let pipeline = word(&m);
    let descriptor_pool = b.object(pool, Kind::DescriptorPool).unwrap();
    let commands: [u64; 4] = std::array::from_fn(|_| {
        ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
        let pool = word(&m);
        ok(&mut b, &mut m, 36, &[dev, pool, OUT]);
        let command = word(&m);
        ok(&mut b, &mut m, 38, &[dev, command, 0]);
        command
    });
    let context = crate::Context::new(b);
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for command in commands {
            let context = &context;
            let barrier = &barrier;
            scope.spawn(move || {
                let mut m = Memory::default();
                m.map(AT, 0x4000, Permissions::RW).unwrap();
                wire(&mut m, 0x3200, &[set]);
                wire(&mut m, AT, &[dev, command, pipeline, 0, 0x3200, 1, 0, 0, 0]);
                barrier.wait();
                for _ in 0..128 {
                    assert_eq!(
                        context.invoke(&mut m, 42, AT, 72, None).0.unwrap(),
                        Invocation::Complete(0)
                    );
                }
                wire(&mut m, AT, &[dev, command]);
                assert_eq!(
                    context.invoke(&mut m, 39, AT, 16, None).0.unwrap(),
                    Invocation::Complete(0)
                );
            });
        }
    });
    // No recording thread remains; inspect membership, then exercise the
    // original exclusive reset path and its link destruction.
    assert_eq!(descriptor_pool.pool.as_ref().unwrap().recordings().len(), 4);
    for (index, command) in commands.into_iter().enumerate() {
        wire(&mut m, AT, &[dev, command, 0]);
        assert_eq!(
            context.invoke(&mut m, 40, AT, 24, None).0.unwrap(),
            Invocation::Complete(0)
        );
        assert_eq!(
            descriptor_pool.pool.as_ref().unwrap().recordings().len(),
            3 - index
        );
    }
}
fn pool_shared_buffer(use_tape: bool) {
    let (mut b, mut m, _) = setup();
    let dev = b.device_id;
    let queue = b.queue_id;
    let family = b.family as u64;
    let (buffer, memory, _) = host_buffer_memory(&mut b, &mut m, 64, false);
    let commands: [u64; 4] = std::array::from_fn(|_| {
        ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
        let pool = word(&m);
        ok(&mut b, &mut m, 36, &[dev, pool, OUT]);
        let command = word(&m);
        ok(&mut b, &mut m, 38, &[dev, command, 0]);
        command
    });
    let context = crate::Context::new(b);
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for (index, command) in commands.into_iter().enumerate() {
            let context = &context;
            let barrier = &barrier;
            scope.spawn(move || {
                let mut m = Memory::default();
                m.map(AT, 0x4000, Permissions::RW).unwrap();
                let h = |op: u64, n: u64, length: u64| op | (n << 16) | (length << 32);
                let tape = [
                    h(46, 6, 7),
                    dev,
                    command,
                    buffer,
                    index as u64 * 4,
                    4,
                    0x10203040 + index as u64,
                    h(44, 10, 11),
                    dev,
                    command,
                    vk::PipelineStageFlags::TRANSFER.as_raw() as u64,
                    vk::PipelineStageFlags::HOST.as_raw() as u64,
                    vk::AccessFlags::TRANSFER_WRITE.as_raw() as u64,
                    vk::AccessFlags::HOST_READ.as_raw() as u64,
                    0,
                    0,
                    12,
                    0,
                    h(39, 2, 3),
                    dev,
                    command,
                ];
                let (op, size) = if use_tape {
                    wire(&mut m, 0x3000, &tape);
                    wire(&mut m, AT, &[dev, command, 0x3000, tape.len() as u64]);
                    (277, 32)
                } else {
                    let mut rows = [0u64; 34];
                    rows[0] = 46;
                    rows[1..7].copy_from_slice(&tape[1..7]);
                    rows[17] = 44;
                    rows[18..28].copy_from_slice(&tape[8..18]);
                    wire(&mut m, 0x3000, &rows);
                    wire(&mut m, AT, &[dev, command, 0x3000, 2, 0x3800, 8]);
                    (276, 48)
                };
                barrier.wait();
                assert_eq!(
                    context.invoke(&mut m, op, AT, size, None).0.unwrap(),
                    Invocation::Complete(0)
                );
                if !use_tape {
                    wire(&mut m, AT, &[dev, command]);
                    assert_eq!(
                        context.invoke(&mut m, 39, AT, 16, None).0.unwrap(),
                        Invocation::Complete(0)
                    );
                }
            });
        }
    });
    let call = |m: &mut Memory, op, args: &[u64]| {
        wire(m, AT, args);
        assert_eq!(
            context
                .invoke(m, op, AT, args.len() as u64 * 8, None)
                .0
                .unwrap(),
            Invocation::Complete(0)
        );
    };
    // Only recorded dependencies keep this native buffer alive from here.
    call(&mut m, 12, &[dev, buffer]);
    wire(&mut m, 0x4000, &commands);
    wire(&mut m, 0x4100, &[0, 0, 0, 0x4000, 4, 0, 0]);
    call(&mut m, 48, &[dev, 0, OUT]);
    let fence = word(&m);
    call(&mut m, 56, &[dev, queue, 0x4100, 1, fence]);
    let start = std::time::Instant::now();
    loop {
        wire(&mut m, AT, &[dev, fence]);
        if context.invoke(&mut m, 51, AT, 16, None).0.unwrap() == Invocation::Complete(0) {
            break;
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    m.map(0x6000, 4096, Permissions::RW).unwrap();
    call(&mut m, 17, &[dev, memory, 0, 16, 0x6000]);
    for i in 0..4 {
        assert_eq!(read32(&m, 0x6000 + i * 4).unwrap(), 0x10203040 + i as u32);
    }
    call(&mut m, 18, &[dev, memory]);
}

#[cfg(windows)]
#[test]
#[ignore = "requires a native Windows Vulkan driver; exercises the original BAR heap"]
fn hardware_windows_buffers_preserve_native_memory_types_and_map_bar() {
    let (mut b, mut m, _) = setup();
    let device = b.device_id;
    let native = b.device.as_ref().unwrap().clone();
    for usage in [3, 0xff] {
        let info = vk::BufferCreateInfo::default()
            .size(1 << 20)
            .usage(vk::BufferUsageFlags::from_raw(usage));
        let original = unsafe { native.native.create_buffer(&info, None) }.unwrap();
        let expected = unsafe { native.native.get_buffer_memory_requirements(original) };
        unsafe { native.native.destroy_buffer(original, None) };
        ok(
            &mut b,
            &mut m,
            11,
            &[device, 1 << 20, u64::from(usage), OUT],
        );
        let buffer = word(&m);
        ok(&mut b, &mut m, 13, &[device, buffer, OUT]);
        assert_eq!(word(&m), expected.size);
        assert_eq!(m.read_u64(OUT + 8).unwrap(), expected.alignment);
        assert_eq!(read32(&m, OUT + 16).unwrap(), expected.memory_type_bits);
        let bar = (0..native.memory_properties.memory_type_count).find(|i| {
            expected.memory_type_bits & (1 << i) != 0
                && native.memory_properties.memory_types[*i as usize]
                    .property_flags
                    .contains(
                        vk::MemoryPropertyFlags::DEVICE_LOCAL
                            | vk::MemoryPropertyFlags::HOST_VISIBLE,
                    )
        });
        if let Some(ty) = bar {
            ok(
                &mut b,
                &mut m,
                14,
                &[device, expected.size, u64::from(ty), OUT],
            );
            let memory = word(&m);
            ok(&mut b, &mut m, 16, &[device, buffer, memory, 0]);
            m.map(0x10000, expected.size, Permissions::RW).unwrap();
            ok(
                &mut b,
                &mut m,
                17,
                &[
                    device,
                    memory,
                    0,
                    expected.size,
                    0x10000,
                    shared_memory::MAP_SHARED,
                ],
            );
            m.write_array(0x10000, 0x1234_5678u64.to_le_bytes())
                .unwrap();
            let allocation = b.object(memory, Kind::Memory).unwrap();
            let ptr = allocation.mapped.get() as *const u64;
            if b.mappings[&memory].direct {
                assert_eq!(unsafe { ptr.read_volatile() }, 0x1234_5678);
            }
            eprintln!(
                "original BAR type={ty} bits={:#x} direct={}",
                expected.memory_type_bits, b.mappings[&memory].direct
            );
            ok(&mut b, &mut m, 18, &[device, memory]);
            m.unmap(0x10000, expected.size).unwrap();
            ok(&mut b, &mut m, 15, &[device, memory]);
        }
        ok(&mut b, &mut m, 12, &[device, buffer]);
    }
}

#[test]
#[ignore = "requires a native Vulkan coherent-memory driver"]
fn hardware_mapping_plans_follow_recording_lifetime_and_pending_readback() {
    let (mut b, mut m, _) = setup();
    let (dev, queue, family) = (b.device_id, b.queue_id, b.family as u64);
    let (buf, mem, _) = host_buffer_memory(&mut b, &mut m, 4096, false);
    m.map(0x6000, 4096, Permissions::RW).unwrap();
    ok(&mut b, &mut m, 17, &[dev, mem, 0, 4096, 0x6000]);
    ok(&mut b, &mut m, 34, &[dev, family, 2, OUT]);
    let pool = word(&m);
    ok(&mut b, &mut m, 36, &[dev, pool, OUT, 0]);
    let command = word(&m);
    ok(&mut b, &mut m, 38, &[dev, command, 0]);
    ok(
        &mut b,
        &mut m,
        46,
        &[dev, command, buf, 0, 4096, 0x51515151],
    );
    ok(
        &mut b,
        &mut m,
        44,
        &[dev, command, 4096, 16384, 4096, 8192, 0, 0, 6],
    );
    ok(&mut b, &mut m, 39, &[dev, command]);
    wire(&mut m, 0x4000, &[command, 1]);
    wire(&mut m, 0x4100, &[0, 0, 0, 0x4000, 1, 0, 0, 0, 0]);
    let mut args = [0; 16];
    args[..4].copy_from_slice(&[dev, queue, 0x4100, 1]);
    let expected: Vec<_> = [mem, 0, 0, 4096]
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .collect();
    for op in [52, 56, 120, 271] {
        let mut a = args;
        if op == 52 {
            a[2] = 0x4000;
        }
        assert_eq!(b.mapping_inputs(&m, op, a, 31), None);
        assert_eq!(b.mapping_inputs(&m, op, a, 32).unwrap(), expected);
    }
    assert!(b.submissions.is_empty());
    assert!(b.mapping_inputs(&m, 51, args, 32).unwrap().is_empty());
    ok(&mut b, &mut m, 56, &args[..4]);
    for op in [51, 119, 201, 202, 222] {
        assert_eq!(b.mapping_inputs(&m, op, args, 32).unwrap(), expected);
    }
    assert_eq!(b.submissions.len(), 1);
    let raw = b.submissions[0].fence.raw;
    unsafe {
        b.device.as_ref().unwrap().native.wait_for_fences(
            &[vk::Fence::from_raw(raw)],
            true,
            10_000_000_000,
        )
    }
    .unwrap();
    b.collect();
    b.coherent_download(&mut m).unwrap();
    assert_eq!(read32(&m, 0x6000).unwrap(), 0x51515151);
    assert!(b.mapping_inputs(&m, 51, args, 32).unwrap().is_empty());
    ok(&mut b, &mut m, 40, &[dev, command, 0]);
    ok(&mut b, &mut m, 38, &[dev, command, 0]);
    ok(&mut b, &mut m, 39, &[dev, command]);
    assert!(b.mapping_inputs(&m, 56, args, 32).unwrap().is_empty());
    ok(&mut b, &mut m, 18, &[dev, mem]);
    ok(&mut b, &mut m, 35, &[dev, pool]);
    ok(&mut b, &mut m, 12, &[dev, buf]);
    ok(&mut b, &mut m, 15, &[dev, mem]);
}

#[test]
#[ignore = "requires a native Vulkan coherent-memory driver"]
fn hardware_pinned_view_merges_partial_ranges_without_a_wire_snapshot() {
    struct Ram(trames_memory::SharedMapping);
    impl crate::transport::GuestRam for Ram {
        fn pin_buffer(
            &self,
            token: u64,
            offset: u64,
            len: usize,
        ) -> Option<trames_memory::SharedMapping> {
            assert_eq!((token, offset, len), (7, 65536, self.0.allocation_len()));
            Some(self.0.clone())
        }
        fn read_range(&self, _: u64, _: &mut [u8]) -> bool {
            unreachable!()
        }
        fn write_range(&self, _: u64, _: &[u8]) -> bool {
            unreachable!()
        }
    }
    let (mut b, mut m, _) = setup();
    let dev = b.device_id;
    let (buf, mem, _) = host_buffer_memory(&mut b, &mut m, 8192, false);
    let size = 8192usize.next_multiple_of(trames_memory::host_mapping_granule());
    let mut bytes = vec![0x5a; size];
    let view = bytes.as_mut_ptr();
    // SAFETY: the mock pin owns initialized storage for the entire mapping.
    let pages = unsafe { trames_memory::SharedMapping::from_allocation(view, size, bytes) };
    b.staged_only = true;
    b.guest_ram = Some(Arc::new(Ram(pages)));
    m.map(0x10000, 8192, Permissions::RW).unwrap();
    ok(
        &mut b,
        &mut m,
        17,
        &[dev, mem, 64, 8000, 0x10040, 0, 0, 0, 7, 65536],
    );
    assert!(b.mappings[&mem].coherent.as_ref().unwrap().pinned());
    // Queue dispatch and completion have no serialized CPU view.
    m.unmap(0x10000, 8192).unwrap();
    let native = b.mappings[&mem].memory.mapped.get() as *mut u8;
    let scope = coherent::Scope::resources(&[b.object(buf, Kind::Buffer).unwrap()]);
    b.coherent_submitted(&scope);
    let mut args = [0; 16];
    args[0] = dev;
    assert!(b.mapping_inputs(&m, 51, args, 32).unwrap().is_empty());
    // SAFETY: both allocations stay mapped and no device work is in flight.
    unsafe {
        assert_eq!(view.add(63).read(), 0x5a);
        assert_eq!(view.add(8064).read(), 0x5a);
        let cpu = view.add(4095).read() ^ 1;
        let gpu = native.add(4096).read_volatile() ^ 2;
        view.add(4095).write(cpu);
        native.add(4096).write_volatile(gpu);
        b.coherent_download(&mut m).unwrap();
        assert_eq!(view.add(4095).read(), cpu);
        assert_eq!(view.add(4096).read(), gpu);
        b.coherent_sync_scope(&mut m, &scope, true).unwrap();
        assert_eq!(native.add(4095).read_volatile(), cpu);
        assert_eq!(native.add(4096).read_volatile(), gpu);
    }
    ok(&mut b, &mut m, 18, &[dev, mem]);
    assert_eq!(b.shadow_mappings, 0);
    ok(&mut b, &mut m, 12, &[dev, buf]);
    ok(&mut b, &mut m, 15, &[dev, mem]);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a Linux Vulkan driver with importable coherent linear images"]
fn hardware_linux_gralloc_clear_survives_fd_and_memory_release() {
    gralloc_clear(65, 37);
}
#[cfg(target_os = "android")]
#[test]
#[ignore = "requires Android hardware buffer import"]
fn hardware_android_gralloc_clear_survives_fd_and_memory_release() {
    gralloc_clear(65, 37);
    gralloc_clear(1024, 768);
}
#[cfg(any(target_os = "android", target_os = "linux"))]
fn gralloc_clear(width: u64, height: u64) {
    use trames_graphics::{Image, ImageFds, NativeHandle};
    use trames_shared::io;
    #[derive(Default)]
    struct Files(std::sync::Mutex<Option<Arc<dyn Image>>>);
    impl ImageFds for Files {
        fn lookup(&self, fd: u32) -> io::Result<Arc<dyn Image>> {
            assert_eq!(fd, 7);
            self.0
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| io::Error::from_raw_os_error(9))
        }
        fn insert(&self, image: Arc<dyn Image>) -> io::Result<u32> {
            assert!(self.0.lock().unwrap().replace(image).is_none());
            Ok(7)
        }
        fn close(&self, fd: u32) {
            assert_eq!(fd, 7);
            self.0.lock().unwrap().take();
        }
    }

    let files = Arc::new(Files::default());
    let (mut b, mut m, _) = setup_with(Backend::new().with_native_images());
    b.authenticate_images(Some(files.clone()));
    let device = b.device_id;
    assert_ne!(b.capabilities.bits & external::CAPABILITY, 0);
    #[cfg(target_os = "android")]
    assert_eq!(b.capabilities.bits & zink::IMAGELESS, 0);
    for format in [37, 44] {
        ok(&mut b, &mut m, 272, &[format, width, height, OUT]);
        let plane = files.lookup(7).unwrap();
        let info = plane.info();
        let texture = trames_graphics::Context::display_texture(plane.as_ref()).unwrap();
        #[cfg(target_os = "android")]
        let NativeHandle::Android(display) = texture.native_handle() else {
            panic!("missing AHB")
        };
        #[cfg(target_os = "linux")]
        let NativeHandle::Linear(display) = texture.native_handle() else {
            panic!("missing display plane")
        };
        let mut create = |pitch| {
            for (i, v) in [0u64, 0, 0, 512, 0, pitch, 0, 1].iter().enumerate() {
                m.write_array(0x2800 + i as u64 * 8, v.to_le_bytes())
                    .unwrap();
            }
            ok(
                &mut b,
                &mut m,
                60,
                &[
                    device,
                    format,
                    width,
                    height,
                    23,
                    OUT,
                    0,
                    0x2800,
                    u64::MAX - 1,
                ],
            );
            word(&m)
        };
        let image = create(info.pitch);
        ok(&mut b, &mut m, 62, &[device, image, OUT]);
        let ty = read32(&m, OUT + 16).unwrap().trailing_zeros();
        ok(
            &mut b,
            &mut m,
            14,
            &[device, info.size, ty.into(), OUT, 0, 2, image, 8, 512],
        );
        let memory = word(&m);
        assert!(files.lookup(7).is_err());
        assert_ne!(
            invoke(&mut b, &mut m, 63, &[device, image, memory, 4]),
            Invocation::Complete(0)
        );
        ok(&mut b, &mut m, 63, &[device, image, memory, 0]);
        assert_ne!(
            invoke(&mut b, &mut m, 63, &[device, image, memory, 0]),
            Invocation::Complete(0)
        );
        ok(&mut b, &mut m, 15, &[device, memory]);
        let target = vk::Image::from_raw(b.object(image, Kind::Image).unwrap().raw);
        let d = &b.device.as_ref().unwrap().native;
        // SAFETY: this test owns the device queue. The bound image retains
        // its allocation until the command completes and the image is deleted.
        unsafe {
            let pool = d
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default().queue_family_index(b.family),
                    None,
                )
                .unwrap();
            let cmd = d
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .unwrap()[0];
            d.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())
                .unwrap();
            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            let [src, dst] =
                external::families(vk::QUEUE_FAMILY_FOREIGN_EXT.into(), b.family.into());
            #[cfg(target_os = "android")]
            assert_eq!([src, dst], [vk::QUEUE_FAMILY_FOREIGN_EXT, b.family]);
            let barrier = vk::ImageMemoryBarrier::default()
                .image(target)
                .subresource_range(range)
                .src_queue_family_index(src)
                .dst_queue_family_index(dst)
                .new_layout(vk::ImageLayout::GENERAL)
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                Default::default(),
                &[],
                &[],
                &[barrier],
            );
            d.cmd_clear_color_image(
                cmd,
                target,
                vk::ImageLayout::GENERAL,
                &vk::ClearColorValue {
                    float32: [1., 0., 0., 1.],
                },
                &[range],
            );
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                Default::default(),
                &[],
                &[],
                &[barrier
                    .src_queue_family_index(dst)
                    .dst_queue_family_index(src)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ)],
            );
            d.end_command_buffer(cmd).unwrap();
            d.queue_submit(
                b.queue,
                &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                vk::Fence::null(),
            )
            .unwrap();
            d.queue_wait_idle(b.queue).unwrap();
            d.destroy_command_pool(pool, None);
        }
        ok(&mut b, &mut m, 61, &[device, image]);
        #[cfg(target_os = "linux")]
        drop(plane);
        drop(texture);
        let expected = if format == 37 {
            [255u8, 0, 0, 255]
        } else {
            [0u8, 0, 255, 255]
        };
        #[cfg(target_os = "android")]
        {
            let mut pixels = vec![0; info.size as usize];
            plane.transfer(0, &mut pixels, false).unwrap();
            for row in pixels.chunks_exact(info.pitch as usize) {
                assert!(row[..width as usize * 4]
                    .chunks_exact(4)
                    .all(|p| p == expected));
            }
            // Overwrite just the staging pages outside a lock. The next
            // acquire must read the committed Android buffer, not stale pages.
            let page = plane.cpu_source(0, 4096).unwrap();
            let mut marker = [17, 29, 41, 255];
            plane.transfer(0, &mut marker, true).unwrap();
            page.write(0, &[0; 4]).unwrap();
            plane.cpu_access(true).unwrap();
            assert!(plane.cpu_access(true).is_err());
            let mut actual = [0; 4];
            page.read(0, &mut actual).unwrap();
            assert_eq!(actual, marker);
            plane.cpu_access(false).unwrap();
            assert!(plane.cpu_access(false).is_err());
            let weak = Arc::downgrade(&plane.android_buffer().unwrap());
            drop(plane);
            assert!(Arc::ptr_eq(&display, &weak.upgrade().unwrap()));
            drop(display);
            assert!(weak.upgrade().is_none());
        }
        #[cfg(target_os = "linux")]
        for y in 0..height {
            let offset = (y * display.info.pitch + (width - 1) * 4) as usize;
            // SAFETY: display retains the original mapping, and GPU writes have completed.
            assert_eq!(
                unsafe {
                    display
                        .mapping
                        .pointer()
                        .add(offset)
                        .cast::<[u8; 4]>()
                        .read()
                },
                expected
            );
        }
    }
}
