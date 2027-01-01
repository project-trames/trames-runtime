//! Explicit diagnostic walks, outside the polling and admission paths.
use super::SocketSet;
use crate::socket::Socket;

/// Sum of TCP payload storage in one direction. All totals saturate at
/// `usize::MAX`. These are overlapping measurements, not additive costs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TcpBufferUsage {
    /// Readable receive bytes or pending and unacknowledged send bytes.
    pub queued_bytes: usize,
    /// Sum of current logical budgets. A resize can leave old data above it.
    pub limit_bytes: usize,
    /// Sum of budgets after each socket reaches its autotuning ceiling.
    pub ceiling_bytes: usize,
    /// Payload allocation capacity, including receive gaps but excluding
    /// metadata, allocator overhead, and device packets.
    pub allocated_bytes: usize,
}

impl TcpBufferUsage {
    fn include(&mut self, queued: usize, limit: usize, ceiling: usize, allocated: usize) {
        self.queued_bytes = self.queued_bytes.saturating_add(queued);
        self.limit_bytes = self.limit_bytes.saturating_add(limit);
        self.ceiling_bytes = self.ceiling_bytes.saturating_add(ceiling);
        self.allocated_bytes = self.allocated_bytes.saturating_add(allocated);
    }
}

/// One owner's socket storage. Each stream's bytes appear only on the
/// owner that can currently access it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SocketResources {
    /// All sockets accessible to this owner, across protocols.
    pub resident: usize,
    /// Slots reserved for TCP queues, including abandoned loans.
    pub reserved: usize,
    /// TCP subset of [Self::resident].
    pub tcp_sockets: usize,
    pub tcp_receive: TcpBufferUsage,
    pub tcp_send: TcpBufferUsage,
}

impl SocketSet<'_> {
    /// Walk the table and receive gaps without allocation or timer changes.
    /// For the bytes behind reserved slots, inspect each [super::TcpQueue]
    /// separately. Avoid this linear scan on the packet path.
    pub fn resources(&self) -> SocketResources {
        let mut r = SocketResources::default();
        for (_, socket) in self.iter() {
            r.resident += 1;
            if let Socket::Tcp(tcp) = socket {
                r.tcp_sockets += 1;
                r.tcp_receive.include(
                    tcp.recv_queue(),
                    tcp.buffer_limit(true),
                    tcp.buffer_ceiling(true),
                    tcp.buffer_allocation(true),
                );
                r.tcp_send.include(
                    tcp.send_queue(),
                    tcp.buffer_limit(false),
                    tcp.buffer_ceiling(false),
                    tcp.buffer_allocation(false),
                );
            }
        }
        r.reserved = self.len() - r.resident;
        r
    }
}
