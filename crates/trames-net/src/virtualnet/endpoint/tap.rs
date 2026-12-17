// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux TAP is an already attached device. Its namespace, interface
//! state and permissions belong to the host, never to the IP fabric.
use super::*;
use nix::libc;
use std::fs::File;
use std::os::fd::AsRawFd;

fn validate(tap: &File) -> io::Result<()> {
    let fd = tap.as_raw_fd();
    let mut req = core::mem::MaybeUninit::<libc::ifreq>::zeroed();
    // SAFETY: the kernel writes ifreq to private aligned storage. Only the
    // flags field is read, after successful TUNGETIFF.
    let flags = unsafe {
        if libc::ioctl(fd, libc::TUNGETIFF, req.as_mut_ptr()) < 0 {
            return Err(io::Error::last_os_error());
        }
        i32::from((*req.as_ptr()).ifr_ifru.ifru_flags)
    };
    let required = libc::IFF_TAP | libc::IFF_NO_PI;
    // SAFETY: F_GETFL reads the open description and takes no pointer.
    let mode = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags & (required | libc::IFF_VNET_HDR) != required
        || mode < 0
        || mode & libc::O_NONBLOCK == 0
        || mode & libc::O_ACCMODE != libc::O_RDWR
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

fn send(tap: &mut File, pending: &mut VecDeque<Frame>) -> io::Result<()> {
    while let Some(frame) = pending.front() {
        match tap.write(&frame.0) {
            Ok(n) if n == frame.0.len() => {
                pending.pop_front();
            }
            Ok(_) => return Err(io::ErrorKind::WriteZero.into()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl EthernetGateway {
    /// Consume an inherited nonblocking IFF_TAP | IFF_NO_PI endpoint.
    /// Stop when the owner signals or closes the shutdown descriptor.
    pub fn serve_tap(
        mut self,
        mut tap: File,
        shutdown: BorrowedFd<'_>,
    ) -> io::Result<NetworkStats> {
        validate(&tap)?;
        let mut pending = VecDeque::new();
        let mut bytes = [0; FRAME + 1];
        while !self.wait(tap.as_fd(), !pending.is_empty(), Some(shutdown))? {
            send(&mut tap, &mut pending)?;
            let mut replies = VecDeque::new();
            // Limit work per turn, not the number of active sockets.
            for _ in 0..64 {
                match tap.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(frame) = Frame::new(&bytes[..n]) {
                            if let Some(reply) = self.ingress(&frame) {
                                replies.push_back(reply);
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            replies.extend(self.poll());
            if pending.is_empty() {
                pending = replies;
                send(&mut tap, &mut pending)?;
            } else if !replies.is_empty() {
                self.network.0.fabric.0.borrow_mut().stats.dropped += replies.len() as u64;
            }
        }
        Ok(self.stats())
    }
}
