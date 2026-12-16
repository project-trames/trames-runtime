// SPDX-License-Identifier: GPL-3.0-or-later
//! AF_UNIX channel state. The owner provides exclusive access, a local
//! clock and optional sender accounting. Release retired charges and
//! disconnected queues after leaving the channel critical section.
mod budget;
use crate::{NetError, Result};
use alloc::{collections::VecDeque, vec::Vec};
pub use budget::{DatagramBudget, DatagramCharge, DatagramSource, SenderWake};

// Keep the queued record aligned for AArch64 vector loads/stores. Sender
// metadata replaces the old per-packet source Vec rather than enlarging it.
#[repr(align(16))]
pub struct Packet<R, C> {
    data: Vec<u8>,
    rights: Option<R>,
    credentials: Option<[u32; 3]>,
    timestamp: Option<[u64; 2]>,
    source: Option<C>,
}

pub struct Options {
    send_limit: usize,
    receive_limit: usize,
    passcred: bool,
    timestamp: u32,
    low_water: usize,
}
pub struct Channel<R, C> {
    kind: u32,
    datagram_backlog: u32,
    // Consumed prefix of the first stream record only. Never changes packet charges.
    head: [usize; 2],
    queues: [VecDeque<Packet<R, C>>; 2],
    used: [usize; 2],
    alive: [bool; 2],
    read_closed: [bool; 2],
    write_closed: [bool; 2],
    error: [u32; 2],
    epochs: [[u64; 2]; 2],
    passcred: [bool; 2],
    timestamp: [u32; 2],
    send_limit: [usize; 2],
    receive_limit: [usize; 2],
    receive_low_water: [usize; 2],
}
pub struct Received<R> {
    pub data: Vec<u8>,
    pub length: usize,
    pub truncated: bool,
    pub has_sender: bool,
    pub rights: Option<R>,
    pub credentials: Option<[u32; 3]>,
    pub timestamp: Option<[u64; 2]>,
    pub source: Vec<u8>,
    pub options: [u32; 2],
}

const SUN_PATH: usize = 108;
/// Abstract names include all bytes and their exact length. Pathname
/// lookup uses the filesystem's inode identity after resolving aliases.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub enum UnixKey {
    Inode(u64),
    Abstract {
        kind: u32,
        len: u8,
        path: [u8; SUN_PATH],
    },
}
impl UnixKey {
    pub fn abstract_name(kind: u32, name: &[u8]) -> Result<Self> {
        if !name.starts_with(&[1, 0, 0]) || name.len() > SUN_PATH + 2 {
            return Err(NetError(22));
        }
        let mut path = [0; SUN_PATH];
        let len = name.len() - 2;
        path[..len].copy_from_slice(&name[2..]);
        Ok(Self::Abstract {
            kind,
            len: len as u8,
            path,
        })
    }
}

#[derive(Default)]
pub struct Autobind(core::sync::atomic::AtomicU32);
impl Autobind {
    /// A complete pass over the Linux five-hex-digit namespace. Competing
    /// callers can move the starting cursor but cannot skip a candidate.
    pub fn claim<T>(
        &self,
        kind: u32,
        mut reserve: impl FnMut(UnixKey) -> Option<T>,
    ) -> Result<(Vec<u8>, T)> {
        let first = self.0.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let mut name = [1, 0, 0, 0, 0, 0, 0, 0];
        for offset in 0..(1 << 20) {
            let mut value = first.wrapping_add(offset);
            for byte in name[3..].iter_mut().rev() {
                *byte = b"0123456789abcdef"[(value & 15) as usize];
                value >>= 4;
            }
            if let Some(binding) = reserve(UnixKey::abstract_name(kind, &name)?) {
                return Ok((name.to_vec(), binding));
            }
        }
        Err(NetError(28))
    }
}

/// Normalize Linux sockaddr_un. Abstract names retain every byte, including
/// embedded and trailing zeros. Pathnames retain just one terminating NUL.
pub fn address(bytes: &[u8]) -> Result<(Vec<u8>, bool)> {
    if !(3..=SUN_PATH + 2).contains(&bytes.len()) || bytes[..2] != [1, 0] {
        return Err(NetError(22));
    }
    if bytes[2] == 0 {
        return Ok((bytes.to_vec(), true));
    }
    let end = bytes[2..]
        .iter()
        .position(|&c| c == 0)
        .map_or(bytes.len(), |i| i + 2);
    let mut name = bytes[..end].to_vec();
    name.push(0);
    Ok((name, false))
}

