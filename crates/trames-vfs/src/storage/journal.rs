// SPDX-License-Identifier: GPL-3.0-or-later
//! Logical namespace transactions. Byte images are built only at open/compact.
use super::*;
mod names;
mod publication;
#[cfg(any(target_os = "none", test))]
pub(super) use publication::Publication;
pub(super) const MAGIC: &[u8; 8] = b"TRMWAL02";
pub(super) const CHECKPOINT_BYTES: u64 = 8 << 20;
pub(super) const CHECKPOINT_RECORDS: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Record {
    pub(super) fixed: [u8; 64],
    pub(super) extra: Vec<u8>,
    pub(super) attrs: BTreeMap<Vec<u8>, Vec<u8>>,
    pub(super) references: usize,
}
impl Record {
    pub(super) fn capture(node: &Inode) -> Result<(u64, Self)> {
        if let Some(h) = node.header() {
            return Ok((
                h.inode,
                Self {
                    fixed: h.disk_metadata(),
                    extra: Vec::new(),
                    attrs: BTreeMap::new(),
                    references: 0,
                },
            ));
        }
        let node = node.borrow();
        let extra = match &node.content {
            Content::Symlink(target) => target.clone(),
            Content::Device(device) => (device.rdev() as u32).to_le_bytes().to_vec(),
            _ => Vec::new(),
        };
        Ok((
            node.inode,
            Self {
                fixed: inode_metadata_bytes(&node)?,
                extra,
                attrs: node.xattrs.clone(),
                references: 0,
            },
        ))
    }
}
#[derive(Clone, Debug)]
pub(super) enum Op {
    Node(u64, Record),
    Path(Vec<u8>, Option<u64>),
    Rename {
        from: Vec<u8>,
        to: Vec<u8>,
        exchange: bool,
    },
}
#[derive(PartialEq, Eq)]
pub(super) struct Image {
    pub(super) sequence: u64,
    pub(super) next_inode: u64,
    pub(super) limits: StorageLimits,
    pub(super) nodes: BTreeMap<u64, Record>,
    pub(super) paths: names::Names,
    pub(super) encoded_len: usize,
}
impl Record {
    fn encoded_len(&self) -> usize {
        76 + self.extra.len()
            + if self.attrs.is_empty() {
                0
            } else {
                12 + self
                    .attrs
                    .iter()
                    .map(|(n, v)| 8 + n.len() + v.len())
                    .sum::<usize>()
            }
    }
    fn same_variable_fields(&self, node: &Node) -> bool {
        self.attrs == node.xattrs
            && match &node.content {
                Content::Symlink(target) => self.extra == *target,
                Content::Device(d) => self.extra == (d.rdev() as u32).to_le_bytes(),
                _ => self.extra.is_empty(),
            }
    }
    fn same_data(&self, other: &Self) -> bool {
        self.fixed == other.fixed && self.extra == other.extra && self.attrs == other.attrs
    }
}
pub(super) struct Undo {
    nodes: BTreeMap<u64, Option<Record>>,
    paths: BTreeMap<Vec<u8>, Option<u64>>,
    sequence: u64,
    next_inode: u64,
    limits: StorageLimits,
    encoded_len: usize,
}
impl Undo {
    fn node(&mut self, image: &Image, ino: u64) {
        self.nodes
            .entry(ino)
            .or_insert_with(|| image.nodes.get(&ino).cloned());
    }
    fn path(&mut self, image: &Image, key: &[u8]) {
        self.paths
            .entry(key.to_vec())
            .or_insert_with(|| image.paths.get(key).copied());
        if let Some(ino) = image.paths.get(key) {
            self.node(image, *ino);
        }
    }
}
fn path(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty()
        || bytes.len() >= MAX_PATH
        || bytes[0] != b'/'
        || bytes.contains(&0)
        || bytes != b"/"
            && bytes[1..]
                .split(|&b| b == b'/')
                .any(|s| s.is_empty() || s == b"." || s == b".." || s.len() > 255)
    {
        return Err(Errno(22));
    }
    Ok(())
}
fn counted(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_le_bytes());
    out.extend(bytes);
}
fn read_counted<'a>(d: &mut Decoder<'a>, limit: usize) -> Result<&'a [u8]> {
    let n = d.u32()? as usize;
    if n > limit {
        return Err(Errno(22));
    }
    d.take(n)
}
fn write_attrs(out: &mut Vec<u8>, attrs: &BTreeMap<Vec<u8>, Vec<u8>>) {
    out.extend((attrs.len() as u32).to_le_bytes());
    for (name, value) in attrs {
        out.extend((name.len() as u32).to_le_bytes());
        out.extend((value.len() as u32).to_le_bytes());
        out.extend(name);
        out.extend(value);
    }
}
fn read_attrs(d: &mut Decoder<'_>) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
    let count = d.u32()?;
    if count > 128 {
        return Err(Errno(22));
    }
    let mut attrs = BTreeMap::new();
    let mut total = 0usize;
    for _ in 0..count {
        let n = d.u32()? as usize;
        let v = d.u32()? as usize;
        if n > 255 || v > 65536 {
            return Err(Errno(22));
        }
        let name = d.take(n)?.to_vec();
        let value = d.take(v)?.to_vec();
        total = total.checked_add(n + v).ok_or(Errno(22))?;
        if total > 65536 || attrs.insert(name, value).is_some() {
            return Err(Errno(22));
        }
    }
    Ok(attrs)
}
impl Image {
    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 48 {
            return Err(Errno(22));
        }
        let (body, digest) = bytes.split_at(bytes.len() - 8);
        if checksum(body).to_le_bytes() != digest {
            return Err(Errno(22));
        }
        let mut d = Decoder { data: body, at: 0 };
        if d.take(8)? != b"TRAMESFS" {
            return Err(Errno(22));
        }
        let version = d.u32()?;
        if !matches!(version, 3..=5) {
            return Err(Errno(22));
        }
        let limits = StorageLimits {
            file_bytes: d.u64()?,
            nodes: d.u32()? as usize,
        };
        limits.validate()?;
        let next_inode = d.u64()?;
        let count = d.u32()? as usize;
        let path_count = d.u32()? as usize;
        if count == 0 || count > limits.nodes || path_count > limits.nodes {
            return Err(Errno(22));
        }
        let sequence = if version == 5 { d.u64()? } else { 0 };
        let mut nodes = BTreeMap::new();
        for _ in 0..count {
            let ino = d.u64()?;
            let fixed = d.take(64)?.try_into().map_err(|_| Errno(22))?;
            let extra = read_counted(&mut d, MAX_PATH - 1)?.to_vec();
            if ino == 0
                || ino >= next_inode
                || nodes
                    .insert(
                        ino,
                        Record {
                            fixed,
                            extra,
                            attrs: BTreeMap::new(),
                            references: 0,
                        },
                    )
                    .is_some()
            {
                return Err(Errno(22));
            }
        }
        if version >= 4 {
            let count = d.u32()? as usize;
            if count > nodes.len() {
                return Err(Errno(22));
            }
            let mut seen = alloc::collections::BTreeSet::new();
            for _ in 0..count {
                let ino = d.u64()?;
                if !seen.insert(ino) {
                    return Err(Errno(22));
                }
                let attrs = read_attrs(&mut d)?;
                if attrs.is_empty() {
                    return Err(Errno(22));
                }
                nodes.get_mut(&ino).ok_or(Errno(22))?.attrs = attrs;
            }
        }
        let mut paths = names::Names::default();
        let mut encoded_len = 60usize;
        for _ in 0..path_count {
            let n = d.u32()? as usize;
            let ino = d.u64()?;
            if n >= MAX_PATH {
                return Err(Errno(22));
            }
            let key = d.take(n)?;
            path(key)?;
            encoded_len = encoded_len.checked_add(12 + n).ok_or(Errno(75))?;
            if !nodes.contains_key(&ino) || paths.insert(key, ino).is_some() {
                return Err(Errno(22));
            }
        }
        if d.at != body.len() {
            return Err(Errno(22));
        }
        for ino in paths.values() {
            let record = nodes.get_mut(ino).ok_or(Errno(22))?;
            record.references = record.references.checked_add(1).ok_or(Errno(75))?;
        }
        encoded_len = nodes
            .values()
            .filter(|n| n.references != 0)
            .try_fold(encoded_len, |sum, record| {
                sum.checked_add(record.encoded_len()).ok_or(Errno(75))
            })?;
        Ok(Self {
            sequence,
            next_inode,
            limits,
            nodes,
            paths,
            encoded_len,
        })
    }
    pub(super) fn encode(&self) -> Result<Vec<u8>> {
        self.encode_refresh(&BTreeMap::new(), None)
    }
    fn encode_refresh(
        &self,
        changes: &BTreeMap<u64, [u8; 64]>,
        paths: Option<&crate::path_cache::Index>,
    ) -> Result<Vec<u8>> {
        let live = self.nodes.iter().filter(|(_, r)| r.references != 0);
        let mut out = Vec::new();
        out.try_reserve_exact(self.encoded_len)
            .map_err(|_| Errno(12))?;
        out.extend(b"TRAMESFS");
        out.extend(5u32.to_le_bytes());
        out.extend(self.limits.file_bytes.to_le_bytes());
        out.extend((self.limits.nodes as u32).to_le_bytes());
        out.extend(self.next_inode.to_le_bytes());
        out.extend((live.clone().count() as u32).to_le_bytes());
        out.extend((self.paths.len() as u32).to_le_bytes());
        out.extend(self.sequence.to_le_bytes());
        for (ino, record) in live.clone() {
            out.extend(ino.to_le_bytes());
            out.extend_from_slice(changes.get(ino).unwrap_or(&record.fixed));
            counted(&mut out, &record.extra);
        }
        let attrs = live.filter(|(_, record)| !record.attrs.is_empty());
        out.extend((attrs.clone().count() as u32).to_le_bytes());
        for (ino, record) in attrs {
            out.extend(ino.to_le_bytes());
            write_attrs(&mut out, &record.attrs);
        }
        if let Some(index) = paths {
            // A clean namespace already supplies the canonical byte order.
            for (key, node) in index {
                out.extend((key.len() as u32).to_le_bytes());
                out.extend(node.number().to_le_bytes());
                out.extend_from_slice(key);
            }
        } else {
            self.paths.encode(&mut out)?;
        }
        out.extend(checksum(&out).to_le_bytes());
        Ok(out)
    }
    fn set_path(&mut self, key: Vec<u8>, inode: Option<u64>, undo: &mut Undo) -> Result<()> {
        path(&key)?;
        undo.path(self, &key);
        if let Some(ino) = inode {
            undo.node(self, ino);
            if !self.nodes.contains_key(&ino) {
                return Err(Errno(22));
            }
        }
        if let Some(old) = self.paths.remove(&key) {
            self.encoded_len = self
                .encoded_len
                .checked_sub(12 + key.len())
                .ok_or(Errno(75))?;
            let record = self.nodes.get_mut(&old).ok_or(Errno(22))?;
            record.references = record.references.checked_sub(1).ok_or(Errno(22))?;
            if record.references == 0 {
                self.encoded_len = self
                    .encoded_len
                    .checked_sub(record.encoded_len())
                    .ok_or(Errno(75))?;
            }
        }
        if let Some(ino) = inode {
            let record = self.nodes.get_mut(&ino).ok_or(Errno(22))?;
            if record.references == 0 {
                self.encoded_len = self
                    .encoded_len
                    .checked_add(record.encoded_len())
                    .ok_or(Errno(75))?;
            }
            record.references = record.references.checked_add(1).ok_or(Errno(75))?;
            self.encoded_len = self
                .encoded_len
                .checked_add(12 + key.len())
                .ok_or(Errno(75))?;
            self.paths.insert(&key, ino);
        }
        Ok(())
    }
    pub(super) fn rollback(&mut self, undo: Undo) {
        for (key, value) in undo.paths {
            match value {
                Some(ino) => {
                    self.paths.insert(&key, ino);
                }
                None => {
                    self.paths.remove(&key);
                }
            }
        }
        for (ino, value) in undo.nodes {
            match value {
                Some(record) => {
                    self.nodes.insert(ino, record);
                }
                None => {
                    self.nodes.remove(&ino);
                }
            }
        }
        self.sequence = undo.sequence;
        self.next_inode = undo.next_inode;
        self.limits = undo.limits;
        self.encoded_len = undo.encoded_len;
    }
    pub(super) fn apply(
        &mut self,
        ops: impl IntoIterator<Item = Op>,
        sequence: u64,
        next_inode: u64,
        limits: StorageLimits,
    ) -> Result<Undo> {
        let mut undo = Undo {
            nodes: BTreeMap::new(),
            paths: BTreeMap::new(),
            sequence: self.sequence,
            next_inode: self.next_inode,
            limits: self.limits,
            encoded_len: self.encoded_len,
        };
        let result = (|| {
            for op in ops {
                match op {
                    Op::Node(ino, mut record) => {
                        if ino == 0 || ino >= next_inode {
                            return Err(Errno(22));
                        }
                        undo.node(self, ino);
                        if let Some(old) = self.nodes.get(&ino) {
                            record.references = old.references;
                            if old.references != 0 {
                                self.encoded_len = self
                                    .encoded_len
                                    .checked_sub(old.encoded_len())
                                    .ok_or(Errno(75))?;
                            }
                        }
                        if record.references != 0 {
                            self.encoded_len = self
                                .encoded_len
                                .checked_add(record.encoded_len())
                                .ok_or(Errno(75))?;
                        }
                        self.nodes.insert(ino, record);
                    }
                    Op::Path(key, ino) => self.set_path(key, ino, &mut undo)?,
                    Op::Rename { from, to, exchange } => {
                        path(&from)?;
                        path(&to)?;
                        if from == b"/"
                            || to == b"/"
                            || !self.paths.contains_key(&from)
                            || exchange && !self.paths.contains_key(&to)
                        {
                            return Err(Errno(22));
                        }
                        let mut moves = Vec::new();
                        for (a, b) in [(&from, &to), (&to, &from)].into_iter().take(if exchange {
                            2
                        } else {
                            1
                        }) {
                            let ino = *self.paths.get(a).ok_or(Errno(22))?;
                            moves.push((a.clone(), b.clone(), ino));
                            let mut prefix = a.clone();
                            prefix.push(b'/');
                            for (key, ino) in self.paths.descendants(&prefix) {
                                let mut dest = b.clone();
                                dest.extend(&key[a.len()..]);
                                path(&dest)?;
                                moves.push((key, dest, ino));
                            }
                        }
                        for (a, _, _) in &moves {
                            self.set_path(a.clone(), None, &mut undo)?;
                        }
                        for (_, b, ino) in moves {
                            self.set_path(b, Some(ino), &mut undo)?;
                        }
                    }
                }
            }
            limits.validate()?;
            self.sequence = sequence;
            self.next_inode = next_inode;
            self.limits = limits;
            for ino in undo.nodes.keys() {
                if self.nodes.get(ino).is_some_and(|node| node.references == 0) {
                    self.nodes.remove(ino);
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.rollback(undo);
            return Err(error);
        }
        Ok(undo)
    }
}
pub(super) fn frame(
    sequence: u64,
    next_inode: u64,
    limits: StorageLimits,
    ops: &[Op],
    out: &mut Vec<u8>,
) -> Result<()> {
    out.clear();
    out.extend(MAGIC);
    out.extend(sequence.to_le_bytes());
    out.extend(0u64.to_le_bytes());
    out.extend(next_inode.to_le_bytes());
    out.extend(limits.file_bytes.to_le_bytes());
    out.extend((limits.nodes as u32).to_le_bytes());
    out.extend(
        u32::try_from(ops.len())
            .map_err(|_| Errno(75))?
            .to_le_bytes(),
    );
    for op in ops {
        match op {
            Op::Node(ino, r) => {
                out.push(1);
                out.extend(ino.to_le_bytes());
                out.extend(r.fixed);
                counted(out, &r.extra);
                write_attrs(out, &r.attrs);
            }
            Op::Path(key, ino) => {
                out.push(2);
                counted(out, key);
                out.extend(ino.unwrap_or(0).to_le_bytes());
            }
            Op::Rename { from, to, exchange } => {
                out.push(3);
                counted(out, from);
                counted(out, to);
                out.push(u8::from(*exchange));
            }
        }
    }
    let length = out.len() - 24;
    out[16..24].copy_from_slice(&(length as u64).to_le_bytes());
    out.extend(checksum(&out[8..]).to_le_bytes());
    Ok(())
}
pub(super) fn decode_transaction(body: &[u8]) -> Result<(u64, StorageLimits, Vec<Op>)> {
    let mut d = Decoder { data: body, at: 0 };
    let next = d.u64()?;
    let limits = StorageLimits {
        file_bytes: d.u64()?,
        nodes: d.u32()? as usize,
    };
    let count = d.u32()?;
    if count as usize > d.data.len() {
        return Err(Errno(22));
    }
    let mut ops = Vec::new();
    for _ in 0..count {
        match d.take(1)?[0] {
            1 => {
                let ino = d.u64()?;
                let fixed = d.take(64)?.try_into().map_err(|_| Errno(22))?;
                let extra = read_counted(&mut d, MAX_PATH - 1)?.to_vec();
                let attrs = read_attrs(&mut d)?;
                ops.push(Op::Node(
                    ino,
                    Record {
                        fixed,
                        extra,
                        attrs,
                        references: 0,
                    },
                ));
            }
            2 => {
                let key = read_counted(&mut d, MAX_PATH - 1)?.to_vec();
                let ino = d.u64()?;
                ops.push(Op::Path(key, (ino != 0).then_some(ino)));
            }
            3 => {
                let from = read_counted(&mut d, MAX_PATH - 1)?.to_vec();
                let to = read_counted(&mut d, MAX_PATH - 1)?.to_vec();
                let flag = d.take(1)?[0];
                if flag > 1 {
                    return Err(Errno(22));
                }
                ops.push(Op::Rename {
                    from,
                    to,
                    exchange: flag != 0,
                });
            }
            _ => return Err(Errno(22)),
        }
    }
    if d.at != d.data.len() {
        return Err(Errno(22));
    }
    Ok((next, limits, ops))
}
pub(super) fn replay(image: &mut Image, bytes: &[u8]) -> Result<usize> {
    replay_before(image, bytes, None)
}
pub(super) fn replay_before(image: &mut Image, bytes: &[u8], before: Option<u64>) -> Result<usize> {
    let mut at = 0usize;
    let mut previous = None;
    while bytes.len() - at >= 24 {
        if &bytes[at..at + 8] != MAGIC {
            return Err(Errno(22));
        }
        let sequence = u64::from_le_bytes(bytes[at + 8..at + 16].try_into().unwrap());
        let length = u64::from_le_bytes(bytes[at + 16..at + 24].try_into().unwrap());
        if length < 24
            || length > isize::MAX as u64
            || sequence == 0
            || previous.is_some_and(|old: u64| old.checked_add(1) != Some(sequence))
        {
            return Err(Errno(22));
        }
        let end = at
            .checked_add(24)
            .and_then(|n| n.checked_add(length as usize))
            .and_then(|n| n.checked_add(8))
            .ok_or(Errno(22))?;
        if end > bytes.len() {
            break;
        }
        if checksum(&bytes[at + 8..end - 8]).to_le_bytes() != bytes[end - 8..end] {
            return Err(Errno(22));
        }
        if sequence > image.sequence && before.is_none_or(|before| sequence < before) {
            if image.sequence.checked_add(1) != Some(sequence) {
                return Err(Errno(22));
            }
            let (next, limits, ops) = decode_transaction(&bytes[at + 24..end - 8])?;
            drop(image.apply(ops, sequence, next, limits)?);
        }
        at = end;
        previous = Some(sequence);
    }
    Ok(at)
}

impl ManifestSnapshot {
    pub(super) fn failed(&self) -> bool {
        self.uncertain || self.wal_file.as_ref().is_some_and(LogFile::failed)
    }
    pub(super) fn new(image: Image) -> Self {
        Self {
            image,
            checkpointed: false,
            wal_present: false,
            uncertain: false,
            wal_file: None,
            #[cfg(any(target_os = "none", test))]
            directory: None,
            #[cfg(any(target_os = "none", test))]
            removal: None,
            #[cfg(any(target_os = "none", test))]
            reclaimed: false,
            #[cfg(any(target_os = "none", test))]
            opening: None,
            #[cfg(any(target_os = "none", test))]
            publication: None,
            scratch: Vec::with_capacity(512),
            operations: Vec::with_capacity(8),
        }
    }
    fn node(&mut self, node: &Inode) -> Result<()> {
        let (ino, record) = Record::capture(node)?;
        if self
            .operations
            .iter()
            .any(|op| matches!(op,Op::Node(id,_)if *id==ino))
        {
            return Ok(());
        }
        if self
            .image
            .nodes
            .get(&ino)
            .is_none_or(|old| !old.same_data(&record))
        {
            self.operations.push(Op::Node(ino, record));
        }
        Ok(())
    }
    fn changes(
        &mut self,
        fs: &Filesystem,
        pending: &crate::path_cache::Pending,
        node: Option<&Inode>,
    ) -> Result<()> {
        self.operations.clear();
        if pending.all {
            let mut seen = alloc::collections::BTreeSet::new();
            for n in fs.paths.values() {
                let (ino, record) = Record::capture(n)?;
                if seen.insert(ino)
                    && self
                        .image
                        .nodes
                        .get(&ino)
                        .is_none_or(|old| !old.same_data(&record))
                {
                    self.operations.push(Op::Node(ino, record));
                }
            }
            for (key, n) in &fs.paths {
                let ino = n.number();
                if self.image.paths.get(key) != Some(&ino) {
                    self.operations.push(Op::Path(key.clone(), Some(ino)));
                }
            }
            self.image.paths.visit(|key, _| {
                if !fs.paths.contains_key(key) {
                    self.operations.push(Op::Path(key.to_vec(), None));
                }
            });
        } else {
            for (key, old) in &pending.keys {
                if let Some(node) = old.as_ref().and_then(alloc::sync::Weak::upgrade) {
                    self.node(&node)?;
                }
                if let Some(node) = fs.paths.get(key) {
                    self.node(node)?;
                }
                if key != b"/" {
                    let at = key.iter().rposition(|&b| b == b'/').unwrap().max(1);
                    if let Some(parent) = fs.paths.get(&key[..at]) {
                        self.node(parent)?;
                    }
                }
            }
            if pending.renames.is_empty() {
                for (key, _) in &pending.keys {
                    let ino = fs.paths.get(key).map(|n| n.number());
                    if self.image.paths.get(key).copied() != ino {
                        self.operations.push(Op::Path(key.clone(), ino));
                    }
                }
            } else {
                for (from, to, exchange) in &pending.renames {
                    self.operations.push(Op::Rename {
                        from: from.clone(),
                        to: to.clone(),
                        exchange: *exchange,
                    });
                }
            }
        }
        if let Some(node) = node {
            self.node(node)?;
        }
        Ok(())
    }
}
#[cfg(any(target_os = "none", test))]
pub(super) struct DirectorySync {
    which: Directory,
    generation: u64,
    request: Arc<provider::device::Submission>,
}
pub(super) struct Removal {
    inode: u64,
    data: bool,
    #[cfg(any(target_os = "none", test))]
    issued: Option<Arc<provider::device::Submission>>,
}
impl Removal {
    fn new(inode: u64) -> Self {
        Self {
            inode,
            data: false,
            #[cfg(any(target_os = "none", test))]
            issued: None,
        }
    }
    fn advance(&mut self, disk: &DiskStore, mut batch: Option<&mut bool>) -> Result<()> {
        // The data name stays occupied until all old sidecars are gone.
        loop {
            let key = if self.data {
                Key::Data(self.inode)
            } else {
                Key::Grant(self.inode)
            };
            #[cfg(any(target_os = "none", test))]
            if batch.is_some() && self.issued.is_none() && resource_io::can_suspend() {
                if let Some(channel) = disk.io.page_channel().filter(|c| c.async_writes()) {
                    self.issued =
                        Some(provider::device::Submission::remove(channel.as_ref(), key)?);
                }
            }
            #[cfg(any(target_os = "none", test))]
            let result = if let Some(request) = &self.issued {
                request.wait_ready()?;
                self.issued
                    .take()
                    .unwrap()
                    .take()
                    .expect("one removal owner")
                    .map(drop)
            } else {
                disk.io.remove(key)
            };
            #[cfg(not(any(target_os = "none", test)))]
            let result = disk.io.remove(key);
            match result {
                Ok(()) => {
                    if let Some(changed) = batch.as_deref_mut() {
                        *changed = true;
                    } else {
                        disk.objects_generation.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(Errno(2)) => {}
                Err(error) => return Err(error),
            }
            if self.data {
                return Ok(());
            }
            self.data = true;
        }
    }
}
impl DiskStore {
    pub(super) fn remove_object(&self, ino: u64) -> Result<()> {
        Removal::new(ino).advance(self, None)
    }
    fn remove_current(&self, _state: &mut ManifestSnapshot, ino: u64) -> Result<()> {
        #[cfg(any(target_os = "none", test))]
        {
            let mut job = _state.removal.take().unwrap_or_else(|| Removal::new(ino));
            assert_eq!(job.inode, ino);
            let result = job.advance(self, Some(&mut _state.reclaimed));
            if result.is_err() && (job.data || resource_io::waiting()) {
                _state.removal = Some(job);
            }
            result
        }
        #[cfg(not(any(target_os = "none", test)))]
        self.remove_object(ino)
    }
    fn finish_removal(&self, _state: &mut ManifestSnapshot) -> Result<()> {
        #[cfg(any(target_os = "none", test))]
        if let Some(job) = &_state.removal {
            self.objects
                .reclaim(job.inode, |n| self.remove_current(_state, n))?;
        }
        Ok(())
    }
    pub(super) fn reclaim(&self, state: &mut ManifestSnapshot, ino: u64) -> Result<()> {
        self.reclaim_batch(state, Some(ino))
    }
    fn sweep(&self, state: &mut ManifestSnapshot) -> Result<()> {
        self.reclaim_batch(state, None)
    }
    fn reclaim_batch(&self, state: &mut ManifestSnapshot, inode: Option<u64>) -> Result<()> {
        let result = self.finish_removal(state).and_then(|()| match inode {
            Some(ino) => self.objects.reclaim(ino, |n| self.remove_current(state, n)),
            None => self.objects.sweep(|ino| self.remove_current(state, ino)),
        });
        // Resuming an async REMOVE re-enters flush_journal. Keep its dirty
        // directory debt on the checkpoint until the batch ends. Independent
        // creates/capability changes still advance the pre-WAL generation.
        // A permanent error must leave a successful prefix dirty for retry.
        #[cfg(any(target_os = "none", test))]
        if (result.is_ok() || !resource_io::waiting()) && core::mem::take(&mut state.reclaimed) {
            self.objects_generation.fetch_add(1, Ordering::Relaxed);
        }
        result
    }
    pub(super) fn sync_dirty_objects(&self) -> Result<()> {
        let files = self.objects.files();
        for file in files {
            file.sync_dirty()?;
        }
        Ok(())
    }
    fn prepare_journal(&self, state: &mut ManifestSnapshot, clear: bool) -> Result<()> {
        if let Some(log) = state.wal_file.as_mut() {
            return if clear { log.clear() } else { Ok(()) };
        }
        #[cfg(any(target_os = "none", test))]
        {
            if state.opening.is_none() && resource_io::can_suspend() {
                state.opening = self.io.begin_journal(clear)?;
            }
            if let Some(opening) = state.opening.as_ref() {
                opening.wait()?;
                let reset = opening.clear;
                let (file, position) = state.opening.take().unwrap().take().inspect_err(|_| {
                    // A lost reset-open reply may already have truncated the WAL.
                    state.uncertain |= reset;
                })?;
                self.install_journal(state, file, position)?;
                // A compactor can inherit an earlier append-open after
                // the initiating mutation was cancelled. Reset it once.
                if clear && !reset {
                    state.wal_file.as_mut().unwrap().clear()?;
                }
                return Ok(());
            }
        }
        let (file, position) = self.io.open_journal(clear)?;
        self.install_journal(state, file, position)
    }
    fn install_journal(
        &self,
        state: &mut ManifestSnapshot,
        file: Box<dyn provider::RecordIo>,
        position: provider::Position,
    ) -> Result<()> {
        if !state.wal_present {
            self.directory_generation.fetch_add(1, Ordering::Relaxed);
            state.wal_present = true;
        }
        // Install before reporting a failed reset. An uncertain cursor must
        // stop subsequent publication, even on the very first open.
        state
            .wal_file
            .insert(LogFile::new(file))
            .positioned(position, true)
    }
    #[cfg(any(target_os = "none", test))]
    fn join_directory(&self, state: &mut ManifestSnapshot) -> Result<()> {
        if let Some(active) = &state.directory {
            active.request.wait_ready()?;
            let active = state.directory.take().unwrap();
            active
                .request
                .take()
                .expect("one directory barrier owner")?;
            let synced = match active.which {
                Directory::Objects => &self.objects_synced,
                Directory::Root => &self.directory_synced,
            };
            synced.fetch_max(active.generation, Ordering::Relaxed);
        }
        Ok(())
    }
    fn flush_directory(&self, _state: &mut ManifestSnapshot, which: Directory) -> Result<()> {
        #[cfg(any(target_os = "none", test))]
        {
            self.join_directory(_state)?;
            if let Some(channel) = self
                .io
                .page_channel()
                .filter(|c| c.async_writes() && resource_io::can_suspend())
            {
                let (generation, synced) = match which {
                    Directory::Objects => (&self.objects_generation, &self.objects_synced),
                    Directory::Root => (&self.directory_generation, &self.directory_synced),
                };
                let generation = generation.load(Ordering::Relaxed);
                if synced.load(Ordering::Relaxed) < generation {
                    let request = provider::device::Submission::directory(channel.as_ref(), which)?;
                    _state.directory = Some(DirectorySync {
                        which,
                        generation,
                        request,
                    });
                    self.join_directory(_state)?;
                }
                return Ok(());
            }
        }
        match which {
            Directory::Objects => self.sync_objects(),
            Directory::Root => self.sync_directory(),
        }
    }
    pub(super) fn flush_journal(&self, state: &mut ManifestSnapshot) -> Result<()> {
        if state.failed() {
            return Err(Errno(5));
        }
        self.flush_directory(state, Directory::Objects)?;
        if let Some(log) = state.wal_file.as_mut() {
            if log.flush()? {
                #[cfg(test)]
                self.sync_trace.lock().unwrap().push("wal");
            }
        }
        self.flush_directory(state, Directory::Root)?;
        self.sweep(state)?;
        self.flush_directory(state, Directory::Objects)
    }
    pub(super) fn flush_namespace(&self) -> Result<()> {
        let mut checkpoint = self.checkpoint.acquire()?;
        self.resume_publication(&mut checkpoint)?;
        if let Some(state) = checkpoint.as_mut() {
            self.flush_journal(state)?;
        }
        Ok(())
    }
    pub(super) fn commit_image(
        &self,
        state: &mut Option<ManifestSnapshot>,
        bytes: Vec<u8>,
    ) -> Result<()> {
        self.prepare_snapshot(state)?;
        let image = publication::Source::Replacement(Image::decode(&bytes)?);
        self.commit_snapshot(state, bytes, image)
    }
    pub(super) fn commit_current(
        &self,
        state: &mut Option<ManifestSnapshot>,
        bytes: Vec<u8>,
    ) -> Result<()> {
        self.prepare_snapshot(state)?;
        self.commit_snapshot(state, bytes, publication::Source::Current)
    }
    fn prepare_snapshot(&self, state: &mut Option<ManifestSnapshot>) -> Result<()> {
        // Test-only native path fault injection. Production retains its open
        // WAL descriptor and never re-stats it on ordinary transactions.
        #[cfg(test)]
        if self
            .root
            .as_ref()
            .is_some_and(|root| root.join("manifest.wal").is_dir())
        {
            return Err(Errno(5));
        }
        if state.as_ref().is_some_and(ManifestSnapshot::failed) {
            return Err(Errno(5));
        }
        #[cfg(any(target_os = "none", test))]
        if let Some(current) = state.as_mut() {
            // A renamed manifest may replace only a known journal prefix.
            // A late sequential write must never reach a truncated cursor.
            if let Some(log) = &mut current.wal_file {
                log.drain()?;
            }
            self.join_directory(current)?;
        }
        // Guest barriers can suspend once per dirty file. Drain before scanning
        // inode metadata or encoding the manifest, still under the same claim.
        self.sync_dirty_objects()
    }
    fn commit_snapshot(
        &self,
        state: &mut Option<ManifestSnapshot>,
        bytes: Vec<u8>,
        image: publication::Source,
    ) -> Result<()> {
        // A mount and a filesystem sync both present a full snapshot. Only
        // elide publication for an unchanged private manifest. Always drain
        // dirty bytes, directory barriers and pending orphan reclamation.
        if self.exclusive_data {
            if let Some(current) = state
                .as_mut()
                .filter(|s| s.checkpointed && image.matches(&s.image))
            {
                self.flush_journal(current)?;
                self.wal_records.store(0, Ordering::Relaxed);
                return Ok(());
            }
        }
        self.publish(state, image, bytes)
    }
    /// A clean path journal identifies exactly the namespace in the accepted
    /// image. Reads, writes and mmap can still change scalar inode metadata
    /// without a namespace edit. Validate active records under their original
    /// guards and retain only the delta until publication. Cold records cannot
    /// have changed. Bulk imports and untracked edits use the full encoder.
    pub(super) fn refresh_snapshot(
        &self,
        fs: &Filesystem,
        state: &mut Option<ManifestSnapshot>,
    ) -> Result<bool> {
        let Some(current) = state.as_ref() else {
            return Ok(false);
        };
        if current.image.next_inode != fs.next_inode
            || current.image.limits != fs.limits
            || current.image.paths.len() != fs.paths.len()
        {
            return Ok(false);
        }
        let pending = fs.paths.journal()?;
        if pending.all || !pending.keys.is_empty() || !pending.renames.is_empty() {
            return Ok(false);
        }
        self.prepare_snapshot(state)?;
        let current = state.as_ref().unwrap();
        let mut changes = BTreeMap::new();
        for inode in fs.inodes.iter().filter_map(alloc::sync::Weak::upgrade) {
            let Some(live) = inode.live.get() else {
                continue;
            };
            let node = live.state.borrow();
            if node.links == 0 {
                continue;
            }
            let Some(record) = current.image.nodes.get(&node.inode) else {
                return Ok(false);
            };
            let fixed = inode_metadata_bytes(&node)?;
            if record.fixed[12] != fixed[12] || !record.same_variable_fields(&node) {
                return Ok(false);
            }
            if record.fixed != fixed {
                changes.insert(node.inode, fixed);
            }
        }
        if current.checkpointed
            && changes.is_empty()
            && self.io.can_reuse_manifest(current.image.encoded_len)
        {
            self.flush_journal(state.as_mut().unwrap())?;
            self.wal_records.store(0, Ordering::Relaxed);
            return Ok(true);
        }
        let bytes = current.image.encode_refresh(&changes, Some(&fs.paths))?;
        self.commit_snapshot(state, bytes, publication::Source::Refresh(changes))?;
        Ok(true)
    }
    fn append_transaction(
        &self,
        state: &mut ManifestSnapshot,
        next: u64,
        limits: StorageLimits,
    ) -> Result<()> {
        #[cfg(test)]
        if self
            .root
            .as_ref()
            .is_some_and(|root| root.join("manifest.wal").is_dir())
        {
            return Err(Errno(5));
        }
        if state.failed() {
            return Err(Errno(5));
        }
        let sequence = state.image.sequence.checked_add(1).ok_or(Errno(75))?;
        frame(
            sequence,
            next,
            limits,
            &state.operations,
            &mut state.scratch,
        )?;
        let permit = cgroup::admit_io(state.scratch.len() as u64, true).map_err(host_errno)?;
        self.prepare_journal(state, false)?;
        let undo = state
            .image
            .apply(state.operations.drain(..), sequence, next, limits)?;
        let log = state.wal_file.as_mut().unwrap();
        let append = || {
            #[cfg(any(target_os = "none", test))]
            if log.queued() {
                return log.enqueue(&mut state.scratch, permit);
            }
            log.append(
                state.scratch.len(),
                |file| {
                    io_write::write_all(file, &state.scratch, permit).map_err(host_errno)?;
                    #[cfg(test)]
                    if self
                        .wal_failures
                        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                        .is_ok()
                    {
                        return Err(Errno(5));
                    }
                    Ok(())
                },
                #[cfg(test)]
                &self.wal_rollback_failures,
            )
        };
        let end = match append() {
            Ok(end) => end,
            Err(error) => {
                state.image.rollback(undo);
                return Err(error);
            }
        };
        state.checkpointed = false;
        self.wal_bytes.store(end, Ordering::Relaxed);
        self.wal_records.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}
impl Filesystem {
    pub(crate) fn journal_node(
        &self,
        node: &Inode,
        overlay: Option<&overlay::Overlay>,
    ) -> Result<()> {
        self.journal_changes(overlay, Some(node), &[], false)
    }
    pub(crate) fn checkpoint(&self, overlay: Option<&overlay::Overlay>) -> Result<()> {
        self.journal_changes(overlay, None, &[], false)
    }
    pub(crate) fn journal_changes(
        &self,
        overlay: Option<&overlay::Overlay>,
        node: Option<&Inode>,
        metadata: &[NodeRef],
        flush_metadata: bool,
    ) -> Result<()> {
        if let Some(overlay) = overlay {
            return overlay.checkpoint(self);
        }
        let Some(disk) = &self.disk else {
            overlay::projection::prepare()?;
            return overlay::projection::publish(|| Ok(()));
        };
        if disk.initializing.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut checkpoint = disk.checkpoint.acquire()?;
        disk.resume_publication(&mut checkpoint)?;
        if checkpoint.is_none() {
            drop(checkpoint);
            return self.checkpoint_full(None);
        }
        if disk.wal_bytes.load(Ordering::Relaxed) >= CHECKPOINT_BYTES
            || disk.wal_records.load(Ordering::Relaxed) >= CHECKPOINT_RECORDS
        {
            disk.prepare_snapshot(&mut checkpoint)?;
            let bytes = checkpoint.as_ref().unwrap().image.encode()?;
            // Only prior accepted state is compacted; the current namespace
            // mutation can still fail and roll back after an admission wait.
            disk.commit_snapshot(&mut checkpoint, bytes, publication::Source::Current)?;
        }
        let mut pending = self.paths.journal()?;
        let state = checkpoint.as_mut().unwrap();
        if flush_metadata && (!pending.keys.is_empty() || !pending.renames.is_empty()) {
            pending.all = true;
        }
        let result = state.changes(self, &pending, node);
        let all = pending.all;
        pending.clear();
        result?;
        if !all && flush_metadata {
            // The namespace is unchanged. Scan each active identity once,
            // without allocating copies of names, symlinks or unchanged attrs.
            for inode in self.inodes.iter().filter_map(alloc::sync::Weak::upgrade) {
                let Some(live) = inode.live.get() else {
                    continue;
                };
                let n = live.state.borrow();
                if n.links == 0 {
                    continue;
                }
                let fixed = inode_metadata_bytes(&n)?;
                if state
                    .image
                    .nodes
                    .get(&n.inode)
                    .is_some_and(|r| r.fixed == fixed && r.same_variable_fields(&n))
                {
                    continue;
                }
                drop(n);
                let (ino, record) = Record::capture(&inode)?;
                state.operations.push(Op::Node(ino, record));
            }
        } else if !all {
            for inode in metadata {
                if inode.borrow().links != 0 {
                    state.node(inode)?;
                }
            }
        }
        if state.operations.is_empty()
            && state.image.next_inode == self.next_inode
            && state.image.limits == self.limits
        {
            return Ok(());
        }
        overlay::projection::prepare()?;
        overlay::projection::publish(|| {
            disk.append_transaction(state, self.next_inode, self.limits)
        })
    }
    pub(crate) fn checkpoint_flush(&self, overlay: Option<&overlay::Overlay>) -> Result<()> {
        // Explicit checkpoint observes file metadata too. Ordinary writes update
        // it under their original byte guard without a namespace transaction.
        self.journal_changes(overlay, None, &[], true)?;
        if let Some(overlay) = overlay {
            overlay.flush_namespace()?;
        }
        if let Some(disk) = &self.disk {
            disk.sync_dirty_objects()?;
            disk.flush_namespace()?;
        }
        Ok(())
    }
}

impl Drop for Filesystem {
    fn drop(&mut self) {
        let Some(disk) = self.disk.clone() else {
            return;
        };
        if disk.initializing.load(Ordering::Relaxed) {
            return;
        }
        // Last filesystem owner. Preserve its accepted inode identities
        // through a contending journal transaction, without retaining a stack
        // borrow or silently abandoning final writeback on contention.
        let paths = core::mem::replace(&mut self.paths, BTreeMap::new().into());
        let checkpoint = disk.checkpoint.clone();
        checkpoint.finish(move |snapshot| {
            if let Err(error) = disk.resume_publication(snapshot) {
                trames_shared::eprintln!("trames: private store publication failed: {}", error.0);
                return;
            }
            let Some(state) = snapshot.as_mut() else {
                return;
            };
            let result = (|| {
                state.operations.clear();
                // Never promote unpublished staged paths on close. Only metadata
                // of already accepted inode identities can enter the final frame.
                let mut seen = alloc::collections::BTreeSet::new();
                for node in paths.values() {
                    let ino = node.number();
                    if state.image.nodes.contains_key(&ino) && seen.insert(ino) {
                        state.node(node)?;
                    }
                }
                if !state.operations.is_empty() {
                    disk.append_transaction(state, state.image.next_inode, state.image.limits)?;
                }
                disk.sync_dirty_objects()?;
                disk.flush_journal(state)
            })();
            if let Err(error) = result {
                trames_shared::eprintln!("trames: private store close failed: {}", error.0);
            }
        });
    }
}

impl Drop for DiskStore {
    fn drop(&mut self) {
        // A pending orphan job can outlive the canonical filesystem. This is
        // the last store owner, not ordinary close of a guest descriptor.
        if self.objects.pending() {
            if let Err(error) = self.flush_namespace() {
                trames_shared::eprintln!("trames: final store close failed: {}", error.0);
            }
        }
    }
}
