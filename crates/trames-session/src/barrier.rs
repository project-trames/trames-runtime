// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest memory barriers over original execution leases, never guest bytes.
use alloc::sync::Arc;
use core::sync::atomic::AtomicU32;
pub(crate) use trames_kernel::barrier::{Action, Scope};
use trames_kernel::sync::binding::Binding;
use trames_shared::queue::Gate;
use trames_vfs::{Errno, IoSignal, IoSubscription, Readiness};
pub(crate) type Request = trames_kernel::barrier::Request<Arc<Readiness>>;
pub(crate) type Dispatch = trames_kernel::barrier::Dispatch<Arc<Readiness>>;

pub(crate) fn prepare(registered: &AtomicU32, command: u64, flags: u64) -> Result<Action, Errno> {
    trames_kernel::barrier::prepare(registered, command, flags).map_err(Errno)
}
pub(crate) struct Wait {
    pub request: Arc<Request>,
    subscription: Gate<Binding<IoSubscription>>,
}
impl Wait {
    pub fn new(request: Arc<Request>) -> Arc<Self> {
        Arc::new(Self {
            request,
            subscription: Gate::default(),
        })
    }
    pub fn bind(&self, signal: &Arc<IoSignal>) {
        Binding::bind(&self.subscription, || self.request.listen(signal));
    }
    pub fn ready(&self) -> bool {
        self.request.ready()
    }
    pub fn finish(&self) -> Option<u64> {
        self.request.finish()
    }
}