/// Same Linux socket budget for all local transports. The queue only
/// allocates for bytes and records actually admitted.
pub const DEFAULT_BUFFER: usize = crate::DEFAULT_SOCKET_BUFFER as usize;
pub use crate::socket_buffer_size;
pub fn check_send_flags(flags: u32) -> Result<()> {
    if flags & !(0x40 | 0x4000 | 0x40000000) != 0 {
        return Err(NetError(95));
    }
    Ok(())
}
pub fn check_receive(kind: u32, count: usize, flags: u32, capacity: usize) -> Result<()> {
    // Linux accepts the output-only MSG_CTRUNC bit on input. Android's
    // ReceiveFileDescriptorVector passes it on every Zygote receive.
    if flags & !(2 | 8 | 0x20 | 0x40 | 0x100 | 0x4000 | 0x40000000) != 0 {
        return Err(NetError(95));
    }
    if kind == 1 && flags & 0x100 != 0 && flags & 0x40 == 0 && count > capacity {
        return Err(NetError(95));
    }
    Ok(())
}
impl<R: Clone, C: AsRef<[u8]>> Channel<R, C> {
    pub fn new(kind: u32, connected: bool, capacity: usize) -> Self {
        Self {
            kind,
            datagram_backlog: 127,
            head: [0; 2],
            queues: [VecDeque::new(), VecDeque::new()],
            used: [0; 2],
            alive: [connected || kind == 2; 2],
            read_closed: [false; 2],
            write_closed: [false; 2],
            error: [0; 2],
            epochs: [[0; 2]; 2],
            passcred: [false; 2],
            timestamp: [0; 2],
            send_limit: [
                capacity,
                if kind == 2 && !connected {
                    usize::MAX
                } else {
                    capacity
                },
            ],
            receive_limit: [capacity; 2],
            receive_low_water: [1; 2],
        }
    }
    /// Snapshot the instance policy at socket creation. Existing sockets
    /// and connected pairs retain their own limits.
    pub fn set_datagram_backlog(&mut self, limit: u32) {
        self.datagram_backlog = limit
    }
    /// Linux admits one more message while the receive queue length
    /// equals the bound copied into an unconnected AF_UNIX socket.
    pub fn datagram_full(&self, side: usize) -> bool {
        self.queues[side].len() > self.datagram_backlog as usize
    }
    pub fn epochs(&self) -> [[u64; 2]; 2] {
        self.epochs
    }
    fn record_budget(&self, side: usize) -> usize {
        // Keep Linux's minimum send budget for metadata even in a
        // transport that chooses a smaller payload window.
        self.send_limit[side]
            .max(socket_buffer_size(7, 0))
            .div_ceil(core::mem::size_of::<Packet<R, C>>())
    }
    pub fn outgoing_bytes(&self, side: usize) -> usize {
        self.used[1 - side]
    }
    pub fn readable_bytes(&self, side: usize) -> usize {
        if self.kind == 2 {
            self.queues[side].front().map_or(0, |p| p.data.len())
        } else {
            self.used[side]
        }
    }
    /// Publish a netlink kernel response atomically. An overfull queue must never
    /// expose a multipart dump without its terminating datagram.
    pub fn kernel_reply(&mut self, side: usize, replies: Vec<Vec<u8>>) -> Result<()> {
        self.netlink_datagrams(side, replies, [0; 3], || None)
    }
    /// Account the per-record allocation too. Small datagrams must
    /// not allow an unbounded queue independently of SO_RCVBUF.
    pub fn netlink_datagrams(
        &mut self,
        side: usize,
        replies: Vec<Vec<u8>>,
        sender: [u32; 3],
        source: impl Fn() -> Option<C>,
    ) -> Result<()> {
        if self.kind != 2 {
            return Err(NetError(95));
        }
        let queue = &mut self.queues[side];
        let total = replies
            .iter()
            .try_fold(self.used[side], |n, v| n.checked_add(v.len()))
            .ok_or(NetError(105))?;
        let overhead =
            (queue.len() + replies.len()).saturating_mul(core::mem::size_of::<Packet<R, C>>());
        // A single datagram can always enter an empty receive queue.
        // Otherwise an oversized unicast could sleep without a reader
        // ever having a packet to dequeue.
        if !(queue.is_empty() && replies.len() == 1)
            && total.saturating_add(overhead) > self.receive_limit[side]
        {
            return Err(NetError(105));
        }
        queue.try_reserve(replies.len()).map_err(|_| NetError(12))?;
        // Linux accepts SO_TIMESTAMP here but does not stamp netlink replies.
        for data in replies {
            queue.push_back(Packet {
                data,
                rights: None,
                credentials: Some(sender),
                timestamp: None,
                source: source(),
            });
            self.epochs[side][0] = self.epochs[side][0].wrapping_add(1);
        }
        self.used[side] = total;
        Ok(())
    }
    pub fn set_passcred(&mut self, side: usize, enabled: bool) {
        self.passcred[side] = enabled;
    }
    pub fn set_timestamp(&mut self, side: usize, mode: u32) {
        self.timestamp[side] = mode;
    }
    pub fn set_low_water(&mut self, side: usize, value: u32) {
        self.receive_low_water[side] = if (value as i32) < 0 {
            i32::MAX as usize
        } else {
            value.max(1) as usize
        };
    }
    pub fn low_water(&self, side: usize) -> u32 {
        self.receive_low_water[side] as u32
    }
    pub fn buffer_size(&self, side: usize, receive: bool) -> usize {
        if receive {
            self.receive_limit[side]
        } else {
            self.send_limit[side]
        }
    }

