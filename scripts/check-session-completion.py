#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Keep terminal lifecycle completion out of the legacy guest-dispatch protocol."""
from pathlib import Path
import re

root = Path(__file__).resolve().parents[1]
source = root / 'crates/trames-session/src'
import runpy
production = runpy.run_path(str(Path(__file__).with_name('production-source.py')))['production']

# Production admission is one-way: there is no provider or generic handoff.
for path in source.rglob('*.rs'):
    if path.name.startswith('.') or path.name.endswith('_tests.rs'):
        continue
    text = production(path.read_text())
    assert not re.search(r'\.(?:handoff|missing_capability|bind_owner)\(|\bMissing\b', text), path
    assert not re.search(r'\b(?:pending_cpu|pending_accounted|pending_entry|seccomp_entry|resumed_policy)\b', text), path
    # The outer public Runtime is moved once when entering a Session. Inside
    # it a transfer must not construct a dummy CPU in the former owner.
    assert not re.search(r'\bmem::take\(\s*&mut\s+(?!runtime\.)[\w.]+\.cpu\s*\)', text), path
control = production((source / 'execution_control.rs').read_text())
assert not re.search(r'fn (?:suspend|handoff|missing_capability)\b|\bHANDOFF\b', control)
queue = production((source / 'run_queue.rs').read_text())
assert 'self.control.closing()' in queue.split('pub fn join(&self)', 1)[1].split('fn test_handoff', 1)[0]
cold = production((source / 'process_lifecycle_dispatch.rs').read_text())
assert 'crate::syscall_dispatch::execute(' in cold and '&mut p.memory' in cold
assert 'progress_original(' in cold and 'start_original_poll(' in cold and 'start_original_byte(' in cold
assert not re.search(r'Kernel::new|Kernel\s*\{|processes\.clone|GuestOutput', cold)
for path in (root / 'crates/trames-linux/src').rglob('*.rs'):
    if path.name.startswith('.'):
        continue
    assert not re.search(r'fn (?:require_owner|owner_required|uring_requires_owner(?:_for)?)\b', path.read_text()), path
linux = (root / 'crates/trames-linux/src/lib.rs').read_text()
assert not re.search(r'fn host_memory\(', linux)
workers = production((source / 'workers.rs').read_text())
assert 'crate::syscall_dispatch::execute_deferred(' in workers
# An accepted operation has one owner, regardless of whether its current
# executor has armed a wake target. A wake must not snapshot a second call.
for body in (workers, queue, cold):
    assert not re.search(r'\b(?:job|done|self)\.retry\b|\bsaved_call\b', body)
assert 'impl From<PendingIo> for IoCall' in (
    root / 'crates/trames-linux/src/direct/accepted.rs').read_text()
# Workers retain their native register owner; cold original-mm custody passes
# a complete input bank. Both entry adapters must keep the same syscall body.
dispatch = production((source / 'syscall_dispatch.rs').read_text())
entries = dispatch.split('fn execution_state<', 1)[0]
assert entries.count('execute_user(') == 2
complete, deferred = entries.split('fn execute_deferred<', 1)
for adapter, bank in [(complete, 'None'), (deferred, 'Some(engine)')]:
    arguments = re.sub(r'\s+', '', adapter)
    assert re.search(r'execute_user\(job,memory,epoch,index,result,' + re.escape(bank) + r',?\)', arguments)
assert dispatch.count('fn execute_user<') == 1

