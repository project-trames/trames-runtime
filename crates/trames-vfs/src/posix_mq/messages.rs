// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Errno, Result};
use alloc::sync::Arc;
use core::cmp::Reverse;
use trames_shared::intervals::Ordered;

#[derive(Clone, Default)]
pub(super) struct State {
    // Highest priority first, then FIFO. Retained versions share payloads
    // and untouched branches, even when all messages use one priority.
    messages: Ordered<(Reverse<u32>, u64), Arc<[u8]>>,
    next: u64,
    bytes: usize,
    epochs: [u64; 2],
}
impl State {
    pub(super) fn len(&self) -> usize {
        self.messages.len()
    }
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }
    pub(super) fn push(&mut self, maximum: usize, priority: u32, data: &Arc<[u8]>) -> Result<()> {
        if self.messages.len() == maximum {
            return Err(Errno(11));
        }
        if self.messages.is_empty() {
            self.epochs[0] = self.epochs[0].wrapping_add(1);
            self.next = 0;
        }
        self.messages
            .insert((Reverse(priority), self.next), data.clone());
        self.next += 1;
        self.bytes += data.len();
        Ok(())
    }
    pub(super) fn pop(&mut self, maximum: usize) -> Result<(u32, Arc<[u8]>)> {
        let key = *self.messages.first_key_value().ok_or(Errno(11))?.0;
        if self.messages.len() == maximum {
            self.epochs[1] = self.epochs[1].wrapping_add(1);
        }
        let data = self.messages.remove(&key).unwrap();
        self.bytes -= data.len();
        let (Reverse(priority), _) = key;
        Ok((priority, data))
    }
    pub(super) fn poll(&self, maximum: usize, events: u16) -> (u16, [u64; 2]) {
        let mut ready = 0;
        if !self.messages.is_empty() {
            ready |= 0x41
        }
        if self.messages.len() < maximum {
            ready |= 0x104
        }
        (ready & events, self.epochs)
    }
}
