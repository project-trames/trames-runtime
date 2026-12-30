// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(windows)]
//! This process only runs one test so unrelated handle activity cannot skew the count.
use std::net::TcpListener;
use trames_platform::{
    fd::{AsFd, AsRawFd},
    poll, pollfd, POLLIN,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

fn handles() -> u32 {
    let mut count = 0;
    // SAFETY: the current process pseudo-handle needs no close and count is writable.
    assert_ne!(
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
        0
    );
    count
}
#[test]
fn repeated_timeouts_release_all_poll_handles() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let (signal, sender) = trames_platform::notification().unwrap();
    let mut fds = [
        pollfd {
            fd: listener.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        },
        pollfd {
            fd: signal.as_fd().as_raw_fd(),
            events: POLLIN,
            revents: 0,
        },
    ];
    for (name, range) in [("event", 1..2), ("socket", 0..1), ("both", 0..2)] {
        let block = &mut fds[range];
        let mut sample = || {
            for _ in 0..32 {
                // SAFETY: both sources remain open through the wait.
                assert_eq!(unsafe { poll(block.as_mut_ptr(), block.len(), 1) }, 0);
                assert!(block.iter().all(|p| p.revents == 0));
            }
        };
        sample();
        let before = handles();
        for _ in 0..4 {
            sample();
        }
        let after = handles();
        eprintln!("{name} before={before} after={after}");
        assert!(after <= before, "{name} retained handles after timeout");
    }

    // A notification that wins the race must survive cleanup of all
    // idle socket requests. Reuse the same objects after every return.
    let idle: Vec<_> = (0..32)
        .map(|_| TcpListener::bind(("127.0.0.1", 0)).unwrap())
        .collect();
    let mut mixed = vec![fds[1]];
    mixed.extend(idle.iter().map(|socket| pollfd {
        fd: socket.as_raw_fd(),
        events: POLLIN,
        revents: 0,
    }));
    let mut wake = || {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(2));
                sender.notify().unwrap();
            });
            // SAFETY: the slice and every source outlive this wait.
            let n = unsafe { poll(mixed.as_mut_ptr(), mixed.len(), 2000) };
            assert_eq!(
                n,
                1,
                "unexpected {:?}",
                mixed.iter().map(|p| p.revents).collect::<Vec<_>>()
            );
            assert_eq!(mixed[0].revents, POLLIN);
            assert!(mixed[1..].iter().all(|p| p.revents == 0));
        });
        signal.clear().unwrap();
    };
    wake();
    let before = handles();
    for _ in 0..32 {
        wake();
    }
    let after = handles();
    eprintln!("wake before={before} after={after}");
    assert!(
        after <= before,
        "idle sockets retained handles after a wake"
    );
}
