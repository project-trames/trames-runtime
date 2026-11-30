// SPDX-License-Identifier: GPL-3.0-or-later
//! Flat 64-slot pages: no tree or per-descriptor Vec on the default path.
//! Only initialized slots enter resource iteration, including sparse bindless sets.
use super::*;
pub(in crate::backend) type Slot = [Option<Rc<Object>>; 2];
const PAGE: usize = 64;
struct Page {
    slots: [Slot; PAGE],
    mask: u64,
    active: usize,
}
impl Page {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| [None, None]),
            mask: 0,
            active: usize::MAX,
        }
    }
}
struct Flat {
    pages: Vec<Option<Box<Page>>>,
    active: Vec<usize>,
    ranges: Vec<(u64, u64)>,
}
enum Store {
    Flat(Flat),
    Sparse {
        slots: BTreeMap<(u32, u32), Slot>,
        ranges: BTreeMap<(u32, u32), (u64, u64)>,
    },
}
pub(in crate::backend) struct Slots {
    layout: Rc<Object>,
    variable: u32,
    store: Store,
    snapshot: Option<Rc<summary::DescriptorSnapshot>>,
}
impl Slots {
    pub(in crate::backend) fn new(layout: Rc<Object>, variable: u32) -> Self {
        static FLAT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let enabled = *FLAT.get_or_init(|| {
            std::env::var("TRAMES_VULKAN_DESCRIPTOR_SLOTS").map_or(true, |v| {
                !matches!(v.as_str(), "0" | "false" | "off" | "sparse")
            })
        });
        let store = (|| {
            if !enabled {
                return None;
            }
            let metadata = layout.layout();
            let count = metadata.slot_count(variable).div_ceil(PAGE);
            let (mut pages, mut ranges) = (Vec::new(), Vec::new());
            pages.try_reserve_exact(count).ok()?;
            ranges.try_reserve_exact(metadata.ranges).ok()?;
            pages.resize_with(count, || None);
            ranges.resize(metadata.ranges, (0, 0));
            Some(Store::Flat(Flat {
                pages,
                ranges,
                active: Vec::new(),
            }))
        })()
        .unwrap_or_else(|| Store::Sparse {
            slots: BTreeMap::new(),
            ranges: BTreeMap::new(),
        });
        Self {
            layout,
            variable,
            store,
            snapshot: None,
        }
    }
    pub(in crate::backend) fn snapshot_matches(
        &self,
        snapshot: &Weak<summary::DescriptorSnapshot>,
    ) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|current| Rc::as_ptr(current) == snapshot.as_ptr())
    }
    pub(in crate::backend) fn snapshot(&mut self) -> Rc<summary::DescriptorSnapshot> {
        if let Some(snapshot) = &self.snapshot {
            return snapshot.clone();
        }
        let snapshot = Rc::new(summary::DescriptorSnapshot::new(
            self.resources().cloned().collect(),
        ));
        self.snapshot = Some(snapshot.clone());
        snapshot
    }
    fn position(&self, key: (u32, u32)) -> Option<(usize, usize)> {
        let binding = self.layout.layout().bindings.get(&key.0)?;
        let count = if binding.flags & 8 != 0 {
            self.variable
        } else {
            binding.count
        };
        if key.1 >= count {
            return None;
        }
        Some((
            binding.slot_base + key.1 as usize,
            if binding.range_base == usize::MAX {
                usize::MAX
            } else {
                binding.range_base + key.1 as usize
            },
        ))
    }
    pub(in crate::backend) fn get(&self, key: (u32, u32)) -> Option<&Slot> {
        match &self.store {
            Store::Sparse { slots, .. } => slots.get(&key),
            Store::Flat(flat) => Self::flat_slot(flat, self.position(key)?.0),
        }
    }
    fn flat_slot(flat: &Flat, index: usize) -> Option<&Slot> {
        let page = flat.pages.get(index / PAGE)?.as_ref()?;
        let at = index % PAGE;
        (page.mask & (1u64 << at) != 0).then_some(&page.slots[at])
    }
    pub(in crate::backend) fn slot_at(&self, index: usize, key: (u32, u32)) -> Option<&Slot> {
        match &self.store {
            Store::Flat(flat) => Self::flat_slot(flat, index),
            Store::Sparse { slots, .. } => slots.get(&key),
        }
    }
    pub(in crate::backend) fn range(&self, key: (u32, u32)) -> Option<&(u64, u64)> {
        match &self.store {
            Store::Sparse { ranges, .. } => ranges.get(&key),
            Store::Flat(flat) => {
                let index = self.position(key)?.1;
                if index == usize::MAX {
                    return None;
                }
                flat.ranges.get(index).filter(|v| v.1 != 0)
            }
        }
    }
    pub(in crate::backend) fn range_at(
        &self,
        index: usize,
        key: (u32, u32),
    ) -> Option<&(u64, u64)> {
        match &self.store {
            Store::Sparse { ranges, .. } => ranges.get(&key),
            Store::Flat(flat) => flat.ranges.get(index).filter(|v| v.1 != 0),
        }
    }
    pub(in crate::backend) fn put(
        &mut self,
        key: (u32, u32),
        slot: Slot,
        range: Option<(u64, u64)>,
    ) {
        let position = self.position(key).expect("validated descriptor slot");
        // Offset/range-only rewrites preserve the same resource snapshot. Once
        // dirty, subsequent writes do not repeat comparisons or rebuild anything.
        if self.snapshot.is_some() {
            let same = self.get(key).map_or_else(
                || slot.iter().all(Option::is_none),
                |previous| {
                    previous.iter().zip(&slot).all(|(a, b)| match (a, b) {
                        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                        (None, None) => true,
                        _ => false,
                    })
                },
            );
            if !same {
                self.snapshot = None;
            }
        }
        let present = slot.iter().any(Option::is_some);
        match &mut self.store {
            Store::Sparse { slots, ranges } => {
                if present {
                    slots.insert(key, slot);
                } else {
                    slots.remove(&key);
                }
                if let Some(range) = range {
                    ranges.insert(key, range);
                } else {
                    ranges.remove(&key);
                }
            }
            Store::Flat(flat) => {
                if position.1 != usize::MAX {
                    flat.ranges[position.1] = range.unwrap_or((0, 0));
                }
                let page_index = position.0 / PAGE;
                let at = position.0 % PAGE;
                if !present && flat.pages[page_index].is_none() {
                    return;
                }
                let page = flat.pages[page_index].get_or_insert_with(|| Box::new(Page::new()));
                page.slots[at] = slot;
                if present {
                    if page.mask == 0 {
                        page.active = flat.active.len();
                        flat.active.push(page_index);
                    }
                    page.mask |= 1u64 << at;
                } else {
                    page.mask &= !(1u64 << at);
                    if page.mask == 0 && page.active != usize::MAX {
                        let position = std::mem::replace(&mut page.active, usize::MAX);
                        flat.active.swap_remove(position);
                        if position < flat.active.len() {
                            let moved = flat.active[position];
                            flat.pages[moved].as_mut().unwrap().active = position;
                        }
                    }
                }
            }
        }
    }
    pub(in crate::backend) fn resources(&self) -> impl Iterator<Item = &Rc<Object>> {
        let (flat, sparse) = match &self.store {
            Store::Flat(flat) => (Some(flat), None),
            Store::Sparse { slots, .. } => (None, Some(slots)),
        };
        flat.into_iter()
            .flat_map(|flat| {
                flat.active.iter().flat_map(move |&index| {
                    let page = flat.pages[index].as_ref().unwrap();
                    std::iter::successors(Some(page.mask), |m| {
                        let next = m & (m - 1);
                        (next != 0).then_some(next)
                    })
                    .filter(|m| *m != 0)
                    .flat_map(move |mask| {
                        page.slots[mask.trailing_zeros() as usize].iter().flatten()
                    })
                })
            })
            .chain(
                sparse
                    .into_iter()
                    .flat_map(|slots| slots.values().flat_map(|s| s.iter().flatten())),
            )
    }
}
