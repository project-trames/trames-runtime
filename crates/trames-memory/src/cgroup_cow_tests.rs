// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{CpuMemory, Memory, Permissions};

const BASE: u64 = 0x40000;
const PAGE: usize = PAGE_SIZE as usize;

fn resident() -> Memory {
    let mut memory = Memory::default();
    memory.map(BASE, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    memory.write_array(BASE, [7]).unwrap();
    memory
}

#[test]
fn fork_shares_physical_ownership_and_only_cow_charges_the_writer() {
    for mechanism in 0..3 {
        let a = MemoryCgroup::new(None);
        let b = MemoryCgroup::new(None);
        a.set_limit(PAGE);
        b.set_limit(0);
        let target = Arc::new(CgroupMemoryTarget::default());
        let _scope = target.scope();
        target.set(Some(a.clone()));
        let parent = resident();
        let mut child = parent.try_fork().unwrap();
        assert_eq!(a.current(), PAGE);
        assert_eq!(child.resident_bytes(), PAGE);
        target.set(Some(b.clone()));
        assert_eq!(child.read_array::<1>(BASE), Ok([7]));
        assert_eq!(child.write_array(BASE, [9]), Err(MemoryError::Limit));
        assert_eq!(parent.read_array::<1>(BASE), Ok([7]));
        assert_eq!(child.read_array::<1>(BASE), Ok([7]));
        assert_eq!(a.current(), PAGE);
        assert_eq!(b.current(), 0);
        b.set_limit(PAGE);
        match mechanism {
            0 => child.write_array(BASE, [9]).unwrap(),
            1 => {
                child
                    .with_write_chunk(BASE, 1, |bytes| bytes[0] = 9)
                    .unwrap();
            }
            _ => {
                let mut view = child
                    .parallel_view(&mut crate::parallel::Registry::default())
                    .unwrap();
                view.write_array(BASE, [9]).unwrap();
                drop(view);
                child.publish_joined().unwrap();
            }
        }
        assert_eq!(child.read_array::<1>(BASE), Ok([9]));
        assert_eq!(parent.read_array::<1>(BASE), Ok([7]));
        assert_eq!(a.current(), PAGE);
        assert_eq!(b.current(), PAGE);
        drop(parent);
        assert_eq!(a.current(), 0);
        drop(child);
        assert_eq!(b.current(), 0);
    }
}

#[test]
fn an_exclusive_survivor_keeps_its_original_charge_after_migration() {
    let a = MemoryCgroup::new(None);
    let b = MemoryCgroup::new(None);
    b.set_limit(0);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(a.clone()));
    let parent = resident();
    let mut child = parent.try_fork().unwrap();
    drop(parent);
    target.set(Some(b.clone()));
    child.write_array(BASE, [9]).unwrap();
    assert_eq!(a.current(), PAGE);
    assert_eq!(b.current(), 0);
    drop(child);
    assert_eq!(a.current(), 0);
}

#[test]
fn a_root_owned_fork_page_still_charges_a_new_private_copy_after_migration() {
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    let parent = resident();
    let mut child = parent.try_fork().unwrap();
    let group = MemoryCgroup::new(None);
    group.set_limit(0);
    target.set(Some(group.clone()));
    assert_eq!(child.write_array(BASE, [9]), Err(MemoryError::Limit));
    assert_eq!(child.read_array::<1>(BASE), Ok([7]));
    group.set_limit(PAGE);
    child.write_array(BASE, [9]).unwrap();
    assert_eq!(group.current(), PAGE);
    assert_eq!(parent.read_array::<1>(BASE), Ok([7]));
}

