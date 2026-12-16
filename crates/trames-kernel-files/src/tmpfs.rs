// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux tmpfs limits and sparse pages. The owner serializes inode changes.
use crate::Errno;
use alloc::{collections::BTreeMap, vec::Vec};
type Result<T> = core::result::Result<T, Errno>;
pub const PAGE: usize = 4096;
fn tmpfs_quantity(value: &str) -> Result<u64> {
    let (number, shift) = match value.as_bytes().last() {
        Some(b'k' | b'K') => (&value[..value.len() - 1], 10),
        Some(b'm' | b'M') => (&value[..value.len() - 1], 20),
        Some(b'g' | b'G') => (&value[..value.len() - 1], 30),
        Some(b't' | b'T') => (&value[..value.len() - 1], 40),
        Some(b'p' | b'P') => (&value[..value.len() - 1], 50),
        Some(b'e' | b'E') => (&value[..value.len() - 1], 60),
        _ => (value, 0),
    };
    number
        .parse::<u64>()
        .map_err(|_| Errno(22))?
        .checked_mul(1u64 << shift)
        .ok_or(Errno(22))
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub bytes: u64,
    pub nodes: usize,
    pub mode: u32,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}
/// Zero in a user option disables accounting for that dimension. Keep
/// internal bounds representable by the sparse file and the host ABI.
pub const UNLIMITED_BYTES: u64 = i64::MAX as u64;
pub const UNLIMITED_NODES: usize = usize::MAX;

impl Options {
    /// Both supported LP64 ABIs have no highmem zone. As in shmem, take
    /// half of total RAM *pages*, independently for blocks and inodes.
    /// Standalone VFS clients without a capacity source get no artificial
    /// quota. An explicit size or nr_inodes overrides only its own dimension.
    pub fn mount(data: &[u8], memory: u64, mode: u32) -> Result<Self> {
        let pages = memory / PAGE as u64 / 2;
        let (bytes, nodes) = if pages == 0 {
            (UNLIMITED_BYTES, UNLIMITED_NODES)
        } else {
            (pages * PAGE as u64, pages as usize)
        };
        Self::parse(data, memory, bytes, nodes, mode)
    }
    /// Unspecified parameters keep their original values on remount.
    /// A previously unlimited dimension cannot be accounted retroactively.
    pub fn reconfigure(
        data: &[u8],
        memory: u64,
        current: (u64, usize),
        used: (u64, usize),
    ) -> Result<(u64, usize)> {
        let next = Self::parse(data, memory, current.0, current.1, 0)?;
        if next.bytes < used.0
            || next.nodes < used.1
            || (current.0 >= UNLIMITED_BYTES && next.bytes < UNLIMITED_BYTES)
            || (current.1 == UNLIMITED_NODES && next.nodes != UNLIMITED_NODES)
        {
            return Err(Errno(22));
        }
        Ok((next.bytes, next.nodes))
    }
    fn parse(
        data: &[u8],
        memory: u64,
        mut size: u64,
        mut nodes: usize,
        mut mode: u32,
    ) -> Result<Self> {
        let mut uid = None;
        let mut gid = None;
        for item in data.split(|b| *b == b',').filter(|v| !v.is_empty()) {
            let at = item.iter().position(|b| *b == b'=').ok_or(Errno(22))?;
            let (key, value) = (&item[..at], &item[at + 1..]);
            let value = core::str::from_utf8(value).map_err(|_| Errno(22))?;
            match key {
                b"uid" | b"gid" => {
                    let id = value.parse::<u32>().map_err(|_| Errno(22))?;
                    if id == u32::MAX {
                        return Err(Errno(22));
                    }
                    if key == b"uid" {
                        uid = Some(id);
                    } else {
                        gid = Some(id);
                    }
                }
                b"mode" => {
                    mode = u32::from_str_radix(value, 8).map_err(|_| Errno(22))?;
                    if mode & !0o7777 != 0 {
                        return Err(Errno(22));
                    }
                }
                b"size" => {
                    let bytes = if let Some(percent) = value.strip_suffix('%') {
                        let percent = percent.parse::<u64>().map_err(|_| Errno(22))?;
                        // Use the same session capacity reported by /proc/meminfo.
                        // The mount records a ceiling; it does not reserve memory.
                        u64::try_from(
                            ((memory / PAGE as u64 * PAGE as u64) as u128 * percent as u128) / 100,
                        )
                        .map_err(|_| Errno(22))?
                    } else {
                        tmpfs_quantity(value)?
                    };
                    size = if bytes == 0 {
                        UNLIMITED_BYTES
                    } else {
                        bytes.checked_add(4095).ok_or(Errno(22))? & !4095
                    };
                    if size > i64::MAX as u64 {
                        return Err(Errno(22));
                    }
                }
                b"nr_blocks" => {
                    let blocks = tmpfs_quantity(value)?;
                    size = if blocks == 0 {
                        UNLIMITED_BYTES
                    } else {
                        blocks
                            .checked_mul(PAGE as u64)
                            .filter(|&v| v <= i64::MAX as u64)
                            .ok_or(Errno(22))?
                    };
                }
                b"nr_inodes" => {
                    let quantity = tmpfs_quantity(value)?;
                    nodes = if quantity == 0 {
                        UNLIMITED_NODES
                    } else {
                        usize::try_from(quantity).map_err(|_| Errno(22))?
                    };
                }
                _ => return Err(Errno(95)),
            }
        }
        Ok(Self {
            bytes: size,
            nodes,
            mode,
            uid,
            gid,
        })
    }
}