# Both execution adapters and every direct producer publish once to the
# original task. A stopped operation must not be a synchronous return payload.
def task_contract(dispatch, workers, cold, queue, local, direct, futex, files):
    step = dispatch.split('struct Step {', 1)[1].split('}', 1)[0]
    assert not re.search(r'\b(?:PendingIo|WaitState|IoCall|IoAttempt|io|waiting)\b', step)
    assert not re.search(r'\bstep\s*\.\s*(?:io|waiting)\b', workers + cold)
    assert dispatch.count('IoAttempt::Blocked(') == 1
    assert re.search(r'job\.io\s*=\s*Io::Armed\(wait\)', dispatch)
    assert 'job.io.waiting().is_some()' in dispatch and 'job.waiting.is_some()' in dispatch
    assert 'action = step.action;' in workers and 'step.action.is_some()' in cold
    assert 'returned = Some((job, action))' in workers
    assert not re.search(r'\b(?:registry|native_cache)\.metrics\b', workers)
    assert 'native_cache.worker(&mut job.stats.native)' in workers
    assert not re.search(r'\bepoch\.park_(?:io|hardware|gpu|maintenance)\b', workers)
    assert not re.search(r'\b(?:parked|parked_gpu|parked_hardware)\s*=', workers)
    assert 'returned: Option<(Box<Job<C>>, Return)>' in queue
    assert 'fn return_task(' in queue
    for kind in ('Wait', 'Io', 'Gpu', 'Hardware', 'Maintenance'):
        assert 'Return::' + kind in queue
    assert not re.search(r'fn park_io\([^)]*PendingIo', queue)
    assert 'self.rotate(slot, job, action,' in queue
    assert 'self.runnable' in queue and 'self.lanes[' in local
    assert not re.search(r'\bq\.(?:runnable|parked)\b', queue)
    assert 'self.deliver(ticket.pid, WakeSource::Futex(ticket)' in queue
    deliver = local.split('fn deliver(', 1)[1].split('fn rotate(', 1)[0]
    assert 'self.sleepers.for_pid(pid)' in deliver and 'self.lanes[' in deliver
    assert 'self.queues.lock()' not in deliver
    assert not re.search(r'\bq\.ready\b|\bready:\s*(?:alloc::collections::)?VecDeque', queue)
    rotate = local.split('fn rotate(', 1)[1].split('fn bind_cpu(', 1)[0]
    assert 'self.lanes[' in rotate and 'self.queues.lock()' not in rotate
    assert '.insert_directed(pid, current)' in rotate
    assert 'self.park_local(slot, job, action,' in queue
    idle, park = re.sub(r'\s+', '', local.split('fn control_idle(', 1)[1]).split('fnpark_local(', 1)
    assert 'self.sleepers.for_pid(pid)' in park and 'self.wake_lane(' in deliver
    for path in (idle, park):
        assert 'self.sleep_lane(' in path and 'self.resume_local(' in path
        assert 'self.queues.lock()' not in path
    resume = park.split('fnresume_local(', 1)[1]
    assert 'domain.admit_local()' in resume and 'self.running_slots.try_local_change(slot,true)' in resume
    assert 'q.sleeping_slots' not in queue and 'fn selected_return(' not in queue
    attempt = direct.split('enum IoAttempt {', 1)[1].split('}', 1)[0]
    assert 'Blocked(PendingIo)' in attempt
    assert not re.search(r'\(\s*(?:Parked|RetainedSocket|RetainedByte)\s*\)', attempt)
    assert not re.search(r'\b(?:Checked|memory\.check)\b', futex)
    assert not re.search(r'(?:Box\s*<\s*(?:FileCopy|StreamTransfer)\s*>|retain_output_inputs\b)', files['file_work.rs'])
    assert not re.search(r'\bcloexec\s*:\s*false\.into\(', files['file_work/context.rs'])
    for file, code in files.items():
        assert not re.search(r'\bVfs\s*::\s*empty\s*\(', code), file

crates = root / 'crates'
local = production((source / 'run_queue/local.rs').read_text())
direct = production((crates / 'trames-linux/src/direct.rs').read_text())
futex = production((crates / 'trames-kernel/src/futex/entry/legacy.rs').read_text())
files = {name: production((crates / 'trames-vfs/src' / name).read_text())
         for name in ('file_work.rs', 'file_work/context.rs', 'path_queries.rs', 'proc_file.rs', 'proc_source.rs', 'storage.rs')}
