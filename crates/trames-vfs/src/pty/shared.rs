// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared terminal queues and endpoint leases. Full PTY OFDs retain the real
//! devpts resources and original task/job-control signal authority.
use super::*;
use crate::readiness::Readiness;
use core::{sync::atomic::AtomicBool, sync::atomic::AtomicU32, sync::atomic::AtomicU8};
use trames_shared::{state::Slot, Custody, CustodyWrite};

/// Original caller authority captured for this byte/control attempt.
#[derive(Clone, Copy)]
pub struct TerminalAccess {
    pub session: u32,
    pub group: u32,
    pub controlling: Option<u32>,
    pub ignore_ttou: bool,
}

pub struct TerminalLock {
    // Master, slave and readiness snapshots may run on different CPUs.
    // Finish each in-memory update synchronously. Queue space, input and
    // job-control waits use the normal resource subscriptions after unlock.
    data: Custody<Terminal>,
    pub(super) readiness: Arc<Readiness>,
}
pub struct TerminalGuard<'a> {
    guard: Option<CustodyWrite<'a, Terminal>>,
    source: &'a TerminalLock,
    before: ([u64; 4], bool),
}
fn epochs(tty: &Terminal) -> ([u64; 4], bool) {
    (
        [
            tty.input_epoch,
            tty.input_space_epoch,
            tty.output_epoch,
            tty.output_space_epoch,
        ],
        tty.eof,
    )
}
impl TerminalLock {
    fn new(tty: Terminal) -> Self {
        Self {
            data: Custody::new(tty),
            readiness: Arc::default(),
        }
    }
    pub fn borrow(&self) -> TerminalGuard<'_> {
        self.borrow_mut()
    }
    pub fn borrow_mut(&self) -> TerminalGuard<'_> {
        self.guard(self.data.borrow_mut_control())
    }
    fn for_io(&self) -> Result<TerminalGuard<'_>> {
        crate::resource_io::data(&self.data).map(|data| self.guard(data))
    }
    fn guard<'a>(&'a self, guard: CustodyWrite<'a, Terminal>) -> TerminalGuard<'a> {
        let before = epochs(&guard);
        TerminalGuard {
            guard: Some(guard),
            source: self,
            before,
        }
    }
}
impl core::ops::Deref for TerminalGuard<'_> {
    type Target = Terminal;
    fn deref(&self) -> &Terminal {
        self.guard.as_ref().unwrap()
    }
}
impl core::ops::DerefMut for TerminalGuard<'_> {
    fn deref_mut(&mut self) -> &mut Terminal {
        self.guard.as_mut().unwrap()
    }
}
impl Drop for TerminalGuard<'_> {
    fn drop(&mut self) {
        let changed = epochs(self.guard.as_ref().unwrap()) != self.before;
        drop(self.guard.take());
        // A callback may poll/read this very PTY; never notify under its lock.
        if changed {
            self.source.readiness.notify_locked();
        }
    }
}

pub struct PtyIo {
    pub id: u32,
    pub terminal: TerminalLock,
    pub master_alive: AtomicBool,
    pub slaves: AtomicU32,
    pub(super) slave_opened: AtomicBool,
    pub packet: AtomicBool,
    pub packet_status: AtomicU8,
    route: trames_shared::Published<Arc<dyn TerminalSignals>>,
    job_references: Slot<[Option<crate::PidReference>; 2]>,
}

