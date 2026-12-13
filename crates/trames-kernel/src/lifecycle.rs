// SPDX-License-Identifier: GPL-3.0-or-later
//! Original task identity, family relationships, group exit and child waits.
//! Callers serialize structural changes on the corresponding graph, group
//! or child. Deliver returned notices only after leaving that transaction.
pub mod family;
pub mod group;
pub mod job;
pub mod members;
pub mod parents;
pub mod trace;
pub mod wait;

// Keep every status bit. Zero in the whole word means not yet published.
fn encode_status(status: i32) -> u64 {
    (1u64 << 32) | u64::from(status as u32)
}
fn decode_status(word: u64) -> Option<i32> {
    (word != 0).then_some(word as i32)
}

/// Query the actual task under its owner's membership transaction. A task
/// number can change on exec and is never a substitute for object identity.
pub trait Task {
    fn tid(&self) -> u32;
    fn tgid(&self) -> u32;
    fn live(&self) -> bool;
    fn kill_pending(&self) -> bool;
}

#[cfg(test)]
mod tests;
