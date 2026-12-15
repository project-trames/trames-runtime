// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux watch queues. Queue size is in notes, rounded to 128-byte
//! slots per accounted page. Reads expose only whole ABI records.
use super::*;
use alloc::{collections::BTreeMap, sync::Weak};
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

pub const FLAG: u32 = 0x80;
pub const SET_SIZE: u32 = 0x5760;
pub const SET_FILTER: u32 = 0x5761;
const PER_PAGE: usize = PAGE_BYTES / 128;

#[derive(Default)]
pub(super) struct Queue {
    capacity: usize,
    losses: usize,
    filters: Option<Vec<Filter>>,
    watches: BTreeMap<i32, Interest>,
}

struct Filter {
    kind: u32,
    value: u32,
    mask: u32,
    subtypes: u32,
}
pub struct Filters(Option<Vec<Filter>>);
pub fn filter_size(header: u64) -> Result<usize> {
    // The reserved upper word must also be zero.
    if !(1..=16).contains(&header) {
        return Err(Errno(22));
    }
    Ok(header as usize * 44)
}
impl Filters {
    pub fn import(at: u64, mut read: impl FnMut(u64, &mut [u8]) -> Result<()>) -> Result<Self> {
        if at == 0 {
            return Ok(Self(None));
        }
        let mut header = [0; 8];
        read(at, &mut header)?;
        let size = filter_size(u64::from_le_bytes(header))?;
        let mut bytes = [0; 16 * 44];
        read(at.checked_add(8).ok_or(Errno(14))?, &mut bytes[..size])?;
        let mut filters = Vec::new();
        for item in bytes[..size].chunks_exact(44) {
            let word = |i: usize| u32::from_le_bytes(item[i..i + 4].try_into().unwrap());
            let (kind, value, mask) = (word(0), word(4), word(8));
            if value & !mask != 0 || mask & 0x7f != 0 {
                return Err(Errno(22));
            }
            // Both supported event families have fewer than 32 subtypes.
            if kind <= 1 {
                filters.push(Filter {
                    kind,
                    value,
                    mask,
                    subtypes: word(12),
                });
            }
        }
        Ok(Self(Some(filters)))
    }
}

struct Interest {
    user: Arc<AtomicU32>,
    _live: Arc<()>,
    tag: u8,
}
impl Drop for Interest {
    fn drop(&mut self) {
        self.user.fetch_sub(1, Relaxed);
    }
}

/// A weak reference to an endpoint resource, never an open file. The
/// deployment handles reader wakeups after publication.
pub trait Sink {
    fn access<T>(&self, call: impl FnOnce(&mut PipeData) -> T) -> Option<T>;
}

