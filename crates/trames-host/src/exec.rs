// SPDX-License-Identifier: GPL-3.0-or-later
//! Structured host commands use original process/pipe/PTY resources while CPUs run.
//! Accepted image loading and task admission use existing runtime workers.
#[cfg(not(target_os = "none"))]
use crate::ipc::Watch;
use alloc::{
    boxed::Box,
    collections::VecDeque,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
#[cfg(test)]
use std::time::Duration;
#[cfg(not(target_os = "none"))]
use std::{
    fs,
    path::{Path, PathBuf},
};
use trames_linux::io::{self, Read, Write};
#[cfg(not(target_os = "none"))]
use trames_platform::local_net::{UnixListener, UnixStream};

pub trait Stream: Read + Write {
    fn close_output(&mut self) -> io::Result<()>;
}
#[cfg(not(target_os = "none"))]
impl Stream for UnixStream {
    fn close_output(&mut self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Write)
    }
}
pub const MAGIC: &[u8; 8] = b"TRMEXEC1";
/// Opt-in handshake for embedders with per-command process attributes. A
/// type-5 frame containing the admitted PID precedes normal stream frames.
/// A failed launch sends only the existing error and negative status frames.
pub const ADMIT_MAGIC: &[u8; 8] = b"TRMEXEC2";
/// An opt-in one-byte inspection request on the control transport. The
/// response uses normal output/error/status frames with no job or stdin.
pub const INSPECT_MAGIC: &[u8; 8] = b"TRMINS01";
pub type Inspect = fn(&Vfs, u8) -> Result<Vec<u8>, Box<dyn core::error::Error>>;
struct Inspection {
    read: Inspect,
    pending: Option<u8>,
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    pub request: Request,
    pub context: serde_json::Value,
}
pub type Configure =
    fn(serde_json::Value, &mut HostSpawn) -> Result<(), Box<dyn core::error::Error>>;