/// Anonymous descriptions can close while their filesystem is borrowed.
/// Prepare sparse bitmap words on creation. Closing only links a previously
/// empty word into the ready list, even when the slot number is very large.
#[derive(Default)]
pub struct Releases {
    words: BTreeMap<usize, ReleaseWord>,
    head: Option<usize>,
}
#[derive(Default)]
struct ReleaseWord {
    live: usize,
    pending: u64,
    next: Option<usize>,
}
impl Releases {
    pub fn register(&mut self, index: usize) {
        self.words.entry(index / 64).or_default().live += 1;
    }
    pub fn mark(&mut self, index: usize) {
        let key = index / 64;
        let word = self.words.get_mut(&key).expect("registered tmpfs slot");
        if word.pending == 0 {
            word.next = self.head.replace(key);
        }
        word.pending |= 1 << (index % 64);
    }
    pub fn pop(&mut self) -> Option<usize> {
        let key = self.head?;
        let word = self.words.get_mut(&key).unwrap();
        let bit = word.pending.trailing_zeros() as usize;
        word.pending &= word.pending - 1;
        if word.pending == 0 {
            self.head = word.next.take();
        }
        Some(key * 64 + bit)
    }
    pub fn unregister(&mut self, index: usize) {
        let key = index / 64;
        let word = self.words.get_mut(&key).unwrap();
        debug_assert_eq!(word.pending & (1 << (index % 64)), 0);
        word.live -= 1;
        if word.live == 0 {
            self.words.remove(&key);
        }
    }
}

