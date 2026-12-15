// SPDX-License-Identifier: GPL-3.0-or-later
//! Provided buffer groups. The ring owns metadata and serializes transitions.
//! Only descriptor pages are retained. Data addresses belong to the submitter.
use super::{Errno, Result, UringSqe};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};

const BIDS: u32 = 1 << 16;
const MMAP: u16 = 1;
const INC: u16 = 2;
const BUF_MORE: u32 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buffer {
    pub address: u64,
    pub length: u32,
    pub id: u16,
}
impl Buffer {
    pub fn selected_len(self, requested: u32) -> u32 {
        if requested == 0 {
            self.length
        } else {
            requested.min(self.length)
        }
    }
}

/// Each successful registration supplies exactly the validated number of
/// descriptors. Writeback never touches bid or the overlaid producer tail.
pub trait Descriptors {
    fn tail_acquire(&self) -> u16;
    fn read(&self, index: usize) -> Buffer;
    fn update(&self, index: usize, address: Option<u64>, length: u32);
}

/// Physical storage only. The 14-byte descriptor and the writeback
/// fields end before the producer's overlaid tail, including at slot zero.
pub trait DescriptorMemory {
    fn acquire_tail(&self) -> u16;
    fn load(&self, offset: usize, bytes: &mut [u8]);
    fn store(&self, offset: usize, bytes: &[u8]);
}
impl<M: DescriptorMemory> Descriptors for M {
    fn tail_acquire(&self) -> u16 {
        self.acquire_tail()
    }
    fn read(&self, index: usize) -> Buffer {
        let mut b = [0; 14];
        self.load(index * 16, &mut b);
        Buffer {
            address: u64::from_le_bytes(b[..8].try_into().unwrap()),
            length: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            id: u16::from_le_bytes(b[12..14].try_into().unwrap()),
        }
    }
    fn update(&self, index: usize, address: Option<u64>, length: u32) {
        let mut b = [0; 12];
        let start = if let Some(a) = address {
            b[..8].copy_from_slice(&a.to_le_bytes());
            0
        } else {
            8
        };
        b[8..].copy_from_slice(&length.to_le_bytes());
        self.store(index * 16 + start, &b[start..]);
    }
}

struct Run {
    first: Buffer,
    stride: u32,
    count: u32,
}
#[derive(Default)]
struct Classic {
    runs: VecDeque<Run>,
    count: u32,
}
impl Classic {
    fn remove(&mut self, n: u32) -> i32 {
        let removed = n.min(self.count);
        self.count -= removed;
        let mut left = removed;
        while left != 0 {
            let r = self.runs.front_mut().unwrap();
            if left < r.count {
                r.first.address += u64::from(left) * u64::from(r.stride);
                r.first.id += left as u16;
                r.count -= left;
                break;
            }
            left -= r.count;
            self.runs.pop_front();
        }
        removed as i32
    }
}

enum Source<M> {
    Classic(Classic),
    Ring {
        memory: M,
        head: u16,
        entries: u16,
        incremental: bool,
    },
}
pub struct Group<M> {
    pub identity: u64,
    owner: u64,
    source: Source<M>,
}
impl<M> Group<M> {
    pub fn slots(&self) -> usize {
        match &self.source {
            Source::Classic(c) => c.count as usize,
            Source::Ring { entries, .. } => *entries as usize,
        }
    }
}

pub struct Pools<M> {
    groups: BTreeMap<u16, Group<M>>,
    retired: BTreeMap<u64, Group<M>>,
    busy: BTreeSet<u64>,
    contended: BTreeSet<u64>,
    next: u64,
}
impl<M> Default for Pools<M> {
    fn default() -> Self {
        Self {
            groups: BTreeMap::new(),
            retired: BTreeMap::new(),
            busy: BTreeSet::new(),
            contended: BTreeSet::new(),
            next: 0,
        }
    }
}
impl<M> core::ops::Index<&u16> for Pools<M> {
    type Output = Group<M>;
    fn index(&self, id: &u16) -> &Self::Output {
        &self.groups[id]
    }
}

