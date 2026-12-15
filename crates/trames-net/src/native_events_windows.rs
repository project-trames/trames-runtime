// SPDX-License-Identifier: GPL-3.0-or-later
//! One Windows observer per original Endpoint, shared by all guest FD clones.
use trames_platform::{
    fd::{BorrowedFd, OwnedFd, RawFd},
    socket_events::SocketEvents,
};
pub(super) struct Events(SocketEvents);
impl Events {
    pub fn new(socket: RawFd) -> Option<Self> {
        // SAFETY: Endpoint retains this exact native socket for this setup;
        // the observer immediately obtains its own native duplicate.
        SocketEvents::new(unsafe { BorrowedFd::borrow_raw(socket) })
            .ok()
            .map(Self)
    }
    pub fn duplicate(&self) -> trames_shared::io::Result<OwnedFd> {
        self.0.duplicate()
    }
    pub fn sample(&mut self) -> trames_shared::io::Result<[u64; 2]> {
        self.0.sample()
    }
}
