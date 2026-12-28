// SPDX-License-Identifier: GPL-3.0-or-later
// Compile in a separate process with the ordinary System allocation probe.
// The shared streams fixture supplies connected() and the in-memory link.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use trames_tcpip_core::iface::TcpQueue;

fn measure<R>(f: impl FnOnce() -> R) -> (R, u64, u64) {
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

fn trial(v6: bool, count: usize, path: &str, varying: bool) {
    let (mut a, mut b) = connected(v6, 256 * 1024);
    let now = Instant::from_millis(10);
    let mut queue = TcpQueue::new(&mut b.iface, &mut b.set, 1500, 128);
    assert!(queue.attach(&mut b.set, b.h));
    a.socket().set_nagle_enabled(false);
    a.socket().set_congestion_control(CongestionControl::None);
    let mss = a.socket().send_mss();
    let body: Vec<_> = (0..count * mss).map(|i| (i % 251) as u8).collect();
    assert_eq!(a.socket().send_slice(&body), Ok(body.len()));
    a.send(&mut b, 10);
    assert_eq!(b.link.rx.len(), count);
    let ((), calls, bytes) = measure(|| {
        for (i, (packet, original)) in b.link.rx.iter().enumerate() {
            let mut meta = *original;
            if varying {
                meta.mark = (i % 2) as u32;
            }
            match path {
                "owned" => queue.receive(now, (packet.clone(), meta)).unwrap(),
                #[cfg(feature = "borrowed")]
                "slice" => assert!(queue.receive_slice(now, packet, meta)),
                _ => unreachable!(),
            }
        }
    });
    let (received, poll_calls, poll_bytes) = measure(|| queue.poll(now).received);
    assert_eq!(queue.socket(b.h).unwrap().peek(body.len()).unwrap(), body);
    queue.transmit_batch(&mut a.link.rx);
    assert!(queue.restore(&mut b.iface, &mut b.set));
    let ip = if v6 { 6 } else { 4 };
    let tags = if varying { "alternate" } else { "same" };
    println!(
        "{ip},{count},{mss},{tags},{path},{received},{calls},{bytes},{poll_calls},{poll_bytes}"
    );
}

fn main() {
    for v6 in [false, true] {
        for count in [1, 2, 4, 8, 16, 32, 44, 64] {
            for varying in [false, true] {
                trial(v6, count, "owned", varying);
                #[cfg(feature = "borrowed")]
                trial(v6, count, "slice", varying);
            }
        }
    }
}