#[test]
fn retained_paid_cpu_and_hardware_mappings_reenter_cow_admission() {
    let a = MemoryCgroup::new(None);
    a.set_limit(PAGE);
    let b = MemoryCgroup::new(None);
    b.set_limit(0);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(a.clone()));
    let mut parent = resident();

    let mut held = parent.task_memory().unwrap();
    held.write_array(BASE, [7]).unwrap(); // prime the paid CPU translation
    assert!(held.mm().hosted_root().page_info(BASE).unwrap().writable);
    let before = held.mm().hardware_generation();
    let child = parent.try_fork().unwrap();
    assert_eq!(a.current(), PAGE);
    assert_ne!(held.mm().hardware_generation(), before);
    assert!(matches!(
        held.mm().hardware_mapping_delta(before),
        Err(crate::HardwareMappingReset::Cow)
    ));
    assert!(held.mm().hardware_mapping_ranges(before).is_none());
    assert!(!held.mm().hosted_root().page_info(BASE).unwrap().writable);
    assert!(held.mm().hosted_root().hardware_write_frame(BASE).is_err());
    target.set(Some(b.clone()));
    assert_eq!(held.write_array(BASE, [9]), Err(MemoryError::Limit));
    assert_eq!(child.read_array::<1>(BASE), Ok([7]));
    b.set_limit(PAGE);
    held.write_array(BASE, [9]).unwrap();
    assert_eq!(b.current(), PAGE);
    assert_eq!(held.read_array::<1>(BASE), Ok([9]));
    assert_eq!(child.read_array::<1>(BASE), Ok([7]));
    drop(held);
    parent.publish_joined().unwrap();
    assert_eq!(parent.read_array::<1>(BASE), Ok([9]));
}

#[test]
fn failed_fork_does_not_revoke_retained_permissions_or_leak_tentative_leases() {
    let group = MemoryCgroup::new(None);
    group.set_limit(2 * PAGE);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(group.clone()));
    let mut parent = resident();
    parent.write_array(BASE + PAGE_SIZE, [8]).unwrap();
    parent.set_total_limit(3 * PAGE).unwrap();

    let mut held = parent.task_memory().unwrap();
    let before = (
        held.mm().hardware_generation(),
        held.mm().write_generation(),
    );
    assert!(matches!(parent.try_fork(), Err(MemoryError::Limit)));
    assert_eq!(
        (
            held.mm().hardware_generation(),
            held.mm().write_generation()
        ),
        before
    );
    assert!(held.mm().hosted_root().page_info(BASE).unwrap().writable);
    assert_eq!(parent.resident_bytes(), 2 * PAGE);
    assert_eq!(group.current(), 2 * PAGE);
    // The failed child's tentative physical lease must have gone away.
    held.write_array(BASE, [9]).unwrap();
    assert_eq!(group.current(), 2 * PAGE);
}

#[test]
fn hardware_fork_charges_before_waking_and_retries_without_copying_unpaid_bytes() {
    let a = MemoryCgroup::new(None);
    let b = MemoryCgroup::new(None);
    b.set_limit(0);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(a.clone()));
    let parent = resident();
    let mut child = parent.try_fork().unwrap();
    let report = child.memory_report();
    report.bind_read_waker(Arc::new(|_| {}));
    target.set(Some(b.clone()));
    let mut view = child.task_memory().unwrap();
    // Park on an actual immutable read export. A cold first store with
    // no hardware translation can claim its own allocation immediately.
    let read =
        crate::hardware_shared::tests::explicit_resident(view.mm(), BASE, crate::Access::Read)
            .unwrap();
    assert!(!read.info.writable);
    assert_eq!(view.write_array(BASE, [8]), Err(MemoryError::Limit));
    assert_eq!(view.read_array::<1>(BASE).unwrap(), [7]);
    assert!(!report.has_requested_reads());
    assert_eq!((a.current(), b.current()), (PAGE, 0));
    let slot = child.owner.pages[&BASE];
    let page = child.owner.frames[slot].as_ref().unwrap();
    assert!(page.charge.written().is_none());
    assert!(page.charge.frozen_page(&page.bytes).is_some());
    b.set_limit(PAGE);
    let Err(MemoryError::Pending(fault)) = view.write_array(BASE, [9]) else {
        panic!("expected first store to park")
    };
    assert_eq!((a.current(), b.current()), (PAGE, PAGE));
    drop(view);
    child.publish_joined().unwrap();
    assert!(child.activate_proc_reads() && fault.wait.ready());
    let mut next = child.task_memory().unwrap();
    next.write_array(BASE, [9]).unwrap();
    drop(next);
    child.publish_joined().unwrap();
    assert_eq!(parent.read_array::<1>(BASE).unwrap(), [7]);
    assert_eq!(child.read_array::<1>(BASE).unwrap(), [9]);
    // SAFETY: the stopped test CPU retains its original read-only storage.
    assert_eq!(unsafe { *read.owner.pointer() }, 7);
    drop(read);
    drop(child);
    assert_eq!((a.current(), b.current()), (PAGE, 0));
    drop(parent);
    assert_eq!(a.current(), 0);
}
