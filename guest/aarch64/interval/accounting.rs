// SPDX-License-Identifier: GPL-3.0-or-later
//! Execution ownership follows the active task and its thread group,
//! independent of address-space borrowing and file-table sharing.
use super::*;

#[derive(Clone, Copy, Default)]
pub(crate) struct Accounts {
    pub own: Usage,
    pub children: Usage,
}
impl Accounts {
    pub fn total(self) -> Usage {
        let mut total = self.own;
        total.include(self.children);
        total
    }
}

impl Table {
    #[inline]
    pub(super) fn update(&mut self, task: usize, bank: usize, change: impl Fn(&mut Usage)) {
        change(&mut self.tasks[task]);
        change(&mut self.groups[bank].own);
    }
}

pub(crate) fn init() {
    prepare(0).expect("initial process accounting");
    prepare_task(0).expect("initial thread accounting");
    resume_kernel();
    CPU_WINDOW.returned.store(irq::ticks(), Relaxed);
    CPU_WINDOW.mode.store(1, Relaxed);
}
pub(crate) fn prepare_task(task: usize) -> Result<(), u32> {
    let mut t = TABLE.0.borrow_mut();
    t.tasks.ensure(task, Usage::default)?;
    t.tasks[task] = Usage::default();
    Ok(())
}
pub(crate) fn exec_peak() {
    let peak = memory::peak(memory::owner_id());
    let mut t = TABLE.0.borrow_mut();
    let own = &mut t.groups[memory::bank()].own;
    own.peak_bytes = own.peak_bytes.max(peak);
}
pub(crate) fn fault(major: bool) {
    let mut table = TABLE.0.borrow_mut();
    // Boot, detached address-space teardown and idle have no issuer.
    if table.running.is_none() {
        return;
    }
    table.update(schedule::slot(), memory::bank(), |u| {
        if major {
            u.major += 1;
        } else {
            u.minor += 1;
        }
    });
}
pub(crate) fn switched(voluntary: bool) {
    TABLE
        .0
        .borrow_mut()
        .update(schedule::slot(), memory::bank(), |u| {
            if voluntary {
                u.voluntary += 1;
            } else {
                u.involuntary += 1;
            }
        });
}
pub(crate) fn block_io(slot: usize, bank: usize, write: bool, n: usize) {
    TABLE.0.borrow_mut().update(slot, bank, |u| {
        if write {
            u.written_bytes += n as u64;
        } else {
            u.read_bytes += n as u64;
        }
    });
}
pub(crate) fn reap(usage: Usage) {
    TABLE.0.borrow_mut().groups[memory::bank()]
        .children
        .include(usage);
}
pub(crate) fn process(bank: usize) -> Accounts {
    let mut table = TABLE.0.borrow_mut();
    table.charge(irq::ticks());
    table.groups[bank]
}
pub(crate) fn thread(slot: usize) -> Usage {
    let mut table = TABLE.0.borrow_mut();
    table.charge(irq::ticks());
    table.tasks[slot]
}
pub(crate) fn query(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let bank = memory::bank();
    let mut op = trames_kernel::query::Snapshot::accounted(
        number,
        args,
        |_| unreachable!(),
        || {
            let g = process(bank);
            g.own.times(&g.children)
        },
        |scope| {
            let group = process(bank);
            if scope == Scope::Children {
                return group.children;
            }
            let mut sample = if scope == Scope::Thread {
                TABLE.0.borrow().tasks[schedule::slot()]
            } else {
                group.own
            };
            sample.peak_bytes = group.own.peak_bytes.max(memory::peak(memory::owner_id()));
            sample
        },
    )?;
    crate::process::result(op.advance(&mut crate::process::User, time::monotonic))
}
