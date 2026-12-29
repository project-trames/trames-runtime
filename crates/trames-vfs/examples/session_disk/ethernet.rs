// SPDX-License-Identifier: GPL-3.0-or-later
//! A separate monitor wait handle observes every data owner. Each pair
//! has one caller at a time. No Guest pointers enter the gateway.
use trames_net::{EthernetFrame, EthernetGateway, NetworkMode};
use trames_platform::fd::BorrowedFd;

// Fourteen bytes of Ethernet header, payload and its length, then an
// optional ten-byte virtio header. All borrowed until the callback returns.
type Receive = extern "C" fn(u16, *const u8, *const u8, usize, *const u8) -> i32;

#[unsafe(no_mangle)]
pub extern "C" fn session_net_tcp_gso(owner: &mut EthernetGateway) {
    owner.enable_private_tcp_gso();
}

#[unsafe(no_mangle)]
pub extern "C" fn session_net_udp_gso(owner: &mut EthernetGateway) {
    owner.enable_private_udp_gso();
}

/// # Safety
/// `owners` holds space for `pairs` unique data handles. The monitor
/// closes all of them and the returned wait handle after joining CPUs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_net_open(
    devices: &super::Devices,
    pairs: u16,
    owners: *mut *mut EthernetGateway,
) -> *mut EthernetGateway {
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
        gateway.split_private(pairs)
    });
    match gateway {
        Ok((observer, queues)) => {
            for (index, queue) in queues.into_iter().enumerate() {
                // SAFETY: split_private produced exactly pairs entries.
                unsafe { owners.add(index).write(Box::into_raw(Box::new(queue))) }
            }
            Box::into_raw(Box::new(observer))
        }
        Err(e) => {
            eprintln!("network grant failed {e}");
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// The monitor holds the unique gateway and an immutable host copy of a
/// complete frame. Replies are drained in order by session_net_poll_parts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_net_send_parts(
    owner: &mut EthernetGateway,
    data: *const u8,
    size: usize,
) -> i32 {
    // SAFETY: the length was checked against the monitor's private buffer.
    let snapshot = unsafe { std::slice::from_raw_parts(data, size) };
    let Some((hdr, packet)) = snapshot.split_at_checked(10) else {
        return 0;
    };
    if hdr[0] != 0 || hdr[1] != 0 {
        return i32::from(owner.ingress_snapshot(packet, hdr));
    }
    let Ok(frame) = EthernetFrame::new(packet) else {
        return 1;
    };
    owner.ingress_device(&frame);
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn session_net_poll_parts(owner: &mut EthernetGateway, pair: u16, receive: Receive) {
    owner.poll_device(|eth, payload, header| {
        receive(
            pair,
            eth.as_ptr(),
            payload.as_ptr(),
            payload.len(),
            header.as_ref().map_or(std::ptr::null(), |h| h.as_ptr()),
        ) != 0
    });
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

/// Called once on the observer after joining all processors and before
/// closing the data handles. The monitor has stopped reading guest slots.
#[unsafe(no_mangle)]
pub extern "C" fn session_net_finish(observer: &EthernetGateway) -> usize {
    observer.finish_device(std::time::Duration::from_secs(1))
}

/// # Safety
/// Unique owner from session_net_open, after the final device turn.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn session_net_close(owner: *mut EthernetGateway) {
    // SAFETY: the monitor consumes its unique handle exactly once.
    unsafe { drop(Box::from_raw(owner)) }
}