    pub fn options(&self, side: usize) -> Options {
        Options {
            send_limit: self.send_limit[side],
            receive_limit: self.receive_limit[side],
            passcred: self.passcred[side],
            timestamp: self.timestamp[side],
            low_water: self.receive_low_water[side],
        }
    }
    pub fn inherit_options(&mut self, side: usize, options: Options) {
        self.send_limit[side] = options.send_limit;
        self.receive_limit[side] = options.receive_limit;
        self.passcred[side] = options.passcred;
        self.timestamp[side] = options.timestamp;
        self.receive_low_water[side] = options.low_water;
    }
    pub fn set_buffer(&mut self, side: usize, receive: bool, bytes: usize) {
        if receive {
            self.receive_limit[side] = bytes;
        } else {
            self.send_limit[side] = bytes;
        }
        self.epochs[side][1] = self.epochs[side][1].wrapping_add(1);
        self.epochs[1 - side][1] = self.epochs[1 - side][1].wrapping_add(1);
    }
    pub fn shutdown(&mut self, side: usize, how: u32) -> Result<()> {
        if how > 2 {
            return Err(NetError(22));
        }
        if how != 1 {
            self.read_closed[side] = true;
            if self.kind != 2 {
                self.write_closed[1 - side] = true;
            }
        }
        if how != 0 {
            self.write_closed[side] = true;
            if self.kind != 2 {
                self.read_closed[1 - side] = true;
            }
        }
        for epoch in &mut self.epochs {
            for counter in epoch {
                *counter = counter.wrapping_add(1);
            }
        }
        Ok(())
    }

    #[must_use = "retire detached messages outside the channel lock"]
    pub fn close(&mut self, side: usize, reset: bool) -> VecDeque<Packet<R, C>> {
        self.head[side] = 0;
        if self.kind != 2 && (reset || !self.queues[side].is_empty()) {
            self.error[1 - side] = 104;
        }
        self.alive[side] = false;
        self.read_closed[side] = true;
        self.write_closed[side] = true;
        if self.kind != 2 {
            // Shutdown/close publish the endpoint's own receive state.
            // Ordinary read/poll need not infer it again from the peer.
            self.read_closed[1 - side] = true;
            self.write_closed[1 - side] = true;
        }
        self.used[side] = 0;
        for counter in &mut self.epochs[1 - side] {
            *counter = counter.wrapping_add(1);
        }
        core::mem::take(&mut self.queues[side])
    }
    /// A receive batch may complete a prefix before a later socket
    /// error. Publish it to poll, SO_ERROR and the next receiver.
    pub fn set_error(&mut self, side: usize, errno: u32) {
        self.error[side] = errno;
        self.epochs[side][0] = self.epochs[side][0].wrapping_add(1);
    }
    pub fn take_error(&mut self, side: usize) -> u32 {
        core::mem::take(&mut self.error[side])
    }
    /// Admission before resolving an addressed destination. Keep size errors
    /// ahead of shutdown, which appears as EPIPE at the sending endpoint.
    pub fn check_datagram_send(&self, length: usize) -> Result<()> {
        // The local endpoint of an addressed datagram is always side zero.
        if length > self.send_limit[0].saturating_sub(32) {
            return Err(NetError(90));
        }
        self.send_check(0).map_err(|_| NetError(32))
    }
    pub fn send_check(&self, side: usize) -> Result<()> {
        if self.write_closed[side] {
            return Err(NetError(32));
        }
        if !self.alive[1 - side] {
            return Err(NetError(if self.kind == 2 { 111 } else { 32 }));
        }
        if self.read_closed[1 - side] {
            return Err(NetError(32));
        }
        Ok(())
    }

