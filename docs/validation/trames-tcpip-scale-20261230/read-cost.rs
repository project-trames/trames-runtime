// SPDX-License-Identifier: GPL-3.0-or-later
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

fn measured<R>(f: impl FnOnce() -> R) -> (R, u64, u64) {
    counter::CALLS.store(0, Ordering::Relaxed);
    counter::BYTES.store(0, Ordering::Relaxed);
    counter::ACTIVE.store(true, Ordering::Relaxed);
    let result = f();
    counter::ACTIVE.store(false, Ordering::Relaxed);
    (
        result,
        counter::CALLS.load(Ordering::Relaxed),
        counter::BYTES.load(Ordering::Relaxed),
    )
}

fn trial(v6: bool, packets: usize, retain: bool) {
    let (mut a, mut b) = connected(v6, 256 * 1024);
    a.socket().set_nagle_enabled(false);
    a.socket().set_congestion_control(CongestionControl::None);
    b.socket().set_ack_delay(None);
    a.link.gso = if packets == 0 { 0 } else { 65535 };
    let mut body = vec![7u8; 60 * 1024];
    for i in 0..3 {
        body[0] = i as u8;
        let ms = i * 10 + 10;
        for chunk in body.chunks(body.len() / packets.max(1)) {
            assert_eq!(a.socket().send_slice(chunk), Ok(chunk.len()));
            a.send(&mut b, ms);
        }
        let count = b.link.rx.len();
        let ((), poll, poll_bytes) = measured(|| b.send(&mut a, ms + 1));
        assert_eq!(b.socket().recv_queue(), body.len());
        let (bytes, read, read_bytes) = measured(|| {
            let s = b.socket();
            if retain {
                let mut data = Vec::with_capacity(body.len());
                s.recv_with(body.len(), |a, b| {
                    data.extend_from_slice(a);
                    data.extend_from_slice(b);
                    (data.len(), ())
                })
                .unwrap();
                data
            } else {
                s.recv_owned(body.len())
            }
        });
        assert_eq!(bytes, body);
        assert_eq!(b.socket().recv_queue(), 0);
        a.poll(ms + 2);
        assert_eq!(a.socket().send_queue(), 0);
        if i == 2 {
            let mode = if retain { "retain" } else { "owned" };
            let ip = if v6 { 6 } else { 4 };
            let kept = b.socket().buffer_allocation(true);
            println!("{ip},{count},{mode},{poll},{read},{poll_bytes},{read_bytes},{kept}");
        }
    }
}

fn main() {
    println!("ip,packets,mode,poll_calls,read_calls,poll_bytes,read_bytes,kept");
    for v6 in [false, true] {
        for packets in [1, 2, 4, 8, 16, 0] {
            trial(v6, packets, false);
            trial(v6, packets, true);
        }
    }
}
