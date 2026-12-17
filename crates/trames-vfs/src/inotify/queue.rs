// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared event queue and watch admission. No inode/path/owner Rc lives here.
use super::index::Index;
use super::*;
use crate::readiness::Readiness;
#[cfg(all(feature = "hostfs", unix))]
use alloc::collections::BTreeSet;

#[derive(Clone, Default)]
struct State {
    index: Index<Registration>,
    #[cfg(all(feature = "hostfs", unix))]
    native_wds: BTreeSet<i32>,
    // Native vnode events coalesce. Remember guest events until the next drain
    // so the host echo does not duplicate an event already emitted by the VFS.
    #[cfg(all(feature = "hostfs", unix))]
    echoes: BTreeSet<(i32, u32, Vec<u8>)>,
}
#[derive(Default)]
pub(crate) struct Queue {
    state: Catalog<State>,
    pub(crate) readiness: Arc<Readiness>,
    #[cfg(all(feature = "hostfs", unix))]
    native: trames_shared::Published<Arc<hostfs::notify::Native>>,
    #[cfg(all(feature = "hostfs", unix))]
    native_revision: AtomicU64,
}
impl Queue {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            state: Catalog::new(State {
                index: Index::new(limit),
                #[cfg(all(feature = "hostfs", unix))]
                native_wds: BTreeSet::new(),
                #[cfg(all(feature = "hostfs", unix))]
                echoes: BTreeSet::new(),
            }),
            ..Default::default()
        }
    }
    pub(super) fn register(
        self: &Arc<Self>,
        source: &Arc<Source>,
        mask: u32,
        creator: &NamespaceCharge,
    ) -> Result<(i32, Arc<Registration>)> {
        let key = Arc::as_ptr(source) as usize;
        if let Some(existing) = self.state.edit(|state| state.index.update(key, mask))? {
            return Ok(existing);
        }
        let prepared = creator
            .related(NamespaceKind::InotifyWatches)
            .map_err(Errno)
            .map(|charge| {
                Arc::new(Registration {
                    queue: Arc::downgrade(self),
                    source: Arc::downgrade(source),
                    charge: Slot::new(Some(charge)),
                })
            });
        self.state
            .edit(|state| state.index.add(key, mask, &prepared))
    }
    pub(super) fn matches(&self, wd: i32, mark: &Arc<Registration>) -> bool {
        self.state.inspect(|state| state.index.matches(wd, mark))
    }
    #[cfg(test)]
    pub(super) fn registered(&self) -> usize {
        self.state.inspect(|state| state.index.len())
    }
    #[cfg(test)]
    pub(super) fn contains(&self, wd: i32) -> bool {
        self.state
            .inspect(|state| state.index.events.mask(wd).is_some())
    }
    #[cfg(test)]
    pub(super) fn update_watch(&self, wd: i32, mask: u32) -> Result<bool> {
        self.state.edit(|state| state.index.events.update(wd, mask))
    }
    #[cfg(test)]
    pub(super) fn set_watch(&self, wd: i32, mask: u32) -> Result<()> {
        self.state.edit(|state| state.index.events.set(wd, mask))
    }
    pub(crate) fn remove(&self, wd: i32) -> bool {
        self.remove_mark(wd, None)
    }
    pub(super) fn remove_mark(&self, wd: i32, mark: Option<&Arc<Registration>>) -> bool {
        self.change(wd, mark, |state| state.index.events.remove(wd))
    }
    fn change(
        &self,
        wd: i32,
        expected: Option<&Arc<Registration>>,
        f: impl Fn(&mut State) -> bool,
    ) -> bool {
        let Some((result, retired, changed)) = self.state.edit(|state| {
            if expected.is_some_and(|mark| !state.index.matches(wd, mark)) {
                return None;
            }
            let before = state.index.events.epoch();
            let result = f(state);
            let retired = if state.index.events.mask(wd).is_none() {
                state.index.detach(wd)
            } else {
                None
            };
            Some((result, retired, state.index.events.epoch() != before))
        }) else {
            return false;
        };
        if let Some(mark) = retired {
            mark.retire();
            #[cfg(all(feature = "hostfs", unix))]
            self.retire_native(wd);
        }
        if changed {
            self.readiness.notify_locked();
        }
        result
    }
    #[cfg(all(feature = "hostfs", unix))]
    fn retire_native(&self, wd: i32) {
        let registered = self.state.edit(|state| {
            state.echoes.retain(|event| event.0 != wd);
            state.native_wds.remove(&wd)
        });
        // Closing a native backend can drop the last Source, which re-enters
        // watch retirement. The already-retired descriptor must not lock that
        // backend again while its source is being destroyed.
        if registered {
            if let Some(native) = self.native.get() {
                let active = native.active();
                native.remove(wd);
                if active && !native.active() {
                    self.native_changed();
                }
            }
        }
    }
    pub(super) fn close(&self) {
        // Final OFD release retires registrations. Weak prepared caches and
        // queue-only capabilities cannot keep the instance active.
        let retired = self.state.edit(|state| {
            #[cfg(all(feature = "hostfs", unix))]
            {
                state.native_wds.clear();
                state.echoes.clear();
            }
            state.index.close()
        });
        for (_, mark) in retired.values() {
            mark.retire();
        }
        #[cfg(all(feature = "hostfs", unix))]
        if let Some(native) = self.native.get() {
            native.close();
            self.native_changed();
        }
    }
    #[cfg(test)]
    pub(super) fn send(
        &self,
        wd: i32,
        mask: u32,
        cookie: u32,
        name: &[u8],
        unlinked: bool,
    ) -> bool {
        self.deliver(wd, None, mask, cookie, name, unlinked)
    }
    pub(super) fn deliver(
        &self,
        wd: i32,
        mark: Option<&Arc<Registration>>,
        mask: u32,
        cookie: u32,
        name: &[u8],
        unlinked: bool,
    ) -> bool {
        self.change(wd, mark, |state| {
            #[cfg(all(feature = "hostfs", unix))]
            if state.index.events.interested(wd, mask, unlinked)
                && state.native_wds.contains(&wd)
                && mask & hostfs::notify::NATIVE_MASK != 0
                && state.echoes.len() < MAX_EVENTS
            {
                state.echoes.insert((wd, mask & ALL, name.to_vec()));
            }
            state.index.events.send(wd, mask, cookie, name, unlinked)
        })
    }
    pub(crate) fn subscribe(self: &Arc<Self>, signal: &Arc<IoSignal>) -> IoSubscription {
        let subscription = self.readiness.subscribe(signal);
        #[cfg(all(feature = "hostfs", unix))]
        {
            let source: Arc<dyn trames_shared::HostSource> = self.clone();
            subscription.with_host_source(Arc::downgrade(&source), signal)
        }
        #[cfg(not(all(feature = "hostfs", unix)))]
        subscription
    }
    pub(crate) fn has_native(&self) -> bool {
        #[cfg(all(feature = "hostfs", unix))]
        if let Some(native) = self.native.get() {
            return native.active();
        }
        false
    }
    #[cfg(all(feature = "hostfs", unix))]
    pub(crate) fn native_fd(&self) -> Option<std::os::fd::OwnedFd> {
        self.native
            .get()
            .and_then(|n| if n.active() { n.fd() } else { None })
    }
    #[cfg(all(feature = "hostfs", unix))]
    pub(super) fn attach_native(
        &self,
        wd: i32,
        host: &hostfs::HostFile,
        source: Arc<Source>,
        directory: bool,
    ) -> Result<()> {
        let mask = self
            .state
            .inspect(|s| s.index.events.mask(wd))
            .ok_or(Errno(22))?;
        if mask & hostfs::notify::NATIVE_MASK == 0 {
            self.retire_native(wd);
            return Ok(());
        }
        let was_native = self.has_native();
        if self.native.get().is_none() {
            let _ = self.native.set(Arc::new(hostfs::notify::Native::new()?));
        }
        self.native
            .get()
            .unwrap()
            .add(wd, host, source, directory, mask)?;
        let live = self.state.edit(|state| {
            if state.index.events.mask(wd).is_none() {
                return false;
            }
            state.native_wds.insert(wd);
            true
        });
        if !live {
            self.native.get().unwrap().remove(wd);
            if !was_native && self.has_native() {
                self.native_changed();
            }
            return Ok(());
        }
        if !was_native && self.has_native() {
            self.native_changed();
        }
        Ok(())
    }
    #[cfg(all(feature = "hostfs", unix))]
    fn native_changed(&self) {
        self.native_revision.fetch_add(1, Ordering::Relaxed);
        self.readiness.notify_atomic();
    }
    fn pump_native(&self) {
        #[cfg(all(feature = "hostfs", unix))]
        if let Some(native) = self.native.get() {
            // Backend/source drops and scheduler callbacks never run under the
            // queue mutex. Native state is separate from guest queue state.
            let events = native.drain().unwrap_or_else(|_| {
                vec![hostfs::notify::Event {
                    wd: -1,
                    mask: 0x4000,
                    cookie: 0,
                    name: Vec::new(),
                }]
            });
            let (retired, changed) = self.state.edit(|state| {
                let before = state.index.events.epoch();
                for event in &events {
                    if event.wd == -1 {
                        state.index.events.overflow();
                        continue;
                    }
                    if event.mask & IGNORED != 0 {
                        state.index.events.remove(event.wd);
                        continue;
                    }
                    if !state.index.events.interested(event.wd, event.mask, false) {
                        continue;
                    }
                    if state
                        .echoes
                        .contains(&(event.wd, event.mask & ALL, event.name.clone()))
                    {
                        continue;
                    }
                    state
                        .index
                        .events
                        .send(event.wd, event.mask, event.cookie, &event.name, false);
                }
                state.echoes.clear();
                let retired: Vec<_> = state
                    .native_wds
                    .iter()
                    .filter(|wd| state.index.events.mask(**wd).is_none())
                    .copied()
                    .collect();
                let marks: Vec<_> = retired
                    .into_iter()
                    .map(|wd| {
                        state.native_wds.remove(&wd);
                        (wd, state.index.detach(wd))
                    })
                    .collect();
                (marks, before != state.index.events.epoch())
            });
            for (wd, mark) in retired {
                if let Some(mark) = mark {
                    mark.retire();
                }
                native.remove(wd);
            }
            if changed {
                self.readiness.notify_locked();
            }
        }
    }
    pub(crate) fn available(&self) -> usize {
        self.pump_native();
        self.state.inspect(|s| s.index.events.available())
    }
    pub(crate) fn poll(&self, events: u16) -> (u16, [u64; 2]) {
        self.pump_native();
        self.state.inspect(|state| {
            (
                if state.index.events.available() != 0 {
                    events & 1
                } else {
                    0
                },
                [state.index.events.epoch(), 0],
            )
        })
    }
    pub(crate) fn read(&self, count: usize) -> Result<Vec<u8>> {
        self.pump_native();
        self.state.edit(|s| s.index.events.read(count))
    }
}
#[cfg(all(feature = "hostfs", unix))]
impl trames_shared::HostSource for Queue {
    fn revision(&self) -> u64 {
        self.native_revision.load(Ordering::Relaxed)
    }
    fn fd(&self) -> trames_shared::io::Result<Option<crate::HostFd>> {
        match self.native.get().filter(|n| n.active()) {
            None => Ok(None),
            Some(native) => native.fd().map(|fd| Some(fd.into())).ok_or_else(|| {
                trames_shared::io::Error::other("inotify native descriptor unavailable")
            }),
        }
    }
}
