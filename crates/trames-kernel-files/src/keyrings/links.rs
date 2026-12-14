// SPDX-License-Identifier: GPL-3.0-or-later
//! Keyring membership owns children; the existing registry lock serializes
//! graph mutations so concurrent opposite links cannot create an owning cycle.
use super::*;
pub(super) fn possessed<N: Domain>(root: &Arc<Ring<N>>, c: &Identity<N>, id: i32) -> bool {
    let mut pending = vec![(root.clone(), 0)];
    let mut seen = BTreeMap::new();
    while let Some((ring, depth)) = pending.pop() {
        if seen.get(&ring.id).is_some_and(|old| *old <= depth) {
            continue;
        }
        seen.insert(ring.id, depth);
        if ring.id == id {
            return true;
        }
        if depth >= 6 || !ring.allows(c, *ring.permissions.guard(), true, SEARCH) {
            continue;
        }
        pending.extend(ring.links.guard().values().map(|r| (r.clone(), depth + 1)));
    }
    false
}
pub(super) fn check<N: Domain>(
    ring: &Ring<N>,
    c: &Identity<N>,
    possessed: bool,
    need: u32,
) -> Result<()> {
    if ring.allows(c, *ring.permissions.guard(), possessed, need) {
        Ok(())
    } else {
        Err(Errno(13))
    }
}
impl<N: Domain> SessionKeys<N> {
    pub fn link(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        source: i32,
        destination: i32,
        unlink: bool,
    ) -> Result<u64> {
        let (source, have_source) = self.resolve(registry, c, source, false)?;
        let (destination, have_destination) = self.resolve(registry, c, destination, !unlink)?;
        destination.directory()?;
        if !unlink {
            source.live()?;
            check(&source, c, have_source, LINK)?;
        }
        check(&destination, c, have_destination, WRITE)?;
        let _graph = registry.index.guard();
        destination.live()?;
        if unlink {
            let mut links = destination.links.guard();
            if links.get(&source.label()).is_none_or(|r| r.id != source.id) {
                return Err(Errno(2));
            }
            links.remove(&source.label());
        } else {
            source.live()?;
            let mut pending = vec![(source.clone(), 0)];
            let mut seen = BTreeMap::new();
            while let Some((ring, depth)) = pending.pop() {
                if ring.id == destination.id {
                    return Err(Errno(35));
                }
                if seen.get(&ring.id).is_some_and(|old| *old >= depth) {
                    continue;
                }
                seen.insert(ring.id, depth);
                let children = ring.links.guard();
                if depth >= 6 && !children.is_empty() {
                    return Err(Errno(40));
                }
                pending.extend(children.values().map(|r| (r.clone(), depth + 1)));
            }
            destination.links.guard().insert(source.label(), source);
        }
        Ok(0)
    }
    pub fn clear(&self, registry: &KeyRegistry<N>, c: &Identity<N>, id: i32) -> Result<u64> {
        let (ring, have) = self.resolve(registry, c, id, true)?;
        ring.directory()?;
        check(&ring, c, have, WRITE)?;
        let _graph = registry.index.guard();
        ring.links.guard().clear();
        Ok(0)
    }
}
