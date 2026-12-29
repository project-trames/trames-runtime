#![cfg(feature = "routing")]

use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
};
use trames_tcpip_core::{
    device::{Device, Packet, PacketMeta},
    iface::{Config, Interface, IpCidr, SocketSet},
    routing::{Action, Driver, Error, Forwarding, Link, MAIN, Query, Route, Router, Rule},
    socket::{tcp, udp},
    storage::PacketQueue,
    time::Instant,
    wire::{
        icmp,
        ip::{self, IpHeader, IpPacket},
        transport,
    },
};
#[cfg(feature = "ethernet")]
#[path = "routing/ethernet.rs"]
mod ethernet;
#[path = "routing/forward.rs"]
mod forward;
#[path = "routing/local.rs"]
mod local;
#[path = "routing/paths.rs"]
mod paths;

const NOW: Instant = Instant::ZERO;
fn ms(t: u64) -> Instant {
    Instant::from_millis(t)
}
fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}
fn cidr(s: &str) -> IpCidr {
    let (host, mask) = s.split_once('/').unwrap();
    IpCidr::new(ip(host), mask.parse().unwrap())
}

struct Nic {
    mtu: usize,
    mtu6: usize,
    rx: VecDeque<Packet>,
    tx: VecDeque<(Vec<u8>, PacketMeta, IpAddr)>,
    credit: usize,
}
impl Nic {
    fn new(mtu: usize) -> Self {
        Self {
            mtu,
            mtu6: mtu,
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            credit: usize::MAX,
        }
    }
}
impl Device for Nic {
    fn mtu(&self) -> usize {
        self.mtu
    }
    fn ipv6_mtu(&self) -> usize {
        self.mtu6
    }
    fn receive(&mut self) -> Option<Packet> {
        self.rx.pop_front()
    }
    fn transmit(&mut self, _: Vec<u8>, _: PacketMeta) -> Result<(), Vec<u8>> {
        panic!("routed writes require the selected next hop")
    }
}
impl Driver for Nic {
    fn transmit_via(
        &mut self,
        bytes: Vec<u8>,
        meta: PacketMeta,
        next: IpAddr,
    ) -> Result<(), Vec<u8>> {
        if self.credit == 0 {
            return Err(bytes);
        }
        self.credit -= 1;
        self.tx.push_back((bytes, meta, next));
        Ok(())
    }
    fn flush_link(&mut self) {
        self.rx.clear();
        self.tx.clear();
    }
}
type Net = Router<'static, Nic>;
fn link(index: u32) -> Link<'static, Nic> {
    let mut iface = Interface::new(
        Config {
            random_seed: index.into(),
            ..Default::default()
        },
        NOW,
    );
    iface.update_ip_addrs(|v| {
        v.extend([
            cidr(&format!("10.{index}.0.1/24")),
            cidr(&format!("fd00:{index}::1/64")),
            cidr("fe80::1/64"),
        ])
    });
    Link::new(Nic::new(1500), iface, SocketSet::new(vec![]))
}
fn router() -> Net {
    let mut r = Router::new();
    for i in [2, 1] {
        r.attach(i, link(i)).unwrap();
    }
    r
}
fn nic(r: &mut Net, index: u32) -> &mut Nic {
    &mut r.link_mut(index).unwrap().device
}
fn udp(port: u16) -> udp::Socket {
    let mut s = udp::Socket::new(PacketQueue::new(16, 100_000), PacketQueue::new(16, 100_000));
    s.bind(port).unwrap();
    s
}
fn packet(src: &str, dst: &str, data: &[u8], hops: u8, df: bool) -> Vec<u8> {
    let src = ip(src);
    let dst = ip(dst);
    let mut h = IpHeader::new(src, dst, ip::UDP);
    h.hop_limit = hops;
    h.dont_fragment = df;
    h.id = 0x1234;
    h.traffic_class = 0x2b;
    h.flow_label = 0xecd;
    let mut bytes = vec![0; h.size() + 8 + data.len()];
    h.emit(&mut bytes, 8 + data.len()).unwrap();
    transport::Udp {
        src_port: 1000,
        dst_port: 2000,
        payload: data,
    }
    .emit(src, dst, &mut bytes[h.size()..])
    .unwrap();
    bytes
}
fn inject(r: &mut Net, index: u32, bytes: Vec<u8>) {
    nic(r, index).rx.push_back((
        bytes,
        PacketMeta {
            ingress_index: 99,
            mark: 0xe7,
            ..Default::default()
        },
    ));
}
fn endpoints() -> [(&'static str, &'static str); 2] {
    [("10.1.0.2", "10.2.0.2"), ("fd00:1::2", "fd00:2::2")]
}
