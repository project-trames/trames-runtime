// SPDX-License-Identifier: GPL-3.0-or-later
//! One browser Worker owns one interpreter session. Parked syscalls retain
//! guest registers, never a borrowed Rust stack or a JS promise.
// Share Linux load accounting without pulling in native kernel stack switching.
extern crate alloc;
mod fs;
#[allow(dead_code)]
#[path = "../../crates/trames-shared/src/load.rs"]
mod load;
mod memory;
mod syscall;
mod tty;
use fs::{Fd, Fs};
use memory::{Budget, Space};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
};
use trames_execution::{Aarch64Abi, SyscallEntry};
use trames_interpreter::{wasm::ticks, Cpu, Event};
use tty::Tty;
type Errno = i32;
type Result<T> = std::result::Result<T, Errno>;
const EFAULT: Errno = 14;
const EINVAL: Errno = 22;
const ENOMEM: Errno = 12;
const BLOCK: Errno = -1;
const MAX_TASKS: usize = 32;
const STAGING: usize = 32 * 1024 * 1024 + 4096;

#[link(wasm_import_module = "env")]
extern "C" {
    fn wall_ms() -> f64;
}
fn now() -> u64 {
    // SAFETY: synchronous read of wall-clock milliseconds, no memory access.
    unsafe { wall_ms() as u64 }
}

struct Task {
    cpu: Cpu,
    mem: Space,
    pid: u32,
    parent: u32,
    group: u32,
    cwd: String,
    exe: String,
    cmdline: std::rc::Rc<Vec<u8>>,
    cpu_ns: u64,
    start_ticks: u64,
    files: trames_kernel_files::Table<Fd>,
    pending: Option<SyscallEntry<Aarch64Abi>>,
    deadline: Option<u64>,
    status: Option<u32>,
    mask: u64,
    actions: BTreeMap<u64, [u8; 32]>,
    umask: u32,
}
const NS_PER_TICK: u64 = 10_000_000; // Linux USER_HZ = 100

struct Accounting {
    start_ns: u64,
    boot_seconds: u64,
    busy_ns: u64,
    last_pid: u32,
    switches: u64,
    load: load::Load,
}
impl Accounting {
    fn elapsed(&self) -> u64 {
        ticks().saturating_sub(self.start_ns)
    }
}

struct Session {
    accounting: Accounting,
    template: Space,
    busybox: std::rc::Rc<fs::Node>,
    fs: Fs,
    tty: Tty,
    tasks: VecDeque<Task>,
    zombies: Vec<(u32, u32, u32, u32)>,
    next: u32,
    steps: u64,
    calls: u64,
    exit: Option<u32>,
}
impl Session {
    fn load(fs: &Fs, exe: &fs::Node, budget: &Budget) -> Result<Space> {
        let loader = fs.get("/lib/ld-musl-aarch64.so.1").ok();
        let ld = loader.as_ref().map(|n| n.data.borrow());
        Space::image(
            &exe.data.borrow(),
            ld.as_ref().map(|v| v.as_slice()),
            budget,
        )
    }
    fn new(guest: &[u8], cols: u16, rows: u16) -> Result<Self> {
        let mut fs = Fs::new(guest)?;
        fs.add_pid(1);
        let path = fs.walk("/", "/bin/sh", true)?;
        let busybox = fs.get(&path)?;
        let template = Self::load(&fs, &busybox, &Budget::default())?;
        let mut mem = template.clone();
        let env = [
            "PATH=/bin:/usr/bin:/sbin:/usr/sbin",
            "HOME=/home/demo",
            "TERM=xterm-256color",
            "USER=root",
            "LOGNAME=root",
            "LANG=C.UTF-8",
            "SHELL=/bin/sh",
            "ENV=/etc/ashrc",
            "PS1=trames:\\w # ",
            "PWD=/home/demo",
        ]
        .map(String::from);
        let cpu = mem.start(&["/bin/sh".into(), "-i".into()], &env)?;
        let mut files = trames_kernel_files::Table::default();
        for fd in 0..3 {
            files.insert(fd, fs.open("/dev/tty".into(), 2, 0)?);
        }
        let task = Task {
            cpu,
            mem,
            pid: 1,
            parent: 0,
            group: 1,
            exe: path,
            cmdline: std::rc::Rc::new(b"/bin/sh\0-i\0".to_vec()),
            cpu_ns: 0,
            start_ticks: 0,
            cwd: "/home/demo".into(),
            files,
            pending: None,
            deadline: None,
            status: None,
            mask: 0,
            actions: BTreeMap::new(),
            umask: 0o022,
        };
        Ok(Self {
            accounting: Accounting {
                start_ns: ticks(),
                boot_seconds: now() / 1000,
                busy_ns: 0,
                last_pid: 0,
                switches: 0,
                load: load::Load::default(),
            },
            template,
            busybox,
            fs,
            tty: Tty::new(cols, rows),
            tasks: VecDeque::from([task]),
            zombies: vec![],
            next: 2,
            steps: 0,
            calls: 0,
            exit: None,
        })
    }
    fn interrupt(&mut self) {
        let fg = self.tty.line.foreground;
        for t in &mut self.tasks {
            if t.group == fg && t.pid != 1 {
                t.status = Some(2);
            }
        }
    }
    fn finish(&mut self, t: Task, status: u32) {
        if t.pid == 1 {
            self.exit = Some(status);
            self.tasks.clear();
            return;
        }
        self.fs.remove_pid(t.pid);
        for child in &mut self.tasks {
            if child.parent == t.pid {
                child.parent = 1;
            }
        }
        for z in &mut self.zombies {
            if z.0 == t.pid {
                z.0 = 1;
            }
        }
        self.zombies.push((t.parent, t.pid, t.group, status));
    }
    fn turn(&mut self, t: &mut Task, budget: u32) -> u32 {
        let mut retired = 0;
        while retired < budget && t.status.is_none() {
            let entry = if let Some(entry) = t.pending {
                entry
            } else {
                retired += 1;
                match t.cpu.step(&mut t.mem) {
                    Ok(Event::Continue | Event::Yield) => continue,
                    Ok(Event::Syscall) => {
                        self.calls += 1;
                        SyscallEntry::aarch64(&t.cpu)
                    }
                    fault => {
                        self.tty.write(
                            format!("\nTrames: pid {} at {:#x}: {fault:?}\n", t.pid, t.cpu.pc)
                                .as_bytes(),
                        );
                        t.status = Some(11);
                        break;
                    }
                }
            };
            let result = self.syscall(t, entry.dispatch_number(), entry.args);
            if result == Err(BLOCK) {
                t.pending = Some(entry);
                break;
            }
            t.pending = None;
            t.deadline = None;
            t.cpu
                .set_x(0, result.unwrap_or_else(|e| (-(e as i64)) as u64));
            if self.tty.output.len() >= 65536 {
                break;
            }
        }
        self.steps += retired as u64;
        retired
    }
    // Zero requests another slice. A positive result is the next clock
    // deadline; -1 waits exclusively for input and -2 means the shell exited.
    fn pump(&mut self) -> i32 {
        // Charge a long wait to the tasks runnable before wakeup. A sleeping
        // terminal needs no periodic timer just to update its load average.
        let seconds = self.accounting.elapsed() / 1_000_000_000;
        self.accounting.load.sample(
            seconds,
            self.tasks.iter().filter(|t| t.pending.is_none()).count(),
        );
        let mut budget = 50000;
        let mut stalled = 0;
        while self.exit.is_none() && budget > 0 && self.tty.output.len() < 65536 {
            if stalled >= self.tasks.len() {
                let next = self.tasks.iter().filter_map(|t| t.deadline).min();
                return next.map_or(-1, |t| {
                    t.saturating_sub(ticks())
                        .div_ceil(1_000_000)
                        .min(i32::MAX as u64) as i32
                });
            }
            let mut task = self.tasks.pop_front().unwrap();
            let start = ticks();
            let used = self.turn(&mut task, budget.min(8192));
            // A single virtual CPU. Keep completed tasks' time in the total,
            // but don't bill blocked syscall retries to sleeping processes.
            if used != 0 {
                let ns = ticks().saturating_sub(start);
                task.cpu_ns += ns;
                self.accounting.busy_ns += ns;
                if self.accounting.last_pid != task.pid {
                    self.accounting.switches += 1;
                    self.accounting.last_pid = task.pid;
                }
            }
            budget -= used;
            if let Some(status) = task.status {
                self.finish(task, status);
                stalled = 0;
            } else {
                self.tasks.push_back(task);
                if used == 0 {
                    stalled += 1
                } else {
                    stalled = 0
                }
            }
        }
        if self.exit.is_some() {
            -2
        } else {
            0
        }
    }
}

