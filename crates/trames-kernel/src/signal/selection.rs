// SPDX-License-Identifier: GPL-3.0-or-later
//! Selection is advisory. The reader must claim the original queue record
//! under its own lock; signalfd or a peer can win between those operations.
use super::{disposition, Action, Disposition, UNBLOCKABLE};

const KILL: u64 = 1 << 8;
const CONT: u64 = 1 << 17;

pub trait DeliverySource {
    fn thread_bits(&self) -> u64;
    fn process_bits(&self) -> u64;
    fn next_thread(&self, mask: u64) -> Option<u32>;
    fn next_process(&self, mask: u64) -> Option<u32>;
    fn fault(&self) -> Option<u32>;
    fn tracing_stop(&self) -> bool;
    fn job_stop(&self) -> bool;
    fn allowed(&self, mask: u64) -> u64 {
        if self.tracing_stop() {
            mask & KILL
        } else if self.job_stop() {
            mask & (KILL | CONT)
        } else {
            mask
        }
    }
    fn select_pending(&self, mask: u64) -> Option<(u32, bool)> {
        let mask = self.allowed(mask);
        self.next_thread(mask)
            .map(|s| (s, false))
            .or_else(|| self.next_process(mask).map(|s| (s, true)))
    }
    /// The idle path only reads two pending bitsets. Defer inspecting
    /// dispositions until after SIGKILL and precise thread faults.
    fn delivery(
        &self,
        mask: impl FnOnce() -> u64,
        allow_fault: impl FnOnce() -> bool,
    ) -> Option<(u32, bool)> {
        let thread = self.thread_bits();
        let pending = thread | self.process_bits();
        if pending == 0 {
            return None;
        }
        if pending & KILL != 0 {
            return self.select_pending(KILL);
        }
        if thread != 0 && allow_fault() {
            if let Some(signal) = self.fault() {
                return Some((signal, false));
            }
        }
        self.select_pending(mask())
    }
    fn select_return(
        &self,
        blocked: u64,
        stopped: bool,
        defer: impl FnOnce() -> u64,
    ) -> Option<(u32, bool)> {
        self.delivery(
            || {
                let mut mask = !blocked | UNBLOCKABLE;
                if stopped {
                    mask &= CONT;
                }
                mask & !defer()
            },
            || true,
        )
    }
    /// A frozen task can exit on an unblocked default-fatal signal. Signals
    /// whose default action dumps core need the task to thaw first.
    fn frozen(&self, mask: u64, get: impl Fn(u32) -> Action) -> Option<(u32, bool, Action)> {
        let pending = self.thread_bits() | self.process_bits();
        if pending & KILL != 0 {
            return self
                .select_pending(KILL)
                .map(|(sig, shared)| (sig, shared, Action::default()));
        }
        let mut eligible = pending & !mask;
        while let Some((sig, shared)) = self.select_pending(eligible) {
            eligible &= !(1u64 << (sig - 1));
            if matches!(sig, 3..=8 | 11 | 24 | 25 | 31) {
                continue;
            }
            let action = get(sig);
            if disposition(sig, action) == Disposition::Terminate {
                return Some((sig, shared, action));
            }
        }
        None
    }
}

pub fn discard_opposing(signal: u32, mut discard: impl FnMut(u32)) {
    match signal {
        18 => {
            for stop in 19..=22 {
                discard(stop);
            }
        }
        19..=22 => discard(18),
        _ => {}
    }
}

/// Signals whose generation changes group state or discards opposing
/// pending records. Other senders synchronize on the mailbox and sighand.
pub fn group_transition(signal: u32) -> bool {
    matches!(signal, 9 | 18..=22)
}
