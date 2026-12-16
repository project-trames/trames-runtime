// SPDX-License-Identifier: GPL-3.0-or-later
//! The IPC namespace owns keys and IDs. IPC_RMID unlinks the key immediately;
//! attachments keep the original ID and sparse bytes until the last mm detaches.
use super::sysv_ipc::Directory;
use super::*;
use crate::sysv_ipc::{now, Permissions};
use trames_memory::{MemoryError, PageBacking, SegmentAttachment, SharedAnonymousPages, PAGE_SIZE};
use trames_shared::state::Catalog;

pub(super) const MAX_SEGMENTS: u64 = 4096;
pub(super) const MAX_SIZE: u64 = u64::MAX - (1 << 24);
#[derive(Default)]
pub(super) struct Segments(Catalog<Directory<Segment>>);
struct Segment {
    id: u32,
    key: i32,
    size: u64,
    creator: u32,
    _creator_ref: Option<PidReference>,
    pages: SharedAnonymousPages,
    state: Catalog<State>,
}
#[derive(Default, Clone)]
struct State {
    perm: Permissions,
    removed: bool,
    attached: u64,
    pending: u64,
    changed: u64,
    atime: u64,
    dtime: u64,
    last: u32,
    last_ref: Option<PidReference>,
}
impl Directory<Segment> {
    fn reap(&mut self, s: &Segment, state: &State) {
        if state.removed && state.attached == 0 && state.pending == 0 {
            self.remove(s.key, s.id);
            self.units -= s.size.div_ceil(PAGE_SIZE);
        }
    }
}
pub struct Attachment {
    ns: Arc<linux_namespace::IpcNamespace>,
    segment: Arc<Segment>,
    pid_ns: PidNamespace,
    pid: core::sync::atomic::AtomicU32,
    active: bool,
}
impl Attachment {
    pub fn size(&self) -> u64 {
        self.segment.size
    }
    pub fn pages(&self) -> Vec<Arc<dyn PageBacking>> {
        self.segment
            .pages
            .mapping(self.size().div_ceil(PAGE_SIZE) as usize)
    }
    /// Publish once, after the mm has accepted the mapping. Dropping a pending
    /// attach releases its pin without changing the guest-visible timestamps.
    pub fn commit(mut self) -> Arc<Self> {
        let pid = self.pid.load(Ordering::Relaxed);
        let reference = self.pid_ns.retain(pid);
        self.segment.state.edit(|st| {
            st.pending -= 1;
            st.attached += 1;
            st.atime = now();
            st.last = pid;
            st.last_ref = reference.clone();
        });
        self.active = true;
        Arc::new(self)
    }
}
impl SegmentAttachment for Attachment {
    fn detached_by(&self, pid: u32) {
        self.pid.store(pid, Ordering::Relaxed);
    }
    fn fork(&self, pid: u32) -> Arc<dyn SegmentAttachment> {
        let pid = if pid == 0 {
            self.pid.load(Ordering::Relaxed)
        } else {
            pid
        };
        let reference = self.pid_ns.retain(pid);
        self.segment.state.edit(|st| {
            st.attached += 1;
            st.atime = now();
            st.last = pid;
            st.last_ref = reference.clone();
        });
        Arc::new(Self {
            ns: self.ns.clone(),
            segment: self.segment.clone(),
            pid_ns: self.pid_ns.clone(),
            pid: pid.into(),
            active: true,
        })
    }
    fn page(&self, offset: u64) -> core::result::Result<Arc<dyn PageBacking>, MemoryError> {
        let index = offset / PAGE_SIZE;
        if index >= self.size().div_ceil(PAGE_SIZE) {
            return Err(MemoryError::InvalidRange);
        }
        self.segment
            .pages
            .page(index as usize)
            .ok_or(MemoryError::InvalidRange)
    }
}
impl Drop for Attachment {
    fn drop(&mut self) {
        let pid = *self.pid.get_mut();
        let reference = if self.active {
            self.pid_ns.retain(pid)
        } else {
            None
        };
        self.ns.shm.0.edit_pair(
            &self.segment.state,
            |dir, st| {
                if self.active {
                    st.attached -= 1;
                    st.dtime = now();
                    st.last = pid;
                    st.last_ref = reference.clone();
                } else {
                    st.pending -= 1;
                }
                dir.reap(&self.segment, st);
            },
            |_| {},
        );
    }
}
impl DescriptorFactory {
    pub fn shm_get(&self, key: i32, size: u64, flags: u32, pid: u32) -> Result<u32> {
        let ns = &self.ipc_namespace;
        ns.shm.0.edit(|dir| {
            if let Some((id, s)) = dir.find(key, flags)? {
                if size > s.size {
                    return Err(Errno(22));
                }
                let bits = (flags | flags >> 3 | flags >> 6) & 7;
                if !s
                    .state
                    .inspect(|st| st.perm.allowed(&self.credentials, bits, &ns.user_namespace))
                {
                    return Err(Errno(13));
                }
                return Ok(id);
            }
            if !(1..=MAX_SIZE).contains(&size) {
                return Err(Errno(22));
            }
            if flags & 0o4000 != 0 {
                return Err(Errno(95));
            }
            let total = dir
                .units
                .checked_add(size.div_ceil(PAGE_SIZE))
                .filter(|n| *n <= MAX_SIZE)
                .ok_or(Errno(28))?;
            let id = dir.create(key, MAX_SEGMENTS as usize, |id| Segment {
                id,
                key,
                size,
                creator: pid,
                _creator_ref: self.pid_namespace.retain(pid),
                pages: Default::default(),
                state: Catalog::new(State {
                    perm: Permissions::new(&self.credentials, flags),
                    changed: now(),
                    ..Default::default()
                }),
            })?;
            dir.units = total;
            Ok(id)
        })
    }
    pub fn shm_attach(&self, id: u32, bits: u32, pid: u32) -> Result<Attachment> {
        let ns = &self.ipc_namespace;
        let segment = ns.shm.0.inspect(|dir| dir.lookup(id, false).cloned())?;
        segment.state.edit(|st| {
            // IPC_RMID may have reaped this exact handle since the lookup.
            // A still attached (or in-progress) segment remains attachable.
            if st.removed && st.attached == 0 && st.pending == 0 {
                return Err(Errno(22));
            }
            if !st.perm.allowed(&self.credentials, bits, &ns.user_namespace) {
                return Err(Errno(13));
            }
            st.pending += 1;
            Ok(())
        })?;
        Ok(Attachment {
            ns: ns.clone(),
            segment,
            pid_ns: self.pid_namespace.clone(),
            pid: pid.into(),
            active: false,
        })
    }
    pub fn shm_control(
        &self,
        id: u32,
        cmd: u32,
        input: Option<&[u8; 112]>,
    ) -> Result<(u64, Vec<u8>)> {
        let ns = &self.ipc_namespace;
        if matches!(cmd, 3 | 14) {
            return ns.shm.0.with_snapshot(|dir| {
                let last = dir.last();
                let fields = if cmd == 3 {
                    vec![
                        MAX_SIZE,
                        1,
                        MAX_SEGMENTS,
                        MAX_SEGMENTS,
                        MAX_SIZE,
                        0,
                        0,
                        0,
                        0,
                    ]
                } else {
                    let rss = dir.entries().map(|s| s.pages.resident_pages()).sum();
                    vec![dir.len() as u64, dir.units, rss, 0, 0, 0]
                };
                Ok((
                    last,
                    fields.into_iter().flat_map(u64::to_le_bytes).collect(),
                ))
            });
        }
        let s = ns
            .shm
            .0
            .inspect(|dir| dir.lookup(id, matches!(cmd, 13 | 15)).cloned())?;
        let c = &self.credentials;
        if cmd == 0 {
            return ns.shm.0.edit_pair(
                &s.state,
                |dir, st| {
                    if !Arc::ptr_eq(dir.lookup(id, false)?, &s) {
                        return Err(Errno(22));
                    }
                    if !st.perm.controls(c, &ns.user_namespace) {
                        return Err(Errno(1));
                    }
                    if !st.removed {
                        dir.unlink(s.key, id);
                    }
                    st.removed = true;
                    dir.reap(&s, st);
                    Ok((0, vec![]))
                },
                |_| {},
            );
        }
        if cmd == 1 {
            return s.state.edit(|st| {
                if st.removed && st.attached == 0 && st.pending == 0 {
                    return Err(Errno(22));
                }
                if !st.perm.controls(c, &ns.user_namespace) {
                    return Err(Errno(1));
                }
                let b = input.ok_or(Errno(14))?;
                let word = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
                let uid = c.mapped_id(false, word(4))?;
                let gid = c.mapped_id(true, word(8))?;
                st.perm.uid = uid;
                st.perm.gid = gid;
                st.perm.mode = word(20) & 0o777;
                st.changed = now();
                Ok((0, vec![]))
            });
        }
        s.state.with_snapshot(|st| {
            if st.removed && st.attached == 0 && st.pending == 0 {
                return Err(Errno(22));
            }
            match cmd {
                2 | 13 | 15 => {
                    if cmd != 15 && !st.perm.allowed(c, 4, &ns.user_namespace) {
                        return Err(Errno(13));
                    }
                    let mut out = vec![0; 112];
                    for (i, val) in [
                        (0, if st.removed { 0 } else { s.key as u32 }),
                        (4, c.local_id(false, st.perm.uid)),
                        (8, c.local_id(true, st.perm.gid)),
                        (12, c.local_id(false, st.perm.cuid)),
                        (16, c.local_id(true, st.perm.cgid)),
                        (20, st.perm.mode | if st.removed { 0o1000 } else { 0 }),
                        (24, s.id >> 15),
                        (80, self.local_pid(s.creator)),
                        (84, self.local_pid(st.last)),
                    ] {
                        out[i..i + 4].copy_from_slice(&val.to_le_bytes())
                    }
                    for (i, val) in [
                        (48, s.size),
                        (56, st.atime),
                        (64, st.dtime),
                        (72, st.changed),
                        (88, st.attached),
                    ] {
                        out[i..i + 8].copy_from_slice(&val.to_le_bytes())
                    }
                    Ok((if cmd == 2 { 0 } else { s.id.into() }, out))
                }
                _ => Err(Errno(22)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn removal_while_attaching_preserves_original_pages_and_replacement_key() {
        let f = Vfs::default().descriptor_factory();
        let id = f.shm_get(52, 4097, 0o1600, 9).unwrap();
        let pending = f.shm_attach(id, 6, 9).unwrap();
        f.shm_control(id, 0, None).unwrap();
        assert_eq!(f.shm_get(52, 0, 0, 9), Err(Errno(2)));
        let new = f.shm_get(52, 4096, 0o1600, 9).unwrap();
        let pages = pending.pages();
        assert_eq!(pages.len(), 2);
        let active = pending.commit();
        let inherited = active.fork(10);
        let late = f.shm_attach(id, 4, 11).unwrap();
        assert!(Arc::ptr_eq(&late.pages()[1], &pages[1]));
        let late = late.commit();
        let count = || {
            let stat = f.shm_control(id, 2, None).unwrap().1;
            u64::from_le_bytes(stat[88..96].try_into().unwrap())
        };
        assert_eq!(count(), 3);
        let a = active.page(4096).unwrap();
        let b = late.page(4096).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        f.shm_control(id, 0, None).unwrap();
        drop((active, inherited));
        assert_eq!(count(), 1);
        drop(late);
        assert_eq!(f.shm_control(id, 2, None), Err(Errno(22)));
        assert_eq!(f.shm_get(52, 0, 0, 9).unwrap(), new);
        assert_eq!(f.ipc_namespace.shm.0.inspect(|d| d.units), 1);
        let cancelled = f.shm_attach(new, 4, 9).unwrap();
        f.shm_control(new, 0, None).unwrap();
        drop(cancelled);
        assert_eq!(
            f.ipc_namespace.shm.0.inspect(|d| (d.len(), d.units)),
            (0, 0)
        );
    }
}