args = dict(dispatch=dispatch, workers=workers, cold=cold, queue=queue, local=local,
            direct=direct, futex=futex, files=files)
task_contract(**args)

# A user page miss keeps its original operand. Only independently executing
# work may create a service receipt. Moving an armed request must also retire
# the old notification target.
def operand_contract(direct, accepted, suspension, files):
    parked = direct.split('struct Parked {', 1)[1].split('}', 1)[0]
    assert 'call: IoCall' in parked
    assert not re.search(r'\b(?:args|number|held|target|byte|message|poll|socket|file|binder|aio):', parked)
    resources = accepted.split('struct IoResources {', 1)[1].split('}', 1)[0]
    assert 'request: IoRequest' in resources and 'Option<' not in resources
    assert 'pub enum IoRequest {' in accepted
    receipt = files.split('struct FilePending {', 1)[1].split('}', 1)[0]
    assert not re.search(r'\b(?:input|copyout|FileCopyout|Accepted)\b', receipt)
    for name in ('park_input', 'deliver_copyout', 'park_resource_input'):
        body = files.split('fn ' + name + '(', 1)[1].split('\n    }', 1)[0]
        assert 'TaskCopy::' in body and 'FilePending' not in body and 'FileResult' not in body
    sleep = suspension.split('fn suspend_task(', 1)[1].split('move |next|', 1)[0]
    for op in ('Copy', 'Byte', 'Message', 'Flock', 'Record'):
        assert 'IoRequest::' + op + '(' in sleep
    assert not re.search(r'IoRequest::(?:Aio|Uring|Binder)\(', sleep)
    assert 'fn cancel_copies(self)' in suspension

operands = [direct] + [production((crates / 'trames-linux/src/direct' / name).read_text())
                       for name in ('accepted.rs', 'suspension.rs', 'file.rs')]
operand_contract(*operands)
for idx, marker, value in (
    (0, 'call: IoCall', 'call: IoCall, target: Weak<dyn IoWake>'),
    (1, 'request: IoRequest', 'request: IoRequest, byte: Option<RetainedByte>'),
    (2, 'IoRequest::Copy(', 'IoRequest::Aio('),
    (2, 'fn cancel_copies(self)', 'fn cancel_copies(&self)'),
    (3, 'struct FilePending {', 'struct FilePending { input: Option<Accepted>,'),
    (3, 'fn park_input(', 'fn park_input( FilePending::new('),
    (3, 'fn deliver_copyout(', 'fn deliver_copyout( FileResult::default('),
):
    modified = operands.copy()
    modified[idx] = modified[idx].replace(marker, value)
    try:
        operand_contract(*modified)
    except AssertionError:
        continue
    raise AssertionError('duplicate I/O ownership accepted: ' + value)
print('Single-owner I/O and cancellation verified with 7 negative controls')

# Exercise the rejection paths using in-memory copies, never the working tree.
for field, damaged in (
    ('dispatch', dispatch.replace('struct Step {', 'struct Step { io: Option<PendingIo>,')),
    ('workers', workers + '\nlet pending = step.io;'),
    ('workers', workers + '\nstats.native.merge(core::mem::take(&mut registry.metrics));'),
    ('files', {**files, 'file_work.rs': 'transfer: Box<FileCopy>,'}),
    ('files', {**files, 'file_work/context.rs': 'cloexec: false.into(),'}),
    ('cold', cold + '\nlet pending = step.waiting;'),
    ('workers', workers + '\nepoch.park_gpu(job, pending);'),
    ('queue', queue.replace('returned: Option<(Box<Job<C>>, Return)>', 'returned: Option<(Box<Job<C>>, Option<WaitState>)>')),
    ('queue', queue + '\nq.ready.push_back(job);'),
    ('local', local.replace('fn rotate(', 'fn rotate( self.queues.lock() ')),
    ('local', local.replace('fn deliver(', 'fn deliver( self.queues.lock() ')),
    ('local', local.replace('fn park_local(', 'fn park_local( self.queues.lock() ')),
    ('local', local.replace('fn control_idle(', 'fn control_idle( self.queues.lock() ')),
    ('local', local.replace('self.resume_local(', 'self.pick(', 1)),
    ('local', local.replace('domain.admit_local()', 'true')),
    ('local', local.replace('self.running_slots.try_local_change(slot, true)', 'true')),
    ('local', local.replace('self.wake_lane(', 'self.notify_slot(')),
    ('queue', queue + '\nq.sleeping_slots |= 1;'),
    ('queue', queue + '\nq.parked.insert(pid, job);'),
    ('local', local.replace('.insert_directed(pid, current)', '.insert(pid, current)')),
    ('direct', direct.replace('Blocked(PendingIo)', 'Blocked(Parked)')),
    ('futex', futex + '\nmemory.check(address);'),
    ('files', {**files, 'file_work.rs': 'let mut temporary = Vfs::empty(fs);'}),
):
    try:
        task_contract(**{**args, field: damaged})
    except AssertionError:
        continue
    raise AssertionError('old task execution route passed: ' + field)
