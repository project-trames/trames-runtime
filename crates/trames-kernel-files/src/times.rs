// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux utimensat selection and canonical stat timestamps.
use crate::inotify;

pub const UTIME_NOW: i64 = (1 << 30) - 1;
pub const UTIME_OMIT: i64 = UTIME_NOW - 1;
pub type Stamp = [i64; 2];
pub type Pair = [Stamp; 2];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Update(Pair);
impl Update {
    pub fn new(raw: Option<Pair>) -> Result<Option<Self>, u32> {
        let pair = raw.unwrap_or([[0, UTIME_NOW]; 2]);
        if pair.iter().all(|p| p[1] == UTIME_OMIT) {
            return Ok(None);
        }
        if pair
            .iter()
            .any(|p| !matches!(p[1], 0..=999_999_999 | UTIME_NOW | UTIME_OMIT))
        {
            return Err(22);
        }
        Ok(Some(Self(pair)))
    }
    pub fn explicit(self) -> bool {
        self.0.iter().any(|p| p[1] != UTIME_NOW)
    }
    pub fn event(self) -> u32 {
        match [self.0[0][1], self.0[1][1]] {
            [UTIME_OMIT, _] => inotify::MODIFY,
            [_, UTIME_OMIT] => inotify::ACCESS,
            _ => inotify::ATTRIB,
        }
    }
    pub fn values(self, now: Stamp) -> [Option<Stamp>; 2] {
        self.0.map(|p| match p[1] {
            UTIME_NOW => Some(now),
            UTIME_OMIT => None,
            _ => Some(p),
        })
    }
    pub fn decode(bytes: &[u8; 32]) -> Pair {
        core::array::from_fn(|i| decode(&bytes[i * 16..][..16]))
    }
    pub fn encode(self) -> [u8; 32] {
        let mut out = [0; 32];
        encode(&self.0, &mut out);
        out
    }
}

fn decode(raw: &[u8]) -> Stamp {
    [
        i64::from_le_bytes(raw[..8].try_into().unwrap()),
        i64::from_le_bytes(raw[8..].try_into().unwrap()),
    ]
}
fn encode(fields: &[Stamp], out: &mut [u8]) {
    for (dest, v) in out.chunks_exact_mut(8).zip(fields.iter().flatten()) {
        dest.copy_from_slice(&v.to_le_bytes());
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Times([Stamp; 3]);
impl Times {
    pub fn new(now: Stamp) -> Self {
        Self([now; 3])
    }
    pub fn decode(bytes: &[u8; 48]) -> Result<Self, u32> {
        let fields = core::array::from_fn(|i| decode(&bytes[i * 16..][..16]));
        if fields.iter().any(|p| !(0..1_000_000_000).contains(&p[1])) {
            return Err(5);
        }
        Ok(Self(fields))
    }
    pub fn fill(&self, stat: &mut [u8; 128]) {
        encode(&self.0, &mut stat[72..120]);
    }
    pub fn modified(&mut self, now: Stamp) {
        self.0[1] = now;
        self.changed(now);
    }
    pub fn changed(&mut self, now: Stamp) {
        self.0[2] = now;
    }
    pub fn apply(&mut self, update: Update, now: Stamp) {
        for (field, value) in self.0.iter_mut().zip(update.values(now)) {
            if let Some(value) = value {
                *field = value;
            }
        }
        self.changed(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn omit_is_a_noop_and_now_does_not_require_ownership() {
        assert_eq!(Update::new(Some([[99, UTIME_OMIT]; 2])), Ok(None));
        for bad in [-1, 1_000_000_000, UTIME_OMIT - 1, UTIME_NOW + 1] {
            assert_eq!(Update::new(Some([[1, UTIME_OMIT], [0, bad]])), Err(22));
        }
        let both = Update::new(None).unwrap().unwrap();
        assert!(!both.explicit());
        assert_eq!(both.event(), inotify::ATTRIB);
        assert_eq!(both.values([7, 9]), [Some([7, 9]); 2]);
    }
    #[test]
    fn signed_times_and_partial_updates_round_trip() {
        let mut t = Times::new([42, 22]);
        for (pair, event) in [
            ([[-3, 999_999_999], [7, UTIME_OMIT]], inotify::ACCESS),
            ([[0, UTIME_OMIT], [0, UTIME_NOW]], inotify::MODIFY),
        ] {
            let update = Update::new(Some(pair)).unwrap().unwrap();
            assert!(update.explicit());
            assert_eq!(update.event(), event);
            assert_eq!(Update::decode(&update.encode()), pair);
            t.apply(update, [11, 1]);
        }
        t.changed([12, 5]);
        assert_eq!(t.0, [[-3, 999_999_999], [11, 1], [12, 5]]);
        let mut stat = [0; 128];
        t.fill(&mut stat);
        assert_eq!(Times::decode(stat[72..120].try_into().unwrap()), Ok(t));
        stat[87] = 255;
        assert_eq!(Times::decode(stat[72..120].try_into().unwrap()), Err(5));
    }
}
