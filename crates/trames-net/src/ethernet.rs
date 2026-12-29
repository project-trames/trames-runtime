// SPDX-License-Identifier: GPL-3.0-or-later
//! Internal Ethernet frames and object-owned switching state; never a host NIC.
use crate::virtualnet::packet::reassembly::{Fragment, Reassembly};
use crate::{NetError, Result};
use alloc::{collections::BTreeMap, sync::Arc};
use core::{sync::atomic::AtomicU64, sync::atomic::Ordering::Relaxed};
use trames_shared::prelude::*;
use trames_shared::time::Instant;
use trames_shared::{collections::CatalogMap, state::Catalog};
/// Linux ingress packet classes used by both AF_PACKET and Netfilter.
#[derive(Clone, Copy, Default)]
#[repr(u8)]
pub(crate) enum PacketType {
    #[default]
    Host = 0,
    Broadcast = 1,
    Multicast = 2,
    OtherHost = 3,
}

pub(crate) type Mac = [u8; 6];
pub(crate) fn header(source: Mac, destination: Mac, protocol: u16) -> [u8; 14] {
    let mut bytes = [0; 14];
    bytes[..6].copy_from_slice(&destination);
    bytes[6..12].copy_from_slice(&source);
    bytes[12..].copy_from_slice(&protocol.to_be_bytes());
    bytes
}
#[derive(Clone, Debug)]
pub struct Frame(pub Arc<[u8]>, pub u32);
impl Frame {
    pub fn with_mark(mut self, mark: u32) -> Self {
        self.1 = mark;
        self
    }
    pub fn new(bytes: &[u8]) -> Result<Self> {
        Self::from_link(bytes, false)
    }
    pub fn from_link(bytes: &[u8], loopback: bool) -> Result<Self> {
        Self::check_link(bytes, loopback)?;
        Ok(Self(Arc::from(bytes), 0))
    }
    pub fn from_tap(bytes: &[u8]) -> Result<Self> {
        Self::from_link(bytes, true)
    }
    pub(crate) fn check_link(bytes: &[u8], loopback: bool) -> Result<()> {
        if !(14..=65575 + 22).contains(&bytes.len())
            || bytes.len() < 18 && bytes[12..14] == [0x81, 0]
            || !loopback && (bytes[6] & 1 != 0 || bytes[6..12] == [0; 6])
        {
            return Err(NetError(22));
        }
        Ok(())
    }
    pub fn build(source: Mac, destination: Mac, protocol: u16, payload: &[u8]) -> Self {
        // Keep the single allocation and copy the payload as a slice. A
        // chained iterator can turn a whole GSO batch into a byte loop.
        let mut bytes = Arc::<[u8]>::new_uninit_slice(14 + payload.len());
        let data = Arc::get_mut(&mut bytes).unwrap();
        data[..14].write_copy_of_slice(&header(source, destination, protocol));
        data[14..].write_copy_of_slice(payload);
        // SAFETY: the disjoint writes above cover the entire fresh
        // allocation before the first shared reference can escape.
        Self(unsafe { bytes.assume_init() }, 0)
    }
    pub fn source(&self) -> Mac {
        self.0[6..12].try_into().unwrap()
    }
    pub fn destination(&self) -> Mac {
        self.0[..6].try_into().unwrap()
    }
    pub fn outer_protocol(&self) -> u16 {
        u16::from_be_bytes([self.0[12], self.0[13]])
    }
    pub fn protocol(&self) -> u16 {
        if self.vlan().is_some() {
            u16::from_be_bytes([self.0[16], self.0[17]])
        } else {
            self.outer_protocol()
        }
    }
    pub fn vlan(&self) -> Option<u16> {
        (self.outer_protocol() == 0x8100)
            .then(|| u16::from_be_bytes([self.0[14], self.0[15]]) & 4095)
    }
    pub fn payload(&self) -> &[u8] {
        &self.0[if self.vlan().is_some() { 18 } else { 14 }..]
    }
    pub(crate) fn ingress_type(&self, local: bool) -> PacketType {
        if self.destination() == [255; 6] {
            PacketType::Broadcast
        } else if self.multicast() {
            PacketType::Multicast
        } else if local {
            PacketType::Host
        } else {
            PacketType::OtherHost
        }
    }
    pub fn multicast(&self) -> bool {
        self.0[0] & 1 != 0
    }
    pub fn reserved(&self) -> bool {
        self.0[..5] == [1, 0x80, 0xc2, 0, 0] && self.0[5] < 16
    }
    pub fn tagged(&self, vlan: Option<u16>) -> Self {
        if self.vlan() == vlan {
            return self.clone();
        }
        let mut v = Vec::with_capacity(self.payload().len() + 18);
        v.extend_from_slice(&self.0[..12]);
        if let Some(vid) = vlan {
            v.extend_from_slice(&0x8100u16.to_be_bytes());
            let pcp = self
                .vlan()
                .map_or(0, |_| u16::from_be_bytes([self.0[14], self.0[15]]) & 0xf000);
            v.extend_from_slice(&(pcp | vid).to_be_bytes());
        }
        v.extend_from_slice(&self.protocol().to_be_bytes());
        v.extend_from_slice(self.payload());
        Self(v.into(), self.1)
    }
    pub fn with_payload(&self, payload: &[u8]) -> Self {
        let n = self.0.len() - self.payload().len();
        let mut v = self.0[..n].to_vec();
        v.extend_from_slice(payload);
        Self(v.into(), self.1)
    }
}
#[derive(Clone)]
pub(crate) struct PortConfig {
    pub state: u8,
    pub hairpin: bool,
    pub learning: bool,
    pub flood: bool,
    pub multicast_flood: bool,
    pub broadcast_flood: bool,
    pub vlans: BTreeMap<u16, u16>,
}
impl Default for PortConfig {
    fn default() -> Self {
        Self {
            state: 3,
            hairpin: false,
            learning: true,
            flood: true,
            multicast_flood: true,
            broadcast_flood: true,
            vlans: BTreeMap::from([(1, 6)]),
        }
    }
}
impl PortConfig {
    pub fn pvid(&self) -> Option<u16> {
        self.vlans
            .iter()
            .find_map(|(v, f)| (f & 2 != 0).then_some(*v))
    }
    pub fn ingress(&self, f: &Frame) -> Option<u16> {
        let vid = f.vlan().filter(|v| *v != 0).or_else(|| self.pvid())?;
        self.vlans.contains_key(&vid).then_some(vid)
    }
    pub fn egress(&self, f: &Frame, vid: u16) -> Option<Frame> {
        let flags = self.vlans.get(&vid)?;
        Some(f.tagged(if flags & 4 != 0 { None } else { Some(vid) }))
    }
    pub fn vlan(&mut self, vid: u16, flags: u16, add: bool) -> Result<()> {
        if !(1..4095).contains(&vid) || flags & !6 != 0 {
            return Err(NetError(22));
        }
        if add {
            if flags & 2 != 0 {
                for f in self.vlans.values_mut() {
                    *f &= !2;
                }
            }
            self.vlans.insert(vid, flags);
        } else if self.vlans.remove(&vid).is_none() {
            return Err(NetError(2));
        }
        Ok(())
    }
}
#[derive(Clone)]
pub(crate) struct BridgeConfig {
    pub vlan_filtering: bool,
    pub ageing: u32,
}
impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            vlan_filtering: false,
            ageing: 30000,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FdbEntry {
    pub mac: Mac,
    pub vlan: u16,
    pub port: u32,
    pub permanent: bool,
    pub local: bool,
}
struct Learned {
    entry: FdbEntry,
    seen: AtomicU64,
}
#[derive(Default, Clone)]
struct Forwarding {
    entries: CatalogMap<(u16, Mac), Arc<Learned>>,
    swept: u64,
}
impl Forwarding {
    fn retain(&mut self, keep: impl Fn(&Learned) -> bool) {
        let remove: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(&key, e)| (!keep(e)).then_some(key))
            .collect();
        for key in remove {
            self.entries.remove(&key);
        }
    }
}
impl Learned {
    fn live(&self, now: u64, ageing: u32) -> bool {
        self.entry.permanent
            || ageing == 0
            || now.saturating_sub(self.seen.load(Relaxed)) < u64::from(ageing)
    }
}
pub(crate) struct Switch {
    started: Instant,
    table: Catalog<Forwarding>,
}
impl Default for Switch {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            table: Default::default(),
        }
    }
}
#[derive(Default)]
pub(crate) struct BridgeFragments {
    settings: Arc<crate::IpSettings>,
    active: core::sync::atomic::AtomicBool,
    fragments: Catalog<Reassembly>,
}
impl BridgeFragments {
    pub fn new(settings: Arc<crate::IpSettings>) -> Self {
        Self {
            settings,
            active: Default::default(),
            fragments: Default::default(),
        }
    }
    fn edit<R>(&self, run: impl Fn(&mut Reassembly) -> R) -> R {
        self.fragments
            .edit_and_publish(run, |r| self.active.store(r.active(), Relaxed))
    }
    pub fn deadline(&self) -> Option<Instant> {
        if !self.active.load(Relaxed) {
            return None;
        }
        self.fragments.inspect(Reassembly::deadline)
    }
    pub fn expire(&self, now: Instant) {
        if self.deadline().is_some_and(|at| at <= now) {
            self.edit(|r| r.expire(now));
        }
    }
    pub fn forget(&self, port: u32) {
        if self.active.load(Relaxed) {
            self.edit(|r| r.forget(port));
        }
    }
    // br_netfilter alone needs IP defragmentation. Ordinary L2 traffic never
    // enters this table. Flow keys include the original ingress port.
    pub fn defragment(&self, input: u32, frame: Frame) -> Option<(Frame, bool)> {
        let p = frame.payload();
        let fragmented = match p.first().map(|v| v >> 4) {
            Some(4) if p.len() >= 20 => u16::from_be_bytes([p[6], p[7]]) & 0x3fff != 0,
            Some(6) if p.len() >= 40 => matches!(p[6], 0 | 43 | 44 | 60),
            _ => false,
        };
        if !fragmented {
            return Some((frame, false));
        }
        let Some(fragment) = Fragment::parse(p, input, frame.1).ok()? else {
            return Some((frame, false));
        };
        let now = Instant::now();
        let timeout = self.settings.get(crate::IpSysctl::Ipv6FragmentTime) as u64;
        let (p, mark) = self
            .edit(|r| r.push(&fragment, now, timeout))
            .ok()??
            .finish();
        Some((frame.with_payload(&p).with_mark(mark), true))
    }
}
impl Switch {
    fn ticks(&self) -> u64 {
        self.started.elapsed().as_millis().min(u64::MAX as u128) as u64 / 10
    }
    pub fn lookup(&self, vlan: u16, mac: Mac, ageing: u32) -> Option<u32> {
        self.lookup_entry(vlan, mac, ageing).map(|e| e.port)
    }
    pub fn lookup_entry(&self, vlan: u16, mac: Mac, ageing: u32) -> Option<FdbEntry> {
        let now = self.ticks();
        self.table.inspect(|t| {
            t.entries
                .get(&(vlan, mac))
                .filter(|e| e.live(now, ageing))
                .map(|e| e.entry)
        })
    }
    pub fn learn(&self, vlan: u16, mac: Mac, port: u32, ageing: u32) {
        if mac[0] & 1 != 0 || mac == [0; 6] {
            return;
        }
        let key = (vlan, mac);
        let now = self.ticks();
        if let Some(e) = self.table.inspect(|t| t.entries.get(&key).cloned()) {
            if e.entry.permanent {
                return;
            }
            if e.entry.port == port && e.live(now, ageing) {
                e.seen.fetch_max(now, Relaxed);
                return;
            }
        }
        let entry = FdbEntry {
            mac,
            vlan,
            port,
            permanent: false,
            local: false,
        };
        let learned = Arc::new(Learned {
            entry,
            seen: AtomicU64::new(now),
        });
        self.table.edit(|t| {
            // An administrator can install a static entry between the
            // optimistic observation and publication of this address move.
            if t.entries.get(&key).is_some_and(|e| e.entry.permanent) {
                return;
            }
            // Lookups enforce the exact age. Amortize storage reclamation
            // across a burst of newly learned addresses.
            if ageing != 0 && now.saturating_sub(t.swept) >= u64::from(ageing.min(100)) {
                t.retain(|e| e.live(now, ageing));
                t.swept = now;
            }
            t.entries.insert(key, learned.clone());
        });
    }
    pub fn entries(&self, ageing: u32) -> Vec<FdbEntry> {
        let now = self.ticks();
        self.table.inspect(|t| {
            t.entries
                .iter()
                .filter(|(_, e)| e.live(now, ageing))
                .map(|(_, e)| e.entry)
                .collect()
        })
    }
    pub fn modify(&self, e: FdbEntry, add: bool, flags: u16) -> Result<FdbEntry> {
        if e.mac[0] & 1 != 0 || e.mac == [0; 6] || e.vlan >= 4095 {
            return Err(NetError(22));
        }
        let key = (e.vlan, e.mac);
        let now = self.ticks();
        self.table.edit(|t| {
            if !add {
                return t.entries.remove(&key).map(|v| v.entry).ok_or(NetError(2));
            }
            let exists = t.entries.contains_key(&key);
            if exists && flags & 0x200 != 0 {
                return Err(NetError(17));
            }
            if !exists && flags & 0x400 == 0 {
                return Err(NetError(2));
            }
            t.entries.insert(
                key,
                Arc::new(Learned {
                    entry: e,
                    seen: AtomicU64::new(now),
                }),
            );
            Ok(e)
        })
    }
    pub fn forget(&self, port: u32) {
        self.table.edit(|t| t.retain(|e| e.entry.port != port));
    }
}
// Most link steps have exactly one successor. Preserve fanout and fragment
// ordering by spilling only the exceptional multi-frame cases.
pub(crate) type Actions = smallvec::SmallVec<[Action; 1]>;
#[derive(Clone)]
pub(crate) enum Action {
    Send(u64, u32, Frame),
    Receive(u64, u32, Frame),
    Local(u64, u32, Frame),
    NeighborFailed(u64, Vec<u8>),
    External(u64, u32, Frame),
}
mod neighbor;
pub(crate) use neighbor::{Event as NeighborEvent, NeighborCache};

#[test]
fn shared_frame_initializes_the_entire_header_and_payload() {
    let src = [2, 12, 13, 14, 15, 16];
    let dst = [2, 32, 33, 34, 35, 36];
    for len in [0, 1, 92, 1500, 16360, 65512] {
        let data: Vec<_> = (0..len).map(|n| (n % 251) as u8).collect();
        let frame = Frame::build(src, dst, 0x86dd, &data);
        assert_eq!(frame.0.len(), len + 14);
        assert_eq!(frame.source(), src);
        assert_eq!(frame.destination(), dst);
        assert_eq!(frame.outer_protocol(), 0x86dd);
        assert_eq!(frame.payload(), data);
        assert_eq!(frame.1, 0);
    }
}
