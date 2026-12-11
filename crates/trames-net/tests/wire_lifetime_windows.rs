// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(windows)]
//! A separate process makes the handle census independent of parallel unit tests.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use trames_net::{Fabric, Network, NetworkMode, Socket};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut std::ffi::c_void;
    fn GetProcessHandleCount(process: *mut std::ffi::c_void, count: *mut u32) -> i32;
}
fn handles() -> u32 {
    let mut count = 0;
    assert_ne!(
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
        0
    );
    count
}
fn round(directory: &std::path::Path) {
    let a = Fabric::new().unwrap();
    let b = Fabric::new().unwrap();
    a.attach(directory, 2, false).unwrap();
    b.attach(directory, 3, false).unwrap();
    let na = Network::virtual_network(&a, 2, NetworkMode::Outbound).unwrap();
    let nb = Network::virtual_network(&b, 3, NetworkMode::Outbound).unwrap();
    let tx = na.socket(2, 2, 0).unwrap();
    let rx = nb.socket(2, 2, 0).unwrap();
    rx.bind("0.0.0.0:32004".parse().unwrap()).unwrap();
    let bytes = vec![0x5a; 60000];
    tx.send(&bytes, 0, Some("10.0.0.3:32004".parse().unwrap()))
        .unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let interests: [(Arc<Socket>, u16); 2] = [(tx.clone(), 0), (rx.clone(), 1)];
    loop {
        match rx.recv(60000, 0) {
            Ok(r) => {
                assert_eq!(r.data, bytes);
                break;
            }
            Err(trames_net::NetError(11)) => (),
            Err(e) => panic!("{e}"),
        }
        assert!(Instant::now() < end);
        trames_net::wait(&interests, Duration::from_millis(1)).unwrap();
    }
    drop((interests, tx, rx, na, nb, a, b));
    assert!(!directory.join("p2").exists() && !directory.join("p3").exists());
}
#[test]
fn repeated_real_wire_reconnects_return_all_native_handles() {
    let directory = std::env::temp_dir().join(format!("tn-handle-census-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    round(&directory); // Initialize process-wide Winsock/crypto state before census.
    let before = handles();
    for _ in 0..32 {
        round(&directory);
    }
    let after = handles();
    eprintln!("Wire handle census: before={before}, after={after}, reconnects=32");
    assert_eq!(
        after, before,
        "native handles leaked across Wire teardown/reconnect"
    );
    std::fs::remove_dir_all(directory).unwrap();
}