    /// Keep an owning reference outside the queue until the operation returns.
    /// The clock and reservation callbacks must not block or reenter the channel.
    #[allow(clippy::too_many_arguments)]
    pub fn send<const ADDRESSED: bool, const WHOLE: bool>(
        &mut self,
        side: usize,
        bytes: &[u8],
        rights: Option<&R>,
        identity: Option<[u32; 3]>,
        explicit: bool,
        clock: impl FnOnce() -> [u64; 2],
        charge: impl FnOnce(usize) -> Result<C>,
    ) -> Result<usize> {
        self.send_with::<ADDRESSED, WHOLE>(
            side,
            bytes.len(),
            rights,
            identity,
            explicit,
            clock,
            charge,
            |n| Ok(&bytes[..n]),
        )
    }

    /// Request only the prefix that fits. Failure to supply that prefix
    /// leaves both the queue and the sender's accounting untouched.
    #[allow(clippy::too_many_arguments)]
    pub fn send_with<'a, const ADDRESSED: bool, const WHOLE: bool>(
        &mut self,
        side: usize,
        length: usize,
        rights: Option<&R>,
        identity: Option<[u32; 3]>,
        explicit: bool,
        clock: impl FnOnce() -> [u64; 2],
        charge: impl FnOnce(usize) -> Result<C>,
        supply: impl FnOnce(usize) -> Result<&'a [u8]>,
    ) -> Result<usize> {
        self.send_check(side)?;
        if self.kind == 1 && length == 0 {
            return Ok(0);
        }
        let peer = 1 - side;
        let credentials = if explicit || self.passcred[side] || self.passcred[peer] {
            Some(identity.ok_or(NetError(95))?)
        } else {
            None
        };

        let timestamp = (self.timestamp[peer] != 0).then(clock);
        let budget = self.record_budget(side);
        let queue = &mut self.queues[peer];
        if self.kind != 1 && length > self.send_limit[side].saturating_sub(32) {
            return Err(NetError(90));
        }
        // AF_UNIX flow control uses the sender's SO_SNDBUF. SO_RCVBUF is
        // observable but does not constrain the peer's write budget.
        let room = self.send_limit[side].saturating_sub(self.used[peer]);
        // The connected sender pays for queue entries even for empty
        // datagrams. Addressed sends use a separate per-sender charge.
        let slots = if ADDRESSED {
            (self.datagram_backlog as usize).saturating_add(1)
        } else {
            budget
        };
        if (WHOLE && room < length)
            || (self.kind != 1 && (room < length || queue.len() >= slots))
            || (self.kind == 1 && room == 0 && length != 0)
        {
            return Err(NetError(11));
        }
        let count = room.min(length);
        let merge = self.kind == 1
            && rights.is_none()
            && queue.back().is_some_and(|p| {
                p.rights.is_none() && p.credentials == credentials && p.timestamp == timestamp
            });
        if !merge && queue.len() >= slots {
            return Err(NetError(11));
        }
        if !merge {
            queue.try_reserve(1).map_err(|_| NetError(12))?;
        }
        let bytes = supply(count)?;
        assert_eq!(bytes.len(), count);
        if merge && count != 0 {
            // Compact only on append, and only if the bytes already consumed
            // cover the cost of moving the live suffix. For multiple records the
            // offset belongs to a different packet and must stay untouched.
            let single = queue.len() == 1;
            let tail = &mut queue.back_mut().expect("stream queue").data;
            let head = self.head[peer];
            if single && head != 0 && head >= tail.len() - head {
                tail.drain(..head);
                self.head[peer] = 0;
            }
            tail.extend_from_slice(bytes);
        } else if count != 0 || self.kind != 1 {
            // Compile distinct paired/addressed entry points. Ordinary
            // streams and socketpairs never execute sender-budget code.
            let charge = if ADDRESSED {
                Some(charge(count)?)
            } else {
                None
            };
            queue.push_back(Packet {
                data: bytes.to_vec(),
                rights: rights.cloned(),
                credentials,
                timestamp,
                source: charge,
            });
        }
        self.used[peer] += count;
        self.epochs[peer][0] = self.epochs[peer][0].wrapping_add(1);
        Ok(count)
    }
    /// None defers an ancillary receive without consuming any stream bytes.
    /// A charge returned in the second slot may wake senders on drop.
    pub fn receive<const ADDRESSED: bool>(
        &mut self,
        side: usize,
        count: usize,
        flags: u32,
        ancillary: bool,
        message: bool,
    ) -> (Option<Result<Received<R>>>, Option<C>) {
        self.receive_if::<ADDRESSED>(side, count, flags, ancillary, message, |_| true)
    }

    /// Inspect the exact ready record before dequeue, including the metadata
    /// boundary of a stream. A rejected copy leaves bytes, rights, epochs and
    /// the sender's charge intact. Never block or reenter from the callback.
    pub fn receive_if<const ADDRESSED: bool>(
        &mut self,
        side: usize,
        count: usize,
        flags: u32,
        ancillary: bool,
        message: bool,
        accept: impl FnOnce(&Received<R>) -> bool,
    ) -> (Option<Result<Received<R>>>, Option<C>) {
        let mut retired = None;
        let result = (|| {
            let options = [u32::from(self.passcred[side]), self.timestamp[side]];
            let peer = 1 - side;
            let eof = self.read_closed[side];
            let queue = &mut self.queues[side];
            // read(0) does not wait or consume a pending error. Socket receive
            // APIs instead inspect the queue, error and shutdown state.
            if self.kind == 1 && count == 0 && !message {
                let out = Received::empty(options);
                return accept(&out).then_some(Ok(out));
            }
            if queue.is_empty() {
                let error = core::mem::take(&mut self.error[side]);
                return Some(if error != 0 {
                    Err(NetError(error))
                } else if eof {
                    let out = Received::empty(options);
                    return accept(&out).then_some(Ok(out));
                } else {
                    Err(NetError(11))
                });
            }
            if self.kind == 1 && count == 0 && message {
                let packet = queue.front_mut().expect("stream packet");
                if !ancillary
                    && (packet.rights.is_some()
                        || packet.credentials.is_some()
                        || packet.timestamp.is_some())
                {
                    return None;
                }
                let out = Received {
                    has_sender: true,
                    data: Vec::new(),
                    length: 0,
                    truncated: false,
                    rights: packet.rights.clone(),
                    credentials: packet.credentials,
                    timestamp: packet.timestamp,
                    source: Vec::new(),
                    options,
                };
                if !accept(&out) {
                    return None;
                }
                // recvmsg(0) detaches SCM_RIGHTS without consuming payload.
                if flags & 2 == 0 {
                    packet.rights = None;
                }
                return Some(Ok(out));
            }
            if self.kind != 1 {
                let packet = queue.front().expect("packet");
                if !ancillary
                    && (packet.rights.is_some()
                        || packet.credentials.is_some()
                        || packet.timestamp.is_some())
                {
                    return None;
                }
                let length = packet.data.len();
                let out = Received {
                    has_sender: true,
                    data: packet.data[..count.min(length)].to_vec(),
                    length,
                    truncated: count < length,
                    rights: packet.rights.clone(),
                    credentials: packet.credentials,
                    timestamp: packet.timestamp,
                    source: packet
                        .source
                        .as_ref()
                        .map_or_else(Vec::new, |charge| charge.as_ref().to_vec()),
                    options,
                };
                if !accept(&out) {
                    return None;
                }
                if flags & 2 == 0 {
                    // The returned rights clone keeps every original OFD
                    // alive. Only the sender charge can notify on retirement;
                    // carry that small token out of Data, not a whole Packet.
                    if ADDRESSED {
                        retired = queue
                            .pop_front()
                            .and_then(|mut packet| packet.source.take());
                    } else {
                        queue.pop_front();
                    }
                    self.used[side] -= length;
                    self.epochs[peer][1] = self.epochs[peer][1].wrapping_add(1);
                }
                return Some(Ok(out));
            }
            let mut bytes = Vec::new();
            let mut rights = None;
            let credentials = queue.front().and_then(|p| p.credentials);
            let timestamp = queue.front().and_then(|p| p.timestamp);
            let mut boundary = false;
            let mut skip = self.head[side];
            for packet in queue.iter() {
                if self.passcred[side] && packet.credentials != credentials
                    || packet.timestamp != timestamp
                {
                    boundary = true;
                    break;
                }
                if !ancillary && (packet.credentials.is_some() || packet.timestamp.is_some()) {
                    return None;
                }
                let payload = &packet.data[skip..];
                skip = 0;
                let n = (count - bytes.len()).min(payload.len());
                bytes.extend_from_slice(&payload[..n]);
                if packet.rights.is_some() {
                    // A plain prefix ending before the rights-bearing packet
                    // can complete locally. Crossing its boundary defers the
                    // entire call before any queue or guest-memory effects.
                    if !ancillary {
                        return None;
                    }
                    rights = packet.rights.clone();
                    break;
                }
                if bytes.len() == count {
                    break;
                }
            }
            if flags & 2 == 0
                && (flags & 0x100 != 0 || self.receive_low_water[side] > 1)
                && flags & 0x40 == 0
                && !eof
                && !boundary
                && bytes.len()
                    < if flags & 0x100 != 0 {
                        count
                    } else {
                        count.min(self.receive_low_water[side])
                    }
                && rights.is_none()
            {
                return Some(Err(NetError(11)));
            }
            let length = bytes.len();
            let out = Received {
                has_sender: true,
                data: bytes,
                length,
                truncated: false,
                rights,
                credentials,
                timestamp,
                source: Vec::new(),
                options,
            };
            if !accept(&out) {
                return None;
            }
            if flags & 2 == 0 {
                let mut remaining = length;
                while remaining != 0 {
                    let packet = queue.front_mut().expect("stream bytes");
                    let n = remaining.min(packet.data.len() - self.head[side]);
                    self.head[side] += n;
                    packet.rights = None;
                    remaining -= n;
                    if self.head[side] == packet.data.len() {
                        self.head[side] = 0;
                        queue.pop_front();
                    }
                }
                self.used[side] -= length;
                if length != 0 {
                    self.epochs[peer][1] = self.epochs[peer][1].wrapping_add(1);
                }
            }
            Some(Ok(out))
        })();
        (result, retired)
    }
    pub fn poll(
        &self,
        side: usize,
        events: u16,
        budget: Option<(usize, usize, u64)>,
    ) -> (u16, [u64; 2]) {
        let peer = 1 - side;
        let eof = self.read_closed[side];
        let queue = &self.queues[side];
        let send_queue = &self.queues[peer];
        let room = self.send_limit[side].saturating_sub(self.used[peer]);
        let writable = if let Some((used, limit, _)) = budget {
            used <= limit / 4
        } else {
            room != 0
                && (send_queue.len() < self.record_budget(side)
                    || self.kind == 1 && send_queue.back().is_some_and(|p| p.rights.is_none()))
        };
        let ready = (if !queue.is_empty() || eof {
            events & 1
        } else {
            0
        }) | (if writable { events & 4 } else { 0 })
            | (if eof { events & 0x2000 } else { 0 })
            | (if !self.alive[peer] || (eof && self.write_closed[side]) {
                16
            } else {
                0
            })
            | if self.error[side] != 0 { 8 } else { 0 };
        let mut epochs = self.epochs[side];

        if let Some((_, _, epoch)) = budget {
            epochs[1] = epochs[1].wrapping_add(epoch);
        }
        (ready, epochs)
    }
}
impl<R> Received<R> {
    fn empty(options: [u32; 2]) -> Self {
        Self {
            has_sender: false,
            data: Vec::new(),
            length: 0,
            truncated: false,
            rights: None,
            credentials: None,
            timestamp: None,
            source: Vec::new(),
            options,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn abstract_address_identity_and_autobind_wrap() {
        let name = b"\x01\0\0a\0b";
        let stream = UnixKey::abstract_name(1, name).unwrap();
        assert!(stream != UnixKey::abstract_name(2, name).unwrap());
        assert!(stream != UnixKey::abstract_name(1, b"\x01\0\0a\0b\0").unwrap());
        let mut longest = [0; 110];
        longest[0] = 1;
        assert!(UnixKey::abstract_name(1, &longest).is_ok());
        assert!(UnixKey::abstract_name(1, &[1; 111]).is_err());
        let auto = Autobind(u32::MAX.into());
        let last = UnixKey::abstract_name(1, b"\x01\0\0fffff").unwrap();
        let (name, key) = auto.claim(1, |key| (key != last).then_some(key)).unwrap();
        assert_eq!(name, b"\x01\0\x0000000");
        assert!(key == UnixKey::abstract_name(1, &name).unwrap());
        let mut visited = 0;
        let result = auto.claim(1, |_| {
            visited += 1;
            None::<()>
        });
        assert_eq!(visited, 1 << 20);
        assert_eq!(result.err().unwrap().0, 28);
    }

    type Queue = Channel<u32, Vec<u8>>;
    fn send(q: &mut Queue, bytes: &[u8], rights: Option<&u32>) {
        assert_eq!(
            q.send::<false, true>(
                0,
                bytes,
                rights,
                None,
                false,
                || unreachable!(),
                |_| unreachable!()
            ),
            Ok(bytes.len())
        );
    }
    fn read(q: &mut Queue, count: usize, flags: u32) -> Received<u32> {
        q.receive::<false>(1, count, flags, true, true)
            .0
            .unwrap()
            .unwrap()
    }
    #[test]
    fn datagram_policy_accepts_full_backlog_plus_one_and_recovers_after_dequeue() {
        let mut q = Queue::new(2, false, 8192);
        q.set_datagram_backlog(512);
        let push = |q: &mut Queue| {
            q.send::<true, true>(
                1,
                b"x",
                None,
                None,
                false,
                || unreachable!(),
                |_| Ok(Default::default()),
            )
        };
        for _ in 0..513 {
            assert!(!q.datagram_full(0));
            assert_eq!(push(&mut q), Ok(1));
        }
        assert!(q.datagram_full(0));
        assert_eq!(push(&mut q), Err(NetError(11)));
        assert!(q.receive::<true>(0, 1, 0, false, false).0.unwrap().is_ok());
        assert!(!q.datagram_full(0));
        assert_eq!(push(&mut q), Ok(1));
    }
    #[test]
    fn supply_observes_admission_and_can_defer_without_charging() {
        let mut q = Queue::new(1, true, 4);
        send(&mut q, b"123", None);
        assert_eq!(
            q.send_with::<false, false>(
                0,
                4,
                None,
                None,
                false,
                || unreachable!(),
                |_| unreachable!(),
                |n| {
                    assert_eq!(n, 1);
                    Err(NetError(14))
                }
            ),
            Err(NetError(14))
        );
        assert_eq!(read(&mut q, 8, 0).data, b"123");
        let mut q = Queue::new(2, true, 128);
        assert_eq!(
            q.send_with::<true, true>(
                0,
                97,
                None,
                None,
                false,
                || unreachable!(),
                |_| unreachable!(),
                |_| panic!()
            ),
            Err(NetError(90))
        );
        assert_eq!(
            q.send_with::<true, true>(
                0,
                1,
                None,
                None,
                false,
                || unreachable!(),
                |_| unreachable!(),
                |_| Err(NetError(14))
            ),
            Err(NetError(14))
        );
        assert_eq!(q.poll(1, 1, None).0, 0);
    }

    #[test]
    fn only_ready_records_reach_copy_admission() {
        let mut q = Queue::new(1, true, 8192);
        send(&mut q, b"a", None);
        assert!(matches!(
            q.receive_if::<false>(1, 2, 0x100, true, true, |_| panic!())
                .0,
            Some(Err(NetError(11)))
        ));
        send(&mut q, b"b", Some(&42));
        send(&mut q, b"c", None);
        for flags in [0, 2, 0x100] {
            let before = q.poll(0, 4, None);
            let (record, charge) = q.receive_if::<false>(1, 8, flags, true, true, |msg| {
                assert_eq!(msg.data, b"ab");
                assert_eq!(msg.rights, Some(42));
                false
            });
            assert!(record.is_none() && charge.is_none());
            assert_eq!(q.poll(0, 4, None), before);
            assert_eq!(q.readable_bytes(1), 3);
        }
        assert_eq!(read(&mut q, 1, 0).data, b"a");
        assert!(q
            .receive_if::<false>(1, 0, 0, true, true, |_| false)
            .0
            .is_none());
        assert_eq!(read(&mut q, 0, 0).rights, Some(42));
        assert_eq!(read(&mut q, 2, 0).data, b"bc");
    }
    #[test]
    fn deferred_error_is_local_and_consumed_once() {
        let mut q = Queue::new(2, true, 8192);
        let before = q.poll(1, 0, None).1;
        q.set_error(1, 14);
        let (bits, after) = q.poll(1, 0, None);
        assert_eq!(bits, 8);
        assert_ne!(before, after);
        assert_eq!(q.take_error(0), 0);
        assert_eq!(q.take_error(1), 14);
        assert_eq!(q.poll(1, 0, None).0, 0);
        q.set_error(1, 14);
        assert!(matches!(
            q.receive::<false>(1, 1, 0, true, true).0,
            Some(Err(NetError(14)))
        ));
        assert_eq!(q.take_error(1), 0);
    }
    #[test]
    fn short_reads_do_not_slide_payload_and_only_detach_rights_once() {
        let mut q = Queue::new(1, true, 65536);
        let input: Vec<_> = (0..65536).map(|n| n as u8).collect();
        send(&mut q, &input, Some(&9));
        assert_eq!(read(&mut q, 1, 2).rights, Some(9));
        for (i, &byte) in input.iter().enumerate() {
            let out = read(&mut q, 1, 0);
            assert_eq!(out.data, [byte]);
            assert_eq!(out.rights, (i == 0).then_some(9));
            if i + 1 < input.len() {
                let record = &q.queues[1][0];
                assert_eq!(record.data.len(), input.len());
                assert_eq!(record.data[0], 0);
            }
        }
        assert_eq!(q.head[1], 0);
        assert_eq!(q.outgoing_bytes(0), 0);
        assert_eq!(q.poll(1, 1, None).0, 0);
    }
    #[test]
    fn alternating_append_compacts_only_the_consumed_front() {
        let mut q = Queue::new(1, true, 64);
        let initial: Vec<_> = (0..64).collect();
        send(&mut q, &initial, None);
        for i in 0..4096 {
            assert_eq!(read(&mut q, 1, 0).data, [i as u8]);
            send(&mut q, &[(i + 64) as u8], None);
            assert_eq!(q.readable_bytes(1), 64);
            assert!(q.queues[1][0].data.len() <= 128);
        }
        assert_eq!(read(&mut q, 64, 2).data, initial);
        assert_eq!(read(&mut q, 64, 0).data, initial);
    }
    #[test]
    fn wait_peek_and_ancillary_deferral_preserve_partial_head_and_epochs() {
        let mut q = Queue::new(1, true, 128);
        send(&mut q, b"abcdefgh", None);
        assert_eq!(read(&mut q, 7, 0).data, b"abcdefg");
        q.set_low_water(1, 3);
        let before = q.epochs();
        for flags in [0, 0x100] {
            assert!(matches!(
                q.receive::<false>(1, 4, flags, true, true).0,
                Some(Err(NetError(11)))
            ));
        }
        assert_eq!(read(&mut q, 8, 2).data, b"h");
        assert_eq!(before, q.epochs());
        send(&mut q, b"ij", Some(&7));
        send(&mut q, b"k", None);
        send(&mut q, b"l", None);
        let before = q.epochs();
        assert!(q.receive::<false>(1, 8, 0, false, true).0.is_none());
        assert_eq!(read(&mut q, 8, 2).data, b"hij");
        assert_eq!(before, q.epochs());
        let out = read(&mut q, 2, 0);
        assert_eq!(out.data, b"hi");
        assert_eq!(out.rights, Some(7));
        assert_eq!(read(&mut q, 8, 0).data, b"jkl");
    }
    #[test]
    fn closing_a_partial_record_resets_cursor_and_returns_owners() {
        let mut q = Queue::new(1, true, 128);
        send(&mut q, b"abc", None);
        assert_eq!(read(&mut q, 1, 0).data, b"a");
        send(&mut q, b"x", Some(&3));
        q.shutdown(0, 1).unwrap();
        assert_eq!(q.send_check(0), Err(NetError(32)));
        let detached = q.close(1, false);
        assert_eq!(detached[1].rights, Some(3));
        assert_eq!(q.head[1], 0);
        assert_eq!(q.readable_bytes(1), 0);
        assert_eq!(q.take_error(0), 104);
    }
    #[test]
    fn empty_datagram_retires_sender_only_on_consumption() {
        let mut q = Queue::new(2, false, 128);
        assert_eq!(
            q.send::<true, false>(
                1,
                b"",
                None,
                None,
                false,
                || unreachable!(),
                |len| {
                    assert_eq!(len, 0);
                    Ok(b"src".to_vec())
                }
            ),
            Ok(0)
        );
        let (msg, token) = q.receive_if::<true>(0, 8, 0, true, true, |msg| {
            assert_eq!(msg.source, b"src");
            false
        });
        assert!(msg.is_none() && token.is_none());
        for flags in [2, 0] {
            let (msg, token) = q.receive::<true>(0, 8, flags, true, true);
            let msg = msg.unwrap().unwrap();
            assert!(msg.has_sender && msg.data.is_empty());
            assert_eq!(msg.source, b"src");
            assert_eq!(token.is_some(), flags == 0);
        }
        assert_eq!(q.poll(0, 1, None).0, 0);
    }
}
