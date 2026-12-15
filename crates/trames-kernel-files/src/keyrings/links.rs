// SPDX-License-Identifier: GPL-3.0-or-later
//! Keyring membership owns children; the existing registry lock serializes
//! graph mutations so concurrent opposite links cannot create an owning cycle.
use super::*;
pub(super) fn possessed<N: Domain>(root: &Arc<Ring<N>>, c: &Identity<N>, target: &Ring<N>) -> bool {
    let label = target.label();
    let mut pending = vec![(root.clone(), 0)];
    let mut seen = BTreeMap::new();
    while let Some((ring, depth)) = pending.pop() {
        if seen.get(&ring.id).is_some_and(|old| *old <= depth) {
            continue;
        }
        seen.insert(ring.id, depth);
        if ring.id == target.id {
            return true;
        }
        if depth >= 6 || !ring.allows(c, *ring.permissions.guard(), true, SEARCH) {
            continue;
        }
        let children = ring.links.guard();
        if children.get(&label).is_some_and(|r| r.id == target.id) {
            return true;
        }
        // Type::Ring sorts before leaf types, so a large flat set of
        // payload keys needs just one membership lookup.
        pending.extend(
            children
                .values()
                .take_while(|r| r.kind == Type::Ring)
                .map(|r| (r.clone(), depth + 1)),
        );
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
impl<N: Domain> Ring<N> {
    fn reserve_link(&self, registry: &KeyRegistry<N>) -> Result<()> {
        self.charge.grow(
            quota::LINK_BYTES,
            registry.read(Setting::Bytes(self.uid == 0)),
        )
    }
    pub(super) fn insert(&self, registry: &KeyRegistry<N>, key: Arc<Self>) -> Result<()> {
        let mut links = self.links.guard();
        let label = key.label();
        if !links.contains_key(&label) {
            self.reserve_link(registry)?;
        }
        links.insert(label, key);
        Ok(())
    }
    pub(super) fn remove(&self, key: &Self) -> bool {
        let mut links = self.links.guard();
        let label = key.label();
        if links.get(&label).is_none_or(|k| k.id != key.id) {
            return false;
        }
        links.remove(&label);
        self.charge.refund(quota::LINK_BYTES);
        true
    }
    pub(super) fn clear_members(&self) {
        let mut links = self.links.guard();
        self.charge.refund(links.len() * quota::LINK_BYTES);
        links.clear();
    }
}
fn check_cycle<N: Domain>(source: &Arc<Ring<N>>, destination: &Ring<N>) -> Result<()> {
    if source.kind != Type::Ring {
        return Ok(());
    }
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
        pending.extend(
            children
                .values()
                .take_while(|r| r.kind == Type::Ring)
                .map(|r| (r.clone(), depth + 1)),
        );
    }
    Ok(())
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
            if !destination.remove(&source) {
                return Err(Errno(2));
            }
        } else {
            source.live()?;
            check_cycle(&source, &destination)?;
            destination.insert(registry, source.clone())?;
        }
        destination.notify(if unlink { 3 } else { 2 }, source.id as u32);
        Ok(0)
    }
    pub(super) fn move_key(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        id: i32,
        from: i32,
        to: i32,
        flags: u32,
    ) -> Result<u64> {
        if flags & !1 != 0 {
            return Err(Errno(22));
        }
        let (key, have) = self.resolve(registry, c, id, true)?;
        key.live()?;
        check(&key, c, have, LINK)?;
        let (from, have) = self.resolve(registry, c, from, false)?;
        from.live()?;
        check(&from, c, have, WRITE)?;
        let (to, have) = self.resolve(registry, c, to, true)?;
        to.live()?;
        check(&to, c, have, WRITE)?;
        if from.id == to.id {
            return Ok(0);
        }
        let _graph = registry.index.guard();
        key.live()?;
        from.directory()?;
        to.directory()?;
        let label = key.label();
        if from
            .links
            .guard()
            .get(&label)
            .is_none_or(|k| k.id != key.id)
        {
            return Err(Errno(2));
        }
        let new_link = !to.links.guard().contains_key(&label);
        if !new_link && flags == 1 {
            return Err(Errno(17));
        }
        if new_link {
            to.reserve_link(registry)?;
        }
        if let Err(error) = check_cycle(&key, &to) {
            if new_link {
                to.charge.refund(quota::LINK_BYTES);
            }
            return Err(error);
        }
        // Only graph writers take two member guards. Keep both through
        // publication so a reader cannot observe an intermediate unlink.
        let mut old = from.links.guard();
        let mut new = to.links.guard();
        old.remove(&label);
        from.charge.refund(quota::LINK_BYTES);
        let serial = key.id as u32;
        let replaced = new.insert(label, key);
        drop((old, new));
        from.notify(3, serial);
        to.notify(2, serial);
        drop(replaced);
        Ok(0)
    }
    pub fn clear(&self, registry: &KeyRegistry<N>, c: &Identity<N>, id: i32) -> Result<u64> {
        let (ring, have) = self.resolve(registry, c, id, true)?;
        ring.directory()?;
        check(&ring, c, have, WRITE)?;
        let _graph = registry.index.guard();
        ring.live()?;
        ring.clear_members();
        ring.notify(4, 0);
        Ok(0)
    }
}
