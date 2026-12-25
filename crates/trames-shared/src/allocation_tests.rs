// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use core::cell::RefCell;
type Inode = SharedAllocation<RefCell<Charges>>;

fn charge(
    file: &Inode,
    offset: usize,
    length: usize,
    op: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    file.with_charge(
        offset,
        length,
        || 4096,
        |gate| Ok((gate.borrow_mut(), None)),
        |_| length,
        op,
    )
    .map(|_| ())
}

#[cfg(feature = "hosted")]
#[test]
fn large_native_page_coverage_changes_only_on_first_and_last_linux_lane() {
    let p = 4096;
    let unit = 4 * p;
    let budget = SharedBudget::new(2 * unit);
    let file = Inode::native(budget.clone(), unit);
    for i in [1, 3, 2] {
        charge(&file, i * p, 1, || Ok(())).unwrap();
        assert_eq!(budget.available(), unit);
    }
    assert_eq!(file.allocated(), 3 * p);
    file.discard(&mut file.charged.borrow_mut(), 2 * p..3 * p, 0);
    assert_eq!((file.allocated(), budget.available()), (2 * p, unit));
    charge(
        &file,
        2 * p,
        4 * p,
        || Err(io::ErrorKind::BrokenPipe.into()),
    )
    .unwrap_err();
    assert_eq!((file.allocated(), budget.available()), (2 * p, unit));
    file.with_charge(
        0,
        6 * p,
        || p,
        |gate| Ok((gate.borrow_mut(), None)),
        |_| p,
        || Ok(()),
    )
    .unwrap();
    assert_eq!((file.allocated(), budget.available()), (3 * p, unit));
    charge(&file, 5 * p, 1, || Ok(())).unwrap();
    assert_eq!(budget.available(), 0);
    assert!(charge(&file, 9 * p, 1, || panic!()).is_err());
    file.discard(&mut file.charged.borrow_mut(), p..5 * p, 0);
    assert_eq!((file.allocated(), budget.available()), (2 * p, 0));
    file.discard(&mut file.charged.borrow_mut(), 3 * p..usize::MAX, 0);
    assert_eq!((file.allocated(), budget.available()), (p, unit));
    drop(file);
    assert_eq!(budget.available(), 2 * unit);
}

#[test]
fn sparse_quota_rollback_and_final_release_use_one_budget() {
    let budget = SharedBudget::new(3 * 4096);
    let a = Inode::new(budget.clone());
    let b = Inode::new(budget.clone());
    charge(&a, 4095, 2, || Ok(())).unwrap();
    assert_eq!(a.allocated(), 8192);
    charge(&a, 0, 8192, || {
        // No charge change. The underlying byte operation may reenter.
        charge(&a, 8, 1, || Ok(()))
    })
    .unwrap();
    assert_eq!(
        charge(&b, 0, 4097, || panic!()).unwrap_err().kind(),
        io::ErrorKind::StorageFull
    );
    assert_eq!(
        charge(&b, MAX_SHARED_LENGTH, 1, || Err(
            io::ErrorKind::BrokenPipe.into()
        ))
        .unwrap_err()
        .kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(budget.available(), 4096);
    charge(&b, MAX_SHARED_LENGTH, 1, || Ok(())).unwrap();
    assert_eq!(budget.available(), 0);
    assert_eq!(
        charge(&b, MAX_SHARED_LENGTH, 2, || panic!())
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        charge(&b, usize::MAX, 1, || panic!()).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    charge(&b, 0, 0, || Ok(())).unwrap();
    drop(a);
    assert_eq!(budget.available(), 8192);
    drop(b);
    assert_eq!(budget.available(), 12288);
}
#[test]
fn bridging_two_ranges_only_charges_the_gap() {
    let budget = SharedBudget::new(3 * 4096);
    let inode = Inode::new(budget.clone());
    for (start, len) in [(0, 1), (8192, 1), (4095, 4098), (4096, 4096)] {
        charge(&inode, start, len, || Ok(())).unwrap();
    }
    assert_eq!(budget.available(), 0);
    assert_eq!(inode.allocated(), 12288);
    assert_eq!(inode.charged.borrow().0.len(), 1);
    assert_eq!(
        read_buffer(usize::MAX).unwrap_err().kind(),
        io::ErrorKind::OutOfMemory
    );
}

#[test]
fn short_writes_refund_unwritten_pages_without_bridging_a_hole() {
    let budget = SharedBudget::new(4 * 4096);
    let inode = Inode::new(budget.clone());
    charge(&inode, 3 * 4096, 1, || Ok(())).unwrap();
    for n in [0, 1, 2] {
        inode
            .with_charge(
                4095,
                3 * 4096,
                || 4096,
                |gate| Ok((gate.borrow_mut(), None)),
                |n| *n,
                || Ok(n),
            )
            .unwrap();
        assert_eq!(inode.allocated(), (1 + n) * 4096);
        assert_eq!(budget.available(), (3 - n) * 4096);
    }
    assert_eq!(inode.charged.borrow().0.len(), 2);
    charge(&inode, 2 * 4096, 1, || Ok(())).unwrap();
    assert_eq!(budget.available(), 0);
}
