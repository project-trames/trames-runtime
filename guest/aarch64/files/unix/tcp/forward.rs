// SPDX-License-Identifier: GPL-3.0-or-later
//! A granted host listener is a source of byte streams. Each peer owns
//! one ordinary channel endpoint, never a user-visible descriptor.
//! Single-vCPU launch serializes IRQ handling and socket operations.
use super::*;
use core::net::Ipv4Addr;
use core::sync::atomic::{
    AtomicU32,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};

pub(super) const LANES: usize = 8;
const BASE: usize = memory::STREAMS as usize;
const RING: u32 = 65536;
const OPEN: u32 = 1 << 8;
const STOP: u32 = 1 << 9;
const FIN: u32 = 1;
const RESET: u32 = 2;
const GENERATION: usize = 0;
const STATUS: usize = 1;
const RX_TAIL: usize = 2;
const TX_HEAD: usize = 3;
const DONE: usize = 4;
const FLAGS: usize = 5;
const RX_HEAD: usize = 6;
const TX_TAIL: usize = 7;
const WANT_TX: usize = 8;
const _: () = assert!(4096 + LANES * 3 * RING as usize <= 2 << 20);

fn destination() -> Option<SocketAddr> {
    // SAFETY: immutable supervisor launch record. Zero without a grant.
    let cap = unsafe { (0x11f0c8 as *const u64).read() };
    let port = cap as u16;
    (cap >> 16 == 0x54524d530001 && port != 0).then(|| loopback(port))
}

pub(crate) fn enabled() -> bool {
    destination().is_some()
}
fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn word(address: usize) -> &'static AtomicU32 {
    // SAFETY: fixed aligned control fields in the permanent EL1 grant.
    unsafe { &*(address as *const AtomicU32) }
}

fn kick(bits: u32) {
    if word(BASE + 4).fetch_or(bits, Release) == 0 {
        crate::files::bell(crate::ENDPOINT + 56);
    }
}

pub(super) fn listening(bind: Binding) {
    if destination().is_some_and(|a| bind.local.port() == a.port() && bind.covers(a.ip())) {
        kick(OPEN);
    }
}

#[derive(Clone, Copy)]
pub(super) struct Lane {
    index: usize,
    generation: u32,
    eof: bool,
}

impl Lane {
    fn base(self) -> usize {
        BASE + 4096 + self.index * 3 * RING as usize
    }
    fn field(self, n: usize) -> &'static AtomicU32 {
        word(self.base() + 4 * n)
    }
    fn notify(self) {
        kick(1 << self.index);
    }
    fn finish(self, flags: u32) {
        self.field(FLAGS).store(flags, Release);
        // Final access to this generation. The provider may now drain
        // outstanding TX and reuse the storage before the next IRQ.
        self.field(DONE).store(self.generation, Release);
        self.notify();
    }
    fn attach(self, files: &mut Files, dest: SocketAddr, status: u32) -> Result<Rc<Socket>, u32> {
        let source = loopback((status >> 16) as u16);
        let ports = &files.unix.tcp;
        let listener = ports.listener(dest, source).ok_or(111u32)?;
        if !listener.room() || ports.in_use(dest, source) {
            return Err(111);
        }
        let client = files.unix.allocate(1, 2, 6)?;
        client.local(source);
        listener.establish(files, &client, dest)?;
        // Batch a full ring per send unless the listener selected SO_SNDBUF.
        client.with_data(|d, s| {
            d.set_buffer(s, false, RING as usize);
            if !listener.options.send_configured.get() {
                d.set_buffer(1 - s, false, RING as usize);
            }
        });
        client.ip().forward.set(Some(self));
        Ok(client)
    }

    fn input(&mut self, d: &mut Data, s: usize, status: u32) -> bool {
        let mut head = self.field(RX_HEAD).load(Relaxed);
        let tail = self.field(RX_TAIL).load(Acquire);
        let mut progress = false;
        while head != tail {
            let used = tail.wrapping_sub(head);
            assert!(used <= RING);
            let offset = head % RING;
            let n = used.min(RING - offset);
            // SAFETY: acquired, contiguous RX bytes remain ours until RX_HEAD.
            let bytes = unsafe {
                core::slice::from_raw_parts(
                    (self.base() + (RING + offset) as usize) as *const u8,
                    n as usize,
                )
            };
            let Ok(sent) = d.send::<false, false>(
                s,
                bytes,
                None,
                None,
                false,
                time::timestamp,
                |_| unreachable!(),
            ) else {
                break;
            };
            if sent == 0 {
                break;
            }
            head = head.wrapping_add(sent as u32);
            progress = true;
        }
        if progress {
            self.field(RX_HEAD).store(head, Release);
        }
        if !self.eof && status & FIN != 0 && head == tail {
            d.shutdown(s, 1).unwrap();
            self.eof = true;
            progress = true;
        }
        progress
    }

    fn output(self, d: &mut Data, s: usize) -> bool {
        let start = self.field(TX_TAIL).load(Relaxed);
        let mut tail = start;
        while d.readable_bytes(s) != 0 {
            let used = tail.wrapping_sub(self.field(TX_HEAD).load(Acquire));
            assert!(used <= RING);
            if used == RING {
                // Pair with the provider's exchange after TX_HEAD advances.
                // Recheck to cover a drain just before arming the wakeup.
                self.field(WANT_TX).swap(1, AcqRel);
                if tail.wrapping_sub(self.field(TX_HEAD).load(Acquire)) == RING {
                    break;
                }
                continue;
            }
            let offset = tail % RING;
            let n = (RING - used).min(RING - offset);
            let bytes = d
                .receive::<false>(s, n as usize, 0x40, true, true)
                .0
                .unwrap()
                .unwrap()
                .data;
            assert!(!bytes.is_empty() && bytes.len() <= n as usize);
            // SAFETY: sole TX producer, bounded free span, published below.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    (self.base() + (2 * RING + offset) as usize) as *mut u8,
                    bytes.len(),
                )
            };
            tail = tail.wrapping_add(bytes.len() as u32);
        }
        if tail != start {
            self.field(TX_TAIL).store(tail, Release);
        }
        tail != start
    }
}

