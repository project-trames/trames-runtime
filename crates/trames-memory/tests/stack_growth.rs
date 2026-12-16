// SPDX-License-Identifier: GPL-3.0-or-later
use std::sync::{
    atomic::{AtomicU64, Ordering::Relaxed},
    Arc,
};
use trames_memory::{
    parallel::Registry,
    regions::{initial_stack, Change, RegionLayout, StackLimits, GUARD},
    Access, CpuMemory, Memory, MemoryError, PageFault, Permissions, PAGE_SIZE as P,
};
const TOP: u64 = 1 << 30;
struct Limits(AtomicU64, AtomicU64);
impl StackLimits for Limits {
    fn bounds(&self) -> (u64, u64) {
        (self.0.load(Relaxed), self.1.load(Relaxed))
    }
}
fn limits() -> Arc<Limits> {
    Arc::new(Limits((8 << 20).into(), u64::MAX.into()))
}
fn pending(e: MemoryError) -> PageFault {
    match e {
        MemoryError::Pending(p) => p,
        e => panic!("expected page wait, got {e:?}"),
    }
}
#[test]
fn argument_pages_growth_soft_limit_and_guard_are_independent() {
    let start = TOP - 4 * P;
    assert_eq!(initial_stack(TOP, start + 16, 8 << 20), start - 131072..TOP);
    assert_eq!(initial_stack(TOP, start + 16, 3 * P), start..TOP);
    assert_eq!(initial_stack(TOP, start + 16, 6 * P - 1), TOP - 5 * P..TOP);
    let mut layout = RegionLayout::default();
    layout.install_stack(start..TOP);
    let fault = start - 8 * P;
    for (gap, p, allowed) in [
        (GUARD, Permissions::RW, true),
        (GUARD - P, Permissions::R, false),
        (0, Permissions::NONE, true),
    ] {
        let mut child = layout.clone();
        let end = fault - gap;
        child.change(end - P..end, Change::Anonymous(p), 2).unwrap();
        assert_eq!(child.grow_stack(fault + 1, 12 * P - 1, u64::MAX), None);
        assert_eq!(child.grow_stack(fault + 1, 12 * P, 13 * P - 1), None);
        assert_eq!(
            child.grow_stack(fault + 1, 12 * P, 13 * P).is_some(),
            allowed
        );
        assert_eq!(
            child.stack_at(TOP - 1).unwrap().start,
            if allowed { fault } else { start }
        );
    }
    layout
        .change(
            fault + P..fault + 2 * P,
            Change::Anonymous(Permissions::NONE),
            2,
        )
        .unwrap();
    assert_eq!(layout.grow_stack(fault, u64::MAX, u64::MAX), None);
}
#[test]
fn same_mm_faults_follow_the_issuers_live_policy_and_coalesce() {
    let mut mm = Memory::default();
    mm.map_initial_stack(TOP - P, P).unwrap();
    let report = mm.memory_report();
    let mut registry = Registry::default();
    let a = TOP - (48 << 20);
    let policy = limits();
    let mut v = mm.parallel_view(&mut registry).unwrap();
    v.bind_stack_limits(policy.clone());
    let mut other = v.clone();
    other.bind_stack_limits(limits());
    assert_eq!(v.read_array::<1>(a), Err(MemoryError::Unmapped(a)));
    policy.0.store(u64::MAX, Relaxed);
    let fault = pending(v.write_array(a, [42]).unwrap_err());
    let read = pending(v.read_array::<1>(a + 1).unwrap_err());
    assert!(Arc::ptr_eq(&fault.wait, &read.wait));
    assert_eq!(other.read_array::<1>(a), Err(MemoryError::Unmapped(a)));
    assert_eq!(report.vm_sizes().stack, P);
    drop((v, other));
    mm.commit_parallel().unwrap();
    policy.1.store(48 << 20, Relaxed);
    assert!(mm.activate_proc_reads() && fault.wait.ready());
    assert_eq!(report.vm_sizes().stack, 48 << 20);
    assert_eq!(report.resident_bytes(), 0);
    let mut v = mm.parallel_view(&mut registry).unwrap();
    v.bind_stack_limits(policy);
    v.write_array(a, [42]).unwrap();
    assert_eq!(v.read_array::<1>(a), Ok([42]));
    assert_eq!(v.read_array::<1>(a - 1), Err(MemoryError::Unmapped(a - 1)));
    drop(v);
    mm.commit_parallel().unwrap();
    assert_eq!(mm.read_array::<1>(a), Ok([42]));
    assert_eq!(report.resident_bytes(), P as usize);
}
#[test]
fn hardware_fault_revalidates_limits_and_unmaps_before_publication() {
    for unmap in [false, true] {
        let mut mm = Memory::default();
        mm.map_initial_stack(TOP - P, P).unwrap();
        mm.prepare_hardware().unwrap();
        let mut registry = Registry::default();
        registry.use_hardware();
        let mut v = mm.parallel_view(&mut registry).unwrap();
        v.enable_hardware();
        let policy = limits();
        v.bind_stack_limits(policy.clone());
        let a = TOP - 3 * P + 7;
        let fault = v.with_mapping_read(|view| {
            // SAFETY: sole installer in the mapping read scope. No physical
            // export may take place before the missing VMA has been extended.
            let err = unsafe {
                view.admit_hardware_page(a, Access::Write, |_| unreachable!(), |_| unreachable!())
            }
            .err()
            .unwrap();
            pending(err)
        });
        assert_eq!(fault.address, a);
        drop(v);
        mm.commit_parallel().unwrap();
        if unmap {
            mm.unmap(TOP - P, P).unwrap();
        } else {
            policy.0.store(P, Relaxed);
        }
        assert!(mm.activate_proc_reads() && fault.wait.ready());
        let mut v = mm.parallel_view(&mut registry).unwrap();
        v.bind_stack_limits(policy);
        assert_eq!(v.read_array::<1>(a), Err(MemoryError::Unmapped(a)));
    }
}
#[test]
fn removal_protection_fork_and_anonymous_replacement_preserve_vma_identity() {
    let mut mm = Memory::default();
    mm.map_initial_stack(TOP - 8 * P, 8 * P).unwrap();
    mm.protect(TOP - 8 * P, 2 * P, Permissions::R).unwrap();
    assert!(mm.expand_stack(TOP - 9 * P, 3 * P, u64::MAX));
    assert!(matches!(
        mm.write_array(TOP - 9 * P, [0]),
        Err(MemoryError::Permission { .. })
    ));
    mm.unmap(TOP - 9 * P, P).unwrap();
    assert!(mm.expand_stack(TOP - 9 * P, 3 * P, u64::MAX));
    let mut child = mm.clone();
    child.map_fixed(TOP - 9 * P, P, Permissions::RW).unwrap();
    assert!(!child.expand_stack(TOP - 10 * P, u64::MAX, u64::MAX));
    assert!(mm.expand_stack(TOP - 10 * P, u64::MAX, u64::MAX));
    assert_eq!(mm.memory_report().vm_sizes().stack, 10 * P);
    assert_eq!(child.memory_report().vm_sizes().stack, 8 * P);
}
