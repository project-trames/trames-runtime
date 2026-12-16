// SPDX-License-Identifier: GPL-3.0-or-later
//! Connection/error state belongs to the original transport, not an owner copy.
use super::*;
pub(super) use trames_kernel_net::transport::ConnectionState as State;
impl Endpoint {
    pub(super) fn local_addr(&self, family: u32) -> Result<SocketAddr> {
        self.address_for(family, self.state.connection() == Connection::Idle)
    }
    pub(super) fn poll(&self, events: u16) -> Result<u16> {
        self.sample(events, self.state.connection() == Connection::Connected)
    }
    // Only connection completion serializes its host readiness/error sampling
    // and state transition. Ordinary TCP byte calls never take this lock.
    pub(super) fn complete_connect(
        &self,
        policy: impl FnOnce(SocketAddr) -> Result<()>,
    ) -> Result<bool> {
        let _completion = self.completion.lock().unwrap();
        if self.state.connection() == Connection::Connecting && self.poll(4)? & (4 | 8 | 16) != 0 {
            if let Some(error) = self.take_error()? {
                self.state.set_connection(Connection::Failed(error));
            } else {
                let check = self.peer_addr().and_then(policy);
                if let Err(error) = check {
                    self.state.set_connection(Connection::Failed(error.0));
                    let _ = self.shutdown(2);
                } else {
                    self.state.set_connection(Connection::Connected);
                }
            }
        }
        self.state.completion()
    }
}
