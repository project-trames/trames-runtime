// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared event queue and watch admission. No inode/path/owner Rc lives here.
use super::*;
use crate::readiness::Readiness;
#[cfg(all(feature = "hostfs", unix))]
use alloc::collections::BTreeSet;
use std::sync::Mutex;

#[derive(Default)]
struct State {
    events: trames_kernel_files::inotify::Queue,
    #[cfg(all(feature = "hostfs", unix))]
    native_wds: BTreeSet<i32>,
    // Native vnode events coalesce. Remember guest events until the next drain
    // so the host echo does not duplicate an event already emitted by the VFS.
    #[cfg(all(feature = "hostfs", unix))]
    echoes: BTreeSet<(i32, u32, Vec<u8>)>,
}
#[derive(Default)]
pub(crate) struct Queue {
    state: Mutex<State>,
    pub(crate) readiness: Arc<Readiness>,
    #[cfg(all(feature = "hostfs", unix))]
    native: trames_shared::Published<Arc<hostfs::notify::Native>>,
    #[cfg(all(feature = "hostfs", unix))]
    native_revision: AtomicU64,
}
impl Queue {
    fn change<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state.lock().unwrap();
        let before = state.events.epoch();
        let result = f(&mut state);
        let changed = state.events.epoch() != before;
        drop(state);
        if changed {
            self.readiness.notify_locked();
        }
        result
    }
    pub(super) fn contains(&self, wd: i32) -> bool {
        self.state.lock().unwrap().events.mask(wd).is_some()
    }
    pub(super) fn update_watch(&self, wd: i32, mask: u32) -> Result<bool> {
        self.state.lock().unwrap().events.update(wd, mask)
    }
    pub(super) fn set_watch(&self, wd: i32, mask: u32) -> Result<()> {
        self.state.lock().unwrap().events.set(wd, mask)
    }
    pub(crate) fn remove(&self, wd: i32) -> bool {
        let removed = self.change(|state| state.events.remove(wd));
        #[cfg(all(feature = "hostfs", unix))]
        if removed {
            self.retire_native(wd);
        }
        removed
    }
    #[cfg(all(feature = "hostfs", unix))]
    fn retire_native(&self, wd: i32) {
        let mut state = self.state.lock().unwrap();
        let registered = state.native_wds.remove(&wd);
        state.echoes.retain(|event| event.0 != wd);
        drop(state);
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
        let mut state = self.state.lock().unwrap();
        state.events.clear_watches();
        #[cfg(all(feature = "hostfs", unix))]
        {
            state.native_wds.clear();
            state.echoes.clear();
        }
        drop(state);
        #[cfg(all(feature = "hostfs", unix))]
        if let Some(native) = self.native.get() {
            native.close();
            self.native_changed();
        }
    }
    pub(super) fn send(
        &self,
        wd: i32,
        mask: u32,
        cookie: u32,
        name: &[u8],
        unlinked: bool,
    ) -> bool {
        let alive = self.change(|state| {
            #[cfg(all(feature = "hostfs", unix))]
            if state.events.interested(wd, mask, unlinked)
                && state.native_wds.contains(&wd)
                && mask & hostfs::notify::NATIVE_MASK != 0
                && state.echoes.len() < MAX_EVENTS
            {
                state.echoes.insert((wd, mask & ALL, name.to_vec()));
            }
            state.events.send(wd, mask, cookie, name, unlinked)
        });
        #[cfg(all(feature = "hostfs", unix))]
        if !alive {
            self.retire_native(wd);
        }
        alive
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
            .lock()
            .unwrap()
            .events
            .mask(wd)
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
        let mut state = self.state.lock().unwrap();
        if state.events.mask(wd).is_some() {
            state.native_wds.insert(wd);
        } else {
            drop(state);
            self.native.get().unwrap().remove(wd);
            if !was_native && self.has_native() {
                self.native_changed();
            }
            return Ok(());
        }
        drop(state);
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
            let retired = self.change(|state| {
                for event in events {
                    if event.wd == -1 {
                        state.events.overflow();
                        continue;
                    }
                    if event.mask & IGNORED != 0 {
                        state.events.remove(event.wd);
                        continue;
                    }
                    if !state.events.interested(event.wd, event.mask, false) {
                        continue;
                    }
                    if state
                        .echoes
                        .contains(&(event.wd, event.mask & ALL, event.name.clone()))
                    {
                        continue;
                    }
                    state
                        .events
                        .send(event.wd, event.mask, event.cookie, &event.name, false);
                }
                state.echoes.clear();
                let retired: Vec<_> = state
                    .native_wds
                    .iter()
                    .filter(|wd| state.events.mask(**wd).is_none())
                    .copied()
                    .collect();
                for wd in &retired {
                    state.native_wds.remove(wd);
                }
                retired
            });
            for wd in retired {
                native.remove(wd);
            }
        }
    }
    pub(crate) fn available(&self) -> usize {
        self.pump_native();
        self.state.lock().unwrap().events.available()
    }
    pub(crate) fn poll(&self, events: u16) -> (u16, [u64; 2]) {
        self.pump_native();
        let state = self.state.lock().unwrap();
        (
            if state.events.available() != 0 {
                events & 1
            } else {
                0
            },
            [state.events.epoch(), 0],
        )
    }
    pub(crate) fn read(&self, count: usize) -> Result<Vec<u8>> {
        self.pump_native();
        self.state.lock().unwrap().events.read(count)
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