print('Task execution verified: common reply, original waits, CPU queues and 23 negative controls')
# An unbound wake or a retirement is owned by its original registration.
# A cold executor may claim ready work and its own memory domains only.
def completion_routes(inbox, adapter, groups, exits, queue):
    assert 'Completions<' in inbox and 'Completions<' in exits
    assert not re.search(r'\b(?:ControlMutex|ControlRwLock|wait_control)\b', inbox + adapter + groups)
    assert not re.search(r'\bBTreeMap\b|\.release\(signal\)', inbox)
    assert not re.search(r'\bretirement_notified\b|\bq\.finished\b', queue)
    assert not re.search(r'\b(?:take_retirements|publish_retirements)\b|retiring\.lock\(', exits)
    assert 'self.retiring.claim(id)' in exits
    assert 'self.retiring.resources.prepare(' in re.sub(r'\s+', '', exits)

routes = [production(path.read_text()) for path in (
    crates / 'trames-kernel/src/futex/ready.rs', source / 'futex.rs', source / 'exit_groups.rs',
    source / 'process_lifecycle_retirement.rs', source / 'run_queue.rs')]
completion_routes(*routes)
for index, old in enumerate(('waiting: BTreeMap<usize, Batch<T>>', 'ready: ControlMutex<Ready>',
                             'groups: ControlMutex<Groups>', 'self.retiring.lock().unwrap()',
                             'q.retirement_notified = true;')):
    damaged = routes.copy()
    damaged[index] += '\n' + old
    try:
        completion_routes(*damaged)
    except AssertionError:
        continue
    raise AssertionError('old completion route passed: ' + old)
print('Completion routing verified: original registration, mm selection and 5 negative controls')

# Completion selection and CPU placement are separate ownership decisions.
# A release selects an exact registration. Only the coordinator's genuine
# stop, activation or contention paths can recover an unplaced task.
def original_routes(queue, local, checkpoints, domains, lifecycle, receipts, task, execution, resources, launches, layouts):
    assert not re.search(r'\bcustody_waits\b|\bReservations\b', queue + local + checkpoints)
    assert 'ResourceQueue<Checkpoint<C>>' in checkpoints and 'receipt.submit(' in resources
    assert 'records.pop()' in ''.join(checkpoints.split()) and 'records.detach()' in checkpoints
    assert 'IoSubscription::timer_source' in resources and '.with_snapshot(' in resources
    assert 'ResourceQueue<Launch<C>>' in launches and 'ResourceQueue<PendingLayout>' in layouts
    assert 'ResourceQueue<WaitingHost>' in layouts and 'Requests<dyn trames_memory::SyncResource>' in layouts
    for driver in (launches, layouts):
        assert '.select_with(' in driver
        assert not re.search(r'\b(?:ControlMutex|BTreeMap|BTreeSet|State)\b|pending:\s*Vec<', driver)
    assert not re.search(r'\.sleepers\b|\.io_target\(', checkpoints)
    assert 'self.migrate_ready(signal)' in queue and 'self.migrate_running(slot, job)' in local
    migration = local.split('fn destination_lane(', 1)[1].split('fn deliver(', 1)[0]
    assert 'self.lanes[to].try_lock()' in migration and 'self.queues.lock()' not in migration
    assert 'source.unlink(index)' in migration and 'destination.push(job, to)' in migration
    assert 'self.interrupts.with_snapshot(' in domains and 'Slot<Option<Active<M>>>' in domains
    assert not re.search(r'\bControl(?:RwLock|Mutex)\b|\.interrupts\.lock\(', domains + receipts + execution)
    assert 'Slot<Option<Box<Report>>>' in lifecycle and 'reports.lock()' not in lifecycle
    affinity = task.split('pub fn affinity(', 1)[1].split('fn cpu_deadline_changed(', 1)[0]
    assert '.migrate(' in affinity and '.state.lock()' not in affinity
    assert 'departure: Option<Arc<W>>' in execution and 'self.departure.take()' in execution

