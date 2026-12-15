// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold directory metadata. A missing component and a getdents page use
//! the same record format. Only the original caller retries its operation.
use super::*;
use alloc::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Cursor {
    names: BTreeMap<Rc<[u8]>, usize>,
    done: bool,
    after: Vec<u8>,
}
impl Cursor {
    pub(super) fn new(done: bool) -> Self {
        Self {
            names: BTreeMap::new(),
            done,
            after: Vec::new(),
        }
    }
}

pub(super) struct Query {
    op: u64,
    parent: usize,
    key: Vec<u8>,
}

impl Volume {
    fn cursor(&self, dir: usize) -> &Cursor {
        if dir == self.dir {
            &self.root
        } else {
            &self.objects[self.leaves[dir - self.base].object].cursor
        }
    }
    fn cursor_mut(&mut self, dir: usize) -> &mut Cursor {
        if dir == self.dir {
            &mut self.root
        } else {
            &mut self.objects[self.leaves[dir - self.base].object].cursor
        }
    }
    pub(super) fn lookup(&self, parent: usize, name: &[u8]) -> Option<usize> {
        self.cursor(parent).names.get(name).copied()
    }
    pub(super) fn register(&mut self, parent: usize, name: Rc<[u8]>, id: usize) {
        assert!(self.cursor_mut(parent).names.insert(name, id).is_none());
    }
    pub(super) fn forget(&mut self, id: usize) -> Rc<[u8]> {
        let parent = self.leaves[id].parent;
        let name = core::mem::take(&mut self.leaves[id].name);
        assert_eq!(self.cursor_mut(parent).names.remove(&name), Some(id));
        name
    }
    pub(super) fn need(&self, op: u64, parent: usize, name: &[u8]) -> u32 {
        assert!(self
            .query
            .replace(Some(Query {
                op,
                parent,
                key: name.to_vec()
            }))
            .is_none());
        11
    }
    pub(in crate::root) fn child(&self, dir: usize, name: &[u8]) -> Result<usize, u32> {
        if let Some(slot) = self.lookup(dir, name) {
            return Ok(self.base + slot);
        }
        if self.cursor(dir).done
            || dir != self.dir && self.leaves[dir - self.base].name.is_empty()
            || self
                .negative
                .iter()
                .any(|(parent, part)| *parent == dir && part == name)
        {
            return Err(2);
        }
        Err(self.need(LOOKUP, dir, name))
    }
    pub(super) fn adjust(&mut self, parent: usize, add: bool) {
        let count = if parent == self.dir {
            let Some(n) = &mut self.root_links else {
                return;
            };
            n
        } else {
            &mut self.objects[self.leaves[parent - self.base].object].links
        };
        if add {
            *count += 1;
        } else {
            *count -= 1;
        }
    }
    pub(super) fn detach(&mut self, id: usize) {
        let object = self.leaves[id].object;
        if self.node(id).kind() == DIR {
            self.objects[object].links = 0;
            self.adjust(self.leaves[id].parent, false);
        } else {
            self.objects[object].links -= 1;
        }
        let name = self.forget(id);
        self.detached.insert(id, name);
    }