struct Extension {
    configure: Configure,
    context: Option<serde_json::Value>,
    pending_ack: bool,
}
pub const LIMIT: usize = 65536;
/// TRMEXEC1 wire request. The independently versioned host CLI uses this same
/// public wire schema without depending on a runtime or CPU executor.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub argv: Vec<String>,
    pub environment: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    pub cwd: Option<String>,
    pub tty: bool,
    pub size: Option<(u16, u16)>,
}
use trames_linux::{HostProcess, HostSpawn, HOST_RUNNING};
use trames_vfs::{DirectFd, Vfs};
struct Job {
    input: Option<DirectFd>,
    output: [Option<DirectFd>; 2],
    terminal: Option<Arc<trames_vfs::Pty>>,
    process: Arc<HostProcess>,
}
impl Drop for Job {
    fn drop(&mut self) {
        if self.process.status() == HOST_RUNNING {
            self.process.cancel();
        }
    }
}
pub struct Peer<S> {
    pub socket: S,
    incoming: Vec<u8>,
    outgoing: VecDeque<u8>,
    request: Option<Request>,
    extension: Option<Extension>,
    inspection: Option<Inspection>,
    job: Option<Job>,
    stdin: VecDeque<u8>,
    eof: bool,
    done: bool,
    write_closed: bool,
}
impl<S: Stream> Peer<S> {
    fn frame(&mut self, kind: u8, bytes: &[u8]) {
        self.outgoing.push_back(kind);
        self.outgoing.extend((bytes.len() as u32).to_be_bytes());
        self.outgoing.extend(bytes);
    }
    fn flush(&mut self) -> bool {
        while !self.outgoing.is_empty() {
            match self.socket.write(self.outgoing.as_slices().0) {
                Ok(0) => return false,
                Ok(n) => {
                    self.outgoing.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        if self.done && self.outgoing.is_empty() && !self.write_closed {
            // Preserve the final status even when the command exits before
            // consuming stdin. Closing an AF_UNIX socket with unread bytes can
            // reset the peer; half-close output, then drain until it disconnects.
            if self.socket.close_output().is_err() {
                return false;
            }
            self.write_closed = true;
            self.job = None;
            self.stdin.clear();
            self.incoming.clear();
        }
        true
    }
}
#[cfg(not(target_os = "none"))]
pub fn path(console: &Path) -> PathBuf {
    console.with_extension("exec")
}
#[cfg(not(target_os = "none"))]
pub struct Server {
    wake: Option<Arc<trames_linux::HostWake>>,
    pub(crate) listener: UnixListener,
    path: PathBuf,
    peers: Vec<Peer<UnixStream>>,
    launches: VecDeque<HostSpawn>,
    environment: Vec<String>,
    configure: Option<Configure>,
    inspect: Option<Inspect>,
}
#[cfg(not(target_os = "none"))]
impl Server {
    pub fn bind_wake(&mut self, wake: Arc<trames_linux::HostWake>) {
        self.wake = Some(wake);
    }
    pub fn interest(&self, wait: &mut trames_linux::HostWait) -> io::Result<()> {
        self.listener.interest(wait, true, false)?;
        for peer in &self.peers {
            peer.socket.interest(
                wait,
                peer.done || (peer.incoming.len() < LIMIT + 12 && peer.stdin.len() < LIMIT),
                !peer.outgoing.is_empty(),
            )?;
            let signal = wait.signal().clone();
            peer.subscribe(&signal, |binding| wait.retain(binding));
        }
        Ok(())
    }

    pub fn bind(console: &Path, environment: Vec<String>) -> io::Result<Self> {
        let path = path(console);
        crate::ipc::remove_stale(&path)?;
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        crate::ipc::restrict(&path)?;
        Ok(Self {
            wake: None,
            listener,
            path,
            peers: vec![],
            launches: VecDeque::new(),
            environment,
            configure: None,
            inspect: None,
        })
    }
    /// Legacy listeners remain strict TRMEXEC1 endpoints by default.
    pub fn with_admission(mut self, configure: Configure) -> Self {
        self.configure = Some(configure);
        self
    }
    pub fn with_inspection(mut self, inspect: Inspect) -> Self {
        self.inspect = Some(inspect);
        self
    }
    pub fn spawn(&mut self) -> Option<HostSpawn> {
        self.launches.pop_front()
    }
    pub fn poll(&mut self) -> io::Result<()> {
        match self.listener.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(true)?;
                if let Some(wake) = &self.wake {
                    wake.notify();
                }
                let mut peer = Peer::new(socket);
                if let Some(configure) = self.configure {
                    peer.enable_admission(configure);
                }
                if let Some(inspect) = self.inspect {
                    peer.enable_inspection(inspect);
                }
                self.peers.push(peer);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e),
        }
        for mut p in std::mem::take(&mut self.peers) {
            let (alive, changed) = p.poll();
            if alive {
                if changed {
                    if let Some(wake) = &self.wake {
                        wake.notify();
                    }
                }
                self.peers.push(p);
            }
        }
        Ok(())
    }
    pub fn control(&mut self, root: &Vfs) {
        for p in &mut self.peers {
            if !p.pending_request() {
                continue;
            }
            if let Some(launch) = p.control(root, &self.environment) {
                self.launches.push_back(launch);
            }
            if let Some(wake) = &self.wake {
                wake.notify();
            }
        }
    }
}

impl<S: Stream> Peer<S> {
    pub fn new(socket: S) -> Self {
        Self {
            socket,
            incoming: Vec::new(),
            outgoing: VecDeque::new(),
            request: None,
            extension: None,
            inspection: None,
            job: None,
            stdin: VecDeque::new(),
            eof: false,
            done: false,
            write_closed: false,
        }
    }
    pub fn enable_admission(&mut self, configure: Configure) {
        self.extension = Some(Extension {
            configure,
            context: None,
            pending_ack: false,
        });
    }
    pub fn enable_inspection(&mut self, read: Inspect) {
        self.inspection = Some(Inspection {
            read,
            pending: None,
        });
    }
    pub fn subscribe(
        &self,
        signal: &Arc<trames_vfs::IoSignal>,
        mut retain: impl FnMut(Vec<trames_vfs::IoSubscription>),
    ) {
        if self.done {
            return;
        }
        if let Some(job) = &self.job {
            retain(alloc::vec![job.process.completion().subscribe(signal)]);
            if !self.stdin.is_empty() {
                if let Some(fd) = &job.input {
                    retain(fd.subscribe(signal));
                }
            }
            if self.outgoing.len() <= LIMIT {
                for fd in job.output.iter().flatten() {
                    retain(fd.subscribe(signal));
                }
            }
        }
    }
    /// Return liveness and whether a new nonblocking turn can make progress.
    pub fn poll(&mut self) -> (bool, bool) {
        let p = self;
        let before = (p.incoming.len(), p.stdin.len(), p.outgoing.len(), p.done);
        let mut read = false;
        let mut alive = p.flush();
        if alive && p.done {
            let mut discard = [0; 4096];
            match p.socket.read(&mut discard) {
                Ok(1..) => read = true,
                Ok(0) => alive = false,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => alive = false,
            }
            return (alive, read);
        }
        if alive && !p.done && p.incoming.len() < LIMIT + 12 && p.stdin.len() < LIMIT {
            let mut bytes = [0; 4096];
            match p.socket.read(&mut bytes) {
                Ok(0) => alive = false,
                Ok(n) => {
                    read = true;
                    p.incoming.extend_from_slice(&bytes[..n]);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => alive = false,
            }
        }
        if alive && !p.pending_request() && p.job.is_none() && p.incoming.len() >= 12 {
            let n = u32::from_be_bytes(p.incoming[8..12].try_into().unwrap()) as usize;
            let extended = &p.incoming[..8] == ADMIT_MAGIC && p.extension.is_some();
            if &p.incoming[..8] == INSPECT_MAGIC {
                let Some(query) = p.inspection.as_mut().filter(|_| n == 1) else {
                    return (false, false);
                };
                if p.incoming.len() >= 13 {
                    query.pending = Some(p.incoming[12]);
                    p.incoming.drain(..13);
                }
            } else if (!extended && &p.incoming[..8] != MAGIC) || n > LIMIT {
                alive = false;
            } else if p.incoming.len() >= n + 12 {
                let bytes = &p.incoming[12..12 + n];
                let request = if extended {
                    serde_json::from_slice::<Admission>(bytes).map(|a| {
                        let ext = p.extension.as_mut().unwrap();
                        ext.context = Some(a.context);
                        ext.pending_ack = true;
                        a.request
                    })
                } else {
                    serde_json::from_slice::<Request>(bytes)
                };
                match request {
                    Ok(r)
                        if !r.argv.is_empty()
                            && r.argv
                                .iter()
                                .chain(&r.environment)
                                .all(|s| !s.contains('\0')) =>
                    {
                        p.request = Some(r)
                    }
                    _ => alive = false,
                }
                p.incoming.drain(..12 + n);
            }
        }
        while alive && p.job.is_some() && p.incoming.len() >= 5 {
            let kind = p.incoming[0];
            let n = u32::from_be_bytes(p.incoming[1..5].try_into().unwrap()) as usize;
            if n > 4096 || !matches!((kind, n), (0, _) | (1, 0) | (2, 1) | (3, 4)) {
                alive = false;
                break;
            }
            if p.incoming.len() < n + 5 || (kind == 0 && p.stdin.len() + n > LIMIT) {
                break;
            }
            match kind {
                0 if !p.eof => p.stdin.extend(&p.incoming[5..5 + n]),
                1 => p.eof = true,
                2 => {
                    if let Some(job) = &p.job {
                        // Keep this frame in order until the scheduler has
                        // published the group and installed its signal route.
                        if job.process.pid() == 0 && job.process.status() == HOST_RUNNING {
                            break;
                        }
                        let signal = p.incoming[5] as u32;
                        job.process.signal(signal);
                    }
                }
                3 => {
                    if let Some(pair) = p.job.as_ref().and_then(|j| j.terminal.as_ref()) {
                        pair.resize_from_host(
                            u16::from_be_bytes(p.incoming[5..7].try_into().unwrap()),
                            u16::from_be_bytes(p.incoming[7..9].try_into().unwrap()),
                        );
                    }
                }
                _ => (),
            }
            p.incoming.drain(..n + 5);
        }
        if alive {
            let queued = p.outgoing.len();
            Self::pump(p);
            read |= p.outgoing.len() > queued;
            alive = p.flush();
        }

        (
            alive,
            read || before != (p.incoming.len(), p.stdin.len(), p.outgoing.len(), p.done),
        )
    }
    fn pump(p: &mut Self) {
        if let (Some(job), Some(extension)) = (&p.job, &mut p.extension) {
            if extension.pending_ack {
                // Only a failed launch may send a status without a PID.
                // Publication and exit can race this turn of the I/O loop.
                let status = job.process.status();
                if status == HOST_RUNNING || status >= 0 {
                    let pid = job.process.pid();
                    if pid == 0 {
                        return;
                    }
                    extension.pending_ack = false;
                    p.frame(5, &pid.to_be_bytes());
                }
            }
        }
        let Some(job) = &mut p.job else {
            return;
        };
        if let Some(input) = &job.input {
            if !p.stdin.is_empty() {
                let result = if let Some(pair) = &job.terminal {
                    pair.master_write(p.stdin.as_slices().0)
                        .map(|(n, signals)| {
                            pair.queue_host_signals(signals);
                            n
                        })
                } else {
                    input.write(p.stdin.as_slices().0)
                };
                match result {
                    Ok(n) => {
                        p.stdin.drain(..n);
                    }
                    Err(e) if e.0 == 11 => (),
                    Err(_) => {
                        p.stdin.clear();
                        p.eof = true;
                    }
                }
            }
            if p.eof && p.stdin.is_empty() {
                if let Some(pair) = &job.terminal {
                    let _ = pair.master_write(&[4]);
                }
                job.input = None;
            }
        }
        if let Some(pair) = &job.terminal {
            pair.flush_echo();
        }
        for (index, output) in job.output.iter_mut().enumerate() {
            if p.outgoing.len() > LIMIT {
                break;
            }
            if let Some(fd) = output.as_ref() {
                match fd.read(4096) {
                    Ok(bytes) if bytes.is_empty() => *output = None,
                    Ok(bytes) => {
                        p.outgoing.push_back(index as u8 + 1);
                        p.outgoing.extend((bytes.len() as u32).to_be_bytes());
                        p.outgoing.extend(bytes);
                    }
                    Err(e) if e.0 == 11 => (),
                    Err(_) => *output = None,
                }
            }
        }
        let status = job.process.status();
        if status != HOST_RUNNING
            && (status < 0 || job.output.iter().all(Option::is_none))
            && !p.done
        {
            if status < 0 {
                p.frame(
                    4,
                    format!("cannot execute command: Linux errno {}", -status).as_bytes(),
                );
            }
            p.frame(3, &status.to_be_bytes());
            p.done = true;
        }
    }

    pub fn pending_request(&self) -> bool {
        (self.request.is_some()
            || self
                .inspection
                .as_ref()
                .is_some_and(|i| i.pending.is_some()))
            && self.job.is_none()
            && !self.done
    }

    pub fn control(&mut self, root: &Vfs, environment: &[String]) -> Option<HostSpawn> {
        let p = self;
        if p.job.is_some() || p.done {
            return None;
        }
        if let Some((inspect, kind)) = p
            .inspection
            .as_mut()
            .and_then(|i| i.pending.take().map(|k| (i.read, k)))
        {
            match inspect(root, kind) {
                Ok(reply) => {
                    for part in reply.chunks(4096) {
                        p.frame(1, part);
                    }
                    p.frame(3, &0i32.to_be_bytes());
                }
                Err(e) => {
                    p.frame(4, e.to_string().as_bytes());
                    p.frame(3, &(-22i32).to_be_bytes());
                }
            }
            p.done = true;
            return None;
        }
        let r = p.request.as_ref()?;
        let admission = p
            .extension
            .as_mut()
            .and_then(|ext| ext.context.take().map(|data| (ext.configure, data)));
        let prepared = prepare(root, r, environment).and_then(|(job, mut launch)| {
            if let Some((configure, data)) = admission {
                configure(data, &mut launch)?;
            }
            Ok((job, launch))
        });
        match prepared {
            Ok((job, launch)) => {
                p.job = Some(job);
                return Some(launch);
            }
            Err(e) => {
                p.frame(4, e.to_string().as_bytes());
                p.frame(3, &(-22i32).to_be_bytes());
                p.done = true;
            }
        }
        None
    }
}
/// Apply the resolved login to an independent command view. Retain its
/// namespace, access restrictions and the permitted root capability set.
pub fn set_identity(child: &mut Vfs, uid: u32, gid: u32) {
    if (uid, gid) != (child.credentials.euid, child.credentials.egid) {
        let mut credentials = trames_vfs::Credentials::user_in_namespace(
            child.credentials.user_namespace.clone(),
            uid,
            gid,
        );
        credentials.landlock = child.credentials.landlock.clone();
        if credentials.user_namespace.from_global(false, uid) == Some(0) {
            credentials.caps = child.credentials.caps.clone();
        } else if child.credentials.caps.no_new_privs.get() {
            credentials.caps.no_new_privs.set();
        }
        child.credentials = credentials;
    }
}
fn prepare(
    root: &Vfs,
    r: &Request,
    base: &[String],
) -> Result<(Job, HostSpawn), Box<dyn core::error::Error>> {
    let mut host = root.clone();
    // This is a new host transport, not close(2) by PID 1. Discard only the
    // copied table view; closing it under PID 1 would release its POSIX locks.
    host.detach_file_table();
    host.set_lock_owner(0);
    host.set_controlling_terminal(None)?;
    let (mut child, input, output, terminal) = if r.tty {
        // The embedding grants inherited PTY descriptors just as it
        // grants pipes. No open performed by the command gains authority.
        let [master, slave] = host.command_pty()?;
        let pair = host.pty(master)?.ok_or("PTY unavailable")?.pair.clone();
        let (rows, cols) = r.size.unwrap_or((24, 80));
        pair.resize_from_host(rows, cols);
        let mut child = host.clone();
        // The detached transport table contained only this pair.
        child.dup3(slave, 0, 0)?;
        child.dup3(0, 1, 0)?;
        child.dup3(0, 2, 0)?;
        let master = retain(&host, master)?;
        (child, master.clone(), [Some(master), None], Some(pair))
    } else {
        let [stdin, input] = host.pipe(0)?;
        let [output, stdout] = host.pipe(0)?;
        let [error, stderr] = host.pipe(0)?;
        let input = retain(&host, input)?;
        let output = [Some(retain(&host, output)?), Some(retain(&host, error)?)];
        let mut child = host.clone();
        if stdin != 0 {
            child.dup3(stdin, 0, 0)?;
        }
        child.dup3(stdout, 1, 0)?;
        child.dup3(stderr, 2, 0)?;
        for fd in 3..6 {
            child.close(fd)?;
        }
        (child, input, output, None)
    };
    host.close_all();
    if let Some(user) = &r.user {
        if user.is_empty() {
            return Err("empty exec user".into());
        }
        let login = trames_vfs::account(&mut child, user);
        // Minimal images may omit passwd's conventional root entry. An unknown
        // non-root account must never inherit the resolver's root fallback.
        if !login.user_found && user != "root" {
            return Err(format!("unknown exec user: {user}").into());
        }
        let uid = child.credentials.mapped_id(false, login.uid)?;
        let gid = child.credentials.mapped_id(true, login.gid)?;
        set_identity(&mut child, uid, gid);
    }
    if let Some(cwd) = &r.cwd {
        child.chdir(cwd.as_bytes())?;
    }
    let mut environment = base.to_vec();
    for entry in &r.environment {
        let (key, _) = entry
            .split_once('=')
            .filter(|(key, _)| !key.is_empty())
            .ok_or("--setenv requires KEY=VALUE")?;
        environment.retain(|e| e.split_once('=').is_none_or(|(k, _)| k != key));
        environment.push(entry.clone());
    }
    let process = Arc::new(HostProcess::default());
    let launch = HostSpawn {
        argv: r.argv.iter().map(|s| s.as_bytes().to_vec()).collect(),
        environment: environment.iter().map(|s| s.as_bytes().to_vec()).collect(),
        vfs: child,
        process: process.clone(),
    };
    Ok((
        Job {
            input: Some(input),
            output,
            terminal,
            process,
        },
        launch,
    ))
}
fn retain(vfs: &Vfs, fd: u32) -> Result<DirectFd, Box<dyn core::error::Error>> {
    vfs.shared_files()
        .lookup(fd)
        .ok_or("descriptor not shared")??
        .direct_byte()
        .ok_or_else(|| "descriptor is not a byte resource".into())
}
#[cfg(not(target_os = "none"))]
impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inspection_requires_opt_in_and_never_admits_a_command() {
        let wire = || {
            let mut p = Peer::new(crate::multiplex::Channel::default());
            p.incoming.extend(INSPECT_MAGIC);
            p.incoming.extend(1u32.to_be_bytes());
            p
        };
        assert!(!wire().poll().0);
        let mut p = wire();
        p.enable_inspection(|_, op| {
            assert_eq!(op, 2);
            Ok(vec![7; 4100])
        });
        assert!(p.poll().0);
        assert!(!p.pending_request());
        p.incoming.push(2);
        assert!(p.poll().0 && p.pending_request());
        assert!(p.control(&Vfs::default(), &[]).is_none());
        assert!(p.job.is_none() && p.done && !p.pending_request());
        let frames = p.outgoing.make_contiguous();
        assert_eq!(&frames[..5], &[1, 0, 0, 16, 0]);
        assert_eq!(&frames[4101..4106], &[1, 0, 0, 0, 4]);
        assert_eq!(&frames[4110..], &[3, 0, 0, 0, 4, 0, 0, 0, 0]);
        let mut malformed = wire();
        malformed.enable_inspection(|_, _| panic!());
        malformed.incoming[11] = 2;
        assert!(!malformed.poll().0);
    }
    #[test]
    fn admission_extension_is_opt_in_and_acknowledges_only_publication() {
        let body = br#"{"request":{"argv":["echo"],"environment":[],"tty":false},"context":31}"#;
        let new_peer = || {
            let mut peer = Peer::new(crate::multiplex::Channel::default());
            peer.incoming.extend(ADMIT_MAGIC);
            peer.incoming.extend((body.len() as u32).to_be_bytes());
            peer.incoming.extend(body);
            peer
        };
        assert!(!new_peer().poll().0);
        let mut peer = new_peer();
        peer.enable_admission(|context, spawn| {
            assert_eq!(context, serde_json::json!(31));
            spawn.environment.push(b"X=1".to_vec());
            Ok(())
        });
        assert!(peer.poll().0);
        let launch = peer.control(&Vfs::default(), &[]).unwrap();
        assert_eq!(launch.environment, [b"X=1".to_vec()]);
        Peer::pump(&mut peer);
        assert!(peer.outgoing.is_empty());
        assert!(launch.process.publish(30));
        Peer::pump(&mut peer);
        Peer::pump(&mut peer);
        assert_eq!(
            peer.outgoing.make_contiguous(),
            &[5, 0, 0, 0, 4, 0, 0, 0, 30]
        );
        let mut missing = new_peer();
        missing.enable_admission(|_, _| Ok(()));
        assert!(missing.poll().0);
        let launch = missing.control(&Vfs::default(), &[]).unwrap();
        launch.process.fail(2);
        Peer::pump(&mut missing);
        assert!(missing.done);
        assert_eq!(missing.outgoing.front(), Some(&4));

        let mut bad = new_peer();
        bad.enable_admission(|_, _| Err("rejected policy".into()));
        assert!(bad.poll().0);
        assert!(bad.control(&Vfs::default(), &[]).is_none());
        assert!(bad.done);
        assert_eq!(bad.outgoing.front(), Some(&4));
    }
    #[test]
    fn signal_arriving_with_request_waits_for_admission_and_routes_once() {
        let mut peer = Peer::new(crate::multiplex::Channel::default());
        let body = br#"{"argv":["/bin/sh"],"environment":[],"tty":false}"#;
        peer.incoming.extend(MAGIC);
        peer.incoming.extend((body.len() as u32).to_be_bytes());
        peer.incoming.extend(body);
        peer.incoming.extend([2, 0, 0, 0, 1, 15]);
        assert!(peer.poll().0);
        let launch = peer.control(&Vfs::default(), &[]).unwrap();
        assert!(peer.poll().0);
        assert_eq!(peer.incoming.len(), 6);
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = calls.clone();
        launch.process.bind_control(Arc::new(move |pid, sig| {
            observed.lock().unwrap().push((pid, sig));
        }));
        assert!(launch.process.publish(24));
        assert!(peer.poll().0);
        assert!(peer.poll().0);
        assert!(peer.incoming.is_empty());
        assert_eq!(*calls.lock().unwrap(), [(24, 15)]);
    }

