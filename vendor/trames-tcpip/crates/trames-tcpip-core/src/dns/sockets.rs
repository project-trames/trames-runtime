//! Glue for one SocketSet. TCP state exists only on truncation.
use super::*;
use crate::{
    iface::{Interface, SocketHandle, SocketSet},
    socket::{Socket, tcp, udp},
    storage::PacketQueue,
};

pub(super) fn port(set: &SocketSet<'_>, tcp: bool, seed: u16) -> Option<u16> {
    let start = seed & 0x3fff;
    (0..16384u16)
        .map(|i| 49152 + ((start + i) & 0x3fff))
        .find(|p| {
            !set.iter().any(|(_, s)| match s {
                Socket::Tcp(s) if tcp => {
                    s.local_endpoint().is_some_and(|a| a.port() == *p)
                        || s.listen_endpoint().port == *p
                }
                Socket::Udp(s) if !tcp => s.endpoint().port == *p,
                _ => false,
            })
        })
}

struct Stream {
    key: Token,
    id: u16,
    server: SocketAddr,
    socket: SocketHandle,
    output: Vec<u8>,
    written: usize,
    input: Vec<u8>,
}

impl Stream {
    fn advance(&mut self, s: &mut tcp::Socket) -> Result<Option<&[u8]>> {
        if !s.may_send() {
            return if s.state() == tcp::State::SynSent {
                Ok(None)
            } else {
                Err(Error::Transport)
            };
        }
        if self.written < self.output.len() {
            self.written += s
                .send_slice(&self.output[self.written..])
                .map_err(|_| Error::Transport)?;
        }
        let mut buf = [0u8; 1024];
        while s.can_recv() {
            let n = s.recv_slice(&mut buf).map_err(|_| Error::Transport)?;
            if n == 0 {
                break;
            }
            self.input.extend_from_slice(&buf[..n]);
            if wire::stream_message(&self.input)
                .map_err(|_| Error::Transport)?
                .is_some()
            {
                break;
            }
        }
        match wire::stream_message(&self.input).map_err(|_| Error::Transport)? {
            None if !s.may_recv() => Err(Error::Transport),
            reply => Ok(reply),
        }
    }
}

/// Use with one [Resolver] and one [SocketSet]. Do not externally remove
/// its sockets. Call [Sockets::close] before replacing the network.
pub struct Sockets {
    udp: SocketHandle,
    streams: Vec<Stream>,
    closing: Vec<(SocketHandle, Instant)>,
}
impl Sockets {
    /// Reserve an unused UDP source port using host-supplied randomness.
    pub fn open(set: &mut SocketSet<'_>, seed: u16) -> Result<Self> {
        if !set.has_room() {
            return Err(Error::Full);
        }
        let mut s = udp::Socket::new(PacketQueue::new(32, 65536), PacketQueue::new(32, 16384));
        s.bind(port(set, false, seed).ok_or(Error::Full)?)
            .map_err(|_| Error::Configuration)?;
        Ok(Self {
            udp: set.add(s),
            streams: Vec::new(),
            closing: Vec::new(),
        })
    }
    pub fn close(self, set: &mut SocketSet<'_>) {
        for h in self
            .streams
            .iter()
            .map(|s| s.socket)
            .chain(self.closing.iter().map(|(h, _)| *h))
        {
            if set.try_get::<tcp::Socket>(h).is_some() {
                set.remove(h);
            }
        }
        if set.try_get::<udp::Socket>(self.udp).is_some() {
            set.remove(self.udp);
        }
    }
    /// Combine with Interface::poll_at and any application deadline.
    pub fn poll_at(&self, now: Instant, resolver: &Resolver) -> Option<Instant> {
        resolver
            .poll_at(now)
            .into_iter()
            .chain(self.closing.iter().map(|(_, t)| *t))
            .min()
    }
    /// Drive before polling the interface and after it receives input.
    /// The caller supplies random transaction IDs and ephemeral port offsets.
    pub fn drive(
        &mut self,
        now: Instant,
        resolver: &mut Resolver,
        iface: &mut Interface,
        set: &mut SocketSet<'_>,
        mut random: impl FnMut() -> u16,
    ) -> Result<()> {
        self.closing.retain(|&(h, until)| {
            let Some(s) = set.try_get::<tcp::Socket>(h) else {
                return false;
            };
            if !s.is_active() || now >= until {
                set.remove(h);
                false
            } else {
                true
            }
        });
        let udp = set
            .try_get_mut::<udp::Socket>(self.udp)
            .ok_or(Error::Transport)?;
        while let Ok((body, meta)) = udp.recv() {
            resolver.receive(now, meta.endpoint, Transport::Udp, &body);
        }
        resolver.advance(now);
        self.streams.retain_mut(|stream| {
            let key = stream.key;
            let id = stream.id;
            let server = stream.server;
            let Some(s) = set.try_get_mut::<tcp::Socket>(stream.socket) else {
                resolver.failed(key, id);
                return false;
            };
            if resolver.ids.get(&id) == Some(&key) {
                match stream.advance(s) {
                    Ok(None) => return true,
                    Ok(Some(m))
                        if m[..2] == id.to_be_bytes()
                            && resolver.receive(now, server, Transport::Tcp, m) => {}
                    _ => {
                        resolver.failed(key, id);
                    }
                }
            }
            if s.may_send() {
                s.close_final();
                if self.closing.len() >= resolver.config.capacity {
                    set.remove(self.closing.swap_remove(0).0);
                }
                self.closing
                    .push((stream.socket, now + Duration::from_secs(5)));
            } else {
                set.remove(stream.socket);
            }
            false
        });
        // A failed attempt must not monopolize a drive turn.
        let budget = resolver.jobs.len();
        for _ in 0..budget {
            if !resolver
                .jobs
                .values()
                .any(|j| matches!(j.phase, Phase::Ready))
            {
                break;
            }
            let mut failed = None;
            let sent = resolver.dispatch(now, random(), |tx| {
                let id = u16::from_be_bytes([tx.body[0], tx.body[1]]);
                if iface.context().source_for(tx.server.ip()).is_some() {
                    match tx.transport {
                        Transport::Udp => match set
                            .get_mut::<udp::Socket>(self.udp)
                            .send_slice(tx.body, tx.server)
                        {
                            Ok(()) => return true,
                            Err(udp::SendError::BufferFull) => return false,
                            _ => {}
                        },
                        Transport::Tcp => {
                            if !set.has_room() && !self.closing.is_empty() {
                                set.remove(self.closing.swap_remove(0).0);
                            }
                            if set.has_room() {
                                let mut tcp = tcp::Socket::new(16384, 1024);
                                if let Some(p) = port(set, true, random())
                                    && tcp.connect(iface.context(), tx.server, p).is_ok()
                                {
                                    self.streams.push(Stream {
                                        key: tx.token,
                                        id,
                                        server: tx.server,
                                        socket: set.add(tcp),
                                        output: wire::frame(tx.body).unwrap(),
                                        written: 0,
                                        input: vec![],
                                    });
                                    return true;
                                }
                            }
                        }
                    }
                }
                failed = Some((tx.token, id));
                true
            });
            if let Some((key, id)) = failed {
                resolver.failed(key, id);
            }
            if !sent {
                break;
            }
        }
        Ok(())
    }
}
