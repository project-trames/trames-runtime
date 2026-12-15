// SPDX-License-Identifier: GPL-3.0-or-later
//! Option state belongs to the endpoint, independent of descriptor flags.
use super::*;

#[derive(Default)]
pub(super) struct Options {
    pub timeouts: [Cell<Option<Duration>>; 2],
    pub passcred: Cell<bool>,
    stamp: Cell<u32>,
    pub(super) linger: Cell<Option<Duration>>,
    toggles: Cell<u32>,
    pub(super) send_configured: Cell<bool>,
}

impl Options {
    pub(super) fn enabled(&self, key: u32) -> bool {
        self.toggles.get() & (1 << key) != 0
    }
}
impl Socket {
    pub(super) fn inherit(&self, listener: &Socket) {
        let options = listener.with_data(|d, s| d.options(s));
        self.with_data(|d, s| d.inherit_options(s, options));
        for i in 0..2 {
            self.options.timeouts[i].set(listener.options.timeouts[i].get())
        }
        self.options.passcred.set(listener.options.passcred.get());
        self.options.stamp.set(listener.options.stamp.get());
        self.options.linger.set(listener.options.linger.get());
        self.options.toggles.set(listener.options.toggles.get());
    }
    pub(in crate::files) fn control(
        self: &Rc<Self>,
        files: &mut Files,
        n: u32,
        a: [u64; 6],
    ) -> ResultCode {
        match n {
            201 if self.tcp.is_some() => self.listen_tcp(files, a[1] as u32),
            201 => self.listen(a[1] as u32),
            204 => address::output(a[1], a[2], &self.name.borrow()),
            205 => address::output(a[1], a[2], &self.peer_name()?),
            208 if self.route.is_some() && a[1] as u32 == 270 => {
                self.set_netlink(a[2] as u32, a[3], a[4] as u32)
            }
            208 if a[1] as u32 != 1 => {
                let ip = self.tcp.as_ref().ok_or(92u32)?;
                if (a[4] as i32) < 4 {
                    return Err(22);
                }
                let mut raw = [0; 4];
                memory::read(a[3], &mut raw)?;
                ip.option(a[1] as u32, a[2] as u32, Some(u32::from_le_bytes(raw)))?;
                Ok(0)
            }
            208 => self.set(a[2] as u32, a[3], a[4] as u32),
            209 => self.get(a[1] as u32, a[2] as u32, a[3], a[4]),
            210 if self.route.is_some() => Err(95),
            210 if self.tcp.is_some() && self.link.borrow().peer.is_none() => {
                if a[1] as u32 > 2 {
                    return Err(22);
                }
                if self.listener.borrow().is_none() {
                    return Err(107);
                }
                if a[1] as u32 != 1 {
                    self.listener.borrow_mut().take();
                    self.tcp.as_ref().unwrap().cancel();
                    self.notify.wake();
                }
                Ok(0)
            }
            210 => {
                let how = a[1] as u32;
                if let Some(ip) = &self.tcp {
                    if how > 2 {
                        return Err(22);
                    }
                    if how != 1 {
                        ip.read_shutdown.set(true);
                    }
                    if how != 0 {
                        self.with_data(|d, s| d.shutdown(s, 1)).map_err(|e| e.0)?;
                    }
                } else {
                    self.with_data(|d, s| d.shutdown(s, how)).map_err(|e| e.0)?;
                }
                self.changed();
                Ok(0)
            }
            _ => unreachable!(),
        }
    }

