//! Borrow ring-buffer regions or transfer ownership of complete payloads.
use super::*;

// A short read, callback error, or panic must never leave uninitialized
// application data scheduled for transmission. Existing bytes are immutable.
struct Reservation<'a> {
    queue: &'a mut VecDeque<u8>,
    keep: usize,
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.queue.truncate(self.keep);
    }
}

impl Socket {
    /// Borrow up to `maximum` bytes in stream order. Neither the payload
    /// nor the ring head moves. The second slice is empty unless the
    /// selected prefix crosses the allocation boundary.
    pub fn peek_slices(&self, maximum: usize) -> (&[u8], &[u8]) {
        let (a, b) = self.rx.data.as_slices();
        let first = a.len().min(maximum);
        (&a[..first], &b[..b.len().min(maximum - first)])
    }

    /// Read from both parts of a receive ring and report how many bytes
    /// were consumed. No callback runs for an empty offer. A panic or an
    /// excessive count leaves the stream untouched.
    pub fn recv_with<R>(
        &mut self,
        maximum: usize,
        read: impl FnOnce(&[u8], &[u8]) -> (usize, R),
    ) -> Result<R> {
        let (a, b) = self.peek_slices(maximum);
        let offered = a.len() + b.len();
        if offered == 0 {
            return Err(Error::Exhausted);
        }
        let (used, result) = read(a, b);
        if used > offered {
            return Err(Error::Invalid);
        }
        self.discard_received(used)?;
        Ok(result)
    }

    /// Return up to `maximum` bytes. Whole, reasonably sized receive rings
    /// transfer their allocation to the caller. Converting a wrapped or
    /// offset ring to a vector can still move bytes within that allocation.
    /// Partial reads and small tails of large rings copy only the prefix.
    pub fn recv_owned(&mut self, maximum: usize) -> Vec<u8> {
        let n = maximum.min(self.recv_queue());
        if n == 0 {
            return Vec::new();
        }
        if n == self.recv_queue() && self.rx.data.capacity() <= n.saturating_mul(2).max(4096) {
            let data = self.rx.take_data();
            self.receive_progress(self.last_rx, n);
            return data;
        }
        let (a, b) = self.peek_slices(n);
        let mut out = Vec::with_capacity(n);
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        self.rx.consume(n);
        self.receive_progress(self.last_rx, n);
        out
    }

    /// Queue an entire vector or return it unchanged on backpressure or
    /// shutdown. An empty queue can adopt a vector within its byte budget.
    /// Otherwise append the payload in order after all pending bytes.
    pub fn send_owned(&mut self, data: Vec<u8>) -> core::result::Result<(), Vec<u8>> {
        if !self.may_send() || data.len() > self.tx.budget.saturating_sub(self.send_queue()) {
            return Err(data);
        }
        if data.is_empty() {
            return Ok(());
        }
        if self.tx.data.is_empty() && data.capacity() <= self.tx.budget {
            self.tx.data = data.into();
        } else {
            self.tx.data.extend(&data);
        }
        self.tx.capacity = self.tx.capacity.max(self.send_queue());
        Ok(())
    }

    /// Allocated payload capacity in bytes, independent of logical budgets.
    /// The receive total includes out-of-order payloads. Container metadata
    /// and allocator overhead are excluded.
    pub fn buffer_allocation(&self, receive: bool) -> usize {
        if receive {
            self.rx.allocated()
        } else {
            self.tx.data.capacity()
        }
    }
    /// Reclaim spare payload and tracking space on demand. Returns released
    /// payload capacity in bytes. Outstanding bytes, advertised credit,
    /// autotuning and the configured limits remain unchanged.
    pub fn trim_buffers(&mut self) -> usize {
        let old = self.rx.allocated().saturating_add(self.tx.data.capacity());
        self.rx.trim();
        self.tx.data.shrink_to_fit();
        self.tx.scoreboard.trim();
        if let Some(model) = &mut self.path.bbr {
            model.trim();
        }
        old.saturating_sub(self.rx.allocated())
            .saturating_sub(self.tx.data.capacity())
    }
    /// Trim empty queues after an interval without accepted TCP traffic.
    /// The caller supplies the interface clock. No timer is armed.
    pub fn trim_idle_buffers(&mut self, now: Instant, idle_for: Duration) -> usize {
        if self.tx.data.is_empty() && self.rx.idle() && now.elapsed_since(self.last_rx) >= idle_for
        {
            self.trim_buffers()
        } else {
            0
        }
    }

    /// Fill an initialized contiguous part of the send queue in place.
    /// The callback returns the number of bytes committed and its result.
    /// Returning zero commits nothing, including on a would-block result.
    /// The offered length can be shorter than requested at a ring boundary.
    /// A closed socket, empty request or exhausted send budget does not
    /// invoke the callback. A reported length beyond the offer is rejected.
    pub fn send_with<R>(
        &mut self,
        maximum: usize,
        fill: impl FnOnce(&mut [u8]) -> (usize, R),
    ) -> Result<R> {
        if !self.may_send() {
            return Err(Error::Invalid);
        }
        let keep = self.send_queue();
        let space = maximum.min(self.tx.budget.saturating_sub(keep));
        if space == 0 {
            return Err(Error::Exhausted);
        }
        let mut reservation = Reservation {
            queue: &mut self.tx.data,
            keep,
        };
        reservation.queue.resize(keep + space, 0);
        let (a, b) = reservation.queue.as_mut_slices();
        let offer = if keep < a.len() {
            &mut a[keep..]
        } else {
            &mut b[keep - a.len()..]
        };
        let (written, result) = fill(offer);
        if written > offer.len() {
            return Err(Error::Invalid);
        }
        reservation.keep += written;
        self.tx.capacity = self.tx.capacity.max(reservation.keep);
        Ok(result)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_send_adopts_an_empty_queue_and_respects_its_budget() {
        let mut s = Socket::new(4096, 4096);
        s.state = State::Established;
        let payload = alloc::vec![7; 4096];
        let ptr = payload.as_ptr();
        s.send_owned(payload).unwrap();
        assert_eq!(s.tx.data.as_slices().0.as_ptr(), ptr);
        assert_eq!(s.send_queue(), 4096);

        let mut s = Socket::new(4096, 4096);
        s.state = State::Established;
        let mut tiny = Vec::with_capacity(65536);
        tiny.extend_from_slice(b"hello");
        s.send_owned(tiny).unwrap();
        assert_eq!(s.tx.data.as_slices().0, b"hello");
        assert!(s.buffer_allocation(false) <= 4096);
    }
}
