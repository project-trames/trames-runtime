// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise the production task name and creator directory under Guest
//! preemption checking, including allocation on a pinned publication.
use alloc::{sync::Arc, vec};
use trames_kernel::files::credentials::namespace::quota;
use trames_shared::state::Slot;

#[path = "../../../../crates/trames-vfs/src/user_namespace/accounts.rs"]
mod accounts;
#[path = "../../../../crates/trames-vfs/src/task_name.rs"]
mod task_name;

pub fn publication() {
    let name = task_name::TaskName::default();
    name.set(b"0123456789abcdef");
    let child = name.fork();
    name.set(b"exec");
    assert_eq!(name.get(), b"exec");
    assert_eq!(child.get(), b"0123456789abcde");

    let record = Slot::new(Arc::new(vec![1u64, 2]));
    let original = record.load();
    record.edit(|value| value[1] = 7);
    assert_eq!(original[1], 2);
    assert_eq!(record.load()[1], 7);
    let pending = Slot::new(Some(original.clone()));
    let replacement = vec![9u64];
    drop(pending.edit_present(|value| core::mem::replace(value, replacement)));
    assert_eq!(pending.load().unwrap()[0], 9);
    assert_eq!(original[0], 1);

    let root = Arc::new(quota::Limits::<accounts::CreatorAccounts>::new(2));
    let _first = root.charge(1, None).unwrap();
    let owner = root.charge(2, None).unwrap();
    let nested = Arc::new(quota::Limits::<accounts::CreatorAccounts>::new(1));
    let next = nested.charge(3, Some(&owner)).unwrap();
    assert_eq!(root.charge(2, None).err(), Some(28));
    drop(owner);
    drop(next);
    root.set(0);
    assert_eq!(root.charge(2, None).err(), Some(28));
    root.set(1);
    let _reused = root.charge(2, None).unwrap();
    assert_eq!(root.charge(2, None).err(), Some(28));
}
