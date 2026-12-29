use super::{Device, Entry, FqCodel, Instant, Packet, PacketMeta};
use alloc::vec::Vec;

/// A transient device view for one interface poll. RX and route lookup
/// delegate to the real device. TX enters the scheduler at the supplied
/// timestamp. It requests ordinary MTU packets so that a change in the
/// downstream offload grant cannot strand an aggregate in the queue.
pub struct Egress<'a, D> {
    queue: &'a mut FqCodel,
    link: &'a mut D,
    now: Instant,
}

/// Outcome of a bounded device turn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Drain {
    /// Records accepted by the device.
    pub sent: usize,
    /// Wait for downstream capacity before trying the retained head again.
    pub blocked: bool,
}

impl FqCodel {
    /// Borrow this view for `Interface::poll`. After polling, call
    /// [Self::drain] when the underlying device is writable.
    pub fn egress<'a, D: Device>(&'a mut self, now: Instant, link: &'a mut D) -> Egress<'a, D> {
        Egress {
            queue: self,
            link,
            now,
        }
    }

    /// Offer up to `budget` records. On a short write the first refused
    /// packet retains its metadata and reserved position. It counts against
    /// both limits. A later retry cannot mark it twice or double-charge it.
    /// For manually enqueued aggregates the caller owns the offload grant.
    pub fn drain(&mut self, now: Instant, link: &mut impl Device, budget: usize) -> Drain {
        let mut outcome = Drain::default();
        while outcome.sent < budget {
            let Some(Entry {
                item: (data, meta),
                at,
                bytes,
                packets,
            }) = self.select(now)
            else {
                break;
            };
            if let Err(data) = link.transmit(data, meta) {
                self.retry = Some(Entry {
                    item: (data, meta),
                    at,
                    bytes,
                    packets,
                });
                outcome.blocked = true;
                break;
            }
            self.complete(bytes, packets);
            outcome.sent += 1;
        }
        outcome
    }
}

impl<D: Device> Device for Egress<'_, D> {
    fn mtu(&self) -> usize {
        self.link.mtu()
    }
    fn ipv6_mtu(&self) -> usize {
        self.link.ipv6_mtu()
    }
    #[cfg(feature = "routing")]
    fn local_route(
        &self,
        cx: &crate::iface::Context,
        source: Option<core::net::IpAddr>,
        destination: core::net::IpAddr,
        mark: u32,
    ) -> Option<crate::routing::Path> {
        self.link.local_route(cx, source, destination, mark)
    }
    fn receive(&mut self) -> Option<Packet> {
        self.link.receive()
    }
    fn transmit(&mut self, bytes: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>> {
        if meta.tcp_segment_size != 0 || meta.udp_segment_size != 0 {
            return Err(bytes);
        }
        // Congestion is an intentional queue drop after ownership has
        // transferred. A caller retry would immediately undo that decision.
        self.queue.enqueue(self.now, (bytes, meta));
        Ok(())
    }
}
