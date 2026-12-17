// SPDX-License-Identifier: GPL-3.0-or-later
//! Drive the distribution's original, credential-checked init endpoint on
//! the boot executor. No task, descriptor table or VFS borrow survives boot.
use super::systemd;
use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use trames_shared::{
    io, state::Slot, EmbeddingWait, IoSignal, IoSubscription, IoWake, Protocol, ProtocolTurn,
    Readiness,
};

pub(super) struct Driver {
    state: Slot<Option<(systemd::Monitor, Option<IoSubscription>)>>,
    change: Arc<Readiness>,
}
impl Driver {
    pub(super) fn prepare(
        vfs: &mut trames_vfs::Vfs,
        env: &mut Vec<String>,
        deployment: systemd::Deployment,
        resident: bool,
    ) -> Result<Arc<Self>, Box<dyn core::error::Error>> {
        systemd::ensure_machine_identity(vfs)?;
        let monitor = systemd::prepare_for(vfs, super::arena::usage().0, deployment)?;
        env.retain(|s| !s.starts_with("container=") && !s.starts_with("NOTIFY_SOCKET="));
        if deployment == systemd::Deployment::Container {
            env.push("container=trames".into());
        }
        env.push("NOTIFY_SOCKET=/run/host/notify".into());
        let driver = Arc::new(Self {
            state: Slot::new(Some((monitor, None))),
            change: Arc::default(),
        });
        // A resident service already owns a protocol turn. Only that
        // owner may drain the notification socket and advance shutdown.
        if !resident {
            EmbeddingWait::new()?
                .wake()
                .register_protocol(driver.clone())?;
        }
        Ok(driver)
    }
    pub(super) fn control(
        &self,
        signal: &Arc<IoSignal>,
        stopping: bool,
    ) -> io::Result<(bool, Option<u32>)> {
        let (mut monitor, mut binding) = self.state.take().expect("single init owner");
        binding.get_or_insert_with(|| monitor.subscribe(signal));
        let result = monitor
            .control(stopping)
            .map(|request| (monitor.ready(), request));
        drop(self.state.replace(Some((monitor, binding))));
        result.map_err(|_| io::Error::other("init notification failed"))
    }
    pub(super) fn finish(&self) -> bool {
        let (mut monitor, _) = self.state.take().expect("init owner");
        self.change.notify_atomic();
        monitor.control(false).unwrap();
        monitor.ready()
    }
}
impl Protocol for Driver {
    fn identity(&self) -> usize {
        self as *const Self as usize
    }
    fn alive(&self) -> bool {
        self.state.with(|s| s.is_some())
    }
    fn changed(&self) -> Arc<Readiness> {
        self.change.clone()
    }
    fn progress(&self, signal: &Arc<IoSignal>) -> io::Result<ProtocolTurn> {
        self.control(signal, false)?;
        Ok(ProtocolTurn::Observed((Vec::new(), None)))
    }
}