/// Validate at import, before queuing the operation. access_ok checks the
/// address domain, not whether every page is currently resident or writable.
pub fn validate(s: &UringSqe, access_ok: impl FnOnce(u64, usize) -> bool) -> Result<()> {
    let count = s.fd() as u32;
    if s.op_flags() != 0 || s.u32(44) != 0 {
        return Err(Errno(22));
    }
    if s.opcode() == 32 {
        if !(1..=BIDS).contains(&count) || s.length() != 0 || s.address() != 0 || s.offset() != 0 {
            return Err(Errno(22));
        }
        return Ok(());
    }
    if s.opcode() != 31 {
        return Err(Errno(22));
    }
    if !(1..=BIDS).contains(&count) {
        return Err(Errno(7));
    }
    if s.length() == 0 {
        return Err(Errno(22));
    }
    let size = u64::from(count) * u64::from(s.length());
    s.address().checked_add(size).ok_or(Errno(75))?;
    if !access_ok(s.address(), usize::try_from(size).map_err(|_| Errno(75))?) {
        return Err(Errno(14));
    }
    if s.offset() >= u64::from(BIDS) {
        return Err(Errno(7));
    }
    if s.offset() + u64::from(count) > u64::from(BIDS) {
        return Err(Errno(22));
    }
    Ok(())
}

pub enum Allocation {
    Pin { address: u64, size: u64 },
    Map { size: u64 },
}
/// Linux decodes the mmap selector before extracting the group. Dropping
/// high bits directly into a u16 would let invalid offsets alias group zero.
pub fn mapping_id(offset: u64) -> Result<Option<u16>> {
    const MASK: u64 = 0xf800_0000;
    if offset & MASK != 0x8000_0000 {
        return Ok(None);
    }
    let id = ((offset & !MASK) >> 16) as u32;
    u16::try_from(id).map(Some).map_err(|_| Errno(12))
}

impl<M> Pools<M> {
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }
    pub fn idle(&self) -> bool {
        self.busy.is_empty() && self.retired.is_empty()
    }
    pub fn retired(&self, key: u64) -> bool {
        self.retired.contains_key(&key)
    }
    pub fn busy(&self, id: u16) -> Option<u64> {
        let key = self.groups.get(&id)?.identity;
        self.busy.contains(&key).then_some(key)
    }
    pub fn contend(&mut self, keys: impl IntoIterator<Item = u64>) {
        self.contended.extend(keys)
    }
    pub fn release(&mut self, key: u64) -> (bool, Option<Group<M>>) {
        self.busy.remove(&key);
        (self.contended.remove(&key), self.retired.remove(&key))
    }
    fn insert(&mut self, id: u16, owner: u64, source: Source<M>) {
        self.next = self.next.wrapping_add(1);
        self.groups.insert(
            id,
            Group {
                identity: self.next,
                owner,
                source,
            },
        );
    }
    pub fn manage(&mut self, s: &UringSqe, owner: u64) -> Result<i32> {
        validate(s, |_, _| true)?;
        let id = s.buffer_group();
        let count = s.fd() as u32;
        if self.busy(id).is_some() {
            return Err(Errno(16));
        }
        if s.opcode() == 31 && !self.groups.contains_key(&id) {
            self.insert(id, owner, Source::Classic(Classic::default()));
        }
        let group = self.groups.get_mut(&id).ok_or(Errno(2))?;
        let Source::Classic(c) = &mut group.source else {
            return Err(Errno(22));
        };
        if s.opcode() == 32 {
            return Ok(c.remove(count));
        }
        if c.count != 0 && group.owner != owner {
            return Err(Errno(17));
        }
        let accepted = count.min(u32::from(u16::MAX) - c.count);
        if accepted == 0 {
            return Err(Errno(75));
        }
        c.runs.try_reserve(1).map_err(|_| Errno(12))?;
        group.owner = owner;
        c.runs.push_back(Run {
            first: Buffer {
                address: s.address(),
                length: s.length().min(0x7fff_f000),
                id: s.offset() as u16,
            },
            count: accepted,
            stride: s.length(),
        });
        c.count += accepted;
        Ok(0)
    }
    pub fn register<E: From<Errno>>(
        &mut self,
        bytes: &[u8; 40],
        owner: u64,
        allocate: impl FnOnce(Allocation) -> core::result::Result<M, E>,
    ) -> core::result::Result<(), E> {
        let id = u16::from_le_bytes(bytes[12..14].try_into().unwrap());
        let flags = u16::from_le_bytes(bytes[14..16].try_into().unwrap());
        let address = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if bytes[16..].iter().any(|&b| b != 0)
            || flags & !(MMAP | INC) != 0
            || !n.is_power_of_two()
            || n >= BIDS
        {
            return Err(Errno(22).into());
        }
        if self.groups.get(&id).is_some_and(|g| g.slots() != 0) {
            return Err(Errno(17).into());
        }
        let size = (u64::from(n) * 16).next_multiple_of(4096);
        let memory = allocate(if flags & MMAP != 0 {
            Allocation::Map { size }
        } else {
            if address == 0 {
                return Err(Errno(14).into());
            }
            if !address.is_multiple_of(4096) {
                return Err(Errno(22).into());
            }
            address.checked_add(size).ok_or(Errno(75))?;
            Allocation::Pin { address, size }
        })?;
        self.insert(
            id,
            owner,
            Source::Ring {
                memory,
                head: 0,
                entries: n as u16,
                incremental: flags & INC != 0,
            },
        );
        Ok(())
    }
    pub fn unregister(&mut self, bytes: &[u8; 40]) -> Result<Option<Group<M>>> {
        if bytes[14..].iter().any(|&b| b != 0) {
            return Err(Errno(22));
        }
        let id = u16::from_le_bytes(bytes[12..14].try_into().unwrap());
        if !matches!(
            self.groups.get(&id).ok_or(Errno(2))?.source,
            Source::Ring { .. }
        ) {
            return Err(Errno(22));
        }
        let group = self.groups.remove(&id).unwrap();
        if self.busy.contains(&group.identity) {
            self.retired.insert(group.identity, group);
            return Ok(None);
        }
        Ok(Some(group))
    }
    pub fn status(&self, bytes: &mut [u8; 40]) -> Result<()> {
        if bytes[8..].iter().any(|&b| b != 0) {
            return Err(Errno(22));
        }
        let id = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        let id = u16::try_from(id).map_err(|_| Errno(2))?;
        let Source::Ring { head, .. } = &self.groups.get(&id).ok_or(Errno(2))?.source else {
            return Err(Errno(22));
        };
        bytes[4..8].copy_from_slice(&u32::from(*head).to_le_bytes());
        Ok(())
    }
    pub fn descriptors(&self, id: u16) -> Option<&M> {
        match &self.groups.get(&id)?.source {
            Source::Ring { memory, .. } => Some(memory),
            _ => None,
        }
    }
}

