use std::collections::VecDeque;
use trames_tcpip_core::{
    device::{Device, PacketMeta},
    iface::{Interface, IpCidr, SocketSet},
    time::Instant,
};

type Frame = (Vec<u8>, PacketMeta);

#[derive(Default)]
struct Link {
    rx: VecDeque<Frame>,
    tx: VecDeque<Frame>,
}
impl Device for Link {
    fn mtu(&self) -> usize {
        1500
    }
    fn receive(&mut self) -> Option<Frame> {
        self.rx.pop_front()
    }
    fn transmit(&mut self, p: Vec<u8>, m: PacketMeta) -> Result<(), Vec<u8>> {
        self.tx.push_back((p, m));
        Ok(())
    }
}

pub struct Side {
    pub iface: Interface,
    pub set: SocketSet<'static>,
    link: Link,
}
impl Side {
    pub fn new(id: u8) -> Self {
        let mut iface = Interface::new(Default::default(), Instant::ZERO);
        iface.update_ip_addrs(|a| {
            a.push(IpCidr::new(format!("192.0.2.{id}").parse().unwrap(), 24));
            a.push(IpCidr::new(format!("fd00::{id}").parse().unwrap(), 64));
            a.push(IpCidr::new(format!("fe80::{id}").parse().unwrap(), 64));
        });
        Self {
            iface,
            set: SocketSet::new(vec![]),
            link: Link::default(),
        }
    }
    pub fn step(&mut self, now: Instant, other: &mut Self, drop_v6: bool) {
        self.iface.poll(now, &mut self.link, &mut self.set);
        other.link.rx.extend(
            self.link
                .tx
                .drain(..)
                .filter(|(p, _)| !drop_v6 || p[0] >> 4 != 6),
        );
    }
}
