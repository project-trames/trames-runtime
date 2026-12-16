// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise production socket admission, transport and teardown without a host.
use alloc::sync::Arc;
use core::time::Duration;
use trames_net::{Fabric, NetError, Network, NetworkMode};
use trames_shared::{IoSignal, IoWake};

struct Wake;
impl IoWake for Wake {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        assert!(!super::PREEMPT.disabled());
    }
}

pub fn probe() {
    let wake: Arc<dyn IoWake> = Arc::new(Wake);
    let signal = IoSignal::new(5, Arc::downgrade(&wake));
    let next = IoSignal::new(6, Arc::downgrade(&wake));
    let fabric = Fabric::new().unwrap();
    let net = Network::virtual_network(&fabric, 2, NetworkMode::Full).unwrap();
    let addr = "127.0.0.1:38562".parse().unwrap();
    let timeout = Some(Duration::from_millis(79));
    {
        let udp = net.socket(2, 2, 0).unwrap();
        let wait = udp
            .with_data(&signal, |s| {
                s.with_control(&next, |_| panic!("overlapping control"))
                    .err()
                    .unwrap()
            })
            .ok()
            .unwrap();
        assert!(next.ready());
        drop(wait);
        next.reset();
        udp.with_control(&next, |s| {
            s.bind(addr).unwrap();
            s.set_io_timeout(true, timeout);
            assert_eq!(s.io_timeouts(), [None, timeout]);
        })
        .ok()
        .unwrap();
        udp.with_data(&signal, |s| {
            assert!(matches!(s.recv(5, 0), Err(NetError(11))));
            assert_eq!(s.send(b"hello", 0, Some(addr)), Ok(5));
            assert_eq!(s.recv(5, 0).unwrap().data, b"hello");
        })
        .ok()
        .unwrap();
    }
    assert_eq!(net.live_sockets(), 0);
    let listener = net.socket(2, 1, 0).unwrap();
    listener
        .with_control(&signal, |s| {
            s.bind(addr).unwrap();
            s.listen(1).unwrap();
        })
        .ok()
        .unwrap();
    let client = net.socket(2, 1, 0).unwrap();
    client
        .with_control(&signal, |s| {
            s.set_io_timeout(false, timeout);
            assert_eq!(s.connect(addr), Err(NetError(115)));
        })
        .ok()
        .unwrap();
    client
        .with_data(&signal, |s| {
            assert_eq!(s.connect_complete(), Ok(true));
            assert_eq!(s.io_timeouts(), [timeout, None]);
            assert!(s.direct_tcp().is_none());
        })
        .ok()
        .unwrap();
    let (peer, _) = listener
        .with_control(&signal, |s| s.accept().unwrap())
        .ok()
        .unwrap();
    client
        .with_data(&signal, |s| assert_eq!(s.send(b"stream", 0, None), Ok(6)))
        .ok()
        .unwrap();
    peer.with_data(&next, |s| {
        assert_eq!(s.recv(6, 0).unwrap().data, b"stream");
        assert!(s.direct_tcp().is_none());
    })
    .ok()
    .unwrap();
    client
        .with_control(&signal, |s| s.shutdown(1).unwrap())
        .ok()
        .unwrap();
    peer.with_data(&next, |s| assert!(s.recv(1, 0).unwrap().data.is_empty()))
        .ok()
        .unwrap();
    drop((listener, peer, client));
    assert_eq!(net.live_sockets(), 0);
}
