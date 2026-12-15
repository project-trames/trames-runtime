// SPDX-License-Identifier: GPL-3.0-or-later
//! The boot processor publishes one immutable clock epoch. Checkpoint
//! restore retains it with the counter values and absolute timer deadlines.
use core::time::Duration;
use trames_kernel::{clock::CounterEpoch, Published};

static EPOCH: Published<CounterEpoch> = Published::new();

pub fn init(hz: u64, start: u64, wall_ns: u64) {
    let Some(epoch) = CounterEpoch::new(start, hz, wall_ns) else {
        super::finish(0xbadc);
    };
    assert!(EPOCH.set(epoch).is_ok());
}

#[inline]
pub fn epoch() -> &'static CounterEpoch {
    EPOCH.get().expect("clock initialized before task entry")
}

#[unsafe(no_mangle)]
pub fn trames_guest_clock(wall: bool) -> Duration {
    epoch().sample(super::time::counter(), wall)
}
