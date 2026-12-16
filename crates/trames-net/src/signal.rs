// SPDX-License-Identifier: GPL-3.0-or-later
use alloc::sync::Arc;

/// A resident producer signals the existing executor after publishing its
/// data. Only a standalone hosted FD wait needs a native notification pair.
#[derive(Default)]
pub struct LinkSignal {
    pub(crate) ready: Arc<trames_shared::Readiness>,
    #[cfg(not(target_os = "none"))]
    pub(crate) mirror: std::sync::OnceLock<crate::host_wait::Mirror>,
}
impl LinkSignal {
    pub fn wake(&self) {
        self.ready.notify_atomic();
        #[cfg(not(target_os = "none"))]
        if let Some(mirror) = self.mirror.get() {
            mirror.wake();
        }
    }
}
