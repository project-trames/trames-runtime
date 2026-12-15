// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic EL1 process timers. Absolute counter deadlines share CNTV with
//! preemption, memory recalls and blocking waits. No host clock or worker.
use crate::schedule::{self, Slots};
use trames_kernel::usage::{Scope, Usage};

mod accounting;
use crate::{irq, memory, schedule::family, time};
pub(crate) use accounting::*;
use core::{
    cell::RefCell,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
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
    tasks: Slots<Usage, 0>,
    groups: Slots<Accounts, 0>,
    real: Option<u64>,
    // Some only while a task runs. An EL1 sample stops at handoff, never
    // at the end of a blocking wait or a later task's return to EL0.
    running: Option<(usize, u64)>,
}
struct Local(RefCell<Table>);
// SAFETY: dynamic images run on vCPU 0 with EL1 IRQs masked. No borrow
// crosses delivery, user access, WFI or a scheduler handoff.
unsafe impl Sync for Local {}
static TABLE: Local = Local(RefCell::new(Table {
    banks: Slots::new([const { None }; 16]),
    tasks: Slots::new([]),
    groups: Slots::new([]),
    real: None,
    running: None,
}));
// Shared only with the masked exception entry/return assembly on the
// dynamic CPU. Static SMP only reads mode (zero). No atomic RMW needed.
#[repr(C, align(32))]
struct Window {
    mode: AtomicU64, // 1 for accounting, 2 when a CPU timer also needs rearming
    returned: AtomicU64,
    user_ticks: AtomicU64,
}
const _: () = assert!(
    core::mem::offset_of!(Window, returned) == 8 && core::mem::offset_of!(Window, user_ticks) == 16
);
#[no_mangle]
static CPU_WINDOW: Window = Window {
    mode: AtomicU64::new(0),
    returned: AtomicU64::new(0),
    user_ticks: AtomicU64::new(0),
};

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
        CPU_WINDOW.mode.store(1 + u64::from(cpu), Relaxed);
        irq::interval_deadline(self.real.unwrap_or(0));
    }
    // All samples since the last flush belong to one task. Account user
    // time from EL0 boundaries and the remainder as kernel time. Keep the
    // two divisions and all task lookup off the ordinary syscall path.
    fn charge(&mut self, ticks: u64) {
        if let Some((bank, at)) = self.running {
            let total = ticks.saturating_sub(at);
            let raw = CPU_WINDOW.user_ticks.load(Relaxed).min(total);
            CPU_WINDOW.user_ticks.store(0, Relaxed);
            let delta = Duration::from_nanos(time::counter_ns(total));
            let user = Duration::from_nanos(time::counter_ns(raw));
            self.update(schedule::slot(), bank, |u| {
                u.cpu += delta;
                u.system += delta - user;
            });
            if let Some(b) = &mut self.banks[bank] {
                b.user += user;
                b.prof += delta;
            }
            self.running = Some((bank, ticks));
        }
    }
}

pub fn suspend() {
    if CPU_WINDOW.mode.load(Relaxed) != 0 {
        let mut table = TABLE.0.borrow_mut();
        table.charge(irq::ticks());
        table.running = None;
        irq::interval_deadline(table.real.unwrap_or(0));
    }
}
pub fn resume_kernel() {
    TABLE.0.borrow_mut().running = Some((memory::bank(), irq::ticks()));
}
#[no_mangle]
extern "C" fn resume_intervals() {
    let ticks = irq::ticks();
    let mut table = TABLE.0.borrow_mut();
    table.charge(ticks);
    let cpu = table.banks[memory::bank()]
        .as_ref()
        .and_then(|b| b.cpu_deadline(ticks));
    irq::interval_deadline(cpu.into_iter().chain(table.real).min().unwrap_or(0));
}

pub fn real_pending() -> bool {
    TABLE.0.borrow().real.is_some()
}
pub(crate) fn prepare(id: usize) -> Result<(), u32> {
    let mut t = TABLE.0.borrow_mut();
    t.groups.ensure(id, Accounts::default)?;
    t.banks.ensure(id, || None)
}
pub(crate) fn shutdown() {
    CPU_WINDOW.mode.store(0, Relaxed);
    let mut t = TABLE.0.borrow_mut();
    t.tasks = Slots::new([]);
    t.groups = Slots::new([]);
    t.banks = Slots::new([const { None }; 16]);
}
pub fn release() -> Accounts {
    let mut table = TABLE.0.borrow_mut();
    if table.banks[memory::bank()].take().is_some() {
        let (now, ticks) = time::sample(1);
        table.refresh(now, ticks);
    }
    let mut stats = core::mem::take(&mut table.groups[memory::bank()]);
    stats.own.peak_bytes = stats.own.peak_bytes.max(memory::peak(memory::owner_id()));
    stats
}

pub fn expire() {
    let count = {
        let mut table = TABLE.0.borrow_mut();
        let (now, ticks) = time::sample(1);
        table.charge(ticks);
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
        table.charge(ticks);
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
