// SPDX-License-Identifier: GPL-3.0-or-later
//! Serialize only nested interest changes in connected epoll graphs.
//! A failed join returns the precise wait source before editing either index.
use super::*;
use crate::operation::{Gate, Permit};

#[derive(Default)]
pub(super) struct Graph {
    parent: trames_shared::Published<Arc<Graph>>,
    gate: Arc<Gate>,
}
pub(super) struct Joined {
    _first: Permit,
    _second: Option<Permit>,
}
impl Graph {
    fn root(graph: &Arc<Self>) -> Arc<Self> {
        let mut graph = graph.clone();
        while let Some(parent) = graph.parent.get() {
            graph = parent.clone();
        }
        graph
    }
    pub(super) fn join(a: &Arc<Self>, b: &Arc<Self>) -> core::result::Result<Joined, Arc<Gate>> {
        loop {
            let mut a = Self::root(a);
            let mut b = Self::root(b);
            if Arc::as_ptr(&a) > Arc::as_ptr(&b) {
                core::mem::swap(&mut a, &mut b);
            }
            let first = a.gate.try_enter().ok_or_else(|| a.gate.clone())?;
            let second = if Arc::ptr_eq(&a, &b) {
                None
            } else {
                Some(b.gate.try_enter().ok_or_else(|| b.gate.clone())?)
            };
            // A competing join completed while discovering the roots. Each
            // retry follows a newly published parent and never spins on a holder.
            if a.parent.get().is_some() || b.parent.get().is_some() {
                continue;
            }
            if second.is_some() {
                assert!(b.parent.set(a.clone()).is_ok());
            }
            return Ok(Joined {
                _first: first,
                _second: second,
            });
        }
    }
}
impl Joined {
    pub(super) fn validate(
        &self,
        source: &Arc<epoll::LiveEpoll>,
        target: &Arc<epoll::LiveEpoll>,
    ) -> Result<()> {
        // Only paths through the new edge can become longer. Walk both
        // directions from its endpoints, never unrelated epoll instances.
        fn height(
            node: &Arc<epoll::LiveEpoll>,
            forbidden: &Arc<epoll::LiveEpoll>,
            upwards: bool,
            depth: usize,
            memo: &mut BTreeMap<usize, usize>,
        ) -> Result<usize> {
            if Arc::ptr_eq(node, forbidden) || depth > 5 {
                return Err(Errno(40));
            }
            let id = Arc::as_ptr(node) as usize;
            if let Some(saved) = memo.get(&id) {
                return Ok(*saved);
            }
            let mut longest = 1;
            let adjacent = if upwards {
                node.parents()
            } else {
                node.children()
            };
            for next in adjacent {
                longest = longest.max(1 + height(&next, forbidden, upwards, depth + 1, memo)?);
            }
            memo.insert(id, longest);
            Ok(longest)
        }
        let above = height(source, target, true, 1, &mut BTreeMap::new())?;
        let below = height(target, source, false, 1, &mut BTreeMap::new())?;
        if above + below > 5 {
            return Err(Errno(40));
        }
        Ok(())
    }
}
