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
    let mut b = Backend::new();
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
    let page_skip = std::env::var("TRAMES_VULKAN_COHERENT_PAGE_SKIP")
        .map_or(true, |v| !matches!(v.as_str(), "0" | "false" | "off"));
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
    assert!(trames_memory::CpuMemory::data_page_identity(&m, 0x10001).is_some());
    let view = m.parallel_view(&mut Default::default()).unwrap();
    assert!(trames_memory::CpuMemory::data_page_identity(&view, 0x10000).is_none());
    drop(view);
    m.commit_parallel().unwrap();
    ok(&mut b, &mut m, 18, &[dev, memory]);
    assert_eq!(b.shadow_mappings, 0);
}