impl PipeData {
    pub fn enable_notifications(&mut self) {
        self.watch = Some(Default::default());
    }
    pub fn notification(&self) -> bool {
        self.watch.is_some()
    }
    pub fn set_watch_size(&mut self, notes: u32, caps: Privileges) -> Result<()> {
        let q = self.watch.as_ref().ok_or(Errno(19))?;
        if q.capacity != 0 {
            return Err(Errno(16));
        }
        if !(1..=512).contains(&notes) {
            return Err(Errno(22));
        }
        let pages = (notes as usize).div_ceil(PER_PAGE);
        let capacity = pages * PER_PAGE;
        // Loss reports follow the last successfully posted note and
        // consume no note slot. Reserve space for alternating losses.
        self.prepare(capacity * 24 + 8, capacity * 2 + 1)?;
        if let Some(charge) = &mut self.charge {
            charge.resize_queue(pages * PAGE_BYTES, caps)?;
        }
        self.capacity = pages * PAGE_BYTES;
        self.watch.as_mut().unwrap().capacity = capacity;
        Ok(())
    }
    pub fn set_watch_filter(&mut self, filters: Filters) -> Result<()> {
        self.watch.as_mut().ok_or(Errno(19))?.filters = filters.0;
        Ok(())
    }
    pub(crate) fn subscribe_key(
        &mut self,
        id: i32,
        tag: u8,
        user: Arc<AtomicU32>,
        limit: u32,
    ) -> Result<Weak<()>> {
        let q = self.watch.as_mut().ok_or(Errno(22))?;
        if q.watches.contains_key(&id) {
            return Err(Errno(16));
        }
        user.try_update(Relaxed, Relaxed, |n| (n < limit).then(|| n + 1))
            .map_err(|_| Errno(11))?;
        let live = Arc::new(());
        let weak = Arc::downgrade(&live);
        q.watches.insert(
            id,
            Interest {
                user,
                _live: live,
                tag,
            },
        );
        Ok(weak)
    }
    pub(crate) fn unsubscribe_key(&mut self, id: i32, destroyed: bool) -> Result<()> {
        let interest = self
            .watch
            .as_mut()
            .and_then(|q| q.watches.remove(&id))
            .ok_or(Errno(57))?;
        let tag = interest.tag;
        drop(interest);
        self.post(
            0,
            tag,
            if destroyed { 0 } else { id as u32 },
            0,
            if destroyed { 8 } else { 16 },
        );
        Ok(())
    }
    pub(crate) fn post_key(&mut self, id: i32, subtype: u8, aux: u32) {
        let Some(q) = &self.watch else { return };
        let Some(interest) = q.watches.get(&id) else {
            return;
        };
        let info = u32::from(interest.tag) << 8 | 16;
        if let Some(filters) = &q.filters {
            if !filters.iter().any(|f| {
                f.kind == 1 && f.subtypes & (1 << subtype) != 0 && info & f.mask == f.value
            }) {
                return;
            }
        }
        self.post(
            1 | (u32::from(subtype) << 24),
            interest.tag,
            id as u32,
            aux,
            16,
        );
    }
    fn post(&mut self, ty: u32, tag: u8, id: u32, aux: u32, len: usize) {
        let Some(q) = &mut self.watch else { return };
        if q.capacity == 0 {
            return;
        }
        if self.pages.len() - q.losses >= q.capacity {
            if self.pages.back().is_none_or(|p| p.kind != Kind::Loss) {
                q.losses += 1;
                self.pages.push_back(Segment::new(8, Kind::Loss));
                self.bytes.extend([0, 0, 0, 1, 8, 0, 0, 0]);
            }
            return;
        }
        let mut record = [0; 16];
        record[..4].copy_from_slice(&ty.to_le_bytes());
        record[4] = len as u8;
        record[5] = tag;
        record[8..12].copy_from_slice(&id.to_le_bytes());
        record[12..].copy_from_slice(&aux.to_le_bytes());
        self.pages.push_back(Segment::new(len, Kind::Whole));
        self.publish(&record[..len]);
    }
    pub fn available(&self) -> usize {
        self.bytes.len() - self.watch.as_ref().map_or(0, |q| q.losses * 8)
    }
    pub(super) fn notes(&self) -> usize {
        self.pages.len() - self.watch.as_ref().map_or(0, |q| q.losses)
    }
    pub(super) fn release_loss(&mut self) {
        self.watch.as_mut().unwrap().losses -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizing_uses_uid_page_budget_and_rolls_back_failed_growth() {
        let mut users = quota::Users::default();
        let caps = Privileges::default();
        use quota::Setting::*;
        users.limits.write(MaxSize, b"4096", 0).unwrap();
        let mut pipe = PipeData::charged(users.get(10), caps).unwrap();
        pipe.enable_notifications();
        for limit in [Hard, Soft] {
            users.limits.write(limit, b"2", 0).unwrap();
            assert_eq!(pipe.set_watch_size(65, caps), Err(Errno(1)));
            assert_eq!(pipe.capacity(), PAGE_BYTES);
            users.limits.write(limit, b"0", 0).unwrap();
        }
        users.limits.write(Hard, b"3", 0).unwrap();
        pipe.set_watch_size(65, caps).unwrap();
        assert_eq!(pipe.capacity(), PAGE_BYTES * 3);
        assert!(matches!(
            PipeData::charged(users.get(10), caps),
            Err(Errno(23))
        ));
        drop(pipe);
        assert!(PipeData::charged(users.get(10), caps).is_ok());
    }

    #[test]
    fn subscription_survives_unsized_drops_and_expires_on_queue_release() {
        let user = Arc::new(AtomicU32::new(0));
        let mut pipe = PipeData::new();
        pipe.enable_notifications();
        let live = pipe.subscribe_key(23, 8, user.clone(), 1).unwrap();
        pipe.post_key(23, 3, 4);
        pipe.set_watch_size(1, Privileges::default()).unwrap();
        assert_eq!(pipe.buffered(), 0);
        assert!(matches!(
            pipe.subscribe_key(23, 7, user.clone(), 1),
            Err(Errno(16))
        ));
        assert!(matches!(
            pipe.subscribe_key(24, 7, user.clone(), 1),
            Err(Errno(11))
        ));
        pipe.post_key(23, 3, 5);
        assert_eq!(pipe.read(16).unwrap()[5], 8);
        assert_eq!(live.strong_count(), 1);
        drop(pipe);
        assert_eq!(live.strong_count(), 0);
        assert_eq!(user.load(Relaxed), 0);
    }

    #[test]
    fn repeated_overflow_marks_each_gap_once_and_uses_no_note_slots() {
        let mut pipe = PipeData::new();
        pipe.enable_notifications();
        pipe.set_watch_size(1, Privileges::default()).unwrap();
        pipe.subscribe_key(3, 1, Arc::new(AtomicU32::new(0)), 1)
            .unwrap();
        for i in 0..35 {
            pipe.post_key(3, 1, i);
        }
        pipe.read(16).unwrap();
        for i in 35..39 {
            pipe.post_key(3, 1, i);
        }
        assert_eq!(pipe.available(), 32 * 16);
        let first = pipe.read(1024).unwrap();
        let loss = [0, 0, 0, 1, 8, 0, 0, 0];
        assert_eq!(first.len(), 32 * 16 + 8);
        assert_eq!(first[31 * 16..31 * 16 + 8], loss);
        assert_eq!(&first[first.len() - 4..], &35u32.to_le_bytes());
        assert_eq!(pipe.available(), 0);
        assert_eq!(pipe.read(7), Err(Errno(105)));
        assert_eq!(pipe.read(8).unwrap(), loss);
        assert_eq!(pipe.buffered(), 0);
    }
}
