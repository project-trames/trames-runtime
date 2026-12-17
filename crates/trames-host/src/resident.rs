// SPDX-License-Identifier: GPL-3.0-or-later
//! Native session owner. TRMEXEC1 payloads travel unchanged to the original
//! exec service in the VM. No process, credentials or VFS live in this relay.
use crate::{exec, ipc::Watch, multiplex::*};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, Read, Write},
    path::Path,
};
use trames_linux::HostWait;
use trames_platform::local_net::UnixStream;

struct Client {
    socket: UnixStream,
    channel: Channel,
    finished: bool,
    closed: bool,
}
fn transfer(result: io::Result<usize>) -> io::Result<Option<usize>> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(Some(0)),
        Ok(0) => Err(io::ErrorKind::BrokenPipe.into()),
        result => result.map(Some),
    }
}
impl Client {
    fn pump(&mut self) -> io::Result<bool> {
        let mut progress = false;
        let mut buf = [0; 16384];
        if !self.channel.pending_bytes().is_empty() {
            if let Some(n) = transfer(self.socket.write(self.channel.pending_bytes()))? {
                self.channel.consume(n);
                progress = true;
            }
        }
        if self.finished && !self.closed && self.channel.pending_bytes().is_empty() {
            self.socket.shutdown(std::net::Shutdown::Write)?;
            self.closed = true;
        }
        let n = if self.finished {
            buf.len()
        } else {
            self.channel.capacity().min(buf.len())
        };
        if n != 0 {
            if let Some(n) = transfer(self.socket.read(&mut buf[..n]))? {
                if !self.finished {
                    self.channel.write_all(&buf[..n])?;
                }
                progress = true;
            }
        }
        Ok(progress)
    }
}

/// Bind only after the Guest has installed its command service. The product
/// owns the control socket, ready notification and lifetime lock.
pub fn serve(
    mut device: UnixStream,
    console: &Path,
    ready: impl FnOnce() -> io::Result<()>,
    mut stopping: impl FnMut(&mut HostWait) -> io::Result<bool>,
) -> io::Result<()> {
    device.set_nonblocking(true)?;
    let mut wait = HostWait::new()?;
    let mut server = None;
    let mut notify = Some(ready);
    let mut clients = BTreeMap::<u64, Client>::new();
    let mut last = 0u64;
    let mut bus = Bus::default();
    let mut wire = VecDeque::<u8>::new();
    let mut closing = false;
    loop {
        wait.begin();
        let mut progress = false;
        if !closing && stopping(&mut wait)? {
            closing = true;
            server = None;
            clients.clear();
            bus.command(STOP, 0);
            progress = true;
        }
        device.interest(
            &mut wait,
            true,
            !wire.is_empty() || !bus.outgoing.is_empty(),
        )?;
        let mut buf = [0; 16384];
        match device.read(&mut buf) {
            // A guest may also power off via its own service manager.
            // The owner still validates the monitor and Session exit record.
            Ok(0) if closing || server.is_some() => return Ok(()),
            Ok(0) => return Err(io::Error::other("resident monitor closed before readiness")),
            Ok(n) => {
                bus.incoming.extend_from_slice(&buf[..n]);
                progress = true;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        while let Some(frame) = bus.next_frame()? {
            if closing {
                continue;
            }
            match frame.kind {
                READY if server.is_none() => {
                    server = Some(exec::Server::bind(console, Vec::new())?);
                    notify.take().ok_or(io::ErrorKind::InvalidData)?()?;
                }
                DATA | CREDIT => {
                    if let Some(client) = clients.get_mut(&frame.id) {
                        client.channel.ingest(frame)?
                    }
                }
                FIN => {
                    if let Some(client) = clients.get_mut(&frame.id) {
                        client.finished = true;
                    }
                }
                DROP => {
                    clients.remove(&frame.id);
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        if let Some(server) = &server {
            server.interest(&mut wait)?;
            match server.listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(true)?;
                    last = last.checked_add(1).ok_or(io::ErrorKind::InvalidData)?;
                    bus.command(OPEN, last);
                    clients.insert(
                        last,
                        Client {
                            socket,
                            channel: Channel::default(),
                            finished: false,
                            closed: false,
                        },
                    );
                    progress = true;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        clients.retain(|&id, client| {
            let result = client
                .socket
                .interest(
                    &mut wait,
                    client.finished || client.channel.capacity() != 0,
                    !client.channel.pending_bytes().is_empty(),
                )
                .and_then(|_| client.pump());
            match result {
                Ok(changed) => {
                    progress |= changed;
                    client.channel.publish(&mut bus, id);
                    true
                }
                Err(_) => {
                    bus.command(DROP, id);
                    progress = true;
                    false
                }
            }
        });
        // The native monitor sees only ordinary data frames. It cannot
        // interpret an exec request, select a client, or issue a Linux call.
        if wire.is_empty() && !bus.outgoing.is_empty() {
            let n = bus.outgoing.len().min(buf.len());
            wire.push_back(0);
            wire.extend((n as u32).to_be_bytes());
            wire.extend(bus.outgoing.drain(..n));
        }
        if !wire.is_empty() {
            if let Some(n) = transfer(device.write(wire.as_slices().0))? {
                wire.drain(..n);
                progress = true;
            }
        }
        if !progress {
            wait.wait()?;
        }
    }
}
