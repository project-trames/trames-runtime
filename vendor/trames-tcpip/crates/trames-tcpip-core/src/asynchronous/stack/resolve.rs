use super::*;
use dns::{Connect, ConnectError, Resolver, Sockets, Timing};

fn failed(e: dns::Error) -> StackError {
    StackError::Resolve(ConnectError::Dns(e))
}

// The resolver cache lives on the stack. Queries, race candidates and the
// transport belong to this future, including when it is dropped mid-wait.
struct Lookup<'a> {
    resolver: &'a mut Resolver,
    sockets: &'a mut SocketSet<'static>,
    transport: Option<Sockets>,
    race: Connect,
}
impl Drop for Lookup<'_> {
    fn drop(&mut self) {
        self.race.cancel(self.resolver, self.sockets);
        if let Some(transport) = self.transport.take() {
            transport.close(self.sockets);
        }
    }
}

impl<D: AsyncDevice> Stack<D> {
    /// Race IPv6 and IPv4 via the configured DNS servers. The operation
    /// shares a single deadline and uses the stack's TCP budgets. Allow
    /// room for the resolver's UDP slot and parallel TCP attempts.
    pub async fn connect_host(&mut self, host: &str, port: u16) -> Open<TcpStream<'_, D>> {
        if port == 0 {
            return Err(StackError::InvalidPort);
        }
        let name = host
            .parse()
            .map_err(|_| failed(dns::Error::InvalidQuestion))?;
        self.prepare()?;
        let timeout = self.timeout.unwrap_or(Timing::default().timeout);
        let now = self.device.now();
        let random = self.random;
        let resolver = self
            .resolver
            .as_mut()
            .ok_or_else(|| failed(dns::Error::NoServers))?;
        let mut race = Connect::start(
            resolver,
            now,
            name,
            port,
            Timing {
                timeout: timeout.max(Duration::from_micros(1)),
                ..Timing::default()
            },
        )
        .map_err(failed)?;
        race.buffers = self.buffers;
        let h = {
            let mut lookup = Lookup {
                resolver,
                sockets: &mut self.sockets,
                transport: None,
                race,
            };
            let transport = lookup
                .transport
                .insert(Sockets::open(lookup.sockets, random()).map_err(failed)?);
            let race = &mut lookup.race;
            let resolver = &mut *lookup.resolver;
            let mut driver = Driver::new(&mut self.iface, lookup.sockets, &mut self.device);
            driver
                .drive(Some(now + timeout), |now, _, iface, sockets| {
                    if let Err(e) = transport.drive(now, resolver, iface, sockets, random) {
                        return (Poll::Ready(Err(failed(e))), None);
                    }
                    if let Some(result) = race.poll(now, resolver, iface, sockets, random()) {
                        return (Poll::Ready(result.map_err(StackError::Resolve)), None);
                    }
                    let next = transport
                        .poll_at(now, resolver)
                        .into_iter()
                        .chain(race.poll_at(now, resolver))
                        .min();
                    (Poll::Pending, next)
                })
                .await?
        };
        Ok(TcpStream {
            slot: Slot {
                stack: self,
                h,
                connected: true,
            },
        })
    }
}
