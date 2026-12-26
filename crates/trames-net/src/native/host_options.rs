// SPDX-License-Identifier: GPL-3.0-or-later
//! Options on the original host descriptor and native TCP statistics.
use super::*;

#[cfg(target_vendor = "apple")]
pub(super) fn tcp_connection_info(fd: BorrowedFd<'_>) -> Result<libc::tcp_connection_info> {
    // SAFETY: the Darwin statistics structure contains only integer fields.
    let mut info: libc::tcp_connection_info = unsafe { core::mem::zeroed() };
    let mut length = core::mem::size_of_val(&info) as libc::socklen_t;
    // SAFETY: the descriptor is borrowed and the host writes at most length bytes.
    if unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_CONNECTION_INFO,
            (&mut info as *mut libc::tcp_connection_info).cast(),
            &mut length,
        )
    } != 0
    {
        return Err(from_io(io::Error::last_os_error()));
    }
    Ok(info)
}

impl Endpoint {
    pub(super) fn set_option(
        &self,
        family: u32,
        kind: u32,
        level: u32,
        name: u32,
        value: i32,
    ) -> Result<()> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return echo.set_option(level, name, value);
        }
        #[cfg(windows)]
        if kind == 2 && ((level, name) == (0, 1) || family == 10 && (level, name) == (41, 67)) {
            if level == 41 && !(-1..=255).contains(&value) {
                return Err(NetError(22));
            }
            let class = if level == 41 {
                value.max(0) as u8
            } else {
                value as u8
            };
            if level == 0 {
                self.control()?
                    .set_tos_v4(u32::from(class & !3))
                    .map_err(from_io)?;
            } else {
                self.set_traffic_class_v6(class & !3)?;
            }
            self.udp_ecn[usize::from(level == 41)]
                .store(class & 3, core::sync::atomic::Ordering::Relaxed);
            return Ok(());
        }
        let result = match (level, name) {
            (0, 1) => {
                let socket = self.control()?;
                let tos = if kind == 1 {
                    (value as u8 & !3) | (socket.tos_v4().map_err(from_io)? as u8 & 3)
                } else {
                    value as u8
                };
                socket.set_tos_v4(tos.into())
            }
            (41, 67) if family == 10 => {
                if !(-1..=255).contains(&value) {
                    return Err(NetError(22));
                }
                let class = value.max(0) as u8;
                let class = if kind == 1 {
                    (class & !3) | (self.traffic_class_v6()? as u8 & 3)
                } else {
                    class
                };
                return self.set_traffic_class_v6(class);
            }
            (1, 2) => self.control()?.set_reuse_address(value != 0),
            #[cfg(unix)]
            (1, 15) => self.control()?.set_reuse_port(value != 0),
            #[cfg(windows)]
            (1, 15) => return Err(NetError(92)),
            (1, 6) => self.control()?.set_broadcast(value != 0),
            (0, 2) if family == 2 && (1..=255).contains(&value) => {
                self.control()?.set_ttl_v4(value as u32)
            }
            (41, 16) if family == 10 && (1..=255).contains(&value) => {
                self.control()?.set_unicast_hops_v6(value as u32)
            }
            #[cfg(unix)]
            (1, 10) => self.control()?.set_out_of_band_inline(value != 0),
            #[cfg(windows)]
            (1, 10) => {
                self.oob_inline
                    .store(value != 0, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }
            (1, 9) => {
                let _keepalive = self.keepalive.lock().unwrap();
                self.control()?.set_keepalive(value != 0)
            }
            (1, 7 | 8) => {
                let bytes = if kind == 2 {
                    let size = crate::socket_buffer_size(name, value);
                    if cfg!(target_os = "linux") {
                        size / 2
                    } else {
                        size
                    }
                } else if value > 0 && value as usize <= MAX_BUFFER {
                    value as usize
                } else {
                    return Err(NetError(22));
                };
                if name == 7 {
                    self.control()?.set_send_buffer_size(bytes)
                } else {
                    self.control()?.set_recv_buffer_size(bytes)
                }
            }
            (6, 1) if kind == 1 => return self.set_nodelay(value),
            (6, 4..=6) if kind == 1 => {
                // The host helper toggles SO_KEEPALIVE while Linux's parameter
                // setter preserves it. Exclude only setters of this same state.
                let _keepalive = self.keepalive.lock().unwrap();
                if !(1..=if name == 6 { 127 } else { 32767 }).contains(&value) {
                    return Err(NetError(22));
                }
                let parameters = match name {
                    4 => TcpKeepalive::new().with_time(Duration::from_secs(value as u64)),
                    5 => TcpKeepalive::new().with_interval(Duration::from_secs(value as u64)),
                    _ => TcpKeepalive::new().with_retries(value as u32),
                };
                let socket = self.control()?;
                let enabled = socket.keepalive().map_err(from_io)?;
                let changed = socket.set_tcp_keepalive(&parameters);
                // socket2 enables SO_KEEPALIVE; Linux's individual TCP options
                // preserve it, including when the parameter operation fails.
                let restored = if enabled {
                    Ok(())
                } else {
                    socket.set_keepalive(false)
                };
                changed.and(restored)
            }
            #[cfg(unix)]
            (41, 26) if family == 10 => self.control()?.set_only_v6(value != 0),
            #[cfg(windows)]
            (41, 26) if family == 10 => return self.set_only_v6(value != 0),
            (1, 20 | 21) => return Err(NetError(95)), // guest timeout state is not implemented
            _ => return Err(NetError(92)),
        };
        result.map_err(from_io)
    }
    pub(super) fn get_option(&self, family: u32, kind: u32, level: u32, name: u32) -> Result<i32> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return echo.get_option(level, name);
        }
        #[cfg(windows)]
        if kind == 2 && ((level, name) == (0, 1) || family == 10 && (level, name) == (41, 67)) {
            let class = if level == 0 {
                self.control()?.tos_v4().map_err(from_io)? as i32
            } else {
                self.traffic_class_v6()?
            };
            return Ok(class
                | i32::from(
                    self.udp_ecn[usize::from(level == 41)]
                        .load(core::sync::atomic::Ordering::Relaxed),
                ));
        }
        match (level, name) {
            (0, 1) => self.control()?.tos_v4().map(|v| v as i32).map_err(from_io),
            (41, 67) if family == 10 => self.traffic_class_v6(),
            (1, 2) => Ok(i32::from(self.control()?.reuse_address().map_err(from_io)?)),
            #[cfg(unix)]
            (1, 15) => Ok(i32::from(self.control()?.reuse_port().map_err(from_io)?)),
            #[cfg(windows)]
            (1, 15) => Err(NetError(92)),
            (1, 10) => Ok(i32::from(self.oob_inline()?)),
            (1, 9) => Ok(i32::from(self.control()?.keepalive().map_err(from_io)?)),
            (1, 7) => Ok(self.control()?.send_buffer_size().map_err(from_io)? as i32),
            (1, 8) => Ok(self.control()?.recv_buffer_size().map_err(from_io)? as i32),
            (6, 1) if kind == 1 => self.nodelay(),
            #[cfg(unix)]
            (6, 4) if kind == 1 => Ok(self
                .control()?
                .tcp_keepalive_time()
                .map_err(from_io)?
                .as_secs() as i32),
            #[cfg(unix)]
            (6, 5) if kind == 1 => Ok(self
                .control()?
                .tcp_keepalive_interval()
                .map_err(from_io)?
                .as_secs() as i32),
            #[cfg(windows)]
            (6, 4 | 5) if kind == 1 => {
                host_windows::keepalive_parameter(self.as_fd(), name).map_err(from_io)
            }
            (6, 6) if kind == 1 => {
                Ok(self.control()?.tcp_keepalive_retries().map_err(from_io)? as i32)
            }
            #[cfg(unix)]
            (41, 26) if family == 10 => Ok(i32::from(self.control()?.only_v6().map_err(from_io)?)),
            #[cfg(windows)]
            (41, 26) if family == 10 => host_windows::only_v6(self.as_fd()).map_err(from_io),
            _ => Err(NetError(92)),
        }
    }

    pub(super) fn set_nodelay(&self, value: i32) -> Result<()> {
        self.control()?.set_tcp_nodelay(value != 0).map_err(from_io)
    }
    pub(super) fn nodelay(&self) -> Result<i32> {
        self.control()?
            .tcp_nodelay()
            .map(i32::from)
            .map_err(from_io)
    }

    // socket2 does not expose IPV6_TCLASS on iOS. Use the native ABI here on
    // every host, keeping guest option numbers out of the host call.
    pub(super) fn traffic_class_v6(&self) -> Result<i32> {
        let mut value: libc::c_int = 0;
        let mut length = core::mem::size_of_val(&value) as libc::socklen_t;
        // SAFETY: the retained descriptor and the initialized integer buffer
        // remain live throughout this synchronous host query.
        let result = unsafe {
            libc::getsockopt(
                self.as_fd().as_raw_fd(),
                libc::IPPROTO_IPV6,
                libc::IPV6_TCLASS,
                (&mut value as *mut libc::c_int).cast(),
                &mut length,
            )
        };
        if result == -1 {
            Err(from_io(io::Error::last_os_error()))
        } else {
            Ok(value.max(0))
        }
    }
    fn set_traffic_class_v6(&self, value: u8) -> Result<()> {
        let value = libc::c_int::from(value);
        // SAFETY: setsockopt borrows this local host integer for the call only.
        let result = unsafe {
            libc::setsockopt(
                self.as_fd().as_raw_fd(),
                libc::IPPROTO_IPV6,
                libc::IPV6_TCLASS,
                (&value as *const libc::c_int).cast(),
                core::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        if result == -1 {
            Err(from_io(io::Error::last_os_error()))
        } else {
            Ok(())
        }
    }
}

impl Endpoint {
    pub(super) fn linger(&self) -> Result<Option<Duration>> {
        self.control()?.linger().map_err(from_io)
    }
    pub(super) fn set_linger(&self, value: Option<Duration>) -> Result<()> {
        self.control()?.set_linger(value).map_err(from_io)
    }
    pub(super) fn send_buffer_size(&self) -> Result<usize> {
        self.control()?.send_buffer_size().map_err(from_io)
    }
    pub(super) fn recv_buffer_size(&self) -> Result<usize> {
        self.control()?.recv_buffer_size().map_err(from_io)
    }
    pub(super) fn enable_packet_info(&self, v6: bool, enabled: bool) -> Result<()> {
        pktinfo::enable(self, v6, enabled)
    }
    #[cfg(target_os = "linux")]
    pub(super) fn enable_errors(&self, enabled: bool) -> Result<()> {
        udp_errors::enable(self.as_fd().as_raw_fd(), enabled)
    }
    pub(super) fn tcp_info(&self) -> Result<[u8; 104]> {
        #[cfg(windows)]
        return host_windows::tcp_info(self.as_fd()).map_err(from_io);
        #[cfg(all(unix, not(any(target_os = "linux", target_vendor = "apple"))))]
        return Ok([0; 104]);
        #[cfg(any(target_os = "linux", target_vendor = "apple"))]
        {
            let mut out = [0; 104];
            #[cfg(target_os = "linux")]
            {
                let mut length = out.len() as libc::socklen_t;
                // SAFETY: initialized local ABI buffer and its exact writable length.
                if unsafe {
                    libc::getsockopt(
                        self.as_fd().as_raw_fd(),
                        libc::IPPROTO_TCP,
                        libc::TCP_INFO,
                        out.as_mut_ptr().cast(),
                        &mut length,
                    )
                } != 0
                {
                    return Err(from_io(io::Error::last_os_error()));
                }
            }
            #[cfg(target_vendor = "apple")]
            {
                let info = tcp_connection_info(self.as_fd())?;
                out[0] = match info.tcpi_state {
                    0 => 7,
                    1 => 10,
                    2 => 2,
                    3 => 3,
                    4 => 1,
                    5 => 8,
                    6 => 4,
                    7 => 11,
                    8 => 9,
                    9 => 5,
                    10 => 6,
                    _ => 7,
                };
                out[6] =
                    (info.tcpi_options & 3) as u8 | if info.tcpi_options & 4 != 0 { 4 } else { 0 };
                out[7] = info.tcpi_snd_wscale.min(15) | (info.tcpi_rcv_wscale.min(15) << 4);
                let mss = info.tcpi_maxseg.max(1);
                for (offset, value) in [
                    (8, info.tcpi_rto.saturating_mul(1000)),
                    (16, info.tcpi_maxseg),
                    (68, info.tcpi_srtt.saturating_mul(1000)),
                    (72, info.tcpi_rttvar.saturating_mul(1000)),
                    (76, info.tcpi_snd_ssthresh / mss),
                    (80, info.tcpi_snd_cwnd / mss),
                    (96, info.tcpi_rcv_wnd),
                ] {
                    out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
                }
            }
            Ok(out)
        }
    }
}
