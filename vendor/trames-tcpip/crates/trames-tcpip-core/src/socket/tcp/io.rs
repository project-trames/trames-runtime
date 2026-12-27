//! Borrow one writable part of the retransmission queue for an I/O call.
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
