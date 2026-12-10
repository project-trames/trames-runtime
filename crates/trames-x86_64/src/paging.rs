// SPDX-License-Identifier: GPL-3.0-or-later
//! Four-level, 4 KiB/2 MiB, non-global x86 tables. Policy stays in Memory.
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    ptr::NonNull,
};
use trames_execution::{GuestAbi, X86_64Abi};

pub const PAGE_SIZE: u64 = 4096;
pub const BLOCK_SIZE: u64 = 2 * 1024 * 1024;
const PHYSICAL: u64 = 0x000f_ffff_ffff_f000;
const NX: u64 = 1 << 63;
const PS: u64 = 1 << 7;
type Key = (u8, u64);

/// A uniquely owned VM control page, with no OS/hypervisor handle in this API.
/// # Safety
/// Each live page has distinct, stable, initialized 4096-byte storage aligned
/// to 4096. Its raw pointer and aligned GPA remain valid until Drop. Interior
/// writes, including hardware Accessed/Dirty updates, must not invalidate Rust
/// references: no byte reference may cross execution or a table update.
pub unsafe trait TablePage {
    fn physical_address(&self) -> u64;
    fn pointer(&self) -> NonNull<u64>;
}

#[derive(Debug)]
pub enum MapError<E> {
    VirtualAddress(u64),
    PhysicalAddress(u64),
    Storage(E),
}
impl<E: fmt::Display> fmt::Display for MapError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VirtualAddress(a) => write!(f, "invalid x86 table VA {a:#x}"),
            Self::PhysicalAddress(a) => write!(f, "invalid x86 table GPA {a:#x}"),
            Self::Storage(error) => write!(f, "x86 control page: {error}"),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for MapError<E> {}

/// The transport keeps this owner alive until no hardware can use its root.
/// Dropping a vCPU/root lease and completing its invalidation or destruction
/// precede dropping the table owner; TablePage is not a revocation service.
pub struct Tables<P: TablePage> {
    root: P,
    children: BTreeMap<Key, P>,
    users: BTreeSet<u64>,
    retired: Vec<P>,
    physical_limit: u64,
}
fn read(page: &impl TablePage, index: usize) -> u64 {
    // SAFETY: private helper under the public stopped-vCPU contract. Index is
    // derived from a nine-bit table index or the fixed 512-entry scan.
    u64::from_le(unsafe { page.pointer().as_ptr().add(index).read_volatile() })
}
fn write(page: &impl TablePage, index: usize, value: u64) {
    // SAFETY: same uniquely owned stopped control-page contract as read.
    unsafe {
        page.pointer()
            .as_ptr()
            .add(index)
            .write_volatile(value.to_le());
    }
}
fn physical<E>(address: u64, limit: u64) -> Result<(), MapError<E>> {
    if address & !PHYSICAL != 0 || address >= limit {
        Err(MapError::PhysicalAddress(address))
    } else {
        Ok(())
    }
}
impl<P: TablePage> Tables<P> {
    /// # Safety
    /// The root is not reachable by running hardware. All later mutation must
    /// likewise exclude every vCPU using this root and concurrent host readers.
    /// Retain the owner until all hardware uses end, including cached walks.
    pub unsafe fn new(
        root: P,
        physical_bits: u8,
    ) -> Result<Self, MapError<std::convert::Infallible>> {
        if !(12..=52).contains(&physical_bits) {
            return Err(MapError::PhysicalAddress(u64::from(physical_bits)));
        }
        let limit = 1u64 << physical_bits;
        physical(root.physical_address(), limit)?;
        for index in 0..512 {
            write(&root, index, 0);
        }
        Ok(Self {
            root,
            children: BTreeMap::new(),
            users: BTreeSet::new(),
            retired: Vec::new(),
            physical_limit: limit,
        })
    }
    pub fn root_address(&self) -> u64 {
        self.root.physical_address()
    }
    /// Private root storage for a transport using shared user tables. The
    /// caller must never mix private user mappings with shared user entries.
    /// Supervisor table ownership remains with this stopped private root.
    pub fn root_page(&mut self) -> &mut P {
        &mut self.root
    }
    pub fn user_pages(&self) -> usize {
        self.users.len()
    }
    /// Metadata-only membership, including a stopped leaf awaiting replacement.
    /// Transports use it to distinguish a non-present admission from a change
    /// that requires invalidation; detached table ownership is checked separately.
    pub fn contains_user(&self, va: u64) -> bool {
        self.users.contains(&va)
    }
    pub fn contains_user_range(&self, va: u64, length: u64) -> bool {
        self.users
            .range(va..)
            .next()
            .is_some_and(|&at| at - va < length)
    }
    /// Read only while the transport's stopped-root contract holds.
    pub fn is_user_2m(&self, va: u64) -> bool {
        self.children.get(&(1, va >> 30)).is_some_and(|directory| {
            read(directory, ((va >> 21) & 511) as usize) & (PS | 5) == PS | 5
        })
    }
    pub fn table_pages(&self) -> usize {
        1 + self.children.len() + self.retired.len()
    }
    pub fn retired_pages(&self) -> usize {
        self.retired.len()
    }

