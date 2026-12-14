// SPDX-License-Identifier: GPL-3.0-or-later
//! Option state belongs to the endpoint, independent of descriptor flags.
use super::*;

#[derive(Default)]
pub(super) struct Options {
    pub timeouts: [Cell<Option<Duration>>; 2],
    pub passcred: Cell<bool>,
    stamp: Cell<u32>,
    linger: Cell<Option<Duration>>,
    toggles: Cell<u32>,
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
    pub(super) fn control(self: &Rc<Self>, n: u32, a: [u64; 6]) -> ResultCode {
        match n {
            201 => self.listen(a[1] as u32),
            204 => address::output(a[1], a[2], &self.name.borrow()),
            205 => address::output(a[1], a[2], &self.peer_name()?),
            208 | 209 if a[1] as u32 != 1 => Err(92),
            208 => self.set(a[2] as u32, a[3], a[4] as u32),
            209 => self.get(a[2] as u32, a[3], a[4]),
            210 if self.route.is_some() => Err(95),
            210 => {
                self.with_data(|d, s| d.shutdown(s, a[1] as u32))
                    .map_err(|e| e.0)?;
                self.changed();
                Ok(0)
            }
            _ => unreachable!(),
        }
    }

    fn set(&self, key: u32, at: u64, len: u32) -> ResultCode {
        let mut input = [0; 16];
        let count = match key {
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
            7 | 8 => {
                let amount = channel::buffer_bytes(key == 8, value).min(CAP);
                self.with_data(|d, s| d.set_buffer(s, key == 8, amount));
                if key == 7 {
                    self.budget.set_limit_unnotified(amount)
                }
                self.changed()
            }
            13 => opt.linger.set(net::parse_linger(&input).map_err(|e| e.0)?),
            16 => {
                opt.passcred.set(on);
                self.with_data(|d, s| d.set_passcred(s, on))
            }
            18 => self.with_data(|d, s| d.set_low_water(s, value.min(CAP as u32))),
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
    fn get(&self, key: u32, at: u64, len: u64) -> ResultCode {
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
        let opt = &self.options;
        let v = match key {
            2 | 6 | 9 | 15 => u32::from(opt.toggles.get() & (1 << key) != 0),
            3 => self.route.unwrap_or(self.kind),
            4 => self.with_data(|d, s| d.take_error(s)),
            7 | 8 => self.with_data(|d, s| d.buffer_size(s, key == 8)) as u32,
            13 => return output(&net::linger_bytes(opt.linger.get())),
            16 => opt.passcred.get().into(),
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
            38 => 0,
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
