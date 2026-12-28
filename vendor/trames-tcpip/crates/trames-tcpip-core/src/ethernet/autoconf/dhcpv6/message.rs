//! Parsing is completed before applying any lease or resolver change.
use super::*;
use crate::wire::domain::SearchList;
use alloc::string::ToString;

pub(super) struct Assigned {
    pub status: u16,
    pub t1: u32,
    pub t2: u32,
    pub values: Vec<(Ipv6Addr, u32, u32)>,
}
impl Assigned {
    pub fn parse(options: d::Options<'_>, id: u32, limit: usize) -> Result<Option<Self>> {
        let mut match_ia = None;
        for (_, data) in options.filter(|(k, _)| *k == d::IA_NA) {
            let ia = d::Association::parse(data)?;
            if ia.id != id {
                continue;
            }
            if match_ia.is_some() {
                return Err(Error::Invalid);
            }
            let mut values = Vec::new();
            for (_, data) in ia.options.filter(|(k, _)| *k == d::IA_ADDR) {
                let value = match d::Address::parse(data) {
                    // RFC 9915 section 21.6 discards an address with
                    // inverted lifetimes, not its valid IA_NA siblings.
                    Err(Error::Invalid) => continue,
                    result => result?,
                };
                let ip = value.address;
                if !discovery::server(ip)
                    || ip.is_unicast_link_local()
                    || value.options.status()? != 0
                {
                    continue;
                }
                if values.iter().any(|(old, _, _)| *old == ip) {
                    return Err(Error::Invalid);
                }
                if values.len() < limit {
                    values.push((ip, value.preferred, value.valid));
                }
            }
            match_ia = Some(Self {
                status: ia.options.status()?,
                t1: ia.t1,
                t2: ia.t2,
                values,
            });
        }
        Ok(match_ia)
    }
}

pub(super) fn number(options: d::Options<'_>, code: u16) -> Result<Option<u32>> {
    match options.unique(code)? {
        Some(b) if b.len() == 4 => Ok(Some(discovery::number(b))),
        None => Ok(None),
        _ => Err(Error::Invalid),
    }
}

#[derive(Default)]
pub(super) struct Resolver {
    pub servers: Vec<Ipv6Addr>,
    pub search: Vec<String>,
}
impl Resolver {
    pub fn parse(options: d::Options<'_>, limit: usize) -> Result<Self> {
        let mut r = Self::default();
        if let Some(b) = options.unique(d::DNS_SERVERS)? {
            if b.is_empty() || !b.len().is_multiple_of(16) {
                return Err(Error::Invalid);
            }
            for value in b.as_chunks::<16>().0 {
                let ip = Ipv6Addr::from(*value);
                if r.servers.len() < limit && discovery::server(ip) && !r.servers.contains(&ip) {
                    r.servers.push(ip);
                }
            }
        }
        if let Some(b) = options.unique(d::DOMAIN_LIST)? {
            for name in SearchList::parse(b, false)?.take(limit) {
                let text = name.to_string();
                if !r.search.contains(&text) {
                    r.search.push(text);
                }
            }
        }
        Ok(r)
    }
}

impl State {
    pub(super) fn send(&self, p: &mut Port, link: Ipv6Addr) -> Result<()> {
        let mut packet = vec![0; 1280];
        let out = &mut packet[48..];
        let kind = match self.phase {
            Soliciting => d::SOLICIT,
            Requesting => d::REQUEST,
            InformationRequest => d::INFORMATION_REQUEST,
            Renewing => d::RENEW,
            Rebinding => d::REBIND,
            Declining => d::DECLINE,
            _ => unreachable!(),
        };
        let mut n = d::emit_header(out, kind, self.timer.xid)?;
        n += d::emit_option(&mut out[n..], d::CLIENT_ID, &self.config.duid)?;
        if matches!(self.phase, Requesting | Renewing | Declining) {
            n += d::emit_option(&mut out[n..], d::SERVER_ID, &self.server)?;
        }
        n += d::emit_option(
            &mut out[n..],
            d::ELAPSED_TIME,
            &self.timer.elapsed(p.now).to_be_bytes(),
        )?;
        if self.phase != Declining {
            let requested: &[u8] = if self.phase == InformationRequest {
                &[0, 23, 0, 24, 0, 32, 0, 83]
            } else {
                &[0, 23, 0, 24, 0, 82]
            };
            n += d::emit_option(&mut out[n..], d::ORO, requested)?;
        }
        if self.phase != InformationRequest {
            n += d::write_option(&mut out[n..], d::IA_NA, |ia| {
                // In requests, client-supplied T1, T2 and lifetimes are zero.
                ia[..4].copy_from_slice(&self.config.iaid.to_be_bytes());
                let mut used = 12;
                let mut include = |ip: &Ipv6Addr| -> Result<()> {
                    let mut addr = [0; 24];
                    addr[..16].copy_from_slice(&ip.octets());
                    used += d::emit_option(&mut ia[used..], d::IA_ADDR, &addr)?;
                    Ok(())
                };
                match self.phase {
                    Requesting | Declining => self.hints.iter().try_for_each(&mut include)?,
                    Renewing | Rebinding => self.addresses.keys().try_for_each(&mut include)?,
                    _ => {}
                }
                Ok(used)
            })?;
        }
        let mut h = IpHeader::new(link.into(), d::ALL_SERVERS.into(), UDP);
        h.hop_limit = 1;
        let udp = &mut packet[40..48 + n];
        Udp::emit_header(d::CLIENT_PORT, d::SERVER_PORT, udp)?;
        transport::fill_checksum(h.source, h.destination, UDP, udp)?;
        h.emit(&mut packet, n + 8)?;
        p.frame(multicast(h.destination).unwrap(), V6, &packet[..48 + n]);
        Ok(())
    }
}