    pub(super) fn receive(
        &mut self,
        op: u64,
        arg: u64,
        key: &[u8],
        response: &[u8],
    ) -> Result<usize, u32> {
        let (parent, limit) = self.destination(arg);
        let (&end, mut data) = response.split_last().ok_or(5u32)?;
        if end > 1 || op == LOOKUP && end != 0 || op == LIST && end == 0 && data.is_empty() {
            return Err(5);
        }
        if op == LOOKUP && data.is_empty() {
            // A positive entry takes precedence. Mutations and other lookups
            // share one exclusive grant, so a negative cannot mask a create.
            if self.negative.len() == 64 {
                self.negative.remove(0);
            }
            self.negative.push((parent, key.to_vec()));
        }
        let mut count = 0;
        let mut last = key;
        while !data.is_empty() {
            count += 1;
            if count > limit {
                return Err(5);
            }
            let h = data.get(..RECORD).ok_or(5u32)?;
            let size = u64::from_le_bytes(h[..8].try_into().unwrap());
            let mode = u32::from_le_bytes(h[8..12].try_into().unwrap());
            let links = u32::from_le_bytes(h[12..16].try_into().unwrap());
            let times = Times::decode(h[34..RECORD].try_into().unwrap())?;
            let token = u64::from_le_bytes(h[16..24].try_into().unwrap());
            let n = u16::from_le_bytes(h[24..26].try_into().unwrap()) as usize;
            let owner = u64::from_le_bytes(h[26..34].try_into().unwrap());
            let name = data.get(RECORD..RECORD + n).ok_or(5u32)?;
            data = &data[RECORD + n..];
            if !component(name)
                || (if op == LOOKUP {
                    name != key
                } else {
                    name <= last
                })
                || self.lookup(parent, name).is_some()
                || links == 0
            {
                return Err(5);
            }
            last = name;
            let slot = self.leaves.len();
            let target = match mode & !0o7777 {
                DIR if size == 0 && token == slot as u64 && links >= 2 => &[][..],
                FILE if size <= LIMIT => &[],
                SOCK | FIFO if size == 0 => &[],
                LINK if size > 0 && size < 4096 => {
                    let target = data.get(..size as usize).ok_or(5u32)?;
                    if target.contains(&0) {
                        return Err(5);
                    }
                    data = &data[target.len()..];
                    target
                }
                _ => return Err(5),
            };
            let object = if token == slot as u64 {
                self.add_object(Object {
                    refs: 0,
                    token,
                    len: size as usize,
                    times,
                    mode,
                    owner,
                    links,
                    link: target.to_vec(),
                    ..Object::default()
                })
            } else {
                self.objects
                    .iter()
                    .position(|o| {
                        o.refs != 0
                            && o.token == token
                            && o.mode == mode
                            && o.owner == owner
                            && o.len == size as usize
                            && o.link == target
                            && o.links == links
                    })
                    .ok_or(5u32)?
            };
            self.objects[object].refs += 1;
            let name: Rc<[u8]> = name.into();
            self.register(parent, name.clone(), slot);
            self.leaves.push(Box::new(Leaf {
                name,
                token: slot as u64,
                parent,
                object,
            }));
        }
        if op == LIST {
            let cursor = self.cursor_mut(parent);
            cursor.done = end != 0;
            cursor.after = last.to_vec();
        }
        Ok(0)
    }
}
impl Root {
    pub fn directory_page(&self, dir: usize, pos: u64) -> Result<(), u32> {
        let Some(v) = &self.1 else { return Ok(()) };
        let dir = self.grant_id(dir);
        if self.mounted(dir).is_some() || !self.writable_dir(dir) || self.node(dir).name.is_empty()
        {
            return Ok(());
        }
        let cursor = v.cursor(dir);
        // Already published cookies are independent of provider order.
        if cursor.done
            || v.next(dir, (pos as usize).saturating_sub(2 + v.base))
                .is_some()
        {
            return Ok(());
        }
        Err(v.need(LIST, dir, &cursor.after))
    }
    // A cache-only lookup must never leave work for the next syscall.
    pub(crate) fn discard_query(&self) {
        if let Some(v) = &self.1 {
            v.query.take();
        }
    }
    pub fn query_needed(&self) -> bool {
        self.1.as_ref().is_some_and(|v| v.query.borrow().is_some())
    }
    // A busy volume can change before the owner runs again. Recheck the
    // path in that case instead of retaining a possibly recycled parent.
    pub fn submit_query(&mut self) -> Result<bool, u32> {
        let v = self.1.as_mut().unwrap();
        let Query { op, parent, key } = v.query.take().unwrap();
        if v.pending.is_some() {
            return Ok(true);
        }
        if op == ROOT_STAT {
            v.request(op, DIRECTORY_HANDLE, 0, &[])?;
        } else {
            let room = if op == LOOKUP {
                1
            } else {
                PAGE.min(MAX - v.leaves.len())
            };
            if room == 0 {
                return Err(28);
            }
            v.reserve(room)?;
            let arg = v.location(parent, room as u32)?;
            v.request(op, DIRECTORY_HANDLE, arg, &key)?;
        }
        Ok(false)
    }
}