/// Missing pages have no charge. Growth and hole reads never allocate.
#[derive(Default)]
pub struct Sparse {
    pages: BTreeMap<usize, Vec<u8>>,
    end: usize,
}
impl Sparse {
    pub fn size(&self) -> usize {
        self.end
    }
    pub fn allocated(&self) -> usize {
        self.pages.len() * PAGE
    }
    pub fn contains_page(&self, index: usize) -> bool {
        self.pages.contains_key(&index)
    }
    /// Transfer ownership to an already populated mapped frame. Logical
    /// length is unchanged. The owner accounts for the replacement page.
    pub fn release_page(&mut self, index: usize) {
        self.pages.remove(&index);
    }
    pub fn range(&self, at: usize) -> &[u8] {
        static ZERO: [u8; PAGE] = [0; PAGE];
        if at >= self.end {
            return &[];
        }
        let offset = at % PAGE;
        let page = self
            .pages
            .get(&(at / PAGE))
            .map_or(ZERO.as_slice(), Vec::as_slice);
        &page[offset..PAGE.min(offset + (self.end - at))]
    }
    /// Reserve whole backing pages without changing EOF or touching data.
    /// Shared frames already charged by the caller do not need a second copy.
    /// On failure only newly owned pages are rolled back.
    pub fn reserve(
        &mut self,
        range: core::ops::Range<usize>,
        available: u64,
        shared: impl Fn(usize) -> bool,
        mut room: impl FnMut() -> bool,
    ) -> Result<()> {
        let mut added = Vec::new();
        for index in range.start / PAGE..range.end.div_ceil(PAGE) {
            if self.pages.contains_key(&index) || shared(index) {
                continue;
            }
            let full = added.len() as u64 >= available / PAGE as u64;
            let mut page = Vec::new();
            if full
                || !room()
                || added.try_reserve(1).is_err()
                || page.try_reserve_exact(PAGE).is_err()
            {
                for i in added {
                    self.pages.remove(&i);
                }
                return Err(Errno(if full { 28 } else { 12 }));
            }
            page.resize(PAGE, 0);
            self.pages.insert(index, page);
            added.push(index);
        }
        Ok(())
    }

