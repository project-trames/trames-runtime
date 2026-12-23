// SPDX-License-Identifier: GPL-3.0-or-later
//! Publish returned execution state to its original task; no guest operation runs here.
use super::*;
pub(super) struct Published {
    pub stats: crate::run_queue::Stats,
    pub groups: Vec<Arc<trames_kernel::task_control::Group>>,
}
pub(super) fn publish<C: Cpu>(
    p: &mut Process<C>,
    mut done: crate::workers::Done<C>,
    instructions: u64,
) -> Published {
    Kernel::<C>::log_worker_diagnostics(p, &done);
    p.linux.vfs.sync_task_namespaces();
    done.cpu.transfer_to(&mut p.cpu);
    p.trace = core::mem::take(&mut done.trace);
    p.entry = core::mem::take(&mut done.entry);
    p.signals.finish_io();
    p.state = if let Some(compile) = done.gpu_pending.take() {
        State::Gpu {
            retired: true,
            compile,
            instructions,
        }
    } else if let Some(call) = done.io.call() {
        let state = State::Blocked(call.number, call.args);
        p.io = core::mem::take(&mut done.io);
        #[cfg(all(test, trames_interpreter_conformance))]
        p.serial_entry();
        state
    } else {
        done.waiting.take().map_or(State::Ready, |w| match w {
            crate::run_queue::WaitState::Custody(_) | crate::run_queue::WaitState::Cgroup(_) => {
                State::Ready
            }
            crate::run_queue::WaitState::OwnerEvent => {
                core::mem::replace(&mut p.state, State::Ready)
            }
            wait => State::Waiting(wait),
        })
    };
    p.last_cpu = done.stats.worker;
    p.cpu_time += done.stats.elapsed;
    if let Some(status) = done.thread_exit {
        p.state = State::Zombie(status);
    }
    let group = p.signals.io.lifecycle().clone();
    let mut groups = core::mem::take(&mut done.exit_groups);
    if group.termination().is_some() {
        groups.push(group);
    }
    Published {
        stats: core::mem::take(&mut done.stats),
        groups,
    }
}
