// SPDX-License-Identifier: GPL-3.0-or-later
//! Retain one transport for the full lifetime of its kernel endpoint.

use super::*;
use trames_shared::sync::Mutex;

pub(in crate::native) struct Projected {
    pub(in crate::native) state: state::State,
    pub(in crate::native) completion: Mutex<()>,
    pub(in crate::native) receive_control_update: Mutex<()>,
    device: Arc<dyn Device>,
    opened: Opened,
    _reservation: Reservation,
}
macro_rules! forward {
        ($($name:ident($($arg:ident: $ty:ty),*) -> $result:ty;)*) => {
            $(pub(in crate::native) fn $name(&self, $($arg: $ty),*) -> Result<$result> {
                self.device.$name(self.opened.id, $($arg),*)
            })*
        };
    }
impl Projected {
    #[cfg(target_os = "none")]
    pub(in crate::native) fn open(
        family: u32,
        request: Internet,
        reservation: Reservation,
    ) -> Result<Arc<Self>> {
        let device = device().ok_or(NetError(100))?;
        Self::attach(device.clone(), family, request, reservation)
    }
    fn attach(
        device: Arc<dyn Device>,
        family: u32,
        request: Internet,
        reservation: Reservation,
    ) -> Result<Arc<Self>> {
        let opened = device.open(family, request)?;
        Ok(Self::new(device, opened, reservation, Connection::Idle))
    }
    fn new(
        device: Arc<dyn Device>,
        opened: Opened,
        reservation: Reservation,
        connection: Connection,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: state::State::new(connection),
            completion: Mutex::new(()),
            receive_control_update: Mutex::new(()),
            device,
            opened,
            _reservation: reservation,
        })
    }
    pub(in crate::native) fn accept(
        &self,
        reservation: Reservation,
    ) -> Result<(Arc<Self>, SocketAddr)> {
        let (opened, peer) = self.device.accept(self.opened.id)?;
        Ok((
            Self::new(
                self.device.clone(),
                opened,
                reservation,
                Connection::Connected,
            ),
            peer,
        ))
    }
    pub(in crate::native) fn poll_epoch(&self) -> Option<[u64; 2]> {
        self.device.poll_epoch(self.opened.id)
    }
    pub(in crate::native) fn dedicated_echo(&self) -> bool {
        self.opened.dedicated_echo
    }
    pub(in crate::native) fn error_queue(&self) -> bool {
        self.opened.error_queue
    }
    pub(in crate::native) fn discard_echo(&self) {
        self.device.discard_echo(self.opened.id)
    }
    operations!(forward);
}
impl Drop for Projected {
    fn drop(&mut self) {
        self.device.close(self.opened.id);
    }
}
#[cfg(target_os = "none")]
impl Socket {
    pub(crate) fn native_readiness(&self) -> &Arc<Readiness> {
        &self.native.opened.ready
    }
}
#[cfg(target_os = "none")]
pub(crate) fn ready_many(sockets: &[(&Arc<Socket>, u16)]) -> Vec<u16> {
    let Some((first, _)) = sockets.first() else {
        return Vec::new();
    };
    let keys: Vec<_> = sockets
        .iter()
        .map(|(s, events)| (s.native.opened.id, *events))
        .collect();
    let levels = first.native.device.ready_many(&keys);
    if levels.len() == keys.len() {
        levels
    } else {
        vec![8; keys.len()]
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
