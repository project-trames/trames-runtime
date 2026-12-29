use super::{Device, Packet, PacketMeta, coalesce};
use alloc::{collections::VecDeque, vec::Vec};
use core::net::SocketAddr;

/// A bounded pair of queues for vector I/O. Move packets in with
/// [Self::receive_batch], poll the interface, then pass [Self::pending]
/// to a scatter/gather backend and call [Self::complete] for its accepted
/// prefix. A short write never loses a packet or reorders the suffix.
pub struct Batch {
    mtu: usize,
    capacity: usize,
    pub(crate) offload: usize,
    pub(crate) rx: VecDeque<Packet>,
    tx: VecDeque<Packet>,
}
impl Batch {
    #[cfg(feature = "routing")]
    pub(crate) fn clear_link(&mut self) {
        self.rx.clear();
        self.tx.clear();
    }
    /// Capacity is measured in packets independently for each direction.
    pub fn new(mtu: usize, capacity: usize) -> Self {
        Self {
            mtu,
            capacity,
            offload: 0,
            rx: VecDeque::new(),
            tx: VecDeque::new(),
        }
    }
    /// Advertise a private device's maximum aggregate size. The caller
    /// owns segmentation of any packets already accepted into this queue.
    pub fn set_offload(&mut self, maximum: usize) {
        self.offload = maximum.min(65535);
    }
    pub fn receive_capacity(&self) -> usize {
        self.capacity - self.rx.len()
    }
    pub(crate) fn transmit_capacity(&self) -> usize {
        self.capacity - self.tx.len()
    }
    /// Takes a prefix without touching the unaccepted suffix.
    pub fn receive_batch(&mut self, input: &mut VecDeque<Packet>) -> usize {
        let n = input.len().min(self.receive_capacity());
        if self.rx.is_empty() && n == input.len() {
            core::mem::swap(input, &mut self.rx);
        } else {
            self.rx.extend(input.drain(..n));
        }
        n
    }
    /// Coalesce consecutive ingress packets before polling.
    pub fn gro(&mut self) -> usize {
        coalesce(&mut self.rx)
    }
    /// Borrow both contiguous parts of the transmit ring in wire order.
    pub fn pending(&self) -> (&[Packet], &[Packet]) {
        self.tx.as_slices()
    }
    /// Remove exactly the prefix acknowledged by the backend.
    pub fn complete(&mut self, sent: usize) -> crate::wire::Result<()> {
        if sent > self.tx.len() {
            return Err(crate::wire::Error::Invalid);
        }
        self.tx.drain(..sent);
        Ok(())
    }
    /// Move queued output into another device without copying packet data.
    pub fn transmit_batch(&mut self, output: &mut VecDeque<Packet>) -> usize {
        let n = self.tx.len();
        if output.is_empty() {
            core::mem::swap(output, &mut self.tx);
        } else {
            output.append(&mut self.tx);
        }
        n
    }
}
impl Device for Batch {
    fn mtu(&self) -> usize {
        self.mtu
    }
    fn tcp_gso_max_size(&self, _: SocketAddr, _: SocketAddr) -> usize {
        self.offload
    }
    fn udp_gso_max_size(&self, _: SocketAddr, _: SocketAddr) -> usize {
        self.offload
    }
    fn receive(&mut self) -> Option<Packet> {
        self.rx.pop_front()
    }
    fn transmit(&mut self, bytes: Vec<u8>, meta: PacketMeta) -> Result<(), Vec<u8>> {
        if self.tx.len() == self.capacity {
            return Err(bytes);
        }
        self.tx.push_back((bytes, meta));
        Ok(())
    }
}
