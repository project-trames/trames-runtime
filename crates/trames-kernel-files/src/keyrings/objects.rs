// SPDX-License-Identifier: GPL-3.0-or-later
//! Only owned bytes and links within one Linux instance. No host key store.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Type {
    Ring,
    User,
    Logon,
}
impl Type {
    pub(super) fn parse(raw: &[u8]) -> Result<Self> {
        match raw {
            b"keyring" => Ok(Self::Ring),
            b"user" => Ok(Self::User),
            b"logon" => Ok(Self::Logon),
            b"" => Err(Errno(22)),
            [b'.', ..] => Err(Errno(1)),
            _ => Err(Errno(19)),
        }
    }
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Ring => "keyring",
            Self::User => "user",
            Self::Logon => "logon",
        }
    }
    fn validate(self, name: &[u8], data: &[u8]) -> Result<()> {
        if name.is_empty()
            || match self {
                Self::Ring => !data.is_empty(),
                Self::User | Self::Logon => !(1..=32767).contains(&data.len()),
            }
        {
            return Err(Errno(22));
        }
        if self == Self::Ring && name[0] == b'.' {
            return Err(Errno(1));
        }
        if self == Self::Logon && (!name.contains(&b':') || name[0] == b':') {
            return Err(Errno(22));
        }
        Ok(())
    }
}

impl<N: Domain> Ring<N> {
    fn replace(&self, registry: &KeyRegistry<N>, data: Vec<u8>) -> Result<()> {
        let mut old = self.payload.guard();
        if data.len() > old.len() {
            self.charge.grow(
                data.len() - old.len(),
                registry.read(Setting::Bytes(self.uid == 0)),
            )?;
        } else if data.len() < old.len() {
            self.charge.refund(old.len() - data.len());
        }
        *old = data;
        Ok(())
    }
}

impl<N: Domain> SessionKeys<N> {
    pub(super) fn add(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        dest: i32,
        kind: Type,
        name: Vec<u8>,
        bytes: Vec<u8>,
    ) -> Result<u64> {
        let (parent, have) = self.resolve(registry, c, dest, true)?;
        parent.directory()?;
        links::check(&parent, c, have, WRITE)?;
        kind.validate(&name, &bytes)?;
        let mut index = registry.index.guard();
        parent.live()?;
        if kind != Type::Ring {
            let label = (kind, Arc::from(name.as_slice()));
            let old = parent.links.guard().get(&label).cloned();
            if let Some(key) = old.filter(|k| k.live().is_ok()) {
                links::check(&key, c, have, WRITE)?;
                key.replace(registry, bytes)?;
                key.notify(1, 0);
                return Ok(key.id as u64);
            }
        }
        let key = registry.allocate(&mut index, c, Kind::Child(kind, name, bytes), false)?;
        let id = key.id;
        parent.insert(registry, key)?;
        parent.notify(2, id as u32);
        Ok(id as u64)
    }

    pub(super) fn update(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        id: i32,
        data: Vec<u8>,
    ) -> Result<u64> {
        let (key, have) = self.resolve(registry, c, id, false)?;
        let mask = key.permissions.guard();
        key.live()?;
        if !key.allows(c, *mask, have, WRITE) {
            return Err(Errno(13));
        }
        if key.kind == Type::Ring {
            return Err(Errno(95));
        }
        key.kind.validate(&key.name, &data)?;
        key.replace(registry, data)?;
        key.notify(1, 0);
        Ok(0)
    }

    pub(super) fn revoke(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        id: i32,
        invalidate: bool,
    ) -> Result<u64> {
        let (key, have) = self.resolve(registry, c, id, false)?;
        let index = registry.index.guard();
        let mask = key.permissions.guard();
        let required = if invalidate { SEARCH } else { WRITE | SETATTR };
        if !key.allows(c, *mask, have, required) {
            return Err(Errno(13));
        }
        let code = if invalidate { 126 } else { 128 };
        if key.state.swap(code, Ordering::Relaxed) != code {
            key.notify(if invalidate { 6 } else { 5 }, 0);
        }
        key.clear_members();
        key.replace(registry, Vec::new())?;
        if invalidate {
            for parent in index.by_id.values().filter_map(Weak::upgrade) {
                if parent.kind == Type::Ring {
                    parent.remove(&key);
                }
            }
        }
        Ok(0)
    }

    pub(super) fn search(
        &self,
        registry: &KeyRegistry<N>,
        c: &Identity<N>,
        root: i32,
        kind: Type,
        name: Vec<u8>,
        destination: i32,
    ) -> Result<u64> {
        let (ring, have) = self.resolve(registry, c, root, false)?;
        ring.directory()?;
        links::check(&ring, c, have, SEARCH)?;
        let label = (kind, Arc::from(name));
        let mut seen = alloc::collections::BTreeSet::from([ring.id]);
        let mut missing = Errno(126);
        let mut queue = alloc::collections::VecDeque::from([(ring, 0)]);
        while let Some((r, depth)) = queue.pop_front() {
            if r.live().is_err() || links::check(&r, c, have, SEARCH).is_err() {
                continue;
            }
            let candidate = r.links.guard().get(&label).cloned();
            if let Some(key) = candidate {
                match key.live().and_then(|_| links::check(&key, c, have, SEARCH)) {
                    Err(error) => missing = error,
                    Ok(()) => {
                        if destination != 0 {
                            self.link(registry, c, key.id, destination, false)?;
                        }
                        return Ok(key.id as u64);
                    }
                }
            }
            if depth < 6 {
                queue.extend(
                    r.links
                        .guard()
                        .values()
                        .filter(|k| k.kind == Type::Ring && seen.insert(k.id))
                        .map(|k| (k.clone(), depth + 1)),
                );
            }
        }
        Err(missing)
    }
}
