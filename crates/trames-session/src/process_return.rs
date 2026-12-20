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
    p.cpu = core::mem::take(&mut done.cpu);
    p.trace = core::mem::take(&mut done.trace);
    p.entry = core::mem::take(&mut done.entry);
    p.signals.finish_io();
    let (transfer, mut call) = match core::mem::take(&mut done.io) {
        crate::run_queue::Io::Armed(wait) => (Some(wait), None),
        crate::run_queue::Io::Idle => (None, None),
        crate::run_queue::Io::Retry(call) => (None, Some(call)),
    };
    p.retain_worker_flock(call.as_mut());
    p.file_entry = call
        .as_ref()
        .filter(|call| call.held.file.is_some() || call.held.file_checkpoint.is_some())
        .map(|call| (p.cpu.program_counter(), call.number, call.args));
    p.state = if let Some(compile) = done.gpu_pending.take() {
        State::Gpu {
            retired: true,
            peer_instructions: compile.peer_instructions,
            job: compile.job,
            pc: compile.call.pc,
            operation: compile.call.operation,
            began: compile.began,
            instructions,
        }
    } else if let Some(wait) = transfer {
        let state = State::Blocked(wait.number, wait.args);
        p.byte_wait = Some(*wait);
        state
    } else if let Some(call) = call {
        p.held_io = call.held;
        if matches!(call.number, 63..=66 | 202 | 203 | 242) {
            p.socket_deadline = call.deadline;
        } else {
            p.poll_deadline = call.deadline;
        }
        State::Blocked(call.number, call.args)
    } else {
        if !matches!(done.waiting, Some(crate::run_queue::WaitState::OwnerEvent)) {
            p.poll_deadline = None;
        }
        done.waiting.take().map_or(State::Ready, |w| match w {
            crate::run_queue::WaitState::Futex { wait, deadline } => {
                State::Futex { wait, deadline }
            }
            crate::run_queue::WaitState::ClockSleep(wait) => State::ClockSleep(wait),
            crate::run_queue::WaitState::Sleep {
                deadline,
                remaining,
            } => State::Sleep(deadline, remaining),
            crate::run_queue::WaitState::Signal(wait) => State::Signal(wait),
            crate::run_queue::WaitState::Child(wait) => State::Child(wait),
            crate::run_queue::WaitState::Delivery(wait) => State::Delivery(wait),
            crate::run_queue::WaitState::Namespace(wait) => State::Namespace(wait),
            crate::run_queue::WaitState::Policy(wait) => State::Policy(wait),
            crate::run_queue::WaitState::Barrier(wait) => State::Barrier(wait),
            crate::run_queue::WaitState::Page(wait, _) => State::Page(wait),
            crate::run_queue::WaitState::Custody(_) | crate::run_queue::WaitState::Cgroup(_) => {
                State::Ready
            }
            crate::run_queue::WaitState::Completion(wait) => {
                State::Completion(wait.release.clone())
            }
            crate::run_queue::WaitState::OwnerEvent => {
                core::mem::replace(&mut p.state, State::Ready)
            }
        })
    };
    p.last_cpu = done.worker;
    p.cpu_time += done.elapsed;
    if let Some(status) = done.thread_exit {
        p.state = State::Zombie(status);
    }
    let group = p.signals.io.lifecycle().clone();
    let mut groups = core::mem::take(&mut done.exit_groups);
    if group.termination().is_some() {
        groups.push(group);
    }
    Published {
        stats: done.take_stats(),
        groups,
    }
}
