// SPDX-License-Identifier: GPL-3.0-or-later
//! A single, trusted development monitor on this machine receives a
//! temporary outbound grant. Never bind a public listener.
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use trames_net::{EthernetGateway, NetworkMode};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    if let [mode, device, fd] = std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        use nix::libc;
        use std::os::fd::{AsFd, FromRawFd};
        if mode != "--outbound" || device != "--tap-fd" {
            return Err("expected --outbound --tap-fd FD".into());
        }
        let raw: i32 = fd.parse()?;
        if raw < 3 {
            return Err("expected inherited TAP".into());
        }
        // SAFETY: fcntl validates the inherited number and returns a fresh fd.
        let copy = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 3) };
        if copy < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: sole owner of the duplicate, consumed by serve_tap.
        let tap = unsafe { std::fs::File::from_raw_fd(copy) };
        let gateway = EthernetGateway::new(2, NetworkMode::Outbound)?;
        let stats = gateway.serve_tap(tap, std::io::stdin().as_fd())?;
        println!(
            "packets={} dropped={} rejected={}",
            stats.packets, stats.dropped, stats.gateway_rejected
        );
        return Ok(());
    }
    if std::env::args().skip(1).ne(["--outbound"]) {
        return Err("usage: session_gateway --outbound".into());
    }
    let gateway = EthernetGateway::new(2, NetworkMode::Outbound)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    println!("ready {}", listener.local_addr()?.port());
    std::io::stdout().flush()?;
    let (stream, _) = listener.accept()?;
    drop(listener);
    let stats = gateway.serve(stream)?;
    println!(
        "packets={} dropped={} rejected={}",
        stats.packets, stats.dropped, stats.gateway_rejected
    );
    Ok(())
}
