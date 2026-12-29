// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::NetError;

fn host(nic: &Nic) -> Device {
    let ring = &nic.first().rx;
    // SAFETY: the test owns both endpoints of this grant throughout.
    unsafe { Device::new(ring.base as *mut u8, ring.dma, ring.layout) }.unwrap()
}

#[test]
fn fifo_is_default_and_an_opt_in_only_schedules_waiting_records() {
    for enabled in [false, true] {
        device(4, |nic| {
            let mut host = host(nic);
            let cfg = FqCodelConfig {
                quantum: 100,
                flows: 128,
                ..Default::default()
            };
            assert!(nic.fq_codel_stats(0).is_none());
            if enabled {
                nic.set_fq_codel(Some(cfg)).unwrap();
            }
            for i in 0..4 {
                assert_eq!(nic.send(None, frame(i)), 0);
            }
            if enabled {
                assert_eq!(nic.fq_codel_stats(0).unwrap().queued, 0);
            }
            let make = |port, id| {
                let ip = crate::conntrack::message(
                    core::net::SocketAddr::from(([10, 0, 0, 2], port)),
                    "192.0.2.2:4444".parse().unwrap(),
                    17,
                    0,
                    &[id; 58],
                );
                EthernetFrame::build([2; 6], [4; 6], 0x0800, &ip)
            };
            let a = 4000;
            let map = QueueMap::new(core::num::NonZeroUsize::new(128).unwrap(), 0);
            let key = |port| map.packet(make(port, 0).payload()).unwrap();
            let b = (4001..4200).find(|&p| key(a) != key(p)).unwrap();
            for (port, id) in [(a, 10), (a, 11), (a, 12), (b, 30)] {
                assert_eq!(nic.send(None, make(port, id)), 0);
            }
            assert_eq!(nic.flush(), 0);
            assert_eq!(nic.set_fq_codel(None), Err(NetError(16)));
            if enabled {
                let stats = nic.fq_codel_stats(0).unwrap();
                assert_eq!((stats.queued, stats.bytes), (4, 400));
            }
            for i in 0..4 {
                assert_eq!(host.pop_tx().unwrap().unwrap().0, frame(i).0);
            }
            assert_eq!(nic.flush(), 0);
            let values = [(); 4].map(|_| *host.pop_tx().unwrap().unwrap().0.last().unwrap());
            assert_eq!(
                values,
                if enabled {
                    [10, 30, 11, 12]
                } else {
                    [10, 11, 12, 30]
                }
            );
            assert_eq!(nic.flush(), 0);
            if enabled {
                let stats = nic.fq_codel_stats(0).unwrap();
                assert_eq!((stats.transmitted, stats.bytes, stats.dropped()), (4, 0, 0));
                nic.set_fq_codel(None).unwrap();
                assert!(nic.fq_codel_stats(0).is_none());
            }
        });
    }
}

#[test]
fn queue_pressure_drops_oldest_opaque_frames_once_and_reports_at_flush() {
    device(2, |nic| {
        let mut host = host(nic);
        nic.set_fq_codel(Some(FqCodelConfig::default())).unwrap();
        for i in 0..5 {
            assert_eq!(nic.send(None, frame(i)), 0);
        }
        assert_eq!(nic.flush(), 1);
        assert_eq!(nic.flush(), 0);
        let stats = nic.fq_codel_stats(0).unwrap();
        assert_eq!((stats.queued, stats.bytes, stats.dropped_limit), (2, 30, 1));
        for i in [0, 1, 3, 4] {
            assert_eq!(host.pop_tx().unwrap().unwrap().0, frame(i).0);
            assert_eq!(nic.flush(), 0);
        }
        assert_eq!(nic.fq_codel_stats(0).unwrap().transmitted, 2);
        nic.close();
        assert_eq!(nic.set_fq_codel(None), Err(NetError(19)));
    })
}
