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
