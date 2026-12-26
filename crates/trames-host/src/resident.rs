// SPDX-License-Identifier: GPL-3.0-or-later
//! Native session owner. Exec payloads travel unchanged to the original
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
    let mut relay = Relay::default();
    let mut notify = Some(ready);
    let mut wire = VecDeque::<u8>::new();
    loop {
        wait.begin();
        let mut progress = false;
        if !relay.closing && stopping(&mut wait)? {
            relay.close();
            progress = true;
        }
        device.interest(
            &mut wait,
            true,
            !wire.is_empty() || !relay.bus.outgoing.is_empty(),
        )?;
        let mut buf = [0; 16384];
        match device.read(&mut buf) {
            // A guest may also power off via its own service manager.
            // The owner still validates the monitor and Session exit record.
            Ok(0) if relay.closing || relay.ready => return Ok(()),
            Ok(0) => return Err(io::Error::other("resident monitor closed before readiness")),
            Ok(n) => {
                relay.bus.incoming.extend_from_slice(&buf[..n]);
                progress = true;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        progress |= relay.tick(&mut wait, console)?;
        if relay.ready {
            if let Some(notify) = notify.take() {
                notify()?;
            }
        }
        // The native monitor sees only ordinary data frames. It cannot
        // interpret an exec request, select a client, or issue a Linux call.
        if wire.is_empty() && !relay.bus.outgoing.is_empty() {
            let n = relay.bus.outgoing.len().min(buf.len());
            wire.push_back(0);
            wire.extend((n as u32).to_be_bytes());
            wire.extend(relay.bus.outgoing.drain(..n));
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

/// The stream and direct-ring transports share peer lifetime, backpressure
/// and framing. The embedding owns blocking and device notifications.
#[derive(Default)]
pub struct Relay {
    pub bus: Bus,
    server: Option<exec::Server>,
    clients: BTreeMap<u64, Client>,
    last: u64,
    closing: bool,
    ready: bool,
}
impl Relay {
    /// Reserve the endpoint early if the embedding has a separate init
    /// acknowledgement. No connections are admitted until guest READY.
    pub fn bind(&mut self, console: &Path) -> io::Result<()> {
        if self.server.is_none() {
            self.server = Some(exec::Server::bind(console, Vec::new())?);
        }
        Ok(())
    }
    fn close(&mut self) {
        self.closing = true;
        self.server = None;
        self.clients.clear();
        self.bus.command(STOP, 0);
    }
    pub fn tick(&mut self, wait: &mut HostWait, console: &Path) -> io::Result<bool> {
        let mut progress = false;
        while let Some(frame) = self.bus.next_frame()? {
            if self.closing {
                continue;
            }
            match frame.kind {
                READY if !self.ready => {
                    self.bind(console)?;
                    self.ready = true;
                    progress = true;
                }
                DATA | CREDIT => {
                    if let Some(client) = self.clients.get_mut(&frame.id) {
                        client.channel.ingest(frame)?
                    }
                }
                FIN => {
                    if let Some(client) = self.clients.get_mut(&frame.id) {
                        client.finished = true;
                    }
                }
                DROP => {
                    self.clients.remove(&frame.id);
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        if self.ready && !self.closing {
            let server = self.server.as_ref().ok_or(io::ErrorKind::InvalidData)?;
            server.interest(wait)?;
            match server.listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(true)?;
                    self.last = self.last.checked_add(1).ok_or(io::ErrorKind::InvalidData)?;
                    self.bus.command(OPEN, self.last);
                    self.clients.insert(
                        self.last,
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
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(true),
                Err(e) => return Err(e),
            }
        }
        self.clients.retain(|&id, client| {
            let result = client
                .socket
                .interest(
                    wait,
                    client.finished || client.channel.capacity() != 0,
                    !client.channel.pending_bytes().is_empty(),
                )
                .and_then(|_| client.pump());
            match result {
                Ok(changed) => {
                    progress |= changed;
                    client.channel.publish(&mut self.bus, id);
                    true
                }
                Err(_) => {
                    self.bus.command(DROP, id);
                    progress = true;
                    false
                }
            }
        });
        Ok(progress)
    }
}
