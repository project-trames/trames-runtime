use super::*;
use crate::put;
use alloc::collections::BTreeMap;

struct Writer<'a> {
    bytes: Vec<u8>,
    suffixes: BTreeMap<&'a [u8], u16>,
    limit: usize,
    compress: bool,
}

impl Data {
    /// Uncompressed RDATA in network byte order for mDNS probe comparison.
    pub fn uncompressed(&self) -> Result<Vec<u8>> {
        let mut w = Writer {
            bytes: Vec::new(),
            suffixes: BTreeMap::new(),
            limit: MAX_MESSAGE,
            compress: false,
        };
        w.data(self)?;
        Ok(w.bytes)
    }
}

impl Message {
    /// Emit one complete message. Names share exact (case-preserving) suffixes.
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.write(MAX_MESSAGE, false)
    }
    /// Emit a UDP response, setting TC instead of writing a partial record.
    /// All questions must fit. Use `encode` for queries and mDNS.
    pub fn encode_response(&self, limit: usize) -> Result<Vec<u8>> {
        if self.flags & QR == 0 {
            return Err(Error::Invalid);
        }
        self.write(limit.min(MAX_MESSAGE), true)
    }
    fn write(&self, limit: usize, truncate: bool) -> Result<Vec<u8>> {
        if limit < 12 {
            return Err(Error::TooLarge);
        }
        let mut w = Writer {
            bytes: vec![0; 12],
            suffixes: BTreeMap::new(),
            limit,
            compress: true,
        };
        put(&mut w.bytes, 0, self.id);
        put(&mut w.bytes, 2, self.flags);
        for q in &self.questions {
            w.name(&q.name, true)?;
            w.short(q.kind)?;
            w.short(q.class)?;
        }
        put(&mut w.bytes, 4, self.questions.len() as u16);
        for (offset, section) in [
            (6, &self.answers),
            (8, &self.authorities),
            (10, &self.additionals),
        ] {
            for (i, rr) in section.iter().enumerate() {
                let start = w.bytes.len();
                match w.record(rr) {
                    Err(Error::TooLarge) if truncate => {
                        w.bytes.truncate(start);
                        put(&mut w.bytes, 2, self.flags | TC);
                        return Ok(w.bytes);
                    }
                    result => result?,
                }
                put(&mut w.bytes, offset, (i + 1) as u16);
            }
        }
        Ok(w.bytes)
    }
}
impl<'a> Writer<'a> {
    fn append(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(Error::TooLarge);
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
    fn short(&mut self, v: u16) -> Result<()> {
        self.append(&v.to_be_bytes())
    }
    fn name(&mut self, name: &'a Name, compress: bool) -> Result<()> {
        let mut rest = name.encoded();
        while rest[0] != 0 {
            if compress && self.compress {
                if let Some(&offset) = self.suffixes.get(rest) {
                    return self.short(0xc000 | offset);
                }
                if self.bytes.len() < 0x4000 {
                    self.suffixes.insert(rest, self.bytes.len() as u16);
                }
            }
            let (label, next) = rest.split_at(usize::from(rest[0]) + 1);
            self.append(label)?;
            rest = next;
        }
        self.append(&[0])
    }
    fn record(&mut self, r: &'a Record) -> Result<()> {
        self.name(&r.name, true)?;
        self.short(r.kind())?;
        self.short(r.class)?;
        self.append(&r.ttl.to_be_bytes())?;
        let len = self.bytes.len();
        self.short(0)?;
        self.data(&r.data)?;
        let size = self.bytes.len() - len - 2;
        put(&mut self.bytes, len, size as u16);
        Ok(())
    }
    fn data(&mut self, data: &'a Data) -> Result<()> {
        match data {
            Data::A(ip) => self.append(&ip.octets())?,
            Data::Aaaa(ip) => self.append(&ip.octets())?,
            Data::Nsec(nsec) => {
                self.name(&nsec.next, false)?;
                self.append(&nsec.bitmap)?;
            }
            Data::Ns(n) | Data::Ptr(n) | Data::Cname(n) => self.name(n, true)?,
            Data::Mx {
                preference,
                exchange,
            } => {
                self.short(*preference)?;
                self.name(exchange, true)?;
            }
            Data::Srv {
                priority,
                weight,
                port,
                target,
            } => {
                for n in [priority, weight, port] {
                    self.short(*n)?
                }
                self.name(target, false)?;
            }
            Data::Txt(values) => {
                for v in values {
                    self.append(&[u8::try_from(v.len()).map_err(|_| Error::Invalid)?])?;
                    self.append(v)?;
                }
            }
            Data::Soa(s) => {
                self.name(&s.primary, true)?;
                self.name(&s.mailbox, true)?;
                for v in [s.serial, s.refresh, s.retry, s.expire, s.minimum] {
                    self.append(&v.to_be_bytes())?
                }
            }
            Data::Other(_, bytes) => self.append(bytes)?,
        }
        Ok(())
    }
}
