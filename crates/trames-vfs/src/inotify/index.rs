// SPDX-License-Identifier: GPL-3.0-or-later
//! One version binds the mask, both lookup directions and the event stream.
//! A catalog edit may be retried, so ownership and quota changes stay outside.
use super::{fs, Errno, Result};
use alloc::sync::Arc;
use trames_shared::collections::CatalogMap;

#[derive(Clone, Default)]
pub(super) struct Masks(CatalogMap<i32, u32>);
impl fs::Masks for Masks {
    fn mask(&self, wd: i32) -> Option<u32> {
        self.0.get(&wd).copied()
    }
    fn put(&mut self, wd: i32, mask: u32) {
        self.0.insert(wd, mask);
    }
    fn forget(&mut self, wd: i32) -> bool {
        self.0.remove(&wd).is_some()
    }
}

pub(super) struct Index<R> {
    pub(super) events: fs::EventQueue<Masks>,
    sources: CatalogMap<usize, i32>,
    marks: CatalogMap<i32, (usize, Arc<R>)>,
}
impl<R> Clone for Index<R> {
    fn clone(&self) -> Self {
        Self {
            events: self.events.clone(),
            sources: self.sources.clone(),
            marks: self.marks.clone(),
        }
    }
}
impl<R> Default for Index<R> {
    fn default() -> Self {
        Self::new(fs::MAX_EVENTS)
    }
}
impl<R> Index<R> {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            events: fs::EventQueue::new(limit),
            sources: Default::default(),
            marks: Default::default(),
        }
    }
    pub(super) fn update(&mut self, key: usize, mask: u32) -> Result<Option<(i32, Arc<R>)>> {
        let Some(&wd) = self.sources.get(&key) else {
            return Ok(None);
        };
        let mark = &self.marks.get(&wd).ok_or(Errno(22))?.1;
        self.events.update(wd, mask)?;
        Ok(Some((wd, mark.clone())))
    }
    pub(super) fn add(
        &mut self,
        key: usize,
        mask: u32,
        candidate: &Result<Arc<R>>,
    ) -> Result<(i32, Arc<R>)> {
        // Another alias may have installed the watch while we were charging.
        // Updates (including MASK_CREATE errors) take priority over ENOSPC.
        if let Some(found) = self.update(key, mask)? {
            return Ok(found);
        }
        let mark = candidate.clone()?;
        let wd = self.events.register(mask)?;
        self.sources.insert(key, wd);
        self.marks.insert(wd, (key, mark.clone()));
        Ok((wd, mark))
    }
    pub(super) fn matches(&self, wd: i32, mark: &Arc<R>) -> bool {
        self.marks
            .get(&wd)
            .is_some_and(|(_, registered)| Arc::ptr_eq(mark, registered))
    }
    pub(super) fn detach(&mut self, wd: i32) -> Option<Arc<R>> {
        let (key, mark) = self.marks.remove(&wd)?;
        self.sources.remove(&key);
        Some(mark)
    }
    pub(super) fn close(&mut self) -> CatalogMap<i32, (usize, Arc<R>)> {
        self.events.clear_watches();
        self.sources = Default::default();
        core::mem::take(&mut self.marks)
    }
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.marks.len()
    }
}
