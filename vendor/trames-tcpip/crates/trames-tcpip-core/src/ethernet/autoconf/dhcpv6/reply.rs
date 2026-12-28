//! Match replies to the active exchange, then update a single IA_NA.
use super::*;

impl State {
    fn offer(&mut self, now: Instant, server: &[u8], options: d::Options<'_>) -> Result<bool> {
        let Some(ia) = Assigned::parse(options, self.config.iaid, self.capacity())? else {
            return Ok(false);
        };
        if ia.status != 0 || !ia.values.iter().any(|e| e.2 != 0) {
            return Ok(false);
        }
        let preference = match options.unique(d::PREFERENCE)? {
            None => 0,
            Some(&[n]) => n,
            Some(_) => return Err(Error::Invalid),
        };
        if self
            .offer
            .as_ref()
            .is_none_or(|o| o.preference < preference)
        {
            let addresses = ia
                .values
                .into_iter()
                .filter(|e| e.2 != 0)
                .map(|e| e.0)
                .collect();
            self.offer = Some(Offer {
                preference,
                server: server.to_vec(),
                addresses,
            });
        }
        if preference == 255 || self.timer.attempts > 1 {
            self.timer.next = now;
        }
        Ok(true)
    }

    fn assign(&mut self, now: Instant, server: &[u8], ia: Assigned, resolver: Resolver) {
        let capacity = self.capacity();
        for &(ip, _, valid) in &ia.values {
            if valid == 0 {
                self.addresses.remove(&ip);
            }
        }
        for (ip, preferred, valid) in ia.values {
            if valid == 0 {
                continue;
            }
            let preferred = until(now, preferred);
            let valid = until(now, valid);
            if let Some(a) = self.addresses.get_mut(&ip) {
                a.preferred = preferred;
                a.valid = valid;
                a.deprecated = preferred <= now;
            } else if self.addresses.len() < capacity {
                self.addresses
                    .insert(ip, Address::new(now, preferred, valid));
            }
        }
        // Omitted IAADDRs keep their remaining lifetimes. A zero lifetime
        // is an explicit revocation, not an invitation to keep using it.
        if self.addresses.is_empty() {
            self.solicit_again(now);
            return;
        }
        let shortest = self
            .addresses
            .values()
            .map(|a| {
                if a.preferred > now {
                    a.preferred
                } else {
                    a.valid
                }
            })
            .min()
            .unwrap();
        let fallback = |numerator| {
            if shortest == NEVER {
                return NEVER;
            }
            now + ((shortest - now) / 10 * numerator).max(Duration::from_secs(1))
        };
        let t1 = if ia.t1 == 0 {
            fallback(5)
        } else {
            until(now, ia.t1)
        };
        let t2 = if ia.t2 == 0 {
            fallback(8).max(t1)
        } else {
            until(now, ia.t2)
        };
        self.renew = t1.min(t2);
        self.rebind = t2;
        self.phase = Bound;
        self.server = server.to_vec();
        self.hints.clear();
        self.resolver = resolver;
    }

    pub fn reply(&mut self, now: Instant, bytes: &[u8]) -> Result<bool> {
        if matches!(self.phase, Waiting | Bound | Configured) || self.timer.attempts == 0 {
            return Ok(false);
        }
        let msg = d::Message::parse(bytes)?;
        let expected = if self.phase == Soliciting {
            d::ADVERTISE
        } else {
            d::REPLY
        };
        let opts = msg.options;
        if msg.kind != expected
            || msg.transaction != self.timer.xid
            || opts.unique(d::CLIENT_ID)? != Some(self.config.duid.as_slice())
        {
            return Ok(false);
        }
        let Some(server) = opts.unique(d::SERVER_ID)? else {
            return Ok(false);
        };
        if !(3..=130).contains(&server.len())
            || server[..2] == [0, 0]
            || matches!(self.phase, Requesting | Renewing | Declining) && self.server != server
        {
            return Ok(false);
        }
        let sol_max = number(opts, d::SOL_MAX_RT)?;
        let inf_max = number(opts, d::INF_MAX_RT)?;
        let status = opts.status()?;
        self.timer
            .maxima(self.phase == Soliciting, sol_max, inf_max);
        if self.phase == Declining {
            self.declined(now);
            return Ok(true);
        }
        if status == 4 && self.phase == Requesting && self.addresses.is_empty() {
            self.solicit_again(now);
            return Ok(true);
        }
        if status != 0 {
            return Ok(false);
        }
        if self.phase == Soliciting {
            return self.offer(now, server, opts);
        }

        let resolver = Resolver::parse(opts, self.limit)?;
        if self.phase == InformationRequest {
            let seconds = number(opts, d::REFRESH_TIME)?.unwrap_or(86400).max(600);
            self.refresh = until(now, seconds);
            self.resolver = resolver;
            self.phase = Configured;
            return Ok(true);
        }
        let Some(ia) = Assigned::parse(opts, self.config.iaid, self.capacity())? else {
            return Ok(false);
        };
        if ia.status == 3 && matches!(self.phase, Renewing | Rebinding) {
            self.server = server.to_vec();
            self.hints = self.addresses.keys().copied().collect();
            self.begin(Requesting, now);
            return Ok(true);
        }
        if ia.status != 0 || ia.values.is_empty() {
            return Ok(false);
        }
        self.assign(now, server, ia, resolver);
        Ok(true)
    }
}
