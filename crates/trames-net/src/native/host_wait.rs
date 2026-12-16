// SPDX-License-Identifier: GPL-3.0-or-later
//! Native descriptor registration and standalone poll adapter.
use super::*;

/// The standalone scheduler waits on deduplicated native observers.
/// No guest descriptor number is used as a host descriptor.
pub fn wait_with_fds(
    sockets: &[(Arc<Socket>, u16)],
    extra: &[trames_platform::fd::BorrowedFd<'_>],
    mut timeout: Duration,
) -> Result<()> {
    let mut notifications = Vec::new();
    let mut unique: Vec<(&Socket, u16)> = Vec::new();
    let mut positions = trames_shared::collections::HashMap::default();
    for (socket, events) in sockets {
        let key = Arc::as_ptr(socket);
        if let Some(&index) = positions.get(&key) {
            if let Some(index) = index {
                let (_, interest): &mut (&Socket, u16) = &mut unique[index];
                *interest |= events;
            }
            continue;
        }
        if let Some(delay) = socket.dns_delay() {
            timeout = timeout.min(delay);
        }
        notifications.extend(
            socket
                .dns
                .borrow()
                .values()
                .map(|endpoint| endpoint.waiter()),
        );
        let index = if socket.dns_peer.get() {
            None
        } else {
            let index = unique.len();
            unique.push((socket, *events));
            Some(index)
        };
        positions.insert(key, index);
    }
    let mut fds: Vec<_> = unique
        .iter()
        .map(|(socket, events)| {
            let mut flags = PollFlags::empty();
            if events & 1 != 0 {
                flags |= PollFlags::POLLIN;
            }
            if events & 2 != 0 {
                flags |= PollFlags::POLLPRI;
            }
            if events & 4 != 0 {
                flags |= PollFlags::POLLOUT;
            }
            PollFd::new(socket.native.as_fd(), flags)
        })
        .collect();
    #[cfg(target_vendor = "apple")]
    for (socket, events) in &unique {
        if events & 2 != 0 && socket.kind == 1 {
            fds.push(PollFd::new(
                socket.native.urgent_fd().map_err(from_io)?,
                PollFlags::POLLIN,
            ));
        }
    }
    fds.extend(extra.iter().map(|fd| PollFd::new(*fd, PollFlags::POLLIN)));
    for signal in &notifications {
        let receiver = signal.receiver().map_err(from_io)?;
        fds.push(PollFd::new(receiver.as_fd(), PollFlags::POLLIN));
    }
    let timeout = PollTimeout::try_from(timeout).map_err(|_| NetError(22))?;
    match poll(&mut fds, timeout) {
        Ok(_) | Err(HostErrno::EINTR) => Ok(()),
        Err(error) => Err(from_errno(error)),
    }
}

impl Socket {
    pub(crate) fn wait_event_fd(&self) -> trames_shared::io::Result<trames_platform::fd::OwnedFd> {
        self.native.poll_event_fd()
    }
    pub(crate) fn wait_interests(self: &Arc<Self>) -> Vec<crate::WaitSource> {
        let mut sources = Vec::new();
        if !self.dns_peer.get() {
            sources.push(crate::WaitSource::Native(self.clone()));
        }
        sources.extend(
            self.dns
                .borrow()
                .values()
                .map(|dns| crate::WaitSource::Local(dns.waiter())),
        );
        sources
    }
}
