// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::{
    cell::{Cell, RefCell, UnsafeCell},
    rc::Rc,
};
#[repr(C, align(4096))]
struct Bytes(UnsafeCell<[u64; 512]>);
struct Page {
    gpa: u64,
    bytes: Box<Bytes>,
    dropped: Rc<RefCell<Vec<u64>>>,
}
// SAFETY: distinct aligned owned UnsafeCell pages, initialized storage, no
// escaped byte references and no hardware runs in these pure data tests.
unsafe impl TablePage for Page {
    fn physical_address(&self) -> u64 {
        self.gpa
    }
    fn pointer(&self) -> NonNull<u64> {
        NonNull::new(self.bytes.0.get().cast()).unwrap()
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        self.dropped.borrow_mut().push(self.gpa);
    }
}
struct Pool {
    next: Cell<u64>,
    remaining: Cell<usize>,
    dropped: Rc<RefCell<Vec<u64>>>,
}
impl Pool {
    fn new() -> Self {
        Self {
            next: Cell::new(0x1000),
            remaining: Cell::new(64),
            dropped: Rc::default(),
        }
    }
    fn page(&self) -> Result<Page, &'static str> {
        if self.remaining.get() == 0 {
            return Err("bounded pool exhausted");
        }
        self.remaining.set(self.remaining.get() - 1);
        let gpa = self.next.get();
        self.next.set(gpa + 4096);
        Ok(Page {
            gpa,
            bytes: Box::new(Bytes(UnsafeCell::new([u64::MAX; 512]))),
            dropped: self.dropped.clone(),
        })
    }
}
fn leaf(tables: &Tables<Page>, va: u64) -> u64 {
    read(
        &tables.children[&(2, va >> 21)],
        ((va >> 12) & 511) as usize,
    )
}
#[test]
fn sparse_four_level_user_and_supervisor_mappings_have_independent_leaf_permissions() {
    let pool = Pool::new();
    // SAFETY: uniquely owned data pages, no running vCPU in this test.
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        tables
            .map_supervisor(crate::monitor::VIRTUAL_BASE, 0x10000, false, true, || {
                pool.page()
            })
            .unwrap();
        tables
            .map_user(0x400000, 0x200000, false, true, || pool.page())
            .unwrap();
        tables
            .map_user(0x100000000, 0x201000, true, false, || pool.page())
            .unwrap();
        tables
            .map_user(0x7fff_ffff_d000, 0x202000, true, false, || pool.page())
            .unwrap();
        assert_eq!(leaf(&tables, 0x400000), 0x200005);
        assert_eq!(leaf(&tables, 0x100000000), 0x201007 | NX);
        assert_eq!(leaf(&tables, 0x7fff_ffff_d000), 0x202007 | NX);
        assert_eq!(leaf(&tables, crate::monitor::VIRTUAL_BASE), 0x10001);
        assert_eq!(tables.user_pages(), 3);
        // Hardware may set Accessed on parents. Updating a sibling must retain
        // the same child allocation and not mistake A/D bits for a GPA.
        let old = read(&tables.root, 0);
        write(&tables.root, 0, old | 0x20);
        tables
            .map_user(0x401000, 0x200000, true, false, || pool.page())
            .unwrap();
        assert_eq!(read(&tables.root, 0), old | 0x20);
        assert_eq!(leaf(&tables, 0x401000), 0x200007 | NX);
        assert_eq!(leaf(&tables, 0x400000), 0x200005);
    }
}
#[test]
fn detached_tables_stay_alive_until_the_transport_acknowledges_a_real_tlb_flush() {
    let pool = Pool::new();
    // SAFETY: same stopped pure-data owner as the preceding test.
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        tables
            .map_supervisor(crate::monitor::VIRTUAL_BASE, 0x10000, false, true, || {
                pool.page()
            })
            .unwrap();
        tables
            .map_user(0x400000, 0x200000, true, false, || pool.page())
            .unwrap();
        assert!(tables.unmap_user(0x400000));
        assert_eq!(tables.retired_pages(), 3);
        assert!(pool.dropped.borrow().is_empty());
        assert_eq!(read(&tables.root, 0), 0);
        assert_eq!(leaf(&tables, crate::monitor::VIRTUAL_BASE), 0x10001);
        tables.after_flush();
        assert_eq!(pool.dropped.borrow().len(), 3);
        assert_eq!(tables.retired_pages(), 0);
        tables
            .map_user(0x7fff_ffff_d000, 0x201000, true, false, || pool.page())
            .unwrap();
        tables.clear_users();
        assert_eq!(tables.user_pages(), 0);
        assert_eq!(tables.retired_pages(), 3);
        assert_eq!(leaf(&tables, crate::monitor::VIRTUAL_BASE), 0x10001);
    }
}
#[test]
fn allocation_failure_rolls_back_new_links_and_invalid_addresses_never_reach_the_allocator() {
    let pool = Pool::new();
    // SAFETY: same stopped pure-data owner; allocation failure publishes no leaf.
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        pool.remaining.set(1);
        assert!(matches!(
            tables.map_user(0x400000, 0x200000, true, false, || pool.page()),
            Err(MapError::Storage(_))
        ));
        assert_eq!(tables.user_pages(), 0);
        assert!((0..512).all(|i| read(&tables.root, i) == 0));
        assert_eq!(tables.retired_pages(), 1);
        tables.after_flush();
        let count = pool.next.get();
        assert!(matches!(
            tables.map_user(0x8000_0000_0000, 0x200000, true, false, || pool.page()),
            Err(MapError::VirtualAddress(_))
        ));
        assert!(matches!(
            tables.map_supervisor(0x400000, 0x200000, false, true, || pool.page()),
            Err(MapError::VirtualAddress(_))
        ));
        assert!(matches!(
            tables.map_user(0x400001, 0x200000, false, true, || pool.page()),
            Err(MapError::VirtualAddress(_))
        ));
        assert!(matches!(
            tables.map_user(0x400000, 1 << 36, false, true, || pool.page()),
            Err(MapError::PhysicalAddress(_))
        ));
        assert_eq!(pool.next.get(), count);
    }
}