paths = (source / 'run_queue/checkpoints.rs', source / 'run_queue/domains.rs',
         source / 'process_lifecycle.rs', source / 'run_queue/accepted.rs',
         source / 'run_queue/delivery.rs', crates / 'trames-kernel/src/task_control.rs',
         crates / 'trames-kernel/src/lifecycle/group/execution.rs',
         crates / 'trames-kernel/src/completion/queue.rs', source / 'process_host.rs',
         crates / 'trames-linux/src/file_layouts.rs')
checkpoints, domains, lifecycle, accepted, delivery, task, execution, resources, launches, layouts = (
    production(path.read_text()) for path in paths)
owners = [queue, local, checkpoints, domains, lifecycle, accepted + delivery, task, execution, resources, launches, layouts]
original_routes(*owners)
damages = (
    (0, '', 'let waits = q.custody_waits;'),
    (1, '', 'let cpu = Reservations::default();'),
    (1, 'self.lanes[to].try_lock()', 'self.lanes[to].lock()'),
    (1, 'fn migrate_ready(', 'fn migrate_ready( self.queues.lock() '),
    (2, '.pop()', '.take()'),
    (2, '', 'epoch.sleepers.for_pid(pid);'),
    (3, 'self.interrupts.with_snapshot(', 'self.interrupts.lock('),
    (4, '', 'self.reports.lock();'),
    (5, '', 'call: ControlMutex<Slot<SignalCall>>,'),
    (6, 'pub fn affinity(', 'pub fn affinity( self.state.lock() '),
    (7, 'self.departure.take()', 'self.departure.clone()'),
    (8, 'IoSubscription::timer_source', 'IoSubscription::resource_wait'),
    (9, '', 'pending: Vec<Launch<C>>,'),
    (10, '', 'live: BTreeSet<u64>,'),
    (10, '.select_with(', '.select('),
)
for index, old, new in damages:
    attempt = owners.copy()
    attempt[index] = attempt[index].replace(old, new) if old else attempt[index] + new
    try:
        original_routes(*attempt)
    except AssertionError:
        continue
    raise AssertionError('reintroduced completion or placement owner passed: ' + new)
print(f'Original registrations, execution and migration verified with {len(damages)} negative controls')