    #[test]
    fn completed_command_delivers_status_and_drains_late_stdin_until_client_disconnects() {
        let console = std::env::temp_dir().join(format!(
            "trames-exec-finish-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut server = Server::bind(&console, Vec::new()).unwrap();
        let mut client = UnixStream::connect(&server.path).unwrap();
        let (socket, _) = server.listener.accept().unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut peer = Peer {
            socket,
            incoming: Vec::new(),
            outgoing: VecDeque::new(),
            request: None,
            extension: None,
            inspection: None,
            job: None,
            stdin: VecDeque::new(),
            eof: false,
            done: true,
            write_closed: false,
        };
        peer.frame(3, &(37i32 << 8).to_be_bytes());
        server.peers.push(peer);
        client.write_all(&[0x41; 4096]).unwrap();
        server.poll().unwrap();
        client.set_nonblocking(true).unwrap();
        let mut result = Vec::<u8>::new();
        let mut eof = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !eof && std::time::Instant::now() < deadline {
            let mut bytes = [0; 32];
            match client.read(&mut bytes) {
                Ok(0) => eof = true,
                Ok(n) => result.extend(&bytes[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    std::thread::yield_now()
                }
                Err(e) => panic!("status lost while stdin was queued: {e}"),
            }
            server.poll().unwrap();
        }
        assert!(eof);
        assert_eq!(result, [3, 0, 0, 0, 4, 0, 0, 37, 0]);
        assert_eq!(server.peers.len(), 1);
        client.write_all(b"late stdin after output EOF").unwrap();
        server.poll().unwrap();
        assert_eq!(server.peers.len(), 1);
        drop(client);
        while !server.peers.is_empty() && std::time::Instant::now() < deadline {
            server.poll().unwrap();
            std::thread::yield_now();
        }
        assert!(server.peers.is_empty());
    }
    #[test]
    fn exec_wire_accepts_old_and_user_requests_but_rejects_unknown_fields() {
        let mut wire = serde_json::json!({
            "argv": ["true"], "environment": [], "cwd": null,
            "tty": false, "size": null
        });
        assert!(serde_json::from_value::<Request>(wire.clone())
            .unwrap()
            .user
            .is_none());
        wire["user"] = "root".into();
        assert_eq!(
            serde_json::from_value::<Request>(wire.clone())
                .unwrap()
                .user
                .as_deref(),
            Some("root")
        );
        wire["unexpected"] = true.into();
        assert!(serde_json::from_value::<Request>(wire).is_err());
    }
    #[test]
    fn selected_exec_user_has_guest_credentials_and_unknown_accounts_do_not_become_root() {
        let mut root = Vfs::default();
        root.mkdir_at(trames_vfs::AT_FDCWD, b"/etc", 0o755).unwrap();
        root.import_file(b"/etc/passwd", b"root:x:0:0:root:/:/bin/sh\ndev:x:1000:1001:Dev:/:/bin/sh\nbroken:x:no:1001:Bad:/:/bin/sh\n".to_vec()).unwrap();
        let fd = root
            .open_at(trames_vfs::AT_FDCWD, b"/root-secret", 0x42, 0o600)
            .unwrap();
        root.close(fd).unwrap();
        let request = |user: &str| Request {
            argv: vec!["true".into()],
            user: Some(user.into()),
            ..Default::default()
        };
        root.credentials.caps.no_new_privs.set();
        let (_, mut launch) = prepare(&root, &request("dev"), &[]).unwrap();
        assert!(launch.vfs.credentials.caps.no_new_privs.get());
        assert_eq!(
            (
                launch.vfs.credentials.uid,
                launch.vfs.credentials.euid,
                launch.vfs.credentials.fsuid
            ),
            (1000, 1000, 1000)
        );
        assert_eq!(
            (
                launch.vfs.credentials.gid,
                launch.vfs.credentials.egid,
                launch.vfs.credentials.fsgid
            ),
            (1001, 1001, 1001)
        );
        assert_eq!(launch.vfs.credentials.caps.effective, 0);
        assert!(launch
            .vfs
            .open_at(trames_vfs::AT_FDCWD, b"/root-secret", 0, 0)
            .is_err());
        assert!(prepare(&root, &request("missing"), &[]).is_err());
        assert!(prepare(&root, &request("broken"), &[]).is_err());
        let (_, launch) = prepare(&root, &request("root"), &[]).unwrap();
        assert_eq!(launch.vfs.credentials, root.credentials);
        let (_, launch) = prepare(&Vfs::default(), &request("root"), &[]).unwrap();
        assert_eq!(launch.vfs.credentials.euid, 0);
    }
    #[test]
    fn late_request_admission_notifies_before_new_sources_or_responses_are_waited_on() {
        for invalid_cwd in [false, true] {
            let console = std::env::temp_dir().join(format!(
                "trames-late-exec-{}-{}-{invalid_cwd}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let mut server = Server::bind(&console, vec!["PATH=/bin".into()]).unwrap();
            let mut wait = trames_linux::HostWait::new().unwrap();
            server.bind_wake(wait.wake());
            let _client = UnixStream::connect(&server.path).unwrap();
            let (socket, _) = server.listener.accept().unwrap();
            socket.set_nonblocking(true).unwrap();
            server.peers.push(Peer {
                socket,
                incoming: Vec::new(),
                outgoing: VecDeque::new(),
                extension: None,
                inspection: None,
                request: Some(Request {
                    argv: vec!["cat".into()],
                    cwd: invalid_cwd.then(|| "/missing-directory".into()),
                    ..Default::default()
                }),
                job: None,
                stdin: VecDeque::new(),
                eof: false,
                done: false,
                write_closed: false,
            });
            wait.begin();
            server.interest(&mut wait).unwrap();
            server.control(&Vfs::default());
            assert_eq!(server.peers[0].job.is_some(), !invalid_cwd);
            let start = std::time::Instant::now();
            wait.until(start + Duration::from_secs(2));
            wait.wait().unwrap();
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "new sources/response did not notify the embedding"
            );
        }
    }
    #[test]
    fn launch_transport_preserves_init_locks_and_owns_independent_binary_streams() {
        let mut root = Vfs::default();
        root.set_lock_owner(7);
        let file = root
            .open_at(trames_vfs::AT_FDCWD, b"/init-lock", 0x42, 0o600)
            .unwrap();
        let lock = root.normalize_lock(file, 1, 0, 0, 8).unwrap();
        root.record_lock_set(file, lock).unwrap();
        let mut contender = root.clone();
        contender.set_lock_owner(8);
        let wanted = contender.normalize_lock(file, 1, 0, 0, 8).unwrap();
        assert!(contender
            .record_lock_conflict(file, wanted)
            .unwrap()
            .is_some());
        let request = Request {
            argv: vec!["cat".into()],
            ..Default::default()
        };
        let (mut job, mut launch) = prepare(&root, &request, &["PATH=/bin".into()]).unwrap();
        assert!(contender
            .record_lock_conflict(file, wanted)
            .unwrap()
            .is_some());
        assert!(root.fd_kind(file).is_ok());
        assert!(launch.vfs.fd_kind(3).is_err());
        let bytes = b"a\0b\r\n\xff";
        assert_eq!(
            job.input.as_ref().unwrap().write(bytes).unwrap(),
            bytes.len()
        );
        assert_eq!(launch.vfs.read(0, bytes.len()).unwrap(), bytes);
        launch.vfs.write(1, b"output").unwrap();
        launch.vfs.write(2, b"error").unwrap();
        assert_eq!(job.output[0].as_ref().unwrap().read(16).unwrap(), b"output");
        assert_eq!(job.output[1].as_ref().unwrap().read(16).unwrap(), b"error");
        job.input = None;
        assert!(launch.vfs.read(0, 1).unwrap().is_empty());
        assert!(contender
            .record_lock_conflict(file, wanted)
            .unwrap()
            .is_some());
    }
}