    /// # Safety
    /// All users of this root are stopped. Retain mapped user storage through
    /// removal/replacement and TLB invalidation. Before the next user entry,
    /// invalidate previously present translations and detached parents (CR3
    /// without PCID/PGE, or equivalent). A fresh non-present leaf needs no
    /// invalidation only if all preceding removals were already invalidated.
    pub unsafe fn map_user<E>(
        &mut self,
        va: u64,
        gpa: u64,
        writable: bool,
        executable: bool,
        allocate: impl FnMut() -> Result<P, E>,
    ) -> Result<(), MapError<E>> {
        if va >= X86_64Abi::ADDRESS_LIMIT || va & 4095 != 0 {
            return Err(MapError::VirtualAddress(va));
        }
        self.map(va, gpa, true, writable, executable, allocate)?;
        self.users.insert(va);
        Ok(())
    }
    /// Install one uniformly admitted 2 MiB user extent. Replacing an existing
    /// PT retains that owner until after_flush, just like ordinary unmapping.
    /// # Safety
    /// Same stopped-root, RAM ownership and invalidation contract as map_user.
    pub unsafe fn map_user_2m<E>(
        &mut self,
        va: u64,
        gpa: u64,
        writable: bool,
        executable: bool,
        allocate: impl FnMut() -> Result<P, E>,
    ) -> Result<(), MapError<E>> {
        if va >= X86_64Abi::ADDRESS_LIMIT || !va.is_multiple_of(BLOCK_SIZE) {
            return Err(MapError::VirtualAddress(va));
        }
        if !gpa.is_multiple_of(BLOCK_SIZE)
            || gpa
                .checked_add(BLOCK_SIZE)
                .is_none_or(|end| end > self.physical_limit)
        {
            return Err(MapError::PhysicalAddress(gpa));
        }
        let flags = 5 | PS | u64::from(writable) << 1 | if executable { 0 } else { NX };
        self.map_at(va, gpa, flags, 21, allocate)?;
        self.users
            .extend((va..va + BLOCK_SIZE).step_by(PAGE_SIZE as usize));
        Ok(())
    }
    /// Materialize the old large mapping as exact 4 KiB leaves. Allocation and
    /// initialization complete before replacing the PDE; failure leaves it intact.
    /// # Safety
    /// Same stopped/invalidation contract as map_user. Invalidate the former
    /// large translation before reentry, including when only one leaf changes.
    pub unsafe fn split_user_2m<E>(
        &mut self,
        va: u64,
        mut allocate: impl FnMut() -> Result<P, E>,
    ) -> Result<bool, MapError<E>> {
        if va >= X86_64Abi::ADDRESS_LIMIT || !va.is_multiple_of(PAGE_SIZE) {
            return Err(MapError::VirtualAddress(va));
        }
        if !self.is_user_2m(va) {
            return Ok(false);
        }
        let directory = &self.children[&(1, va >> 30)];
        let index = ((va >> 21) & 511) as usize;
        let old = read(directory, index);
        let page = allocate().map_err(MapError::Storage)?;
        physical(page.physical_address(), self.physical_limit)?;
        let base = old & PHYSICAL & !(BLOCK_SIZE - 1);
        // A/D, rights and cache attributes survive. Large PAT(bit12) becomes
        // the ordinary PTE PAT(bit7); it is not part of the large physical base.
        let flags = old & (NX | 0xf7f) | ((old >> 12) & 1) << 7;
        for slot in 0..512 {
            write(&page, slot, (base + slot as u64 * PAGE_SIZE) | flags);
        }
        let address = page.physical_address();
        assert!(self.children.insert((2, va >> 21), page).is_none());
        // Parent rights stay permissive so a subsequent single-leaf change
        // can independently alter W/U/NX without changing its neighbors.
        write(
            &self.children[&(1, va >> 30)],
            index,
            address | 7 | (old & 0x20),
        );
        Ok(true)
    }
    /// # Safety
    /// Same stopped/invalidation contract as map_user. Only canonical high-half
    /// control addresses are accepted; their leaves are supervisor-only.
    pub unsafe fn map_supervisor<E>(
        &mut self,
        va: u64,
        gpa: u64,
        writable: bool,
        executable: bool,
        allocate: impl FnMut() -> Result<P, E>,
    ) -> Result<(), MapError<E>> {
        if va < 0xffff_8000_0000_0000 || va & 4095 != 0 {
            return Err(MapError::VirtualAddress(va));
        }
        self.map(va, gpa, false, writable, executable, allocate)
    }
    fn map<E>(
        &mut self,
        va: u64,
        gpa: u64,
        user: bool,
        writable: bool,
        executable: bool,
        allocate: impl FnMut() -> Result<P, E>,
    ) -> Result<(), MapError<E>> {
        let flags =
            1 | u64::from(writable) << 1 | u64::from(user) << 2 | if executable { 0 } else { NX };
        self.map_at(va, gpa, flags, 12, allocate)
    }
    fn map_at<E>(
        &mut self,
        va: u64,
        gpa: u64,
        flags: u64,
        leaf_shift: u32,
        mut allocate: impl FnMut() -> Result<P, E>,
    ) -> Result<(), MapError<E>> {
        physical(gpa, self.physical_limit)?;
        if leaf_shift == 12 && self.is_user_2m(va) {
            // SAFETY: inherited stopped root and invalidation requirement.
            unsafe {
                self.split_user_2m(va, &mut allocate)?;
            }
        }
        let mut parent = None;
        let mut added: Vec<(Key, Option<Key>, usize)> = Vec::new();
        let levels = if leaf_shift == 21 { 2 } else { 3 };
        for (level, shift) in [39, 30, 21].into_iter().take(levels).enumerate() {
            let key = (level as u8, va >> shift);
            let index = ((va >> shift) & 511) as usize;
            if !self.children.contains_key(&key) {
                let page = match allocate().map_err(MapError::Storage).and_then(|page| {
                    physical(page.physical_address(), self.physical_limit)?;
                    Ok(page)
                }) {
                    Ok(page) => page,
                    Err(error) => {
                        for (key, parent, index) in added.into_iter().rev() {
                            let table = parent.map_or(&self.root, |k| &self.children[&k]);
                            write(table, index, 0);
                            self.retired.push(self.children.remove(&key).unwrap());
                        }
                        return Err(error);
                    }
                };
                for i in 0..512 {
                    write(&page, i, 0);
                }
                let table = parent.map_or(&self.root, |k| &self.children[&k]);
                // Parent permission is permissive; leaf U/S, W and NX govern.
                write(table, index, page.physical_address() | 7);
                self.children.insert(key, page);
                added.push((key, parent, index));
            }
            parent = Some(key);
        }
        let leaf = &self.children[&parent.unwrap()];
        write(leaf, ((va >> leaf_shift) & 511) as usize, gpa | flags);
        if leaf_shift == 21 {
            if let Some(old) = self.children.remove(&(2, va >> 21)) {
                self.retired.push(old);
            }
        }
        Ok(())
    }
    /// # Safety
    /// Same stopped/invalidation contract as map_user. Empty tables are detached
    /// but retained until after_flush; stale hardware walks cannot use freed RAM.
    /// This original 4 KiB API requires a split leaf; large-map clients use
    /// unmap_user_range with their allocator for transparent partial splitting.
    pub unsafe fn unmap_user(&mut self, va: u64) -> bool {
        assert!(
            !self.is_user_2m(va),
            "split a large leaf before single-page removal"
        );
        if !self.users.remove(&va) {
            return false;
        }
        write(
            &self.children[&(2, va >> 21)],
            ((va >> 12) & 511) as usize,
            0,
        );
        self.retire_empty(va, 2);
        true
    }
    fn retire_empty(&mut self, va: u64, depth: usize) {
        let shifts = [39, 30, 21];
        for level in (0..=depth).rev() {
            let key = (level as u8, va >> shifts[level]);
            // Low-half branches contain only user leaves. Their existing
            // membership index is authoritative for both 4 KiB and 2 MiB
            // mappings, including after a split. Scanning the hardware table
            // after every removal makes ascending teardown quadratic per PT.
            let length = 1 << shifts[level];
            if self.contains_user_range(va & !(length - 1), length) {
                break;
            }
            let table = if level == 0 {
                &self.root
            } else {
                &self.children[&((level - 1) as u8, va >> shifts[level - 1])]
            };
            write(table, ((va >> shifts[level]) & 511) as usize, 0);
            self.retired.push(self.children.remove(&key).unwrap());
        }
    }
    fn unmap_block(&mut self, va: u64) -> bool {
        if !self.contains_user_range(va, BLOCK_SIZE) {
            return false;
        }
        write(
            &self.children[&(1, va >> 30)],
            ((va >> 21) & 511) as usize,
            0,
        );
        self.users.extract_if(va..va + BLOCK_SIZE, |_| true).count();
        if let Some(table) = self.children.remove(&(2, va >> 21)) {
            // The PDE is detached. Retain the entire old PT until the same
            // invalidation boundary as an individually removed final leaf.
            self.retired.push(table);
        }
        self.retire_empty(va, 1);
        true
    }
    /// # Safety
    /// Same stopped/RAM/invalidation contract as map_user. Partial large leaves
    /// split before removal; allocation failure keeps the unsplit mapping intact.
    pub unsafe fn unmap_user_range<E>(
        &mut self,
        va: u64,
        length: u64,
        mut allocate: impl FnMut() -> Result<P, E>,
    ) -> Result<bool, MapError<E>> {
        let end = va.checked_add(length).ok_or(MapError::VirtualAddress(va))?;
        if va >= X86_64Abi::ADDRESS_LIMIT
            || end > X86_64Abi::ADDRESS_LIMIT
            || !va.is_multiple_of(PAGE_SIZE)
            || !length.is_multiple_of(PAGE_SIZE)
        {
            return Err(MapError::VirtualAddress(va));
        }
        let mut changed = false;
        let mut address = va;
        while address < end {
            if address.is_multiple_of(BLOCK_SIZE) && end - address >= BLOCK_SIZE {
                changed |= self.unmap_block(address);
                address += BLOCK_SIZE;
                continue;
            }
            if self.is_user_2m(address) {
                // SAFETY: inherited stopped root and allocator contract.
                unsafe {
                    self.split_user_2m(address, &mut allocate)?;
                }
            }
            // SAFETY: no remaining large mapping at this address.
            changed |= unsafe { self.unmap_user(address) };
            address += PAGE_SIZE;
        }
        Ok(changed)
    }
    /// # Safety
    /// Same stopped/invalidation contract as unmap_user.
    pub unsafe fn clear_users(&mut self) {
        while let Some(&va) = self.users.first() {
            self.unmap_block(va & !(BLOCK_SIZE - 1));
        }
    }
    /// # Safety
    /// Every vCPU which could cache a retired table has completed invalidation
    /// and is stopped. A KVM exit/entry alone does not prove that CR3 was flushed.
    pub unsafe fn after_flush(&mut self) {
        self.retired.clear();
    }
}

#[cfg(test)]
mod tests;