    fn set(&self, key: u32, at: u64, len: u32) -> ResultCode {
        let mut input = [0; 16];
        let count = match key {
            26 if self.route.is_some() => {
                if len != 16 {
                    return Err(22);
                }
                16
            }
            20 | 21 | 66 | 67 => 16,
            13 => 8,
            _ => 4,
        };
        if (len as i32) < count as i32 {
            return Err(22);
        }
        memory::read(at, &mut input[..count])?;
        let value = u32::from_le_bytes(input[..4].try_into().unwrap());
        let on = value != 0;
        let opt = &self.options;
        match key {
            2 | 6 | 9 | 15 => {
                let bit = 1 << key;
                opt.toggles
                    .set((opt.toggles.get() & !bit) | if on { bit } else { 0 });
            }
            26 | 27 | 44 if self.route.is_some() => {
                let ep = self.route.as_ref().unwrap();
                if ep.locked.get() && (key != 44 || !on) {
                    return Err(1);
                }
                match key {
                    26 => {
                        let n = value as u16 as usize;
                        if !(1..=4096).contains(&n) {
                            return Err(22);
                        }
                        let ptr = u64::from_le_bytes(input[8..].try_into().unwrap());
                        let mut bytes = vec![0; n * 8];
                        memory::read(ptr, &mut bytes)?;
                        *ep.filter.borrow_mut() =
                            Some(net::filter::Program::new(&bytes).map_err(|e| e.0)?)
                    }
                    27 => {
                        ep.filter.borrow_mut().take().ok_or(2u32)?;
                    }
                    _ => ep.locked.set(on),
                }
            }
            7 | 8 | 32 | 33 => {
                if key >= 32
                    && !process::has_cap(trames_kernel::credentials::capabilities::NET_ADMIN)
                {
                    return Err(1);
                }
                let receive = matches!(key, 8 | 33);
                let requested = if key >= 32 {
                    (value as i32).max(0) as u32
                } else {
                    value.min(DEFAULT_BUFFER as u32)
                };
                let amount = channel::buffer_bytes(receive, requested);
                self.with_data(|d, s| d.set_buffer(s, receive, amount));
                if !receive {
                    opt.send_configured.set(true);
                    self.budget.set_limit_unnotified(amount)
                }
                self.changed()
            }
            13 => opt.linger.set(net::parse_linger(&input).map_err(|e| e.0)?),
            16 => {
                opt.passcred.set(on);
                self.with_data(|d, s| d.set_passcred(s, on && self.tcp.is_none()))
            }
            18 => self.with_data(|d, s| d.set_low_water(s, value)),
            20 | 21 | 66 | 67 => opt.timeouts[usize::from(matches!(key, 20 | 66))]
                .set(net::parse_timeout(input).map_err(|e| e.0)?),
            29 | 35 | 63 | 64 => {
                let next = if on { key } else { 0 };
                opt.stamp.set(next);
                self.with_data(|d, s| d.set_timestamp(s, next))
            }
            _ => return Err(92),
        }
        Ok(0)
    }
    fn get(&self, level: u32, key: u32, at: u64, len: u64) -> ResultCode {
        let mut raw = [0; 4];
        memory::read(len, &mut raw)?;
        let max = i32::from_le_bytes(raw);
        if max < 0 {
            return Err(22);
        }
        let output = |bytes: &[u8]| {
            let n = bytes.len().min(max as usize);
            memory::store(at, &bytes[..n])?;
            memory::store(len, &(n as u32).to_le_bytes())?;
            Ok(0)
        };
        if let Some(ep) = &self.route {
            if level == 270 {
                return ep.get(key, at, len, max as usize);
            }
            if level == 1 && key == 26 {
                let filter = ep.filter.borrow();
                let count = filter.as_ref().map_or(0, |f| f.instructions());
                if max != 0 {
                    if (max as usize) < count {
                        return Err(22);
                    }
                    if let Some(f) = filter.as_ref() {
                        memory::store(at, &f.encode())?
                    }
                }
                memory::store(len, &(count as u32).to_le_bytes())?;
                return Ok(0);
            }
        }
        if level != 1 {
            let v = self.tcp.as_ref().ok_or(92u32)?.option(level, key, None)?;
            return output(&v.to_le_bytes());
        }
        let opt = &self.options;
        let v = match key {
            2 | 6 | 9 | 15 => u32::from(opt.enabled(key)),
            3 => self.route.as_ref().map_or(self.kind, |ep| ep.kind),
            4 if self.tcp.is_some() && self.link.borrow().peer.is_none() => {
                self.tcp.as_ref().unwrap().take_error()
            }
            4 => self.with_data(|d, s| d.take_error(s)),
            7 | 8 => self.with_data(|d, s| d.buffer_size(s, key == 8)) as u32,
            13 => return output(&net::linger_bytes(opt.linger.get())),
            16 => opt.passcred.get().into(),
            17 if self.tcp.is_some() => {
                return output(
                    [0u32, u32::MAX, u32::MAX]
                        .map(u32::to_le_bytes)
                        .as_flattened(),
                )
            }
            17 => {
                let ids = self
                    .link
                    .borrow()
                    .peer
                    .as_ref()
                    .map_or([0, u32::MAX, u32::MAX], |p| p.identity);
                return output(ids.map(u32::to_le_bytes).as_flattened());
            }
            18 => self.with_data(|d, s| d.low_water(s)),
            20 | 21 | 66 | 67 => {
                return output(&net::timeout_bytes(
                    opt.timeouts[usize::from(matches!(key, 20 | 66))].get(),
                ))
            }
            29 | 35 | 63 | 64 => u32::from(opt.stamp.get() == key),
            30 => self.listener.borrow().is_some().into(),
            38 if self.tcp.is_some() => 6,
            38 => self.route.as_ref().map_or(0, |ep| ep.protocol),
            44 if self.route.is_some() => self.route.as_ref().unwrap().locked.get().into(),
            39 if self.tcp.is_some() => self.tcp.as_ref().unwrap().family,
            39 => {
                if self.route.is_some() {
                    16
                } else {
                    1
                }
            }
            _ => return Err(92),
        };
        output(&v.to_le_bytes())
    }
}
