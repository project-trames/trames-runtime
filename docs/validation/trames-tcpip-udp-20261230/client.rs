// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Barrier};
use std::time::Instant;

const UDP: i32 = 17;
const UDP_SEGMENT: i32 = 103;
const UDP_GRO: i32 = 104;
const WAIT_ONE: i32 = 0x10000;
const TRUNC: i32 = 32;
const WINDOW: usize = 16;

// Linux 64-bit little-endian UAPI. The buffers and headers are stable
// throughout each call, including zero-length and truncated receives.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct IoVec {
    base: usize,
    len: usize,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Msg {
    name: usize,
    name_len: u32,
    iov: usize,
    iov_len: usize,
    control: usize,
    control_len: usize,
    flags: i32,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Multi {
    msg: Msg,
    len: u32,
}
const _: () = assert!(size_of::<Multi>() == 64 && cfg!(target_endian = "little"));
unsafe extern "C" {
    fn syscall(number: i64, ...) -> i64;
    fn setsockopt(fd: i32, level: i32, option: i32, value: *const i32, len: u32) -> i32;
}

// The musl archive shipped with this Rust target implements sendmmsg as
// repeated sendmsg calls. Exercise the actual Linux batch ABI on both sides.
#[cfg(target_arch = "aarch64")]
const MMSG: (i64, i64) = (269, 243);
#[cfg(target_arch = "x86_64")]
const MMSG: (i64, i64) = (307, 299);

unsafe fn sendmmsg(fd: i32, msgs: *mut Multi, len: u32, flags: i32) -> i32 {
    // SAFETY: the caller supplies len readable entries with writable lengths.
    unsafe { syscall(MMSG.0, fd, msgs, len, flags) as i32 }
}
unsafe fn recvmmsg(fd: i32, msgs: *mut Multi, len: u32, flags: i32, timeout: usize) -> i32 {
    // SAFETY: the caller supplies len writable entries and a null timeout.
    unsafe { syscall(MMSG.1, fd, msgs, len, flags, timeout) as i32 }
}

struct Batch {
    data: Vec<Vec<u8>>,
    vectors: Vec<IoVec>,
    control: Vec<[u64; 4]>,
    headers: Vec<Multi>,
}
impl Batch {
    fn new(count: usize, size: usize) -> Self {
        Self {
            data: vec![vec![0; size]; count],
            vectors: vec![IoVec::default(); count],
            control: vec![[0; 4]; count],
            headers: vec![Multi::default(); count],
        }
    }
    fn prepare(&mut self, count: usize, gro: bool) {
        for i in 0..count {
            self.vectors[i] = IoVec {
                base: self.data[i].as_mut_ptr() as usize,
                len: self.data[i].len(),
            };
            self.headers[i] = Multi {
                msg: Msg {
                    iov: &mut self.vectors[i] as *mut _ as usize,
                    iov_len: 1,
                    control: if gro {
                        self.control[i].as_mut_ptr() as usize
                    } else {
                        0
                    },
                    control_len: if gro { 32 } else { 0 },
                    ..Default::default()
                },
                len: 0,
            };
        }
    }
    fn send(&mut self, sock: &UdpSocket) -> usize {
        let n = self.data.len();
        self.prepare(n, false);
        // SAFETY: all n iovecs and their storage remain live through the syscall.
        let sent = unsafe { sendmmsg(sock.as_raw_fd(), self.headers.as_mut_ptr(), n as u32, 0) };
        assert!(sent >= 0, "sendmmsg {}", io::Error::last_os_error());
        for i in 0..sent as usize {
            assert_eq!(self.headers[i].len as usize, self.data[i].len());
        }
        sent as usize
    }
    fn recv(&mut self, sock: &UdpSocket, count: usize, gro: bool, flags: i32) -> io::Result<usize> {
        self.prepare(count, gro);
        // SAFETY: count distinct destination buffers and optional control
        // areas, with a null timeout pointer. Socket receive timeout applies.
        let n = unsafe {
            recvmmsg(
                sock.as_raw_fd(),
                self.headers.as_mut_ptr(),
                count as u32,
                WAIT_ONE | flags,
                0,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }
    fn segment(&self, i: usize) -> Option<usize> {
        let hdr = self.headers[i].msg;
        assert_eq!(hdr.flags & (TRUNC | 8), 0);
        if hdr.control_len == 0 {
            return None;
        }
        let c = &self.control[i];
        assert!((20..=32).contains(&hdr.control_len));
        assert_eq!(c[0], 20);
        assert_eq!(c[1] as i32, UDP);
        assert_eq!((c[1] >> 32) as i32, UDP_GRO);
        Some(c[2] as u32 as usize)
    }
}
fn option(sock: &UdpSocket, name: i32, value: i32) {
    // SAFETY: the kernel copies one live 32-bit integer synchronously.
    assert_eq!(
        unsafe { setsockopt(sock.as_raw_fd(), UDP, name, &value, 4) },
        0,
        "setsockopt {name} {}",
        io::Error::last_os_error()
    );
}
fn udp(host: IpAddr, base: u16, i: usize) -> UdpSocket {
    let local: IpAddr = if host.is_ipv6() { "::" } else { "0.0.0.0" }
        .parse()
        .unwrap();
    let sock = UdpSocket::bind((local, 34048 + i as u16)).unwrap();
    sock.connect((host, base + 8 * i as u16)).unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(350)))
        .unwrap();
    sock
}
fn check(host: IpAddr, base: u16) {
    let sock = udp(host, base, 0);
    let mut out = Batch::new(5, 0);
    out.data = vec![
        b"prefix".to_vec(),
        vec![],
        vec![9; 31],
        vec![7; 4096],
        vec![0; 65536],
    ];
    // The oversized last message must not undo or replay any earlier send.
    assert_eq!(out.send(&sock), 4);
    let mut input = Batch::new(4, 4096);
    input.prepare(4, false);
    input.vectors[2].len = 8;
    // SAFETY: all four prepared receive buffers are writable. The third
    // is intentionally shortened to verify this message's truncation.
    let n = unsafe { recvmmsg(sock.as_raw_fd(), input.headers.as_mut_ptr(), 4, TRUNC, 0) };
    assert_eq!(n, 4, "recvmmsg {}", io::Error::last_os_error());
    for i in 0..4 {
        let len = out.data[i].len();
        assert_eq!(input.headers[i].len as usize, len);
        assert_eq!(input.headers[i].msg.flags & TRUNC != 0, i == 2);
        let n = len.min(input.vectors[i].len);
        assert_eq!(input.data[i][..n], out.data[i][..n]);
    }
    option(&sock, UDP_SEGMENT, 13);
    let payload: Vec<u8> = (0..33).collect();
    assert_eq!(sock.send(&payload).unwrap(), 33);
    for part in payload.chunks(13) {
        let mut b = [0; 40];
        let n = sock.recv(&mut b).unwrap();
        assert_eq!(&b[..n], part);
    }
    println!("integrity=ok partial=4 empty=1 truncated=1 fragmented=4096 tail=7");
}
#[derive(Default)]
struct Counts {
    sent: usize,
    received: usize,
    groups: usize,
    reads: usize,
    late: usize,
    reordered: usize,
}
#[derive(Clone)]
struct Config {
    host: IpAddr,
    port: u16,
    mode: String,
    size: usize,
    span: Duration,
    barrier: Arc<Barrier>,
}

fn timeout(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}
fn worker(cfg: Config, i: usize) -> Counts {
    let sock = udp(cfg.host, cfg.port, i);
    let gro = cfg.mode == "gso";
    if gro {
        option(&sock, UDP_SEGMENT, cfg.size as i32);
        option(&sock, UDP_GRO, 1);
    }
    let mut out = Batch::new(WINDOW, cfg.size);
    let mut input = Batch::new(WINDOW, if gro { WINDOW * cfg.size } else { cfg.size });
    let mut packed = vec![0; WINDOW * cfg.size];
    for (j, packet) in out.data.iter_mut().enumerate() {
        packet.fill((17 * i + j) as u8);
    }
    let mut counts = Counts::default();
    cfg.barrier.wait();
    let end = Instant::now() + cfg.span;
    let mut round = 0u32;
    while Instant::now() < end {
        round += 1;
        for (j, p) in out.data.iter_mut().enumerate() {
            p[..4].copy_from_slice(&round.to_le_bytes());
            p[4] = j as u8;
        }
        let sent = match cfg.mode.as_str() {
            "plain" => {
                for p in &out.data {
                    assert_eq!(sock.send(p).unwrap(), cfg.size);
                }
                WINDOW
            }
            "mmsg" => out.send(&sock),
            "gso" => {
                for (d, p) in packed.chunks_mut(cfg.size).zip(&out.data) {
                    d.copy_from_slice(p);
                }
                assert_eq!(sock.send(&packed).unwrap(), packed.len());
                WINDOW
            }
            _ => panic!("invalid mode"),
        };
        assert!(sent > 0);
        counts.sent += sent;
        let mut got = 0;
        let mut seen = [false; WINDOW];
        let mut largest = 0;
        while got < sent {
            let n = if cfg.mode == "plain" {
                match sock.recv(&mut input.data[0]) {
                    Ok(n) => {
                        input.headers[0].len = n as u32;
                        1
                    }
                    Err(e) if timeout(&e) => break,
                    Err(e) => panic!("recv {e}"),
                }
            } else {
                match input.recv(&sock, sent - got, gro, 0) {
                    Ok(n) if n != 0 => n,
                    Ok(_) => break,
                    Err(e) if timeout(&e) => break,
                    Err(e) => panic!("recvmmsg {e}"),
                }
            };
            counts.reads += 1;
            for k in 0..n {
                let size = input.headers[k].len as usize;
                if gro && size > cfg.size {
                    assert_eq!(input.segment(k), Some(cfg.size));
                    counts.groups += 1;
                } else {
                    assert_eq!(size, cfg.size);
                }
                for p in input.data[k][..size].chunks(cfg.size) {
                    assert_eq!(p.len(), cfg.size);
                    let seq = u32::from_le_bytes(p[..4].try_into().unwrap());
                    if seq < round {
                        counts.late += 1;
                        continue;
                    }
                    assert_eq!(seq, round);
                    let j = usize::from(p[4]);
                    assert!(j < sent && !seen[j], "duplicate or foreign datagram");
                    if j < largest {
                        counts.reordered += 1;
                    }
                    largest = largest.max(j);
                    seen[j] = true;
                    assert_eq!(p, out.data[j]);
                    counts.received += 1;
                    got += 1;
                }
            }
        }
    }
    counts
}
fn latency(cfg: Config, index: usize, tcp: u16, kind: &str) {
    let target = SocketAddr::new(cfg.host, tcp);
    let mut stream = (kind == "tcp").then(|| TcpStream::connect(target).unwrap());
    if let Some(s) = &stream {
        s.set_nodelay(true).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    }
    let media = (kind == "media").then(|| udp(cfg.host, cfg.port, index));
    let dns = UdpSocket::bind("0.0.0.0:0").unwrap();
    dns.connect("10.0.0.1:53").unwrap();
    dns.set_read_timeout(Some(Duration::from_millis(350)))
        .unwrap();
    let mut query=*b"\x00\x01\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07gateway\x06trames\x00\x00\x01\x00\x01";
    let mut data = [0x5a; 160];
    let mut b = [0; 512];
    let mut samples = Vec::new();
    let mut lost = 0;
    let mut id = 0u16;
    cfg.barrier.wait();
    let end = Instant::now() + cfg.span;
    while Instant::now() < end {
        id = id.wrapping_add(1);
        let start = Instant::now();
        data[..2].copy_from_slice(&id.to_be_bytes());
        let valid = if let Some(s) = &mut stream {
            s.write_all(&data[..32]).unwrap();
            s.read_exact(&mut b[..32]).unwrap();
            assert_eq!(b[..32], data[..32]);
            true
        } else if kind == "dns" {
            query[..2].copy_from_slice(&id.to_be_bytes());
            dns.send(&query).unwrap();
            match dns.recv(&mut b) {
                Ok(n) => {
                    n >= 12 && b[..2] == query[..2] && b[2] & 128 != 0 && b[3] & 15 == 0 && b[7] > 0
                }
                Err(e) if timeout(&e) => false,
                Err(e) => panic!("DNS {e}"),
            }
        } else {
            let media = media.as_ref().unwrap();
            media.send(&data).unwrap();
            match media.recv(&mut b) {
                Ok(n) => data == b[..n],
                Err(e) if timeout(&e) => false,
                Err(e) => panic!("media {e}"),
            }
        };
        let elapsed = start.elapsed();
        if valid {
            samples.push(elapsed.as_micros());
        } else {
            lost += 1;
        }
        thread::sleep(Duration::from_millis(20).saturating_sub(elapsed));
    }
    samples.sort_unstable();
    assert!(!samples.is_empty(), "no replies for {kind}");
    let p = |pct: usize| samples[(samples.len() * pct).div_ceil(100) - 1];
    println!(
        "probe={kind} replies={} lost={lost} p50_us={} p95_us={} p99_us={} max_us={}",
        samples.len(),
        p(50),
        p(95),
        p(99),
        p(100)
    );
}

pub fn run(args: &[String]) {
    let host = args[1].parse().unwrap();
    let port = args[2].parse().unwrap();
    let tcp = args[3].parse().unwrap();
    let mode = args[4].clone();
    if mode == "check" {
        check(host, port);
        return;
    }
    let size: usize = args[5].parse().unwrap();
    let flows: usize = args[6].parse().unwrap();
    let span = Duration::from_millis(args[7].parse().unwrap());
    let mixed = args[8] == "mixed";
    assert!((1..=8).contains(&flows) && (8..=1400).contains(&size));
    let barrier = Arc::new(Barrier::new(1 + flows + if mixed { 3 } else { 0 }));
    let cfg = Config {
        host,
        port,
        mode,
        size,
        span,
        barrier,
    };
    let threads = (0..flows)
        .map(|i| {
            let c = cfg.clone();
            thread::spawn(move || worker(c, i))
        })
        .collect::<Vec<_>>();
    let mut probes = Vec::new();
    if mixed {
        for kind in ["dns", "tcp", "media"] {
            let c = cfg.clone();
            probes.push(thread::spawn(move || latency(c, flows, tcp, kind)));
        }
    }
    cfg.barrier.wait();
    let start = Instant::now();
    let mut totals = Counts::default();
    let mut low = usize::MAX;
    let mut high = 0;
    for h in threads {
        let s = h.join().unwrap();
        low = low.min(s.received);
        high = high.max(s.received);
        totals.sent += s.sent;
        totals.received += s.received;
        totals.groups += s.groups;
        totals.reads += s.reads;
        totals.late += s.late;
        totals.reordered += s.reordered;
    }
    let elapsed = start.elapsed().as_secs_f64();
    for h in probes {
        h.join().unwrap();
    }
    let pps = totals.received as f64 / elapsed;
    println!("mode={} flows={flows} size={size} seconds={elapsed:.6} sent={} received={} lost={} late={} reordered={} gro={} reads={} min={low} max={high} pps={pps:.1} mbps={:.3}",
        cfg.mode,totals.sent,totals.received,totals.sent-totals.received,totals.late,totals.reordered,totals.groups,totals.reads,pps*size as f64*8./1e6);
}
