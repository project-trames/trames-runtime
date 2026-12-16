// SPDX-License-Identifier: GPL-3.0-or-later
//! Namespace-group protocol readiness, consumed by existing executors.
use crate::shared_state::State;
use crate::*;
use alloc::sync::Weak;
use core::ops::Deref;
#[derive(Default)]
pub(crate) struct Group {
    state: State<Option<Fabric>>,
    pub changed: Arc<trames_shared::Readiness>,
}
impl Deref for Group {
    type Target = State<Option<Fabric>>;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        self.changed.notify_atomic();
    }
}
pub struct Driver {
    group: Weak<Group>,
    changed: Arc<trames_shared::Readiness>,
}
impl Driver {
    pub(crate) fn new(group: &Arc<Group>) -> Self {
        Self {
            group: Arc::downgrade(group),
            changed: group.changed.clone(),
        }
    }
    fn fabric(&self) -> Option<Fabric> {
        self.group.upgrade()?.borrow().clone()
    }
}
impl trames_shared::Protocol for Driver {
    fn identity(&self) -> usize {
        self.group.as_ptr() as usize
    }
    fn alive(&self) -> bool {
        self.group.strong_count() != 0
    }
    fn changed(&self) -> Arc<trames_shared::Readiness> {
        self.changed.clone()
    }
    fn progress(&self, _signal: &Arc<trames_shared::IoSignal>) -> trames_shared::io::Result<()> {
        if let Some(f) = self.fabric() {
            f.protocol_tick();
        }
        Ok(())
    }
    fn interests(&self) -> trames_shared::io::Result<trames_shared::ProtocolInterests> {
        let Some(fabric) = self.fabric() else {
            return Ok((vec![], None));
        };
        let mut sources = Vec::new();
        match fabric.external_waiter() {
            Some(LinkWait::Local(s)) => {
                sources.push(trames_shared::ProtocolSource::Local(s.ready.clone()))
            }
            #[cfg(not(target_os = "none"))]
            Some(LinkWait::Wire(w)) => {
                for source in w.sources() {
                    sources.push(WaitSource::Wire(source).protocol_source()?);
                }
            }
            None => (),
        }
        #[cfg(not(target_os = "none"))]
        fabric.native_sources(&mut sources)?;
        let mut deadline = fabric
            .protocol_delay()
            .and_then(|d| trames_shared::time::Instant::now().checked_add(d));
        if let Some((queue, expiry)) = fabric.dns_wait() {
            sources.push(trames_shared::ProtocolSource::Local(queue.ready.clone()));
            deadline = Some(deadline.map_or(expiry, |d| d.min(expiry)));
        }
        Ok((sources, deadline))
    }
}