/// The real slave open, independent of its owner-side inode/mount projection.
/// Aliases clone this Arc; independently opening a slave creates another end.
/// Byte/poll snapshots keep only PtyIo and never count as slave opens.
pub struct PtySlaveEndpoint {
    _allocation: Option<Arc<registry::Number>>,
    io: Arc<PtyIo>,
}
impl PtySlaveEndpoint {
    pub(super) fn open(io: Arc<PtyIo>, allocation: Option<Arc<registry::Number>>) -> Arc<Self> {
        io.slaves.fetch_add(1, Ordering::Relaxed);
        io.slave_opened.store(true, Ordering::Relaxed);
        io.notify();
        Arc::new(Self {
            io,
            _allocation: allocation,
        })
    }
}
impl Drop for PtySlaveEndpoint {
    fn drop(&mut self) {
        self.io.slaves.fetch_sub(1, Ordering::Relaxed);
        // No terminal, inode or namespace lock is held during notification.
        self.io.notify();
    }
}
impl PtyIo {
    pub(crate) fn new(id: u32, tty: Terminal) -> Self {
        Self {
            id,
            terminal: TerminalLock::new(tty),
            master_alive: AtomicBool::new(true),
            slaves: AtomicU32::new(0),
            slave_opened: AtomicBool::new(false),
            packet: AtomicBool::new(false),
            packet_status: AtomicU8::new(0),
            route: Default::default(),
            job_references: Default::default(),
        }
    }
    pub fn subscribe(&self, signal: &Arc<crate::IoSignal>) -> crate::IoSubscription {
        self.terminal.readiness.subscribe(signal)
    }
    pub(crate) fn notify(&self) {
        self.terminal.readiness.notify_locked();
    }
    pub fn master_read(&self, count: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.master_read_into(count, &mut bytes)?;
        Ok(bytes)
    }
    pub fn read_console(&self, output: &mut terminal::ConsoleOutput) -> Result<()> {
        output.refill(|bytes| self.master_read_into(4096, bytes))
    }
    fn master_read_into(&self, count: usize, bytes: &mut Vec<u8>) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let packet = self.packet.load(Ordering::Relaxed);
        if packet {
            let status = self.packet_status.swap(0, Ordering::Relaxed);
            if status != 0 {
                self.notify();
                bytes.push(status);
                return Ok(());
            }
        }
        let mut tty = self.terminal.for_io()?;
        let closed = tty.output_queue.is_empty()
            && self.slave_opened.load(Ordering::Relaxed)
            && self.slaves.load(Ordering::Relaxed) == 0;
        tty.master_data_into(count, packet, closed, bytes)
    }
    pub fn poll(&self, master: bool, events: u16) -> u16 {
        self.poll_state(master, events).0
    }
    pub(crate) fn poll_state(&self, master: bool, events: u16) -> (u16, [u64; 2]) {
        let tty = self.terminal.borrow();
        tty.pty_poll(
            master,
            events,
            self.master_alive.load(Ordering::Relaxed),
            self.slave_opened.load(Ordering::Relaxed) && self.slaves.load(Ordering::Relaxed) == 0,
            self.packet.load(Ordering::Relaxed) && self.packet_status.load(Ordering::Relaxed) != 0,
        )
    }
    pub(crate) fn poll_epoch(&self, master: bool) -> [u64; 2] {
        self.poll_state(master, 0).1
    }
    pub fn flush_echo(&self) {
        self.terminal.borrow_mut().flush_echo();
    }
    fn input_locked(&self, tty: &mut Terminal, bytes: &[u8]) -> Result<(usize, Vec<u32>)> {
        let (count, signals, status) = tty.master_input(bytes)?;
        if status != 0 {
            self.packet_status.fetch_or(status, Ordering::Relaxed);
        }
        Ok((count, signals))
    }
    /// Owner input also uses this operation, then delivers the returned signals.
    pub fn master_write(&self, bytes: &[u8]) -> Result<(usize, Vec<u32>)> {
        let mut tty = self.terminal.for_io()?;
        let (count, mut signals) = self.input_locked(&mut tty, bytes)?;
        let (session, group) = (tty.session, tty.foreground);
        drop(tty);
        if let Some(route) = self.route.get() {
            for signal in signals.drain(..) {
                route.signal(session, group, signal);
            }
        } else if session == 0 || group == 0 {
            signals.clear();
        }
        Ok((count, signals))
    }
    pub fn bind_signal_route(&self, route: Arc<dyn TerminalSignals>) {
        self.route.get_or_publish(|| route);
    }
    pub fn has_signal_route(&self) -> bool {
        self.route.get().is_some()
    }
    pub fn retain_job_ids(&self, namespace: &crate::PidNamespace, session: u32, group: u32) {
        // Release retired PID references outside the publication gate.
        drop(
            self.job_references
                .replace([namespace.retain(session), namespace.retain(group)]),
        );
    }
    pub fn signal_foreground(&self, signal: u32) -> bool {
        let Some(route) = self.route.get() else {
            return false;
        };
        let tty = self.terminal.borrow();
        let (session, group) = (tty.session, tty.foreground);
        drop(tty);
        route.signal(session, group, signal);
        true
    }
    pub fn hangup(&self) -> bool {
        let Some(route) = self.route.get() else {
            return false;
        };
        let mut tty = self.terminal.borrow_mut();
        let (session, group) = (tty.session, tty.foreground);
        tty.flush_input();
        tty.eof = true;
        tty.session = 0;
        tty.foreground = 0;
        drop(tty);
        // Retain PID identities until the notifications address the originals.
        route.hangup(self.id, session, group);
        drop(self.job_references.replace(Default::default()));
        true
    }
    fn stop_job(task: &dyn TerminalTask, access: TerminalAccess, signal: u32) -> TerminalIo<()> {
        if task.ignored(signal) {
            return TerminalIo::Complete(if signal == 21 { Err(Errno(5)) } else { Ok(()) });
        }
        if task.orphaned() {
            return TerminalIo::Complete(Err(Errno(5)));
        }
        task.signal(access.session, access.group, signal);
        TerminalIo::Stopped
    }
    pub fn check_job(&self, task: &dyn TerminalTask, signal: u32) -> TerminalIo<()> {
        let tty = self.terminal.borrow();
        let access = task.access();
        let background = self.background(&tty, access);
        drop(tty);
        if background {
            Self::stop_job(task, access, signal)
        } else {
            TerminalIo::Complete(Ok(()))
        }
    }
    pub fn read_live(
        &self,
        master: bool,
        count: usize,
        task: &dyn TerminalTask,
    ) -> TerminalIo<Vec<u8>> {
        if master {
            return TerminalIo::Complete(self.master_read(count));
        }
        let mut tty = match self.terminal.for_io() {
            Ok(data) => data,
            Err(error) => return TerminalIo::Complete(Err(error)),
        };
        if count == 0 || !self.master_alive.load(Ordering::Relaxed) {
            return TerminalIo::Complete(Ok(Vec::new()));
        }
        let access = task.access();
        if self.background(&tty, access) {
            drop(tty);
            return match Self::stop_job(task, access, 21) {
                TerminalIo::Complete(Err(e)) => TerminalIo::Complete(Err(e)),
                TerminalIo::Stopped => TerminalIo::Stopped,
                TerminalIo::Complete(Ok(())) => {
                    unreachable!("SIGTTIN never bypasses a background read")
                }
            };
        }
        TerminalIo::Complete(tty.read(count))
    }
    pub fn write_live(
        &self,
        master: bool,
        bytes: &[u8],
        task: &dyn TerminalTask,
    ) -> TerminalIo<usize> {
        if master {
            return TerminalIo::Complete(self.master_write(bytes).map(|(n, _)| n));
        }
        let mut tty = match self.terminal.for_io() {
            Ok(data) => data,
            Err(error) => return TerminalIo::Complete(Err(error)),
        };
        if !self.master_alive.load(Ordering::Relaxed) {
            return TerminalIo::Complete(Err(Errno(5)));
        }
        let access = task.access();
        if tty.lflag() & 256 != 0 && self.background(&tty, access) && !task.ignored(22) {
            drop(tty);
            return match Self::stop_job(task, access, 22) {
                TerminalIo::Complete(Err(e)) => TerminalIo::Complete(Err(e)),
                TerminalIo::Stopped => TerminalIo::Stopped,
                TerminalIo::Complete(Ok(())) => {
                    TerminalIo::Complete(self.terminal.borrow_mut().queue_output(bytes))
                }
            };
        }
        TerminalIo::Complete(tty.queue_output(bytes))
    }
    fn background(&self, tty: &Terminal, access: TerminalAccess) -> bool {
        access.controlling == Some(self.id)
            && access.session == tty.session
            && access.group != tty.foreground
    }
    pub(crate) fn read(
        &self,
        master: bool,
        count: usize,
        access: Option<TerminalAccess>,
    ) -> Option<Result<Vec<u8>>> {
        if master {
            return Some(self.master_read(count));
        }
        let mut tty = match self.terminal.for_io() {
            Ok(data) => data,
            Err(error) => return Some(Err(error)),
        };
        if count == 0 || !self.master_alive.load(Ordering::Relaxed) {
            return Some(Ok(Vec::new()));
        }
        if self.background(&tty, access?) {
            return None;
        }
        Some(tty.read(count))
    }
    pub(crate) fn write(
        &self,
        master: bool,
        bytes: &[u8],
        access: Option<TerminalAccess>,
    ) -> Option<Result<usize>> {
        let mut tty = match self.terminal.for_io() {
            Ok(data) => data,
            Err(error) => return Some(Err(error)),
        };
        if master {
            let count = bytes.len().min(tty.input_capacity());
            // Check the entire accepted prefix before modifying input or echo.
            // Control-C/Z and other terminal signals still use kernel authority.
            if tty.lflag() & 1 != 0
                && bytes[..count]
                    .iter()
                    .any(|&c| tty.input_signal(c).is_some())
            {
                return None;
            }
            return Some(self.input_locked(&mut tty, bytes).map(|(count, _)| count));
        }
        if !self.master_alive.load(Ordering::Relaxed) {
            return Some(Err(Errno(5)));
        }
        let access = access?;
        if tty.lflag() & 256 != 0 && !access.ignore_ttou && self.background(&tty, access) {
            return None;
        }
        Some(tty.queue_output(bytes))
    }
    pub(crate) fn readable_bytes(&self, master: bool) -> usize {
        self.terminal.borrow().readable_bytes(master)
    }
    pub(crate) fn query(&self, request: u32) -> Option<terminal::control::Snapshot> {
        self.terminal.borrow().snapshot(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicUsize;
    fn access(group: u32) -> TerminalAccess {
        TerminalAccess {
            session: 1,
            group,
            controlling: Some(17),
            ignore_ttou: false,
        }
    }
    #[test]
    fn terminal_admission_does_not_commit_input_or_consume_a_line_twice() {
        let io = PtyIo::new(17, Terminal::default());
        let held = io.terminal.borrow_mut();
        let input =
            || crate::byte_attempt(|| io.write(true, b"line\n", None).map(|r| r.map(|n| n as u64)));
        let pending = input().unwrap_err();
        let read = crate::byte_attempt(|| {
            io.read(false, 16, Some(access(1)))
                .map(|r| r.map(|v| v.len() as u64))
        })
        .unwrap_err();
        assert!(!pending.ready() && !read.ready());
        drop(held);
        assert!(pending.ready() && read.ready());
        assert!(matches!(input(), Ok(Some(Ok(5)))));
        assert_eq!(
            io.read(false, 16, Some(access(1))),
            Some(Ok(b"line\n".to_vec()))
        );
        assert_eq!(io.read(false, 16, Some(access(1))), Some(Err(Errno(11))));
    }
    #[test]
    fn background_terminal_calls_defer_without_consuming_bytes() {
        let io = PtyIo::new(17, Terminal::default());
        assert_eq!(io.write(true, b"line\n", None), Some(Ok(5)));
        assert_eq!(io.read(false, 16, Some(access(2))), None);
        assert_eq!(io.read(false, 0, Some(access(2))), Some(Ok(vec![])));
        assert_eq!(
            io.read(false, 16, Some(access(1))),
            Some(Ok(b"line\n".to_vec()))
        );
        io.terminal.borrow_mut().attributes[13] |= 1; // TOSTOP
        let before = io.terminal.borrow().output_queue.len();
        assert_eq!(io.write(false, b"background", Some(access(2))), None);
        assert_eq!(io.terminal.borrow().output_queue.len(), before);
        let mut ignored = access(2);
        ignored.ignore_ttou = true;
        assert_eq!(io.write(false, b"ignored", Some(ignored)), Some(Ok(7)));
        assert_eq!(io.write(false, b"no-authority", None), None);
        let mut foreign = access(2);
        foreign.session = 2;
        assert_eq!(io.write(false, b"foreign", Some(foreign)), Some(Ok(7)));
    }
    #[test]
    fn signal_input_defers_the_whole_prefix_then_owner_delivers_it_once() {
        let io = PtyIo::new(17, Terminal::default());
        assert_eq!(io.write(true, b"discard\x03after\n", None), None);
        let tty = io.terminal.borrow();
        assert_eq!(tty.input_epoch, 0);
        assert_eq!(tty.input_capacity(), 65536);
        assert!(tty.echo.is_empty() && tty.output_queue.is_empty());
        drop(tty);
        assert_eq!(io.master_write(b"discard\x03after\n"), Ok((14, vec![2])));
        assert_eq!(
            io.read(false, 16, Some(access(1))),
            Some(Ok(b"after\n".to_vec()))
        );
        // Flow control takes precedence if a signal character is remapped to it.
        io.terminal.borrow_mut().attributes[17] = 19;
        assert_eq!(io.write(true, &[19], None), Some(Ok(1)));
        io.terminal.borrow_mut().attributes[17] = b'\n';
        assert_eq!(io.write(true, b"\r", None), None); // ICRNL
    }
    #[test]
    fn master_drain_releases_queued_echo_without_more_input() {
        let io = PtyIo::new(17, Terminal::default());
        let fill = vec![b'x'; 65536];
        assert_eq!(
            io.write(false, &fill, Some(access(1))),
            Some(Ok(fill.len()))
        );
        assert_eq!(io.master_write(b"\r"), Ok((1, vec![])));
        assert_eq!(io.master_read(1), Ok(vec![b'x']));
        // ONLCR needs two free bytes, so the newline must still be pending.
        assert_eq!(io.readable_bytes(true), fill.len() - 1);
        assert_eq!(io.master_read(65536).unwrap(), fill[1..]);
        assert_eq!(io.poll(true, 1), 1);
        assert_eq!(io.master_read(2), Ok(b"\r\n".to_vec()));
        assert_eq!(io.master_read(2), Err(Errno(11)));
        assert_eq!(io.read(false, 2, Some(access(1))), Some(Ok(vec![b'\n'])));
    }
    #[test]
    fn worker_packet_flow_and_output_translation_use_the_original_discipline() {
        let io = PtyIo::new(17, Terminal::default());
        io.packet.store(true, Ordering::Relaxed);
        assert_eq!(io.write(true, &[19], None), Some(Ok(1)));
        assert_eq!(io.poll(true, 3) & 3, 3);
        assert_eq!(io.master_read(1), Ok(vec![4]));
        assert_eq!(io.write(true, &[17], None), Some(Ok(1)));
        assert_eq!(io.master_read(1), Ok(vec![8]));
        assert_eq!(io.write(false, b"a\nb", Some(access(1))), Some(Ok(3)));
        assert_eq!(io.master_read(16), Ok(b"\0a\r\nb".to_vec()));
        assert_eq!(io.master_read(1), Err(Errno(11)));
    }
    struct Target {
        io: Arc<PtyIo>,
        calls: AtomicUsize,
    }
    impl crate::IoWake for Target {
        fn wake_io(&self, _: &Arc<crate::IoSignal>) {
            // Re-enter the notifying terminal. A notification under lock hangs.
            self.io.poll(false, 5);
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[test]
    fn terminal_notifications_allow_reentry_and_wake_both_endpoints() {
        let io = Arc::new(PtyIo::new(17, Terminal::default()));
        let target = Arc::new(Target {
            io: io.clone(),
            calls: AtomicUsize::new(0),
        });
        let erased: Arc<dyn crate::IoWake> = target.clone();
        let signal = crate::IoSignal::new(1, Arc::downgrade(&erased));
        let _subscription = io.subscribe(&signal);
        io.write(true, b"x\n", None).unwrap().unwrap();
        assert!(signal.ready());
        signal.reset();
        io.read(false, 2, Some(access(1))).unwrap().unwrap();
        assert!(signal.ready());
        signal.reset();
        io.master_read(16).unwrap();
        assert!(signal.ready());
        assert_eq!(target.calls.load(Ordering::Relaxed), 3);
    }
}
