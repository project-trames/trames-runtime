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
    accesses: Rc<Cell<usize>>,
}
// SAFETY: distinct aligned owned UnsafeCell pages, initialized storage, no
// escaped byte references and no hardware runs in these pure data tests.
unsafe impl TablePage for Page {
    fn physical_address(&self) -> u64 {
        self.gpa
    }
    fn pointer(&self) -> NonNull<u64> {
        self.accesses.set(self.accesses.get() + 1);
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
    accesses: Rc<Cell<usize>>,
}
impl Pool {
    fn new() -> Self {
        Self {
            next: Cell::new(0x1000),
            remaining: Cell::new(64),
            dropped: Rc::default(),
            accesses: Rc::default(),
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
            accesses: self.accesses.clone(),
        })
    }
}
fn leaf(tables: &Tables<Page>, va: u64) -> u64 {
    read(
        &tables.children[&(2, va >> 21)],
        ((va >> 12) & 511) as usize,
    )
}
fn directory(tables: &Tables<Page>, va: u64) -> u64 {
    read(
        &tables.children[&(1, va >> 30)],
        ((va >> 21) & 511) as usize,
    )
}
#[test]
fn whole_sparse_pt_detaches_without_leaf_walks_and_waits_for_invalidation() {
    let pool = Pool::new();
    const BASE: u64 = 0x400000;
    const OTHER: u64 = BASE + BLOCK_SIZE;
    const CONTROL: u64 = 0xffff_8000_0000_0000;
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        for offset in (0..BLOCK_SIZE).step_by(PAGE_SIZE as usize) {
            tables
                .map_user(BASE + offset, 0x200000 + offset, true, false, || {
                    pool.page()
                })
                .unwrap();
        }
        tables
            .map_user(OTHER, 0x900000, false, true, || pool.page())
            .unwrap();
        tables
            .map_supervisor(CONTROL, 0xa00000, true, false, || pool.page())
            .unwrap();
        let accesses = pool.accesses.get();
        assert!(tables
            .unmap_user_range(BASE, BLOCK_SIZE, || pool.page())
            .unwrap());
        assert!(
            pool.accesses.get() - accesses < 8,
            "whole PT retirement must not walk 512 PTEs"
        );
        assert_eq!(tables.user_pages(), 1);
        assert!(!tables.contains_user_range(BASE, BLOCK_SIZE));
        assert_eq!(directory(&tables, BASE), 0);
        assert_eq!(leaf(&tables, OTHER), 0x900005);
        assert_eq!(leaf(&tables, CONTROL), 0xa00003 | NX);
        assert_eq!(tables.retired_pages(), 1);
        assert!(pool.dropped.borrow().is_empty());
        assert!(!tables
            .unmap_user_range(BASE, BLOCK_SIZE, || pool.page())
            .unwrap());
        tables.after_flush();
        assert_eq!(pool.dropped.borrow().len(), 1);
        assert_eq!(tables.retired_pages(), 0);
    }
}
#[test]
fn ascending_teardown_uses_membership_and_preserves_neighbors_and_control_tables() {
    let pool = Pool::new();
    const BASE: u64 = 0x400000;
    const OTHER: u64 = 0x800000;
    const CONTROL: u64 = 0xffff_8000_0000_0000;
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        for offset in (0..BLOCK_SIZE).step_by(PAGE_SIZE as usize) {
            tables
                .map_user(BASE + offset, 0x200000 + offset, true, false, || {
                    pool.page()
                })
                .unwrap();
        }
        tables
            .map_user(OTHER, 0x900000, false, true, || pool.page())
            .unwrap();
        tables
            .map_supervisor(CONTROL, 0xa00000, true, false, || pool.page())
            .unwrap();
        let accesses = pool.accesses.get();
        for offset in (0..BLOCK_SIZE).step_by(PAGE_SIZE as usize) {
            assert!(tables.unmap_user(BASE + offset));
        }
        assert!(
            pool.accesses.get() - accesses < 512 * 4,
            "removing 512 leaves must not rescan 512 PTEs after each removal"
        );
        assert_eq!(tables.user_pages(), 1);
        assert_eq!(leaf(&tables, OTHER), 0x900005);
        assert_eq!(leaf(&tables, CONTROL), 0xa00003 | NX);
        assert_eq!(tables.retired_pages(), 1);
        assert!(
            pool.dropped.borrow().is_empty(),
            "detached walks remain owned until invalidation"
        );
        assert!(tables.unmap_user(OTHER));
        assert_eq!(tables.retired_pages(), 4);
        assert_eq!(leaf(&tables, CONTROL), 0xa00003 | NX);
        tables.after_flush();
        assert_eq!(pool.dropped.borrow().len(), 4);
        assert_eq!(
            tables.table_pages(),
            4,
            "root and supervisor ancestors survive"
        );
    }
}
#[test]
fn large_user_extent_uses_one_pde_and_splits_without_changing_neighbors() {
    let pool = Pool::new();
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        tables
            .map_user_2m(0x400000, 0x200000, true, false, || pool.page())
            .unwrap();
        assert!(tables.is_user_2m(0x401000));
        assert_eq!(directory(&tables, 0x400000), 0x200087 | NX);
        assert_eq!(tables.user_pages(), 512);
        assert_eq!(tables.table_pages(), 3);
        assert!(!tables.children.contains_key(&(2, 0x400000 >> 21)));
        // Emulate hardware A/D and a large-page PAT attribute before splitting.
        write(&tables.children[&(1, 0)], 2, 0x200087 | NX | 0x60 | 0x1000);
        tables
            .map_user(0x403000, 0x900000, false, true, || pool.page())
            .unwrap();
        assert!(!tables.is_user_2m(0x400000));
        assert_eq!(tables.table_pages(), 4);
        assert_eq!(leaf(&tables, 0x403000), 0x900005);
        for index in (0..512).filter(|&index| index != 3) {
            assert_eq!(
                leaf(&tables, 0x400000 + index * PAGE_SIZE),
                (0x200000 + index * PAGE_SIZE) | NX | 0xe7
            );
        }
        assert_eq!(tables.user_pages(), 512);
    }
}
#[test]
fn partial_large_unmap_retires_only_the_selected_leaf_and_retains_walk_owners() {
    let pool = Pool::new();
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        tables
            .map_user_2m(0x400000, 0x200000, true, false, || pool.page())
            .unwrap();
        assert!(tables
            .unmap_user_range(0x401000, PAGE_SIZE, || pool.page())
            .unwrap());
        assert_eq!(tables.user_pages(), 511);
        assert_eq!(leaf(&tables, 0x401000), 0);
        assert_eq!(leaf(&tables, 0x400000), 0x200007 | NX);
        assert_eq!(leaf(&tables, 0x402000), 0x202007 | NX);
        assert!(!tables.contains_user_range(0x401000, PAGE_SIZE));
        assert!(tables.contains_user_range(0x401000, PAGE_SIZE * 2));
        tables
            .unmap_user_range(0x400000, BLOCK_SIZE, || pool.page())
            .unwrap();
        assert_eq!(tables.user_pages(), 0);
        assert_eq!(tables.retired_pages(), 3);
        assert!(pool.dropped.borrow().is_empty());
        tables.after_flush();
        assert_eq!(pool.dropped.borrow().len(), 3);
        assert_eq!(tables.table_pages(), 1);
    }
}
#[test]
fn failed_large_split_preserves_the_original_pde_and_whole_unmap_needs_no_allocation() {
    let pool = Pool::new();
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        tables
            .map_user_2m(0x400000, 0x200000, true, false, || pool.page())
            .unwrap();
        let before = directory(&tables, 0x400000);
        pool.remaining.set(0);
        assert!(tables
            .unmap_user_range(0x401000, PAGE_SIZE, || pool.page())
            .is_err());
        assert!(tables
            .map_user(0x402000, 0x900000, false, true, || pool.page())
            .is_err());
        assert_eq!(directory(&tables, 0x400000), before);
        assert_eq!(tables.user_pages(), 512);
        assert_eq!(tables.table_pages(), 3);
        assert!(tables
            .unmap_user_range(0x400000, BLOCK_SIZE, || pool.page())
            .unwrap());
        assert_eq!(tables.user_pages(), 0);
        assert_eq!(tables.retired_pages(), 2);
        assert!(pool.dropped.borrow().is_empty());
        tables.after_flush();
        assert_eq!(pool.dropped.borrow().len(), 2);
    }
}
#[test]
fn large_replacement_retires_old_pt_and_clear_keeps_supervisor_mappings() {
    let pool = Pool::new();
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        tables
            .map_supervisor(crate::monitor::VIRTUAL_BASE, 0x10000, false, true, || {
                pool.page()
            })
            .unwrap();
        tables
            .map_user(0x401000, 0x900000, false, true, || pool.page())
            .unwrap();
        tables
            .map_user_2m(0x400000, 0x200000, true, false, || pool.page())
            .unwrap();
        assert_eq!(tables.retired_pages(), 1);
        assert!(pool.dropped.borrow().is_empty());
        tables
            .map_user(0x800000, 0xa00000, false, true, || pool.page())
            .unwrap();
        tables.clear_users();
        assert_eq!(tables.user_pages(), 0);
        assert_eq!(leaf(&tables, crate::monitor::VIRTUAL_BASE), 0x10001);
        assert!(pool.dropped.borrow().is_empty());
        tables.after_flush();
        assert_eq!(tables.table_pages(), 4);
    }
}
#[test]
fn large_mapping_rejects_misalignment_and_physical_width_without_partial_admission() {
    let pool = Pool::new();
    unsafe {
        let mut tables = Tables::new(pool.page().unwrap(), 20).unwrap();
        assert!(tables
            .map_user_2m(0x400000, 0, true, false, || pool.page())
            .is_err());
        assert_eq!(tables.user_pages(), 0);
        let mut tables = Tables::new(pool.page().unwrap(), 36).unwrap();
        for (va, gpa) in [
            (0x401000, 0x200000),
            (0x400000, 0x201000),
            (0x400000, 1 << 36),
        ] {
            assert!(tables
                .map_user_2m(va, gpa, true, false, || pool.page())
                .is_err());
        }
        assert_eq!(tables.user_pages(), 0);
        assert_eq!(tables.table_pages(), 1);
    }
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