process = production((source / 'process.rs').read_text())
# Execution and cold return must use the same accepted request and mask.
def ownership(process, admission, returned, handler, queue, parked):
    state = process.split('enum State {', 1)[1].split('pub(super) struct Continuation', 1)[0]
    assert 'Waiting(WaitState)' in state and re.search(r'use crate::run_queue::(?:\{[^}]*\b)?WaitState\b', process)
    task = process.split('struct Process<C: Cpu> {', 1)[1].split('\n}', 1)[0]
    assert re.search(r'\bio:\s*Io,', task)
    assert not re.search(r'\b(?:held_io|byte_wait|pending_open|flock_wait|poll_deadline|socket_deadline|file_entry)\s*:', task)
    assert 'job.io = core::mem::take(&mut p.io).close()' in admission
    assert 'p.io = core::mem::take(&mut done.io)' in returned
    assert not re.search(r'retain_worker_flock|take_io_call|\.into_call\(', admission + returned)
    assert not re.search(r'Wait::prepare\(|ChildWait::new\(', admission)
    assert not re.search(r'\b(?:Futex|Child|Signal|Page|Completion|Sigwait|PidfdWait|Suspend)\s*[(\{,]', state)
    assert 'State::Waiting(wait) => wait' in admission
    assert 'saved_wait_mask' not in handler + admission
    assert not re.search(r'args:\s*\[operation,\s*0,\s*0\]', admission)
    assert '.register(job.work.pid)' in queue
    assert not re.search(r'\bmembers:\s*BTreeSet<u32>', queue)
    for operation in ('insert_directed', 'insert', 'remove'):
        body = parked.split('pub fn ' + operation + '(', 1)[1].split('\n    }', 1)[0]
        assert not re.search(r'self\.slots\.(insert|remove)\(', body)

sources = dict(process=process, admission=production((source / 'process_dispatch.rs').read_text()),
               returned=production((source / 'process_return.rs').read_text()),
               handler=production((source / 'worker_syscalls.rs').read_text()), queue=queue,
               parked=production((crates / 'trames-kernel/src/parked.rs').read_text()))
ownership(**sources)
ownership_damages = [
        ('process', 'enum State {', 'enum State { Futex { },'),
        ('process', 'io: Io,', 'io: Io, byte_wait: Option<PendingIo>,'),
        ('process', 'io: Io,', 'held_io: IoResources,'),
        ('admission', 'core::mem::take(&mut p.io).close()', 'p.take_io_call(number, args)'),
        ('returned', 'core::mem::take(&mut done.io)', 'done.io.clone()'),
        ('returned', '', 'p.retain_worker_flock(call)'),
        ('admission', 'State::Waiting(wait) => wait', 'State::Waiting(wait) => reimport(wait)'),
        ('admission', '', 'ChildWait::new(Wait::prepare(pid, 260, args))'),
        ('handler', '', 'saved_wait_mask: Cell<Option<u64>>,'),
        ('queue', '', 'members: BTreeSet<u32>,'),
        ('parked', 'pub fn remove(', 'pub fn remove(self.slots.remove(')]
for key, old, bad in ownership_damages:
    try:
        ownership(**{**sources, key: sources[key].replace(old, bad, 1)})
    except AssertionError:
        continue
    raise AssertionError('duplicate task state accepted in ' + key)
print(f'Task ownership verified: one accepted wait and {len(ownership_damages)} negative controls')

# The same entry and suspension contract applies to every engine. Source
# checks catch bypasses which a successful single-CPU round trip can miss.
def task_stacks(worker, scheduler, stack, birth, exit_group):
    assert 'owner.kernel_stack.dispatch(' in worker
    turn = worker.split('owner.kernel_stack.dispatch(', 1)[1].split('returned=Some(', 1)[0]
    assert 'materialize_execution_state(' in turn and 'job.schedule(' in turn
    assert turn.rindex('materialize_execution_state(') < turn.index('drop(execution_guard)')
    assert turn.index('drop(execution_guard)') < turn.index('job.schedule(')
    assert '.kernel_stack.withdraw(' in scheduler
    assert scheduler.index('.kernel_stack.withdraw(') < scheduler.index('self.io.close(')
    assert 'WaitState::prepare_page(' in scheduler and 'PendingIo::suspend_task' in scheduler
    assert 'Stack::allocate(' not in stack.split('fntake(', 1)[1] + scheduler + worker
    assert 'cx.suspend(' in stack and 'finish(None)' in stack
    withdraw = stack.split('fnwithdraw<', 1)[1].split('structTurn<', 1)[0]
    assert 'self.take(true)' in withdraw and 'self.state.' not in withdraw
    assert 'prepare_task()?' in birth and 'task.kernel_stack.retire()' in exit_group

