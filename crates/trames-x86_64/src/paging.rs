// SPDX-License-Identifier: GPL-3.0-or-later
//! Four-level, 4 KiB, non-global x86 tables. Mapping policy stays in Memory.
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    ptr::NonNull,
};
use trames_execution::{GuestAbi, X86_64Abi};

pub const PAGE_SIZE: u64 = 4096;
const PHYSICAL: u64 = 0x000f_ffff_ffff_f000;
const NX: u64 = 1 << 63;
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
    pub fn user_pages(&self) -> usize {
        self.users.len()
    }
    /// Metadata-only membership, including a stopped leaf awaiting replacement.
    /// Transports use it to distinguish a non-present admission from a change
    /// that requires invalidation; detached table ownership is checked separately.
    pub fn contains_user(&self, va: u64) -> bool {
        self.users.contains(&va)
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
        mut allocate: impl FnMut() -> Result<P, E>,
    ) -> Result<(), MapError<E>> {
        physical(gpa, self.physical_limit)?;
        let mut parent = None;
        let mut added: Vec<(Key, Option<Key>, usize)> = Vec::new();
        for (level, shift) in [39, 30, 21].into_iter().enumerate() {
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
        let flags =
            1 | u64::from(writable) << 1 | u64::from(user) << 2 | if executable { 0 } else { NX };
        write(leaf, ((va >> 12) & 511) as usize, gpa | flags);
        Ok(())
    }
    /// # Safety
    /// Same stopped/invalidation contract as map_user. Empty tables are detached
    /// but retained until after_flush; stale hardware walks cannot use freed RAM.
    pub unsafe fn unmap_user(&mut self, va: u64) -> bool {
        if !self.users.remove(&va) {
            return false;
        }
        let mut parent = None;
        let mut path = Vec::new();
        for (level, shift) in [39, 30, 21].into_iter().enumerate() {
            let key = (level as u8, va >> shift);
            path.push((key, parent, ((va >> shift) & 511) as usize));
            parent = Some(key);
        }
        write(
            &self.children[&parent.unwrap()],
            ((va >> 12) & 511) as usize,
            0,
        );
        for (key, parent, index) in path.into_iter().rev() {
            if (0..512).any(|i| read(&self.children[&key], i) != 0) {
                break;
            }
            let table = parent.map_or(&self.root, |k| &self.children[&k]);
            write(table, index, 0);
            self.retired.push(self.children.remove(&key).unwrap());
        }
        true
    }
    /// # Safety
    /// Same stopped/invalidation contract as unmap_user.
    pub unsafe fn clear_users(&mut self) {
        let addresses: Vec<_> = self.users.iter().copied().collect();
        for va in addresses {
            unsafe {
                self.unmap_user(va);
            }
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
