// SPDX-License-Identifier: GPL-3.0-or-later
//! Ownership of the existing asynchronous disk grant. Each bitmap word
//! has its own short gate. Only the head of a write is visible to the
//! monitor, and its entire contiguous payload stays owned until settlement.
use super::*;
use trames_shared::{
    queue::{Record, Records},
    state::Slot,
    EmbeddingWait, ResourceWait,
};

pub const PAGE_LANE: usize = 8192;
pub const MAX_WRITE: usize = 64 * 1024;

struct Word {
    free: u64,
    heads: [Option<Arc<Submission>>; 64],
    retiring: Records<Arc<Submission>>,
}
pub struct LaneQueue {
    words: Box<[Slot<Word>]>,
    slots: usize,
}

fn width(operation: &Submission) -> usize {
    (size_of::<Packet>() + operation.length()).div_ceil(PAGE_LANE)
}

impl LaneQueue {
    pub fn new(slots: usize) -> Result<Self> {
        if slots == 0 {
            return Err(Errno(22));
        }
        let mut words = Vec::new();
        words
            .try_reserve_exact(slots.div_ceil(64))
            .map_err(|_| Errno(12))?;
        for base in (0..slots).step_by(64) {
            words.push(Slot::new(Word {
                free: u64::MAX >> (64 - (slots - base).min(64)),
                heads: [const { None }; 64],
                retiring: Records::default(),
            }));
        }
        Ok(Self {
            words: words.into_boxed_slice(),
            slots,
        })
    }
    pub fn slots(&self) -> usize {
        self.slots
    }
    pub fn max_write_payload(&self) -> usize {
        (self.slots.min(64) * PAGE_LANE - size_of::<Packet>()).min(MAX_WRITE) / PAYLOAD * PAYLOAD
    }
    /// Claim one transfer, or the available prefix of adjacent page reads.
    /// On saturation return a real owner to park on, never a partial claim.
    pub fn reserve(
        &self,
        hint: usize,
        operations: &[Arc<Submission>],
    ) -> core::result::Result<(usize, usize), Arc<Submission>> {
        let span = width(&operations[0]);
        let start = hint / 64;
        let mut busy = None;
        for group in (start..self.words.len()).chain(0..start) {
            if self.slots - group * 64 < span {
                continue;
            }
            let preferred = if group == start { hint % 64 } else { 0 };
            let claim = self.words[group].with(|word| {
                let mut starts = word.free;
                for i in 1..span {
                    starts &= word.free >> i;
                }
                if starts == 0 {
                    if busy.is_none() {
                        busy = word.heads.iter().flatten().next().cloned();
                    }
                    return None;
                }
                let near = starts & (u64::MAX << preferred);
                let first = if near != 0 { near } else { starts }.trailing_zeros() as usize;
                let count = if span == 1 {
                    operations
                        .len()
                        .min((word.free >> first).trailing_ones() as usize)
                } else {
                    1
                };
                let lanes = span.max(count);
                word.free &= !(u64::MAX >> (64 - lanes) << first);
                for (head, op) in word.heads[first..first + count].iter_mut().zip(operations) {
                    debug_assert!(count == 1 || width(op) == 1);
                    *head = Some(op.clone());
                }
                Some((group * 64 + first, count))
            });
            if let Some(taken) = claim {
                return Ok(taken);
            }
        }
        Err(busy.expect("submission exceeds disk grant"))
    }
    pub fn get(&self, index: usize) -> Option<Arc<Submission>> {
        self.words
            .get(index / 64)?
            .with(|word| word.heads[index % 64].clone())
    }
    /// The session has stopped issuing requests. A finishing write or
    /// barrier can still post a last close to an earlier word. Join those
    /// producers first, then the closes, which cannot produce more work.
    pub fn drain(&self) -> trames_shared::io::Result<()> {
        self.drain_with(|index, owner| {
            // The result becomes ready before abandonment and lane handoff
            // finish. Subscribe to the final notification and recheck actual
            // ownership, so teardown never spins on an already-ready result.
            let mut wait = EmbeddingWait::new()?;
            wait.begin();
            wait.retain(owner.subscribe(wait.signal()));
            if self.get(index).is_some_and(|op| Arc::ptr_eq(&op, owner)) {
                wait.wait()?;
            }
            Ok(())
        })
    }
    fn drain_with(
        &self,
        mut join: impl FnMut(usize, &Arc<Submission>) -> trames_shared::io::Result<()>,
    ) -> trames_shared::io::Result<()> {
        for closing in [false, true] {
            for (group, slot) in self.words.iter().enumerate() {
                while let Some((bit, owner)) = slot.with(|word| {
                    word.heads.iter().enumerate().find_map(|(bit, head)| {
                        let op = head.as_ref()?;
                        ((op.request().op == CLOSE) == closing).then(|| (bit, op.clone()))
                    })
                }) {
                    join(group * 64 + bit, &owner)?;
                }
            }
        }
        Ok(())
    }
    /// Drop cannot park on capacity: the dropping task may itself own the
    /// last busy lane. A saturated word passes a lane directly to its oldest
    /// close. Recheck under the same gate as release to avoid a lost handoff.
    pub fn retire(&self, hint: usize, handle: u64) -> Option<(usize, Request)> {
        let request = Request {
            handle,
            ..Request::new(CLOSE)
        };
        let close = Submission::prepare(None, request, 0, None).expect("empty close");
        if let Ok((index, _)) = self.reserve(hint, core::slice::from_ref(&close)) {
            return Some((index, request));
        }
        let group = hint / 64;
        let mut record = Some(Record::new(close.clone()));
        self.words[group].with(|word| {
            if word.free == 0 {
                word.retiring.push(record.take().unwrap());
                return None;
            }
            let bit = word.free.trailing_zeros() as usize;
            word.free &= !(1 << bit);
            word.heads[bit] = Some(close.clone());
            Some((group * 64 + bit, request))
        })
    }
    pub fn release(&self, index: usize) -> Option<Request> {
        let bit = index % 64;
        let (owner, next) = self.words[index / 64].with(|word| {
            let op = word.heads[bit].take().expect("owned disk lane");
            word.free |= (u64::MAX >> (64 - width(&op))) << bit;
            let next = word.retiring.pop();
            if let Some(close) = &next {
                word.free &= !(1 << bit);
                word.heads[bit] = Some(close.target.clone());
            }
            (op, next)
        });
        drop(owner);
        next.map(|close| close.target.request())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_joins_a_last_close_posted_to_an_earlier_word_during_settlement() {
        let queue = LaneQueue::new(65).unwrap();
        let write = Submission::prepare(None, Request::new(WRITE_AT), PAYLOAD, None).unwrap();
        assert_eq!(queue.reserve(64, &[write]).ok(), Some((64, 1)));
        let mut joined = Vec::new();
        queue
            .drain_with(|index, owner| {
                joined.push(index);
                if index == 64 {
                    assert_eq!(queue.retire(0, 7).unwrap().0, 0);
                } else {
                    assert_eq!(owner.request().handle, 7);
                }
                owner.finish(Packet::default(), &[]);
                assert!(queue.release(index).is_none());
                Ok(())
            })
            .unwrap();
        assert_eq!(joined, [64, 0]);
        assert!(queue.get(0).is_none() && queue.get(64).is_none());
    }
}
