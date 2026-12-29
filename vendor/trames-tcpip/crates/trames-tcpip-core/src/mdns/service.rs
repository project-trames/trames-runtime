//! DNS-SD naming and publication records. Instance names are single
//! literal UTF-8 labels, even when the user includes periods.
use super::*;

pub fn enumeration() -> Name {
    "_services._dns-sd._udp.local.".parse().unwrap()
}

pub(super) fn service_type(n: &Name) -> bool {
    let mut labels = n.labels();
    let Some(label) = labels.next().and_then(|v| v.strip_prefix(b"_")) else {
        return false;
    };
    let Some(proto) = labels.next() else {
        return false;
    };
    (1..=15).contains(&label.len())
        && label.iter().any(u8::is_ascii_alphabetic)
        && label
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'-')
        && !label.starts_with(b"-")
        && !label.ends_with(b"-")
        && !label.windows(2).any(|s| s == b"--")
        && (proto.eq_ignore_ascii_case(b"_tcp") || proto.eq_ignore_ascii_case(b"_udp"))
        && labels
            .next()
            .is_some_and(|l| l.eq_ignore_ascii_case(b"local"))
        && labels.next().is_none()
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Service {
    /// Full instance name including the service type and .local.
    pub instance: Name,
    pub port: u16,
    pub priority: u16,
    pub weight: u16,
    /// Individual DNS character strings. Preserve binary values and order.
    pub txt: Vec<Vec<u8>>,
}

impl Service {
    /// Create an instance such as `Cat.1` under `_http._tcp.local.`.
    pub fn new(instance: &str, kind: Name, port: u16) -> Result<Self> {
        let instance = kind
            .prepend(instance.as_bytes())
            .map_err(|_| Error::InvalidName)?;
        let s = Self {
            instance,
            port,
            priority: 0,
            weight: 0,
            txt: vec![],
        };
        s.validate()?;
        Ok(s)
    }
    fn validate(&self) -> Result<Name> {
        let kind = self
            .instance
            .parent()
            .filter(service_type)
            .ok_or(Error::InvalidName)?;
        let label = self.instance.labels().next().unwrap();
        if label.iter().any(u8::is_ascii_control) || core::str::from_utf8(label).is_err() {
            return Err(Error::InvalidName);
        }
        if self.port == 0 || self.txt.iter().any(|s| s.len() > 255) {
            return Err(Error::InvalidRecord);
        }
        Ok(kind)
    }
    /// Return the first matching TXT value. Distinguish absent keys from
    /// flags (`Some(None)`) and empty values (`Some(Some(b""))`).
    pub fn attribute(&self, key: &str) -> Option<Option<&[u8]>> {
        if key.is_empty() || !key.bytes().all(|b| (32..=126).contains(&b) && b != b'=') {
            return None;
        }
        self.txt.iter().find_map(|s| {
            let mut parts = s.splitn(2, |b| *b == b'=');
            parts
                .next()?
                .eq_ignore_ascii_case(key.as_bytes())
                .then(|| parts.next())
        })
    }
}

/// A host and all the services sharing its address records on this link.
#[derive(Debug, Clone)]
pub struct Publication {
    pub host: Name,
    pub addresses: Vec<IpAddr>,
    pub services: Vec<Service>,
}

impl Publication {
    pub(super) fn records(&self) -> Result<Vec<Record>> {
        if !local(&self.host) || self.host.labels().count() != 2 {
            return Err(Error::InvalidName);
        }
        if self.addresses.is_empty() {
            return Err(Error::InvalidRecord);
        }
        let mut records = Vec::new();
        let unique = |name: Name, ttl, data: Data| {
            let mut r = Record::new(name, ttl, data);
            r.class |= HIGH_BIT;
            r
        };
        for &ip in &self.addresses {
            if !valid_source(ip) || ip.is_loopback() {
                return Err(Error::InvalidRecord);
            }
            let addr = unique(self.host.clone(), 120, ip.into());
            if records.contains(&addr) {
                continue;
            }
            records.push(addr);
            records.push(unique(Name::reverse(ip), 120, Data::Ptr(self.host.clone())));
        }
        for s in &self.services {
            let kind = s.validate()?;
            if records.iter().any(|r| r.name == s.instance) {
                return Err(Error::InvalidName);
            }
            let index = Record::new(enumeration(), 4500, Data::Ptr(kind.clone()));
            if !records.contains(&index) {
                records.push(index)
            }
            records.push(Record::new(kind, 4500, Data::Ptr(s.instance.clone())));
            records.push(unique(
                s.instance.clone(),
                120,
                Data::Srv {
                    priority: s.priority,
                    weight: s.weight,
                    port: s.port,
                    target: self.host.clone(),
                },
            ));
            let strings = if s.txt.is_empty() {
                vec![vec![]]
            } else {
                s.txt.clone()
            };
            records.push(unique(s.instance.clone(), 4500, Data::Txt(strings)));
        }
        Ok(records)
    }
}

/// A currently reachable instance. TXT may still be pending. Re-read
/// the snapshot after input or at `expires`, whichever comes first.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Resolved {
    pub service: Service,
    pub host: Name,
    pub addresses: Vec<IpAddr>,
    pub expires: Instant,
}
