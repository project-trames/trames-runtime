// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic EL1 process timers. Absolute counter deadlines share CNTV with
//! preemption, memory recalls and blocking waits. No host clock or worker.
use crate::schedule::Slots;
use crate::{irq, memory, schedule::family, time};
use core::{
    cell::RefCell,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::Duration,
};
use trames_kernel::timers::{Arm, Input, State};

#[derive(Default)]
struct Timers {
    expired: u8,
    timers: [State; 3],
    user: Duration,
    prof: Duration,
}
impl Timers {
    fn clock(&self, which: usize, now: Duration) -> Duration {
        match which {
            0 => now,
            1 => self.user,
            _ => self.prof,
        }
    }
    fn cpu_deadline(&self, ticks: u64) -> Option<u64> {
        [1, 2]
            .into_iter()
            .filter_map(|i| {
                let left = self.timers[i]
                    .deadline()?
                    .saturating_sub(self.clock(i, Duration::ZERO));
                Some(time::after(ticks, left))
            })
            .min()
    }
}
struct Table {
    banks: Slots<Option<Timers>>,
    real: Option<u64>,
    // Some only while a task runs. An EL1 sample stops at handoff, never
    // at the end of a blocking wait or a later task's return to EL0.
    running: Option<(usize, Duration)>,
}
struct Local(RefCell<Table>);
// SAFETY: dynamic images run on vCPU 0 with EL1 IRQs masked. No borrow
// crosses delivery, user access, WFI or a scheduler handoff.
unsafe impl Sync for Local {}
static TABLE: Local = Local(RefCell::new(Table {
    banks: Slots::new([const { None }; 16]),
    real: None,
    running: None,
}));
#[no_mangle]
static CPU_INTERVALS: AtomicBool = AtomicBool::new(false);

impl Table {
    fn refresh(&mut self, now: Duration, ticks: u64) {
        self.real = self
            .banks
            .iter()
            .flatten()
            .filter_map(|b| b.timers[0].deadline())
            .min()
            .map(|d| time::after(ticks, d.saturating_sub(now)));
        let cpu = self
            .banks
            .iter()
            .flatten()
            .any(|b| b.timers[1..].iter().any(|s| s.deadline().is_some()));
        if !cpu {
            self.running = None;
        }
        CPU_INTERVALS.store(cpu, Relaxed);
        irq::interval_deadline(self.real.unwrap_or(0));
    }
    fn charge(&mut self, now: Duration, user: bool) {
        if let Some((bank, at)) = self.running {
            let delta = now.saturating_sub(at);
            if let Some(b) = &mut self.banks[bank] {
                if user {
                    b.user += delta;
                }
                b.prof += delta;
            }
            self.running = Some((bank, now));
        }
    }
}

pub fn enter() {
    if CPU_INTERVALS.load(Relaxed) {
        TABLE.0.borrow_mut().charge(time::monotonic(), true);
    }
}
pub fn suspend() {
    if CPU_INTERVALS.load(Relaxed) {
        let mut table = TABLE.0.borrow_mut();
        table.charge(time::monotonic(), false);
        table.running = None;
        irq::interval_deadline(table.real.unwrap_or(0));
    }
}
#[no_mangle]
extern "C" fn resume_intervals() {
    let (now, ticks) = time::sample(1);
    let mut table = TABLE.0.borrow_mut();
    table.charge(now, false);
    let bank = memory::bank();
    table.running = Some((bank, now));
    let cpu = table.banks[bank]
        .as_ref()
        .and_then(|b| b.cpu_deadline(ticks));
    irq::interval_deadline(cpu.into_iter().chain(table.real).min().unwrap_or(0));
}

pub fn real_pending() -> bool {
    TABLE.0.borrow().real.is_some()
}
pub(crate) fn prepare(id: usize) -> Result<(), u32> {
    TABLE.0.borrow_mut().banks.ensure(id, || None)
}
pub(crate) fn shutdown() {
    TABLE.0.borrow_mut().banks = Slots::new([const { None }; 16]);
}
pub fn release() {
    let mut table = TABLE.0.borrow_mut();
    if table.banks[memory::bank()].take().is_some() {
        let (now, ticks) = time::sample(1);
        table.refresh(now, ticks);
    }
}

pub fn expire() {
    let count = {
        let mut table = TABLE.0.borrow_mut();
        let (now, ticks) = time::sample(1);
        table.charge(now, false);
        for i in 0..table.banks.len() {
            let Some(b) = &mut table.banks[i] else {
                continue;
            };
            for i in 0..3 {
                let sample = b.clock(i, now);
                let t = &mut b.timers[i];
                if t.deadline().is_some_and(|d| t.expire(d, sample)) {
                    b.expired |= 1 << i;
                }
            }
        }
        table.refresh(now, ticks);
        table.banks.len()
    };
    // Deliver outside the table borrow without allocating on the IRQ path.
    for bank in 0..count {
        let mask = TABLE.0.borrow_mut().banks[bank]
            .as_mut()
            .map_or(0, |t| core::mem::take(&mut t.expired));
        if mask == 0 {
            continue;
        }
        for (i, sig) in [14, 26, 27].into_iter().enumerate() {
            if mask & (1 << i) != 0 {
                family::timer_signal(bank, sig);
            }
        }
    }
}

pub fn call(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let Input::Interval(new) = Input::parse(
        number,
        args,
        |at| {
            let mut data = [0; 32];
            memory::read(at, &mut data)?;
            Ok(data)
        },
        |_| unreachable!(),
    )?
    else {
        unreachable!()
    };
    let which = args[0] as u32 as usize;
    if which > 2 {
        return Err(22);
    }
    let out = if number == 102 { args[1] } else { args[2] };
    let prior = {
        let (now, ticks) = time::sample(1);
        let mut table = TABLE.0.borrow_mut();
        table.charge(now, false);
        let entry = &mut table.banks[memory::bank()];
        let prior = entry
            .as_ref()
            .map(|b| b.timers[which].read(b.clock(which, now), false, Duration::from_micros(1)))
            .unwrap_or_default();
        if let Some(times) = new {
            let setting = if which == 0 {
                times.real()
            } else {
                times.bounded()
            };
            let b = entry.get_or_insert_with(Timers::default);
            let arm = Arm::new(setting, b.clock(which, now), None)?;
            b.timers[which].set(arm)?;
            table.refresh(now, ticks);
        }
        prior
    };
    // The setting survives a failed old-value copy, including overlapping buffers.
    if number == 102 || out != 0 {
        memory::store(out, &prior.encode(true))?;
    }
    Ok(0)
}
