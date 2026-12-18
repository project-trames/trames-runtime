// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable sorted layout metadata, dynamic-only iteration and flat slot bases.
use super::*;
#[derive(Debug, PartialEq, Eq)]
pub(in crate::backend) struct Bindings(pub(in crate::backend) Vec<(u32, Binding)>);
impl Bindings {
    pub(in crate::backend) fn get(&self, key: &u32) -> Option<&Binding> {
        self.0
            .binary_search_by_key(key, |(k, _)| *k)
            .ok()
            .map(|i| &self.0[i].1)
    }
    pub(in crate::backend) fn iter(&self) -> impl Iterator<Item = (&u32, &Binding)> {
        self.0.iter().map(|(k, v)| (k, v))
    }
    pub(in crate::backend) fn values(&self) -> impl Iterator<Item = &Binding> {
        self.iter().map(|(_, v)| v)
    }
    pub(in crate::backend) fn range(
        &self,
        range: std::ops::RangeFrom<u32>,
    ) -> impl Iterator<Item = (&u32, &Binding)> {
        let start = self.0.partition_point(|(k, _)| *k < range.start);
        self.0[start..].iter().map(|(k, v)| (k, v))
    }
}
impl std::ops::Index<&u32> for Bindings {
    type Output = Binding;
    fn index(&self, key: &u32) -> &Binding {
        self.get(key).expect("validated descriptor binding")
    }
}
pub(in crate::backend) struct Dynamic {
    pub binding: u32,
    pub ty: u32,
    pub count: u32,
    pub flags: u32,
    pub slot_base: usize,
    pub range_base: usize,
}
pub(in crate::backend) fn descriptor_type_writable(ty: u32) -> bool {
    // Only explicitly read-only Vulkan descriptor types are non-writable.
    // Storage descriptors (3, 5, 7, 9) and any unknown extension stay writable.
    !matches!(ty, 0 | 1 | 2 | 4 | 6 | 8 | 10 | 1000138000)
}
pub(in crate::backend) struct Layout {
    pub bindings: Bindings,
    pub dynamic: Box<[Dynamic]>,
    pub slots: usize,
    pub ranges: usize,
    pub has_writable: bool,
}
impl Layout {
    pub(in crate::backend) fn new(metadata: BTreeMap<u32, Binding>) -> Result<Self> {
        let mut bindings: Vec<_> = metadata.into_iter().collect();
        let mut dynamic = Vec::new();
        let (mut slots, mut ranges) = (0usize, 0usize);
        let mut has_writable = false;
        for (binding, b) in &mut bindings {
            b.slot_base = slots;
            if descriptor_type_writable(b.ty) {
                has_writable = true;
            }
            slots = slots
                .checked_add(b.count as usize)
                .ok_or(Failure::Vk(vk::Result::ERROR_OUT_OF_HOST_MEMORY))?;
            if matches!(b.ty, 8 | 9) {
                b.range_base = ranges;
                dynamic.push(Dynamic {
                    binding: *binding,
                    ty: b.ty,
                    count: b.count,
                    flags: b.flags,
                    slot_base: b.slot_base,
                    range_base: ranges,
                });
                ranges = ranges
                    .checked_add(b.count as usize)
                    .ok_or(Failure::Vk(vk::Result::ERROR_OUT_OF_HOST_MEMORY))?;
            }
        }
        Ok(Self {
            bindings: Bindings(bindings),
            dynamic: dynamic.into_boxed_slice(),
            slots,
            ranges,
            has_writable,
        })
    }
    pub(in crate::backend) fn binding_writable(&self, binding: u32) -> bool {
        self.has_writable
            && self
                .bindings
                .get(&binding)
                .is_none_or(|b| descriptor_type_writable(b.ty))
    }
    pub(in crate::backend) fn slot_writable(&self, index: usize) -> bool {
        if !self.has_writable {
            return false;
        }
        let entries = &self.bindings.0;
        let pos = entries.partition_point(|(_, b)| b.slot_base <= index);
        pos.checked_sub(1)
            .is_none_or(|i| descriptor_type_writable(entries[i].1.ty))
    }
    pub(in crate::backend) fn slot_count(&self, variable: u32) -> usize {
        self.bindings.0.last().map_or(0, |(_, last)| {
            if last.flags & 8 != 0 {
                last.slot_base + variable as usize
            } else {
                self.slots
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sorted_bases_dynamic_offsets_and_actual_variable_tail_are_precomputed() {
        let binding = |ty, count, flags| Binding {
            ty,
            count,
            stages: 32,
            flags,
            immutable: Vec::new(),
            slot_base: 0,
            range_base: usize::MAX,
        };
        let layout = Layout::new(BTreeMap::from([
            (90, binding(0, 100_000, 8)),
            (3, binding(8, 2, 0)),
            (10, binding(6, 64, 0)),
            (12, binding(9, 3, 0)),
        ]))
        .unwrap();
        assert_eq!(layout.slots, 100_069);
        assert_eq!(layout.ranges, 5);
        assert_eq!(layout.slot_count(7), 76);
        assert_eq!(layout.bindings[&10].slot_base, 2);
        assert_eq!(layout.dynamic.len(), 2);
        assert_eq!(
            (
                layout.dynamic[1].binding,
                layout.dynamic[1].slot_base,
                layout.dynamic[1].range_base
            ),
            (12, 66, 2)
        );
        assert!(layout.has_writable);
        assert!(!layout.binding_writable(3));
        assert!(!layout.binding_writable(10));
        assert!(layout.binding_writable(12));
        assert!(!layout.binding_writable(90));
        assert!(!layout.slot_writable(0));
        assert!(!layout.slot_writable(65));
        assert!(layout.slot_writable(66));
        assert!(layout.slot_writable(68));
        assert!(!layout.slot_writable(69));

        let read_only = Layout::new(BTreeMap::from([
            (0, binding(1, 4, 0)),
            (1, binding(6, 2, 0)),
            (2, binding(8, 1, 0)),
        ]))
        .unwrap();
        assert!(!read_only.has_writable);
        assert!(!read_only.binding_writable(0));
        assert!(!read_only.slot_writable(0));
    }
}
