// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the production PFN and table lifetime before launching userspace.
//! No diagnostic PTE is ever installed in a running program's address space.
use super::*;
use trames_memory::{HardwarePageInfo, Permissions};

fn map(pin: &Arc<Pin>, va: u64, owner: &Arc<dyn HardwareStorage>) {
    let shift = Table::root(pin).walk(va).shift;
    let mut prepared = Prepared::new(pin.clone(), shift).unwrap();
    let leaf = prepared.install(pin, va);
    let info = HardwarePageInfo {
        permissions: Permissions::R,
        storage_id: owner.physical_address(),
        backing_version: 0,
        instruction_revision: (0, 0),
        exclusive: false,
        writable: false,
    };
    assert!(Tables::validate(va, Access::Write, &info).is_err());
    Tables::validate(va, Access::Read, &info).unwrap();
    Tables::map_in_leaves(
        leaf,
        &mut HardwareWrites::with_dirty_tracking(),
        &pin.pending,
        va,
        HardwareAdmission {
            owner: owner.clone(),
            info,
            write: None,
        },
        false,
    )
    .unwrap();
    assert_eq!(
        arch::descriptor_pa(leaf.slot(va).load(Relaxed), 12),
        owner.physical_address()
    );
}

fn clear(pin: &Arc<Pin>, ranges: &[Range<u64>]) -> Vec<Retired> {
    let root = Table::root(pin);
    let mut changed = false;
    // The probe installs only read-only leaves, without any write grants.
    root.clear(0, ranges, &mut changed, None);
    assert!(changed);
    pin.revoke();
    let mut held = Vec::new();
    root.prune(0, ranges, pin, &mut Some(&mut held));
    held
}

pub(crate) fn probe_user_tables(pressure: fn(usize, &mut dyn FnMut())) {
    let pin = Pin::new().unwrap();
    for n in 0..3 {
        pressure(n, &mut || {
            assert!(matches!(
                Prepared::new(pin.clone(), 39),
                Err(MemoryError::Limit)
            ));
            assert_eq!(Table::root(&pin).walk(0).shift, 39);
        });
    }
    let alias = Pin::new().unwrap();
    let owner = Page::export(None).unwrap();
    let weak = Arc::downgrade(&owner);
    let high = arch::USER_END - 4096;
    // Two speculative allocations of the same missing path. Return the
    // losing one intact after a competing install, including level links.
    let mut spare = Prepared::new(pin.clone(), 39).unwrap();
    map(&pin, 0, &owner);
    assert_eq!(spare.install(&pin, 0).entries.unwrap().load(Relaxed), 1);
    drop(spare);
    map(&pin, 4096, &owner);
    map(&pin, 8192, &owner);
    map(&pin, high, &owner);
    map(&alias, 0, &owner);
    assert_eq!(Arc::strong_count(&owner), 2);
    drop(owner);
    let partial = clear(&pin, &[4096..8192, 0..8192]);
    assert_eq!(partial.len(), 2);
    drop(partial);
    let last = Table::root(&pin).walk(8192);
    assert_eq!(last.entries.unwrap().load(Relaxed), 1);
    assert_ne!(last.slot(8192).load(Relaxed), 0);

    let users = HardwareUsers::<Retired, 2>::default();
    users.enter(0);
    users.enter(1);
    let old = clear(&pin, &[high..arch::USER_END, 8192..12288]);
    assert_eq!(old.len(), 8);
    let wait = users.withdraw(old).unwrap();
    assert_eq!(Table::root(&pin).walk(high).shift, 39);
    assert_eq!(Table::root(&pin).walk(0).shift, 39);
    drop(clear(&alias, &[0..u64::MAX]));
    drop(alias);
    drop(pin);
    users.leave(0);
    assert!(!wait.ready() && weak.upgrade().is_some());
    users.leave(1);
    assert!(wait.ready() && weak.upgrade().is_none());
}
