// SPDX-License-Identifier: GPL-3.0-or-later
//! Adapter for a monitor-owned NIC. All operations, including destruction,
//! run on the same device loop. No Guest pointers enter the gateway.
use trames_net::{EthernetFrame, EthernetGateway, NetworkMode};
use trames_platform::fd::BorrowedFd;

type Receive = extern "C" fn(*const u8, usize);

#[unsafe(no_mangle)]
pub extern "C" fn session_net_open(devices: &super::Devices) -> *mut EthernetGateway {
    let mode = if devices.host {
        NetworkMode::Full
    } else {
        NetworkMode::Outbound
    };
    let gateway = EthernetGateway::new(2, mode).and_then(|mut gateway| {
        if devices.host {
            gateway.host_services()?;
        }
        for (index, &(kind, addr, port)) in devices.ports.iter().enumerate() {
            gateway.publish(addr, port, kind).inspect_err(|_| {
                // Identify the launch argument without logging the user's addresses.
                let family = if addr.is_ipv4() { "IPv4" } else { "IPv6" };
                eprintln!("Guest: binding {family} publication #{}", index + 1);
            })?;
        }
        Ok(gateway)
    });
    match gateway {
        Ok(g) => Box::into_raw(Box::new(g)),
        Err(e) => {
            eprintln!("network grant failed {e}");
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// The monitor holds the unique gateway and an immutable host copy of a
/// complete frame. The callback copies each reply synchronously.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_net_send(
    owner: &mut EthernetGateway,
    data: *const u8,
    size: usize,
    receive: Receive,
) {
    // SAFETY: the length was checked against the monitor's private buffer.
    if let Ok(frame) = EthernetFrame::new(unsafe { std::slice::from_raw_parts(data, size) }) {
        if let Some(reply) = owner.ingress(&frame) {
            receive(reply.0.as_ptr(), reply.0.len());
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn session_net_poll(owner: &mut EthernetGateway, receive: Receive) {
    for frame in owner.poll() {
        receive(frame.0.as_ptr(), frame.0.len());
    }
}

/// # Safety
/// All handles belong to this monitor and stay open until this call returns.
/// On macOS the kqueue combines the doorbell, CPU exit and console events.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_net_wait(
    owner: &EthernetGateway,
    bell: isize,
    console: isize,
    cpu: isize,
) -> i32 {
    let borrow = |raw: isize| {
        #[cfg(windows)]
        let fd = trames_platform::fd::RawFd::Event(raw);
        #[cfg(unix)]
        let fd = raw as i32;
        // SAFETY: live for the synchronous wait only.
        unsafe { BorrowedFd::borrow_raw(fd) }
    };
    let bell = borrow(bell);
    let mut events = [bell; 2];
    let count = if console != 0 {
        events[1] = borrow(console);
        2
    } else {
        1
    };
    match owner.wait_device(&events[..count], (cpu != 0).then(|| borrow(cpu))) {
        Ok(done) => i32::from(!done),
        Err(e) => {
            eprintln!("network device wait failed {e}");
            -1
        }
    }
}

/// # Safety
/// Unique owner from session_net_open, after the final device turn.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_net_close(owner: *mut EthernetGateway) {
    // SAFETY: the monitor consumes its unique handle exactly once.
    unsafe { drop(Box::from_raw(owner)) }
}
