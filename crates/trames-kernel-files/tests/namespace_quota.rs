// SPDX-License-Identifier: GPL-3.0-or-later
use std::sync::{Arc, Barrier, Mutex};
use trames_kernel_files::credentials::namespace::quota::{Accounts, Limits, Registry};

#[derive(Default)]
struct NoDirectory;
impl Registry for NoDirectory {
    fn with<T>(&self, _: impl Fn(&mut Accounts) -> T) -> T {
        panic!("single-creator path unexpectedly opened an account directory");
    }
}

#[derive(Default)]
struct Directory(Mutex<Accounts>);
impl Registry for Directory {
    fn with<T>(&self, f: impl Fn(&mut Accounts) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }
}

#[test]
fn lowering_the_ceiling_does_not_revoke_charges_or_require_a_directory() {
    let root = Arc::new(Limits::<NoDirectory>::new(2));
    let child = Arc::new(Limits::<NoDirectory>::new(1));
    let owner = root.charge(7, None).unwrap();
    let descendant = child.charge(123, Some(&owner)).unwrap();
    root.set(0);
    assert_eq!(root.charge(7, None).err(), Some(28));
    root.set(2);
    assert_eq!(root.charge(7, None).err(), Some(28));
    drop(descendant);
    root.set(1);
    assert_eq!(child.charge(123, Some(&owner)).err(), Some(28));
    root.set(2);
    assert!(child.charge(123, Some(&owner)).is_ok());
}

#[test]
fn rollback_releases_every_prefix_and_pins_the_original_ancestor_uid() {
    let root = Arc::new(Limits::<Directory>::new(2));
    let middle = Arc::new(Limits::<Directory>::new(2));
    let local = Arc::new(Limits::<Directory>::new(1));
    // Force the charged path through the secondary directory at each level.
    let _one = root.charge(1, None).unwrap();
    let _two = middle.charge(2, None).unwrap();
    let _three = local.charge(3, None).unwrap();
    let parent = root.charge(20, None).unwrap();
    let child = middle.charge(30, Some(&parent)).unwrap();
    assert_eq!(local.charge(40, Some(&child)).err(), Some(28));
    assert!(local.charge(40, None).is_ok());
    assert!(middle.charge(30, None).is_ok());
    root.set(3);
    let descendant = local.charge(40, Some(&child)).unwrap();
    assert_eq!(root.charge(20, None).err(), Some(28));
    assert!(root.charge(40, None).is_ok());
    drop(child);
    drop(parent);
    // A retained descendant still accounts for one in each quota.
    root.set(1);
    assert_eq!(root.charge(20, None).err(), Some(28));
    drop(descendant);
    assert!(root.charge(20, None).is_ok());
}

#[test]
fn competing_uid_reuse_never_splits_a_counter() {
    let limits = Arc::new(Limits::<Directory>::new(2));
    let gate = Barrier::new(8);
    std::thread::scope(|scope| {
        let results: Vec<_> = (0..8)
            .map(|i| {
                let gate = &gate;
                let limits = &limits;
                scope.spawn(move || {
                    let mut admitted = 0;
                    for _ in 0..128 {
                        gate.wait();
                        let grant = limits.charge(100 + (i % 2), None);
                        match &grant {
                            Ok(_) => admitted += 1,
                            Err(errno) => assert_eq!(*errno, 28),
                        }
                        gate.wait();
                        drop(grant);
                    }
                    admitted
                })
            })
            .collect();
        let mut counts = [0; 2];
        for (i, handle) in results.into_iter().enumerate() {
            counts[i % 2] += handle.join().unwrap();
        }
        assert_eq!(counts, [256, 256]);
    });
}

#[test]
fn last_release_and_new_creator_can_race_on_secondary_accounts() {
    let limits = Arc::new(Limits::<Directory>::new(1));
    let _primary = limits.charge(0, None).unwrap();
    std::thread::scope(|scope| {
        let held = std::sync::atomic::AtomicBool::new(false);
        // Keep the indicator live until all competitors have returned.
        let mut tasks = Vec::new();
        let held = Arc::new(held);
        for _ in 0..6 {
            let held = held.clone();
            let limits = &limits;
            tasks.push(scope.spawn(move || {
                use std::sync::atomic::Ordering::Relaxed;
                for _ in 0..1024 {
                    match limits.charge(1, None) {
                        Ok(_guard) => {
                            assert!(!held.swap(true, Relaxed));
                            assert!(held.swap(false, Relaxed));
                        }
                        Err(errno) => assert_eq!(errno, 28),
                    }
                }
            }));
        }
        for task in tasks {
            task.join().unwrap();
        }
    });
    assert!(limits.charge(1, None).is_ok());
}

#[test]
fn resource_kinds_account_each_creator_up_the_user_namespace_chain() {
    use trames_kernel_files::credentials::namespace::quota::Kind;
    let root = Arc::new(Limits::<Directory>::new(2));
    let child = Arc::new(Limits::<Directory>::new(2));
    let parent = root.charge(41, None).unwrap();
    let sibling = root.charge(41, None).unwrap();
    for kind in Kind::ALL.into_iter().filter(|k| *k != Kind::User) {
        root.set_for(kind, 1);
        let first = child.charge_for(kind, 10, Some(&parent)).unwrap();
        assert!(matches!(
            child.charge_for(kind, 11, Some(&sibling)),
            Err(28)
        ));
        let other = root.charge_for(kind, 42, None).unwrap();
        root.set_for(kind, 0);
        drop(first);
        assert!(matches!(root.charge_for(kind, 41, None), Err(28)));
        root.set_for(kind, 1);
        child.set_for(kind, 1);
        let second = child.charge_for(kind, 11, Some(&sibling)).unwrap();
        assert!(matches!(root.charge_for(kind, 42, None), Err(28)));
        drop((other, second));
        assert!(root.charge_for(kind, 41, None).is_ok());
    }
}

#[test]
fn inotify_creator_chain_rolls_back_and_remains_bound_to_the_original_accounts() {
    use trames_kernel_files::credentials::namespace::quota::Kind::*;
    let root = Arc::new(Limits::<Directory>::initial(8));
    let child = Arc::new(Limits::<Directory>::new(1));
    root.set_for(InotifyWatches, 1);
    let creator = root.charge(100, None).unwrap();
    let instance = child
        .charge_for(InotifyInstances, 1000, Some(&creator))
        .unwrap();
    drop(creator);
    let full = root.charge_for(InotifyWatches, 100, None).unwrap();
    assert_eq!(instance.related(InotifyWatches).err(), Some(28));
    drop(full);
    let mark = instance.related(InotifyWatches).unwrap();
    assert_eq!(root.charge_for(InotifyWatches, 100, None).err(), Some(28));
    assert!(root.charge_for(InotifyWatches, 1000, None).is_ok());
    assert_eq!(child.charge_for(InotifyWatches, 1000, None).err(), Some(28));
    drop(mark);
    assert!(instance.related(InotifyWatches).is_ok());
}