impl<M: Descriptors> Pools<M> {
    pub fn select(&mut self, id: u16, owner: u64) -> Result<(u64, Buffer)> {
        let g = self.groups.get(&id).ok_or(Errno(105))?;
        if g.owner != owner {
            return Err(Errno(14));
        }
        if self.busy.contains(&g.identity) {
            return Err(Errno(16));
        }
        let b = match &g.source {
            Source::Classic(c) => c.runs.front().ok_or(Errno(105))?.first,
            Source::Ring {
                memory,
                head,
                entries,
                ..
            } => {
                let available = memory.tail_acquire().wrapping_sub(*head);
                if available == 0 {
                    return Err(Errno(105));
                }
                if available > *entries {
                    return Err(Errno(22));
                }
                memory.read(usize::from(*head & (*entries - 1)))
            }
        };
        self.busy.insert(g.identity);
        Ok((g.identity, b))
    }
    /// A parked copy retains its original generation. Never commit into a
    /// replacement group or use newly published pointers as data destinations.
    pub fn commit(&mut self, id: u16, key: u64, b: Buffer, result: Result<i32>) -> u32 {
        let g = self
            .groups
            .get_mut(&id)
            .filter(|g| g.identity == key)
            .or_else(|| self.retired.get_mut(&key))
            .expect("leased buffer group");
        let flags = 1 | (u32::from(b.id) << 16);
        match &mut g.source {
            Source::Classic(c) => {
                c.remove(1);
            }
            Source::Ring {
                memory,
                head,
                entries,
                incremental,
            } => {
                let Ok(n) = result else { return flags };
                if *incremental {
                    if n == 0 {
                        return flags | BUF_MORE;
                    }
                    let index = usize::from(*head & (*entries - 1));
                    let used = (n as u32).min(b.length);
                    if used < b.length || used == 0 {
                        memory.update(
                            index,
                            Some(b.address.wrapping_add(u64::from(used))),
                            b.length - used,
                        );
                        return flags | BUF_MORE;
                    }
                    memory.update(index, None, 0);
                }
                *head = head.wrapping_add(1);
            }
        }
        flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(op: u8, count: u32, id: u16, first: u64, addr: u64, len: u32) -> UringSqe {
        let mut s = UringSqe([0; 64]);
        s.0[0] = op;
        s.0[4..8].copy_from_slice(&count.to_le_bytes());
        s.0[8..16].copy_from_slice(&first.to_le_bytes());
        s.0[16..24].copy_from_slice(&addr.to_le_bytes());
        s.0[24..28].copy_from_slice(&len.to_le_bytes());
        s.0[40..42].copy_from_slice(&id.to_le_bytes());
        s
    }
    struct Empty;
    impl Descriptors for Empty {
        fn tail_acquire(&self) -> u16 {
            0
        }
        fn read(&self, _: usize) -> Buffer {
            unreachable!()
        }
        fn update(&self, _: usize, _: Option<u64>, _: u32) {
            unreachable!()
        }
    }
    #[test]
    fn all_group_numbers_and_full_lists_do_not_share_a_slot_budget() {
        let mut pools = Pools::<Empty>::default();
        for id in 0..=u16::MAX {
            let add = command(31, BIDS, id, 0, 0x1000, 32);
            assert_eq!(pools.manage(&add, 1), Ok(0));
            assert_eq!(pools[&id].slots(), 65535);
        }
        assert_eq!(
            pools.manage(&command(31, 1, 65535, 0, 0, 1), 1),
            Err(Errno(75))
        );
        assert_eq!(
            pools.manage(&command(32, 65536, 65535, 0, 0, 0), 1),
            Ok(65535)
        );
        assert_eq!(pools[&0].slots(), 65535);
        assert_eq!(pools[&65535].slots(), 0);
    }
    #[test]
    fn classic_fifo_crosses_runs_with_original_stride_and_partial_capacity() {
        let mut p = Pools::<Empty>::default();
        p.manage(&command(31, 65532, 3, 0, 0x1200, 1), 1).unwrap();
        p.manage(&command(31, 4, 3, 65532, 0x3300, u32::MAX), 1)
            .unwrap();
        assert_eq!(p.manage(&command(32, 65533, 3, 0, 0, 0), 1), Ok(65533));
        assert_eq!(p.select(3, 2), Err(Errno(14)));
        let (key, b) = p.select(3, 1).unwrap();
        assert_eq!(
            b,
            Buffer {
                address: 0x3300 + u64::from(u32::MAX),
                length: 0x7fff_f000,
                id: 65533
            }
        );
        assert_eq!(p.select(3, 1), Err(Errno(16)));
        p.contend([key]);
        assert_eq!(p.commit(3, key, b, Ok(1)), 1 | (65533 << 16));
        assert!(p.release(key).0);
        assert_eq!(p[&3].slots(), 1);
        assert_eq!(p.manage(&command(32, BIDS, 3, 0, 0, 0), 1), Ok(1));
        assert_eq!(p.select(3, 1), Err(Errno(105)));
    }
    #[test]
    fn buffer_validation_order_and_empty_classic_conversion() {
        for (op, count, bid, addr, errno) in [
            (31, 0, 0, 0, 7),
            (31, 65537, 0, 0, 7),
            (31, 1, 65536, 0, 7),
            (31, 2, 65535, 0, 22),
            (31, 2, 0, u64::MAX - 1, 75),
            (32, 65537, 0, 0, 22),
        ] {
            assert_eq!(
                validate(&command(op, count, 0, bid, addr, 1), |_, _| true),
                Err(Errno(errno))
            );
        }
        assert_eq!(
            validate(&command(31, 1, 0, 65536, 0, 1), |_, _| false),
            Err(Errno(14))
        );
        let mut p = Pools::<Empty>::default();
        let add = command(31, 1, 0, 65535, 0x1000, 1);
        p.manage(&add, 7).unwrap();
        let mut reg = [0; 40];
        reg[8..12].copy_from_slice(&32768u32.to_le_bytes());
        reg[14] = 3;
        assert_eq!(p.register::<Errno>(&reg, 7, |_| panic!()), Err(Errno(17)));
        assert_eq!(p.manage(&command(32, 1, 0, 0, 0, 0), 7), Ok(1));
        p.register::<Errno>(&reg, 7, |a| {
            assert!(matches!(a, Allocation::Map { size: 524288 }));
            Ok(Empty)
        })
        .unwrap();
        assert_eq!(p.manage(&add, 7), Err(Errno(22)));
        assert!(matches!(p.unregister(&reg), Err(Errno(22))));
        reg[14] = 0;
        assert!(p.unregister(&reg).unwrap().is_some());
        assert_eq!(p.status(&mut [0; 40]), Err(Errno(2)));
    }
}
