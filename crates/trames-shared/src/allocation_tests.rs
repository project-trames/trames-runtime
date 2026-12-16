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
