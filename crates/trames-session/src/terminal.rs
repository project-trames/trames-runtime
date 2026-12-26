// SPDX-License-Identifier: GPL-3.0-or-later
//! Host transport for the original embedding PTY. No guest syscall executes here.
use alloc::sync::Arc;
use trames_linux::{GuestOutput, HostMemoryInfo, HostSpawn, OutputFd, TerminalEvent};
use trames_shared::io;
use trames_shared::prelude::*;
pub use trames_vfs::terminal::Terminal;
use trames_vfs::{terminal::ConsoleOutput, Errno, Pty, Vfs};

pub(crate) trait Executor: Send + Sync {
    fn write(&self, work: Write);
}
pub(crate) struct Write {
    source: Arc<dyn trames_vfs::ConsoleIo>,
    pair: Arc<Pty>,
    output: ConsoleOutput,
    result: Arc<Pending>,
}
impl Write {
    pub(crate) fn fail(self) {
        self.result.complete(self.output, Err(Errno(5)));
    }
    pub(crate) fn run(mut self) {
        let result = crate::catch_unwind(core::panic::AssertUnwindSafe(|| self.flush()))
            .unwrap_or(Err(Errno(5)));
        self.result.complete(self.output, result);
    }
    fn flush(&mut self) -> Result<(), Errno> {
        // Continue on this original I/O worker, not through the host poller for
        // every 4 KiB. Bound one assignment so unrelated native files can run.
        for step in 0..16 {
            let n = self
                .source
                .write(trames_vfs::ConsoleStream::Output, self.output.pending())?;
            self.output.advance(n)?;
            if !self.output.pending().is_empty() || step == 15 {
                return Ok(());
            }
            match self.pair.read_console(&mut self.output) {
                Ok(()) => {}
                Err(Errno(5 | 11)) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        unreachable!()
    }
}
type Reply = (ConsoleOutput, Result<(), Errno>);
struct Pending(
    trames_shared::state::Slot<Option<Reply>>,
    Option<Arc<trames_linux::HostWake>>,
);
impl Pending {
    fn complete(&self, output: ConsoleOutput, result: Result<(), Errno>) {
        drop(self.0.replace(Some((output, result))));
        if let Some(wake) = &self.1 {
            wake.notify();
        }
    }
}

#[cfg(target_os = "none")]
mod resident;
fn pump_input(pair: &Pty, inner: &mut (impl GuestOutput + ?Sized)) -> io::Result<bool> {
    let mut progress = false;
    let mut input = [0; 4096];
    let capacity = {
        let tty = pair.terminal.borrow();
        if tty.eof {
            0
        } else {
            tty.input_capacity().min(input.len())
        }
    };
    if capacity != 0 {
        match inner.poll_stdin(&mut input[..capacity]) {
            Ok(0) => pair.terminal.borrow_mut().eof = true,
            Ok(n) if n <= capacity => {
                progress = true;
                let (written, signals) = pair.master_write(&input[..n]).map_err(io_error)?;
                debug_assert_eq!(written, n);
                pair.queue_host_signals(signals);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
            _ => return Err(io::Error::other("invalid terminal input count")),
        }
    }
    for _ in 0..16 {
        match inner.terminal_event() {
            Some(TerminalEvent::Resize { rows, columns }) => pair.resize_from_host(rows, columns),
            Some(TerminalEvent::Signal(signal @ 1..=64)) => pair.queue_host_signals(vec![signal]),
            Some(_) => {}
            None => break,
        }
        progress = true;
    }
    pair.flush_echo();
    Ok(progress)
}
fn refill(pair: &Pty, output: &mut ConsoleOutput) -> io::Result<()> {
    if output.pending().is_empty() {
        match pair.read_console(output) {
            Ok(()) => {}
            Err(Errno(5 | 11)) => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(())
}
fn send(inner: &mut (impl GuestOutput + ?Sized), output: &mut ConsoleOutput) -> io::Result<bool> {
    if output.pending().is_empty() {
        return Ok(false);
    }
    match inner.write(OutputFd::Stdout, output.pending()) {
        Ok(n) => {
            output.advance(n).map_err(io_error)?;
            Ok(n != 0)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) struct Adapter<'a, T: GuestOutput> {
    #[cfg(target_os = "none")]
    port: Option<Arc<resident::Port>>,
    #[cfg(target_os = "none")]
    draining: bool,
    inner: &'a mut T,
    terminal: Option<Arc<Pty>>,
    output: ConsoleOutput,
    console: Option<Arc<dyn trames_vfs::ConsoleIo>>,
    executor: Arc<dyn Executor>,
    pending: Option<Arc<Pending>>,
    wake: Option<Arc<trames_linux::HostWake>>,
}
impl<'a, T: GuestOutput> Adapter<'a, T> {
    pub fn new(inner: &'a mut T, terminal: Option<Arc<Pty>>, executor: Arc<dyn Executor>) -> Self {
        let console = terminal.as_ref().map(|_| inner.source_console());
        Self {
            #[cfg(target_os = "none")]
            port: None,
            #[cfg(target_os = "none")]
            draining: false,
            inner,
            terminal,
            output: ConsoleOutput::default(),
            console,
            executor,
            pending: None,
            wake: None,
        }
    }
    fn collect_output(&mut self) -> io::Result<bool> {
        let Some(pending) = &self.pending else {
            return Ok(true);
        };
        let result = pending.0.take();
        let Some((output, result)) = result else {
            return Ok(false);
        };
        self.pending = None;
        self.output = output;
        match result {
            Ok(()) | Err(Errno(11)) => {}
            Err(error) => return Err(io_error(error)),
        }
        Ok(true)
    }
    fn pump(&mut self) -> io::Result<()> {
        let Some(pair) = &self.terminal else {
            return Ok(());
        };
        #[cfg(target_os = "none")]
        if self.port.is_some() {
            return Ok(());
        }
        pump_input(pair, self.inner)?;
        if !self.collect_output()? {
            return Ok(());
        }
        let pair = self.terminal.as_ref().expect("embedding transport");
        refill(pair, &mut self.output)?;
        if !self.output.pending().is_empty() {
            if let Some(console) = self.console.as_ref().filter(|c| c.host_work()) {
                if console.poll(trames_vfs::ConsoleStream::Output, 4).0 != 0 {
                    let result = Arc::new(Pending(Default::default(), self.wake.clone()));
                    let work = Write {
                        source: console.clone(),
                        pair: pair.clone(),
                        output: core::mem::take(&mut self.output),
                        result: result.clone(),
                    };
                    self.pending = Some(result);
                    self.executor.write(work);
                }
                return Ok(());
            }
            send(self.inner, &mut self.output)?;
        }
        Ok(())
    }
    #[cfg(target_os = "none")]
    fn stop_port(&mut self) {
        self.draining = true;
        if let Some(port) = self.port.take() {
            self.output = port.retire();
        }
    }
    pub fn finish(mut self) -> Option<Terminal> {
        #[cfg(target_os = "none")]
        self.stop_port();
        // The original runtime pool has completed its accepted native work.
        let _ = self.collect_output();
        debug_assert!(self.pending.is_none());
        let pair = self.terminal?;
        let mut tty = pair.terminal.borrow_mut();
        // CPUs have stopped. Unwritten accepted host bytes remain first on a
        // resumable Runtime; a guest flush can never discard a later write.
        self.output.restore(&mut tty);
        Some(tty.clone())
    }
}
fn io_error(error: Errno) -> io::Error {
    io::Error::other(error.to_string())
}
impl<T: GuestOutput> GuestOutput for Adapter<'_, T> {
    fn paused(&self) -> bool {
        self.inner.paused()
    }
    fn bind_host_files(
        &mut self,
        executor: Arc<dyn trames_linux::FileExecutor>,
        layouts: Arc<trames_linux::FileLayouts>,
    ) {
        self.inner.bind_host_files(executor, layouts);
    }
    fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
        self.console
            .clone()
            .unwrap_or_else(|| self.inner.source_console())
    }
    fn bind_memory_pressure(&mut self, pressure: Arc<trames_memory::MemoryPressure>) {
        self.inner.bind_memory_pressure(pressure);
    }
    fn host_memory_source(&self) -> Option<Arc<dyn Fn() -> HostMemoryInfo + Send + Sync>> {
        self.inner.host_memory_source()
    }

    fn waits_for_host(&self) -> bool {
        self.terminal.is_some() || self.inner.waits_for_host()
    }
    #[cfg(target_os = "none")]
    fn bind_resident(
        &mut self,
        control: alloc::sync::Weak<dyn trames_linux::ResidentControl>,
        root: &Vfs,
        pid1: Arc<trames_kernel::signal::IoTask>,
        directory: Arc<trames_kernel::signal::IoDirectory>,
    ) -> io::Result<()> {
        self.inner.bind_resident(control, root, pid1, directory)
    }
    fn bind_host_wake(&mut self, wake: Arc<trames_linux::HostWake>) {
        self.wake = Some(wake.clone());
        self.inner.bind_host_wake(wake);
    }
    fn host_interest(&mut self, wait: &mut trames_linux::HostWait) -> io::Result<()> {
        #[cfg(target_os = "none")]
        if !self.draining {
            if self.port.is_some() {
                return Ok(());
            }
            if let Some(pair) = &self.terminal {
                if let Some((device, ready)) = self.inner.resident_terminal() {
                    use trames_shared::IoWake;
                    let port = resident::Port::new(pair.clone(), device, ready);
                    wait.wake().register_protocol(port.clone())?;
                    self.port = Some(port);
                    return Ok(());
                }
            }
        }
        self.inner.host_interest(wait)?;
        if let Some(pair) = &self.terminal {
            wait.retain([pair.subscribe(wait.signal())]);
            if let Some(console) = &self.console {
                wait.retain(console.subscribe(wait.signal()));
                let input = {
                    let tty = pair.terminal.borrow();
                    !tty.eof && tty.input_capacity() != 0
                };
                // Ready regular/device input needs no native event filter.
                // Register only a blocked transport, then retry before sleep.
                if input {
                    if console.poll(trames_vfs::ConsoleStream::Input, 1).0 != 0 {
                        wait.wake().notify();
                    } else {
                        #[cfg(not(target_os = "none"))]
                        for fd in console.native_wait_fds(trames_vfs::ConsoleStream::Input) {
                            wait.watch_owned(fd, false)?;
                        }
                    }
                }
                if self.pending.is_none() && !self.output.pending().is_empty() {
                    if console.poll(trames_vfs::ConsoleStream::Output, 4).0 != 0 {
                        wait.wake().notify();
                    } else {
                        #[cfg(not(target_os = "none"))]
                        for fd in console.native_wait_fds(trames_vfs::ConsoleStream::Output) {
                            wait.watch_owned(fd, true)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
    fn cancellation_requested(&self) -> bool {
        self.inner.cancellation_requested()
    }
    fn poll_host(&mut self, vfs: &Vfs) -> io::Result<trames_linux::HostState> {
        let state = self.inner.poll_host(vfs)?;
        if state == trames_linux::HostState::Running {
            self.pump()?;
        }
        Ok(state)
    }

    fn host_spawn(&mut self) -> Option<HostSpawn> {
        self.inner.host_spawn()
    }
    fn host_signal(&mut self) -> Option<(u32, u32)> {
        self.inner.host_signal()
    }
    fn all_signal(&mut self) -> Option<u32> {
        self.inner.all_signal()
    }
    fn root_signal(&mut self) -> Option<u32> {
        self.inner.root_signal()
    }
    fn write(&mut self, fd: OutputFd, bytes: &[u8]) -> io::Result<usize> {
        self.inner.write(fd, bytes)
    }
    fn read_stdin(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.inner.read_stdin(bytes)
    }
    fn poll_stdin(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.inner.poll_stdin(bytes)
    }
    fn stdin_ready(&mut self) -> io::Result<bool> {
        self.inner.stdin_ready()
    }
    fn terminal_event(&mut self) -> Option<TerminalEvent> {
        self.inner.terminal_event()
    }
    fn finish_host(&mut self) {
        #[cfg(target_os = "none")]
        if self.port.is_some() {
            self.stop_port();
            // The previous wait armed the protocol. Re-arm the embedding
            // wait for final drain even if the last device IRQ raced close.
            if let Some(wake) = &self.wake {
                wake.notify();
            }
        }
        self.inner.finish_host();
    }
    fn abort_host(&mut self) {
        self.inner.abort_host();
    }
    fn flush_output(&mut self) -> io::Result<bool> {
        self.pump()?;
        let empty = self.terminal.as_ref().is_none_or(|pair| {
            let tty = pair.terminal.borrow();
            self.pending.is_none()
                && self.output.pending().is_empty()
                && tty.output_queue.is_empty()
                && tty.echo.is_empty()
        });
        Ok(empty && self.inner.flush_output()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    use std::sync::Mutex;
    struct Unused;
    impl Executor for Unused {
        fn write(&self, _: Write) {
            panic!("non-native callbacks must remain on their host caller");
        }
    }
    struct Host {
        source: Arc<dyn trames_vfs::ConsoleIo>,
        input: Arc<Mutex<VecDeque<u8>>>,
        output: Vec<u8>,
        quota: usize,
        eof: bool,
        replace: Option<Arc<Pty>>,
    }
    impl Default for Host {
        fn default() -> Self {
            Self {
                source: Arc::new(trames_vfs::CapturedConsole::default()),
                input: Default::default(),
                output: Vec::new(),
                quota: usize::MAX,
                eof: false,
                replace: None,
            }
        }
    }
    impl GuestOutput for Host {
        fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
            self.source.clone()
        }
        fn poll_host(&mut self, _: &Vfs) -> io::Result<trames_linux::HostState> {
            Ok(trames_linux::HostState::Running)
        }
        fn write(&mut self, _: OutputFd, bytes: &[u8]) -> io::Result<usize> {
            assert!(
                !self.source.host_work(),
                "blocking native bytes use the original I/O pool"
            );
            let n = bytes.len().min(self.quota);
            self.output.extend_from_slice(&bytes[..n]);
            if let Some(pair) = self.replace.take() {
                let mut tty = pair.terminal.borrow_mut();
                tty.output_queue.clear();
                tty.queue_output(b"Z").unwrap();
            }
            Ok(n)
        }
        fn poll_stdin(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let mut input = self.input.lock().unwrap();
            if input.is_empty() && !self.eof {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = bytes.len().min(input.len());
            for byte in &mut bytes[..n] {
                *byte = input.pop_front().unwrap();
            }
            Ok(n)
        }
    }
    fn terminal() -> (Vfs, Arc<Pty>) {
        let mut vfs = Vfs::default();
        vfs.enable_terminal().unwrap();
        let pair = vfs.embedding_terminal().unwrap();
        (vfs, pair)
    }
    #[test]
    fn partial_host_output_survives_a_guest_flush_and_runtime_handoff_without_losing_new_bytes() {
        let (vfs, pair) = terminal();
        pair.terminal.borrow_mut().queue_output(b"abcd").unwrap();
        let mut host = Host {
            quota: 1,
            replace: Some(pair.clone()),
            ..Host::default()
        };
        let mut adapter = Adapter::new(&mut host, Some(pair.clone()), Arc::new(Unused));
        adapter.poll_host(&vfs).unwrap();
        let saved = adapter.finish().unwrap();
        assert_eq!(host.output, b"a");
        assert_eq!(
            saved.output_queue.iter().copied().collect::<Vec<_>>(),
            b"bcdZ"
        );
        *pair.terminal.borrow_mut() = saved;
        let mut adapter = Adapter::new(&mut host, Some(pair), Arc::new(Unused));
        for _ in 0..8 {
            if adapter.flush_output().unwrap() {
                break;
            }
        }
        assert!(adapter.flush_output().unwrap());
        adapter.finish();
        assert_eq!(host.output, b"abcdZ");
    }
    #[test]
    fn worker_stall_then_rejection_returns_only_the_unsent_suffix() {
        struct Queue(Mutex<Option<Write>>);
        impl Executor for Queue {
            fn write(&self, work: Write) {
                assert!(self.0.lock().unwrap().replace(work).is_none());
            }
        }
        let (vfs, pair) = terminal();
        let queue = Arc::new(Queue(Mutex::new(None)));
        let sink = Arc::new(Mutex::new(Vec::new()));
        let written = sink.clone();
        let source = trames_vfs::ConsoleCallbacks::new(
            |_| Err(Errno(11)),
            move |_, bytes| {
                let mut dst = written.lock().unwrap();
                let n = match dst.len() {
                    0 => bytes.len(),
                    4096 => 2,
                    _ => return Err(Errno(11)),
                };
                dst.extend_from_slice(&bytes[..n]);
                Ok(n)
            },
            |_, events| (events & 4, [0; 2]),
        )
        .host();
        let mut host = Host {
            source: Arc::new(source),
            ..Host::default()
        };
        let mut input = vec![b'x'; 4096];
        input.extend_from_slice(b"abcd");
        pair.terminal.borrow_mut().queue_output(&input).unwrap();
        let mut adapter = Adapter::new(&mut host, Some(pair.clone()), queue.clone());
        adapter.poll_host(&vfs).unwrap();
        let work = queue.0.lock().unwrap().take().unwrap();
        work.run();
        assert_eq!(*sink.lock().unwrap(), &input[..4098]);
        for retry in 0..2 {
            adapter.poll_host(&vfs).unwrap();
            let work = queue.0.lock().unwrap().take().unwrap();
            assert_eq!(work.output.pending(), b"cd");
            if retry == 0 {
                work.run();
            } else {
                work.fail();
            }
        }
        pair.terminal.borrow_mut().queue_output(b"new").unwrap();
        assert!(adapter.poll_host(&vfs).is_err());
        let mut saved = adapter.finish().unwrap();
        assert_eq!(saved.drain_output(64), b"cdnew");
        assert_eq!(*sink.lock().unwrap(), &input[..4098]);
    }

    #[test]
    fn host_input_eof_is_a_half_close_and_keeps_guest_output_alive() {
        let (vfs, pair) = terminal();
        let mut host = Host {
            eof: true,
            ..Host::default()
        };
        let mut adapter = Adapter::new(&mut host, Some(pair.clone()), Arc::new(Unused));
        adapter.poll_host(&vfs).unwrap();
        assert!(pair.terminal.borrow().eof);
        assert!(pair
            .master_alive
            .load(core::sync::atomic::Ordering::Relaxed));
        pair.terminal
            .borrow_mut()
            .queue_output(b"after-eof")
            .unwrap();
        assert!(adapter.flush_output().unwrap());
        adapter.finish();
        assert_eq!(host.output, b"after-eof");
    }
    #[test]
    fn xoff_and_xon_use_the_original_line_discipline_without_owner_pause() {
        let (vfs, pair) = terminal();
        let mut host = Host::default();
        let input = host.input.clone();
        input.lock().unwrap().push_back(19);
        pair.terminal.borrow_mut().queue_output(b"a").unwrap();
        let mut adapter = Adapter::new(&mut host, Some(pair.clone()), Arc::new(Unused));
        assert_eq!(
            adapter.poll_host(&vfs).unwrap(),
            trames_linux::HostState::Running
        );
        assert!(pair.terminal.borrow().flow_stopped);
        assert!(!adapter.flush_output().unwrap());
        input.lock().unwrap().push_back(17);
        assert_eq!(
            adapter.poll_host(&vfs).unwrap(),
            trames_linux::HostState::Running
        );
        assert!(!pair.terminal.borrow().flow_stopped);
        assert!(adapter.flush_output().unwrap());
        adapter.poll_host(&vfs).unwrap();
        adapter.finish();
        assert_eq!(host.output, b"a");
    }
    #[cfg(trames_interpreter_conformance)]
    #[test]
    fn blocking_native_output_keeps_host_control_and_original_input_live_on_the_existing_pool() {
        let (vfs, pair) = terminal();
        let (started, entered) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        let output = Arc::new(Mutex::new(Vec::new()));
        let written = output.clone();
        let first = core::sync::atomic::AtomicBool::new(true);
        let source = trames_vfs::ConsoleCallbacks::new(
            |_| Err(Errno(11)),
            move |_, bytes| {
                if first.swap(false, core::sync::atomic::Ordering::Relaxed) {
                    started.send(()).unwrap();
                    released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                written.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            },
            |_, events| (events & 4, [0; 2]),
        )
        .host();
        let mut host = Host {
            source: Arc::new(source),
            ..Host::default()
        };
        let input = host.input.clone();
        pair.terminal.borrow_mut().queue_output(b"native").unwrap();
        let pool = crate::workers::Pool::<trames_cpu::Cpu>::new(1);
        let mut adapter = Adapter::new(&mut host, Some(pair.clone()), pool.terminal_executor());
        adapter.poll_host(&vfs).unwrap();
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        input.lock().unwrap().extend(b"x\n");
        assert_eq!(
            adapter.poll_host(&vfs).unwrap(),
            trames_linux::HostState::Running
        );
        assert_eq!(pair.terminal.borrow_mut().read(2).unwrap(), b"x\n");
        release.send(()).unwrap();
        drop(pool);
        let saved = adapter.finish().unwrap();
        assert!(saved.output_queue.is_empty());
        assert_eq!(*output.lock().unwrap(), b"nativex\r\n");
    }

    #[cfg(any(unix, trames_interpreter_conformance))]
    use core::time::Duration;
    #[cfg(unix)]
    use std::os::fd::AsFd;
    #[cfg(unix)]
    use trames_shared::time::Instant;
    #[cfg(unix)]
    struct ClosedInput<F: AsFd + Send + Sync>(F);
    #[cfg(unix)]
    impl<F: AsFd + Send + Sync> trames_vfs::ConsoleIo for ClosedInput<F> {
        fn read(&self, _: usize) -> Result<Vec<u8>, Errno> {
            Ok(Vec::new())
        }
        fn write(&self, _: trames_vfs::ConsoleStream, bytes: &[u8]) -> Result<usize, Errno> {
            Ok(bytes.len())
        }
        fn poll(&self, _: trames_vfs::ConsoleStream, events: u16) -> (u16, [u64; 2]) {
            (events, [0; 2])
        }
        fn native_wait_fds(&self, stream: trames_vfs::ConsoleStream) -> Vec<trames_vfs::HostFd> {
            if stream == trames_vfs::ConsoleStream::Input {
                vec![self.0.as_fd().try_clone_to_owned().unwrap().into()]
            } else {
                Vec::new()
            }
        }
    }
    #[cfg(unix)]
    struct NoWrites;
    #[cfg(unix)]
    impl Executor for NoWrites {
        fn write(&self, _: Write) {
            panic!("no output");
        }
    }
    #[test]
    #[cfg(unix)]
    fn permanent_host_eof_does_not_keep_the_terminal_wait_readable() {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(writer);
        let mut host = Host {
            source: Arc::new(ClosedInput(reader)),
            eof: true,
            ..Host::default()
        };
        let (vfs, pair) = terminal();
        let mut adapter = Adapter::new(&mut host, Some(pair), Arc::new(NoWrites));
        adapter.poll_host(&vfs).unwrap();
        let mut wait = trames_linux::HostWait::new().unwrap();
        wait.begin();
        adapter.host_interest(&mut wait).unwrap();
        adapter.poll_host(&vfs).unwrap();
        let at = Instant::now() + Duration::from_millis(20);
        wait.until(at);
        wait.wait().unwrap();
        assert!(
            Instant::now() >= at,
            "closed stdin caused an immediate wake"
        );
    }
    #[test]
    #[cfg(unix)]
    fn immediately_ready_device_input_does_not_require_native_registration() {
        let (vfs, pair) = terminal();
        let mut host = Host {
            source: Arc::new(ClosedInput(std::fs::File::open("/dev/null").unwrap())),
            eof: true,
            ..Host::default()
        };
        let mut adapter = Adapter::new(&mut host, Some(pair.clone()), Arc::new(NoWrites));
        let mut wait = trames_linux::HostWait::new().unwrap();
        wait.begin();
        // macOS rejects EVFILT_READ on /dev/null; a ready nonblocking read
        // needs no native wait registration on either host.
        adapter.host_interest(&mut wait).unwrap();
        adapter.poll_host(&vfs).unwrap();
        assert!(pair.terminal.borrow().eof);
        wait.wait().unwrap();
        let at = Instant::now() + Duration::from_millis(20);
        // An already queued coalesced wake is allowed. EOF must not keep
        // producing readiness indefinitely after that event is consumed.
        for _ in 0..4 {
            wait.begin();
            adapter.host_interest(&mut wait).unwrap();
            adapter.poll_host(&vfs).unwrap();
            wait.until(at);
            wait.wait().unwrap();
            if Instant::now() >= at {
                return;
            }
        }
        panic!("ready device EOF kept the native event loop active");
    }
}
