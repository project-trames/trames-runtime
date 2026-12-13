// SPDX-License-Identifier: GPL-3.0-or-later
//! Only providers requiring coupled commits participate. A page identity
//! and a provider identity with the same number are distinct. The caller
//! serializes registration, layout replacement and retirement with pause.
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};

type Key = (u8, u64);
type Keys = BTreeSet<Key>;

#[derive(Default)]
pub struct Dependencies {
    by_domain: BTreeMap<u64, Keys>,
}

impl Dependencies {
    pub fn isolated(&self, id: u64) -> bool {
        !self.by_domain.contains_key(&id)
    }

    pub fn remove(&mut self, id: u64) {
        self.by_domain.remove(&id);
    }

    pub fn replace(&mut self, id: u64, keys: Keys) {
        if keys.is_empty() {
            self.remove(id);
        } else {
            self.by_domain.insert(id, keys);
        }
    }

    /// Return the transitive pause group, in ascending domain order.
    pub fn closure(&self, mut ids: BTreeSet<u64>) -> BTreeSet<u64> {
        if self.by_domain.len() < 2 {
            return ids;
        }
        let mut seeds = ids.iter().filter_map(|id| self.by_domain.get(id));
        let Some(first) = seeds.next() else {
            return ids;
        };
        let mut reached = 1;
        let mut keys = alloc::borrow::Cow::Borrowed(first);
        for other in seeds {
            reached += 1;
            keys.to_mut().extend(other.iter().copied());
        }
        // Usually the first pass already finds all siblings. Borrow the
        // original set until a new sibling really needs to extend it.
        for _ in 0..2 {
            let before = reached;
            for (&id, other) in &self.by_domain {
                if !ids.contains(&id) && !keys.is_disjoint(other) {
                    ids.insert(id);
                    reached += 1;
                    if reached == self.by_domain.len() {
                        return ids;
                    }
                    keys.to_mut().extend(other.iter().copied());
                }
            }
            if before == reached {
                return ids;
            }
        }
        // Avoid unbounded rescans for long chains in unfavorable order.
        // Only unvisited domains need a temporary reverse index.
        let mut edges: Vec<_> = self
            .by_domain
            .iter()
            .filter(|(id, _)| !ids.contains(id))
            .flat_map(|(&id, other)| other.iter().map(move |&key| (key, id)))
            .collect();
        edges.sort_unstable();
        let mut seen = keys.into_owned();
        let mut pending: Vec<_> = seen.iter().copied().collect();
        while let Some(key) = pending.pop() {
            let start = edges.partition_point(|&(k, _)| k < key);
            for &(k, id) in &edges[start..] {
                if k != key {
                    break;
                }
                if ids.insert(id) {
                    for &next in &self.by_domain[&id] {
                        if seen.insert(next) {
                            pending.push(next);
                        }
                    }
                }
            }
        }
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_small_graphs_and_seed_sets_match_transitive_scan() {
        // Four domains, three independent keys. Reuse the same graph
        // throughout so each transition also checks stale edge removal.
        let mut deps = Dependencies::default();
        for bits in 0..4096u32 {
            let mask = |id: u64| (bits >> (3 * id)) & 7;
            for id in 0..4 {
                let keys = (0..3)
                    .filter(|key| mask(id) & (1 << key) != 0)
                    .map(|key| (0, key))
                    .collect();
                deps.replace(id, keys);
                assert_eq!(deps.isolated(id), mask(id) == 0);
            }
            for seed in 0..16u32 {
                let selected = (0..4).filter(|&id| seed & (1 << id) != 0).collect();
                let actual = deps.closure(selected);
                let mut expected = seed;
                loop {
                    let mut keys = 0;
                    for id in 0..4 {
                        if expected & (1 << id) != 0 {
                            keys |= mask(id);
                        }
                    }
                    let old = expected;
                    for id in 0..4 {
                        if keys & mask(id) != 0 {
                            expected |= 1 << id;
                        }
                    }
                    if expected == old {
                        break;
                    }
                }
                assert_eq!(actual.iter().fold(0u32, |x, &id| x | (1 << id)), expected);
            }
        }
    }

    #[test]
    fn reverse_chain_expands_past_two_scans_without_crossing_a_gap() {
        let mut deps = Dependencies::default();
        for id in 0..512 {
            deps.replace(id, Keys::from([(1, id), (1, id + 1)]));
        }
        deps.remove(128);
        let expected = (129..512).chain([999]).collect::<BTreeSet<_>>();
        let seeds = BTreeSet::from([511, 999]);
        assert_eq!(deps.closure(seeds.clone()), expected);
        deps.replace(128, Keys::from([(1, 128), (1, 129)]));
        assert_eq!(deps.closure(seeds), (0..512).chain([999]).collect());
    }

    #[test]
    fn distinct_key_kinds_and_domain_reuse() {
        let mut deps = Dependencies::default();
        let last = u64::MAX;
        deps.replace(0, Keys::from([(0, last)]));
        deps.replace(last, Keys::from([(1, last)]));
        deps.replace(7, Keys::from([(0, last), (1, last)]));
        assert_eq!(
            deps.closure(BTreeSet::from([0])),
            BTreeSet::from([0, 7, last])
        );
        deps.remove(7);
        deps.replace(7, Keys::from([(0, 0)]));
        assert_eq!(deps.closure(BTreeSet::from([last])), BTreeSet::from([last]));
        assert_eq!(deps.closure(BTreeSet::from([0])), BTreeSet::from([0]));
        for id in [7, 0, last] {
            deps.remove(id);
        }
        assert!(deps.by_domain.is_empty());
    }
}