thread_local! {
    static SESSION:RefCell<Option<Session>>=const{RefCell::new(None)};
    static INPUT:RefCell<Vec<u8>>=RefCell::new(vec![0;65536]);
}
fn session<R>(f: impl FnOnce(&mut Session) -> R) -> R {
    SESSION.with_borrow_mut(|slot| f(slot.as_mut().expect("session initialized")))
}
#[no_mangle]
pub extern "C" fn input_ptr() -> *mut u8 {
    INPUT.with_borrow_mut(|b| b.as_mut_ptr())
}
#[no_mangle]
pub extern "C" fn reserve(n: usize) -> *mut u8 {
    if n > STAGING {
        return std::ptr::null_mut();
    }
    INPUT.with_borrow_mut(|buf| {
        buf.resize(n.max(65536), 0);
        buf.as_mut_ptr()
    })
}
#[no_mangle]
pub extern "C" fn start(size: usize, cols: u16, rows: u16) -> i32 {
    if size > INPUT.with_borrow(Vec::len) {
        return EINVAL;
    }
    match INPUT.with_borrow(|buf| Session::new(&buf[..size], cols, rows)) {
        Ok(s) => {
            SESSION.set(Some(s));
            0
        }
        Err(e) => e,
    }
}
#[no_mangle]
pub extern "C" fn send(n: usize) {
    if n <= 65536 {
        session(|s| {
            INPUT.with_borrow(|buf| {
                if s.tty.input(&buf[..n]) {
                    s.interrupt();
                }
            })
        })
    }
}
#[no_mangle]
pub extern "C" fn resize(cols: u16, rows: u16) {
    session(|s| s.tty.line.resize(rows, cols))
}
#[no_mangle]
pub extern "C" fn pump() -> i32 {
    session(Session::pump)
}
#[no_mangle]
pub extern "C" fn output_ptr() -> *const u8 {
    session(|s| s.tty.output.as_ptr())
}
#[no_mangle]
pub extern "C" fn output_len() -> usize {
    session(|s| s.tty.output.len())
}
#[no_mangle]
pub extern "C" fn drain() {
    session(|s| s.tty.output.clear())
}
#[no_mangle]
pub extern "C" fn instructions() -> f64 {
    session(|s| s.steps as f64)
}
#[no_mangle]
pub extern "C" fn syscalls() -> f64 {
    session(|s| s.calls as f64)
}
#[no_mangle]
pub extern "C" fn status() -> u32 {
    session(|s| s.exit.unwrap_or(0))
}