    pub fn resize(&mut self, end: usize) {
        if end <= self.end {
            let first = end.div_ceil(PAGE);
            while self
                .pages
                .last_key_value()
                .is_some_and(|(&i, _)| i >= first)
            {
                self.pages.pop_last();
            }
            if let Some(page) = self.pages.get_mut(&(end / PAGE)) {
                page[end % PAGE..].fill(0);
            }
        }
        self.end = end;
    }
    /// Stop at the first unavailable page. The caller charges only the
    /// increase in allocated bytes, including after a short write.
    pub fn write(
        &mut self,
        at: usize,
        bytes: &[u8],
        mut available: u64,
        mut room: impl FnMut() -> bool,
    ) -> Result<usize> {
        let mut done = 0;
        while done < bytes.len() {
            let pos = at.checked_add(done).ok_or(Errno(27))?;
            let offset = pos % PAGE;
            let n = (PAGE - offset)
                .min(bytes.len() - done)
                .min(usize::MAX - pos);
            if n == 0 {
                if done == 0 {
                    return Err(Errno(27));
                }
                break;
            }
            let page = match self.pages.entry(pos / PAGE) {
                alloc::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                alloc::collections::btree_map::Entry::Vacant(e) => {
                    let mut page = Vec::new();
                    if available < PAGE as u64 || !room() || page.try_reserve_exact(PAGE).is_err() {
                        if done == 0 {
                            return Err(Errno(if available < PAGE as u64 { 28 } else { 12 }));
                        }
                        break;
                    }
                    page.resize(PAGE, 0);
                    available -= PAGE as u64;
                    e.insert(page)
                }
            };
            page[offset..offset + n].copy_from_slice(&bytes[done..done + n]);
            done += n;
            self.end = self.end.max(pos + n);
        }
        Ok(done)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preallocation_is_atomic_and_preserves_holes_outside_its_range() {
        let mut f = Sparse::default();
        let page = PAGE as u64;
        f.write(PAGE, b"x", page, || true).unwrap();
        let extent = 1..3 * PAGE + 1;
        assert_eq!(
            f.reserve(extent.clone(), page, |i| i == 2, || true),
            Err(Errno(28))
        );
        let mut calls = 0;
        assert_eq!(
            f.reserve(
                extent.clone(),
                3 * page,
                |_| false,
                || {
                    calls += 1;
                    calls < 3
                }
            ),
            Err(Errno(12))
        );
        assert_eq!(f.allocated(), PAGE);
        f.reserve(extent, 2 * page, |i| i == 2, || true).unwrap();
        assert_eq!(f.size(), PAGE + 1);
        assert_eq!(f.range(PAGE), b"x");
        assert_eq!(f.allocated(), 3 * PAGE);
        assert!(!f.contains_page(2));
        f.resize(f.size());
        assert_eq!(f.allocated(), 2 * PAGE);
    }

    #[test]
    fn sparse_retirement_coalesces_aliases_and_reuses_reaped_slots() {
        let mut pending = Releases::default();
        let high = usize::MAX - 64;
        for i in [32, 4096, 4097, high] {
            pending.register(i);
        }
        assert_eq!(pending.words.len(), 3);
        for i in [high, 4096, 32, 4097, 4097, 32] {
            pending.mark(i);
        }
        let mut all = Vec::new();
        while let Some(i) = pending.pop() {
            all.push(i);
        }
        all.sort_unstable();
        assert_eq!(all, [32, 4096, 4097, high]);
        for i in all {
            pending.mark(i);
            assert_eq!(pending.pop(), Some(i));
            pending.unregister(i);
            pending.register(i);
            pending.mark(i);
            assert_eq!(pending.pop(), Some(i));
            pending.unregister(i);
        }
        assert!(pending.words.is_empty());
        assert_eq!(pending.pop(), None);
    }
    #[test]
    fn boot_options_and_limits() {
        let parse = |s: &[u8]| Options::mount(s, 1 << 20, 0o1777);
        let o = parse(b"size=20%,mode=0755,nr_inodes=800k,uid=12,gid=13").unwrap();
        assert_eq!(
            (o.bytes, o.mode, o.nodes, o.uid, o.gid),
            (52 * 4096, 0o755, 800 * 1024, Some(12), Some(13))
        );
        assert_eq!(parse(b"nr_blocks=2").unwrap().bytes, 8192);
        for s in [
            b"mode=888".as_slice(),
            b"size=18446744073709551615k",
            b"uid=4294967295",
            b"nr_inodes=2%",
        ] {
            assert_eq!(parse(s), Err(Errno(22)));
        }
    }
    #[test]
    fn defaults_follow_ram_pages_and_quota_changes_are_independent() {
        let memory = 513 * PAGE as u64 + 4095;
        let parse = |data: &[u8]| Options::mount(data, memory, 0o1777).unwrap();
        assert_eq!((parse(b"").bytes, parse(b"").nodes), (256 * 4096, 256));
        assert_eq!(parse(b"size=50%").bytes, 257 * 4096);
        assert_eq!(parse(b"size=0").nodes, 256);
        assert_eq!(parse(b"nr_inodes=0").bytes, 256 * 4096);
        let old = (8 * 4096, 6);
        let resize = |args: &[u8], from| Options::reconfigure(args, memory, from, (4096, 4));
        assert_eq!(resize(b"mode=700", old), Ok(old));
        assert_eq!(resize(b"nr_blocks=1", old), Ok((4096, 6)));
        assert_eq!(resize(b"nr_inodes=3", old), Err(Errno(22)));
        assert_eq!(resize(b"size=0,nr_inodes=4", old), Ok((UNLIMITED_BYTES, 4)));
        assert_eq!(resize(b"size=8k", (UNLIMITED_BYTES, 4)), Err(Errno(22)));
        assert_eq!(
            resize(b"nr_inodes=6", (4096, UNLIMITED_NODES)),
            Err(Errno(22))
        );
    }
    #[test]
    fn sparse_overwrite_and_partial_quota() {
        let mut f = Sparse::default();
        f.resize(1024 * PAGE);
        assert_eq!(f.allocated(), 0);
        assert_eq!(f.write(PAGE - 2, b"abc", 4096, || true), Ok(2));
        assert_eq!(f.range(PAGE - 2), b"ab");
        assert_eq!(f.write(PAGE, b"c", 0, || true), Err(Errno(28)));
        assert_eq!(f.write(PAGE, b"c", 4096, || false), Err(Errno(12)));
        assert_eq!(f.write(PAGE - 1, b"x", 0, || false), Ok(1));
        f.resize(PAGE - 1);
        f.resize(PAGE + 2);
        assert_eq!(f.range(PAGE - 2), b"a\0");
        assert_eq!(f.range(PAGE), [0, 0]);
        assert!(f.contains_page(0));
        f.release_page(0);
        assert!(!f.contains_page(0));
        assert_eq!(f.size(), PAGE + 2);
        assert_eq!(f.allocated(), 0);
        f.resize(0);
        assert_eq!(f.allocated(), 0);
    }
}
