// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the real raw access implementation in the integer-only images.
use core::hint::black_box;
use trames_kernel::raw;

// Exercise the production hardware-only RAM adapter directly until the
// rest of trames-memory can link without its Hosted lock implementations.
#[path = "../../../../crates/trames-memory/src/mmu/checked.rs"]
mod checked;
use checked as host;
use checked::WINDOW;
const P: usize = 4096;
#[path = "../../../../crates/trames-memory/src/mmu/physical.rs"]
mod physical;
fn physical_slots() {
    let pool = physical::Pool::default();
    let first = pool.slot(7, 0x1000).unwrap();
    first.initialize(&[21; P]);
    pool.prune();
    let next = pool.slot(7, 0x1000).unwrap();
    next.initialize_zero();
    assert_ne!(first.pointer(), next.pointer());
    // SAFETY: the two full frames are initialized and independently retained.
    unsafe {
        assert_eq!(raw::read_array::<8>(first.pointer()), [21; 8]);
        assert_eq!(raw::read_array::<8>(next.pointer()), [0; 8]);
    }
}

fn physical_frames() {
    use checked::{CpuMapping, Mapping, WINDOW};
    assert_eq!(WINDOW, 4096);
    assert!(checked::page_size().is_none());
    let first = alloc::sync::Arc::new(Mapping::new().unwrap());
    let second = Mapping::new().unwrap();
    let retained = first.clone();
    first.retain_slot(0);
    let (address, size) = first.native_allocation();
    drop(first);
    assert_eq!(size, WINDOW);
    assert!(address.addr().is_multiple_of(WINDOW));
    assert_ne!(address, second.kernel.as_ptr());
    // SAFETY: both owners are live, all bytes initialized and disjoint.
    unsafe {
        assert!(!checked::access::access::<8>(
            false,
            address,
            second.kernel.as_ptr()
        ));
        for index in (0..size).step_by(8) {
            assert_eq!(raw::read_array::<8>(address.add(index)), [0; 8]);
            raw::write_array(address.add(index), [0x9d; 8]);
        }
        assert_eq!(raw::read_array::<8>(second.kernel.as_ptr()), [0; 8]);
        assert_eq!(raw::read_array::<8>(address.add(size - 8)), [0x9d; 8]);
    }
    retained.release_slot(0);
    if let Some(cpu) = CpuMapping::new() {
        // The checked deployment must never publish a CPU alias.
        panic!(
            "unexpected alias {:?} {} {}",
            cpu.cpu,
            cpu.alias(0, &second, 0, WINDOW),
            cpu.protect(0, WINDOW, true, false)
        );
    }
}

pub fn probe() {
    let before = super::arena::remaining();
    let input = core::array::from_fn::<_, 288, _>(|i| (i * 53) as u8);
    for n in 0..=257 {
        let mut bytes = [0x5a; 288];
        let dest = bytes.as_mut_ptr();
        // SAFETY: disjoint buffers with an initialized source, unaligned
        // endpoints and room for the full span and both sentinel bytes.
        unsafe { raw::copy(input.as_ptr().add(3), dest.add(7), black_box(n)) }
        assert_eq!(bytes[6], 0x5a);
        assert_eq!(bytes[n + 7], 0x5a);
        assert_eq!(&bytes[7..7 + n], &input[3..3 + n]);
        for (src, dst) in [(3, 7), (7, 3), (9, 9)] {
            let mut bytes = input;
            let p = bytes.as_mut_ptr();
            // SAFETY: both ranges stay within bytes, including overlaps.
            unsafe { raw::move_bytes(p.add(src), p.add(dst), black_box(n)) }
            assert_eq!(&bytes[..dst], &input[..dst]);
            assert_eq!(&bytes[dst..dst + n], &input[src..src + n]);
            assert_eq!(&bytes[dst + n..], &input[dst + n..]);
        }
    }
    let mut words = [0u64; 4];
    let p = words.as_mut_ptr().cast::<u8>();
    // SAFETY: the word array supplies aligned retained publication cells.
    unsafe {
        raw::write_array(p.add(3), [0x31; 16]);
        assert_eq!(raw::read_array::<16>(p.add(3)), [0x31; 16]);
        raw::store_release_u16(p.add(14), 0x7832);
        raw::store_release_u32(p.add(16), 0x7654_3210);
        raw::store_release_u64(p.add(24), 0x1234_5678_abcd_9876);
        assert_eq!(raw::load_acquire_u16(p.add(14)), 0x7832);
        assert_eq!(raw::load_acquire_u32(p.add(16)), 0x7654_3210);
        assert_eq!(raw::load_acquire_u64(p.add(24)), 0x1234_5678_abcd_9876);
    }
    assert_eq!(before, super::arena::remaining());
    physical_frames();
    physical_slots();
}