def compact(text):
    return re.sub(r'\s+', '', production(text))

stack_routes = list(map(compact, [workers, queue,
    (crates / 'trames-shared/src/kernel_stack/task.rs').read_text(),
    (source / 'process_birth.rs').read_text(),
    (crates / 'trames-kernel/src/task_control.rs').read_text()]))
task_stacks(*stack_routes)
stack_damage = [(0, 'owner.kernel_stack.dispatch('), (0, 'drop(execution_guard)'),
                (1, '.kernel_stack.withdraw('), (1, 'PendingIo::suspend_task'),
                (2, 'cx.suspend('), (2, 'finish(None)'), (2, 'self.take(true)'),
                (3, 'prepare_task()?'),
                (4, 'task.kernel_stack.retire()')]
for index, removed in stack_damage:
    broken = stack_routes.copy()
    broken[index] = broken[index].replace(removed, '')
    try:
        task_stacks(*broken)
    except (AssertionError, ValueError):
        continue
    raise AssertionError('task stack bypass accepted: ' + removed)
print(f'Task stack ownership and release verified with {len(stack_damage)} negative controls')

assert 'source execution cannot return guest work to the host' in process
mode = process.split('enum ExecutionMode {', 1)[1].split('}', 1)[0]
assert mode.strip() == 'Source,'
drive = process.split('    fn drive(', 1)[1].split('\n}\n', 1)[0]
assert not re.search(r'finish_slice|self\.call\(|State::Blocked|State::Sleep', drive)

control = (source / 'execution_control.rs').read_text()
assert 'phase < CLOSING' in control and 'phase.store(' not in control
completion = (source / 'process_lifecycle_completion.rs').read_text()
assert not re.search(r'\b(Kernel|GuestOutput|SliceOutcome::Syscall)\b|finish_slice|\.handoff\(', completion)
workers = (source / 'workers.rs').read_text()
assert re.search(r'Complete\(Arc<crate::run_queue::Epoch<C>>,\s*mpsc::Sender<\(\)>\)', workers)
process = (source / 'process.rs').read_text()
closed = production(process).split('        if control.closing() {', 1)[1]
assert not re.search(r'finish_slice|restore_worker_return|adopt_worker_return|process_exits|cancel_host_io_requests|\.drain\(', closed)
print('Session completion verified: source-only completion, original providers, no host-dispatched guest checkpoints')

# A release host cannot consume or dispatch a guest checkpoint at all.
assert not re.search(r'fn (?:vm_checkpoint|parallel_timeout(?:_for)?|call|call_with|finish_slice|pump_guest_ptys)\b', production(process))
for name in ('process_vm.rs', 'process_exit.rs', 'process_proc.rs', 'process_host.rs', 'futex.rs'):
    body = production((source / name).read_text())
    assert not re.search(r'\.unpark\(|Event(?:::[^:]+)?::(?:VmReady|Retired|Idle)', body), name
body = production((source / 'workers.rs').read_text())
events = body.split('enum Event<C: Cpu> {', 1)[1].split('}', 1)[0]
assert not re.search(r'\b(?:VmReady|Retired|Idle)\b', events)
linux = (root / 'crates/trames-linux/src/lib.rs').read_text()
assert 'control_poll_interval' not in linux
host = production((source / 'process_vm.rs').read_text()).split('fn wait_source(', 1)[1].split('fn cohort_live_control(', 1)[0]
assert 'wait.wait()' in host
assert not re.search(r'event_timeout|processes|vm_checkpoint|parallel_timeout|finish_slice', host)
print('Host wait verified: native events, no release checkpoint receiver, task scans or periodic control timer')

assert drive.count('io.finish_host()') == 1
assert drive.index('self.completed.take()') < drive.index('io.finish_host()') < re.search(r'\.flush_output\(', drive).start()