impl Socket {
    pub(in crate::files::unix) fn forward_progress(&self) {
        let Some(mut lane) = self.tcp.as_ref().and_then(|ip| ip.forward.get()) else {
            return;
        };
        let status = lane.field(STATUS).load(Acquire);
        let peer = self.other();
        let (changed, empty, eof, reset) = self.with_data(|d, s| {
            let rx = peer.is_some() && lane.input(d, s, status);
            let reset = d.take_error(s) != 0;
            let tx = !reset && lane.output(d, s);
            (
                rx || tx,
                d.readable_bytes(s) == 0,
                d.poll(s, 0x2000, None).0 & 0x2000 != 0,
                reset,
            )
        });
        if reset || peer.is_none() && empty {
            self.ip().forward.set(None);
            lane.finish(if reset { RESET } else { FIN });
            return;
        }
        self.ip().forward.set(Some(lane));
        let fin = empty && eof && lane.field(FLAGS).load(Relaxed) & FIN == 0;
        if fin {
            lane.field(FLAGS).store(FIN, Release);
        }
        if changed || fin {
            if let Some(peer) = peer {
                peer.notify.wake();
            }
            lane.notify();
        }
    }
}

pub(crate) fn receive() {
    let bits = word(BASE).swap(0, AcqRel);
    let dest = destination().unwrap();
    let mut owner = FILES.0.borrow_mut();
    let files = owner.as_mut().unwrap();
    for index in 0..LANES {
        if bits & (1 << index) == 0 {
            continue;
        }
        let mut lane = Lane {
            index,
            generation: 0,
            eof: false,
        };
        lane.generation = lane.field(GENERATION).load(Acquire);
        let mut client = files.unix.tcp.clients[index].take();
        if lane.generation == lane.field(DONE).load(Relaxed) {
            continue;
        }
        let status = lane.field(STATUS).load(Acquire);
        if status & RESET != 0 {
            // Dropping an attached stream signals ECONNRESET to the application.
            drop(client);
            lane.finish(RESET);
            continue;
        }
        if client
            .as_ref()
            .is_none_or(|c| c.ip().forward.get().is_none())
        {
            client = lane.attach(files, dest, status).ok();
        }
        if let Some(c) = client {
            c.forward_progress();
            if c.ip().forward.get().is_some() {
                files.unix.tcp.clients[index] = Some(c);
            }
        } else {
            lane.finish(RESET);
        }
    }
    drop(owner);
    if bits & STOP != 0 {
        schedule::family::shutdown_init();
    }
}
