// SPDX-License-Identifier: GPL-3.0-or-later
//! Logical namespace transactions. Byte images are built only at open/compact.
use super::*;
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
pub(super) struct Image {
    pub(super) sequence: u64,
    pub(super) next_inode: u64,
    pub(super) limits: StorageLimits,
    pub(super) nodes: BTreeMap<u64, Record>,
    pub(super) paths: BTreeMap<Vec<u8>, u64>,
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
        if bytes.len() < 48 || bytes.len() as u64 > MAX_MANIFEST {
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
        let mut paths = BTreeMap::new();
        for _ in 0..path_count {
            let n = d.u32()? as usize;
            let ino = d.u64()?;
            if n >= MAX_PATH {
                return Err(Errno(22));
            }
            let key = d.take(n)?.to_vec();
            path(&key)?;
            if !nodes.contains_key(&ino) || paths.insert(key, ino).is_some() {
                return Err(Errno(22));
            }
        }
        if d.at != body.len() {
            return Err(Errno(22));
        }
        let mut encoded_len = paths.keys().try_fold(60usize, |sum, key| {
            sum.checked_add(12 + key.len()).ok_or(Errno(75))
        })?;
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
        let live: alloc::collections::BTreeSet<_> = self.paths.values().copied().collect();
        let mut out = b"TRAMESFS".to_vec();
        out.extend(5u32.to_le_bytes());
        out.extend(self.limits.file_bytes.to_le_bytes());
        out.extend((self.limits.nodes as u32).to_le_bytes());
        out.extend(self.next_inode.to_le_bytes());
        out.extend((live.len() as u32).to_le_bytes());
        out.extend((self.paths.len() as u32).to_le_bytes());
        out.extend(self.sequence.to_le_bytes());
        for ino in &live {
            let record = self.nodes.get(ino).ok_or(Errno(22))?;
            out.extend(ino.to_le_bytes());
            out.extend(record.fixed);
            counted(&mut out, &record.extra);
        }
        let attrs = live.iter().filter_map(|ino| {
            self.nodes
                .get(ino)
                .filter(|r| !r.attrs.is_empty())
                .map(|r| (*ino, r))
        });
        out.extend((attrs.clone().count() as u32).to_le_bytes());
        for (ino, record) in attrs {
            out.extend(ino.to_le_bytes());
            write_attrs(&mut out, &record.attrs);
        }
        for (key, ino) in &self.paths {
            out.extend((key.len() as u32).to_le_bytes());
            out.extend(ino.to_le_bytes());
            out.extend(key);
        }
        if out.len() as u64 > MAX_MANIFEST - 8 {
            return Err(Errno(22));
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
            self.paths.insert(key, ino);
        }
        Ok(())
    }
    pub(super) fn rollback(&mut self, undo: Undo) {
        for (key, value) in undo.paths {
            match value {
                Some(ino) => {
                    self.paths.insert(key, ino);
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
                            for (key, ino) in self
                                .paths
                                .range(prefix.clone()..)
                                .take_while(|(k, _)| k.starts_with(&prefix))
                            {
                                let mut dest = b.clone();
                                dest.extend(&key[a.len()..]);
                                path(&dest)?;
                                moves.push((key.clone(), dest, *ino));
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
            if self.encoded_len as u64 > MAX_MANIFEST {
                return Err(Errno(28));
            }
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
    out.extend((ops.len() as u32).to_le_bytes());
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
    if length as u64 > MAX_MANIFEST {
        return Err(Errno(22));
    }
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
        if !(24..=MAX_MANIFEST).contains(&length)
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
    pub(super) fn new(image: Image) -> Self {
        Self {
            image,
            wal_file: None,
            wal_len: 0,
            wal_dirty: false,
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
                let ino = n.borrow().inode;
                if self.image.paths.get(key) != Some(&ino) {
                    self.operations.push(Op::Path(key.clone(), Some(ino)));
                }
            }
            for key in self.image.paths.keys() {
                if !fs.paths.contains_key(key) {
                    self.operations.push(Op::Path(key.clone(), None));
                }
            }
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
                    let ino = fs.paths.get(key).map(|n| n.borrow().inode);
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
impl DiskStore {
    fn reclaim_retired(&self) -> Result<()> {
        let mut retired = self.retired.lock().unwrap();
        while let Some(&ino) = retired.last() {
            for suffix in ["dat", "cap"] {
                match fs::remove_file(
                    self.root
                        .join("objects")
                        .join(format!("{ino:016x}.{suffix}")),
                ) {
                    Ok(()) => {
                        self.objects_generation.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(host_errno(error)),
                }
            }
            retired.pop();
        }
        drop(retired);
        self.sync_objects()
    }
    pub(super) fn sync_dirty_objects(&self) -> Result<()> {
        let files = {
            let mut files = self.canonical_files.lock().unwrap();
            files.retain(|_, file| file.strong_count() != 0);
            files
                .values()
                .filter_map(alloc::sync::Weak::upgrade)
                .collect::<Vec<_>>()
        };
        for file in files {
            file.sync_dirty()?;
        }
        Ok(())
    }
    fn journal_file<'a>(&self, state: &'a mut ManifestSnapshot) -> Result<&'a mut File> {
        if state.wal_file.is_none() {
            use trames_shared::io::{Seek, SeekFrom};
            let path = self.root.join("manifest.wal");
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            let mut file = options.open(path).map_err(host_errno)?;
            if !file.metadata().map_err(host_errno)?.is_file() {
                return Err(Errno(22));
            }
            state.wal_len = file.seek(SeekFrom::End(0)).map_err(host_errno)?;
            state.wal_file = Some(file);
            self.directory_generation.fetch_add(1, Ordering::Relaxed);
        }
        Ok(state.wal_file.as_mut().unwrap())
    }
    pub(super) fn flush_journal(&self, state: &mut ManifestSnapshot) -> Result<()> {
        if self.wal_failed.load(Ordering::Relaxed) {
            return Err(Errno(5));
        }
        self.sync_objects()?;
        if state.wal_dirty {
            self.journal_file(state)?.sync_all().map_err(host_errno)?;
            #[cfg(test)]
            self.sync_trace.lock().unwrap().push("wal");
            state.wal_dirty = false;
        }
        self.sync_directory()?;
        self.reclaim_retired()
    }
    pub(super) fn flush_namespace(&self) -> Result<()> {
        let mut checkpoint = self.checkpoint.lock().unwrap();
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
        use trames_shared::io::{Seek, SeekFrom};
        // Test-only native path fault injection. Production retains its open
        // WAL descriptor and never re-stats it on ordinary transactions.
        #[cfg(test)]
        if self.root.join("manifest.wal").is_dir() {
            return Err(Errno(5));
        }
        if self.wal_failed.load(Ordering::Relaxed) {
            return Err(Errno(5));
        }
        let image = Image::decode(&bytes)?;
        let permit = cgroup::admit_io(bytes.len() as u64, true).map_err(host_errno)?;
        self.sync_dirty_objects()?;
        self.commit_admitted(&bytes, permit)?;
        // Rename has committed this image. A directory-flush failure leaves
        // its sequence available for recovery against the retained old journal.
        if let Some(current) = state.as_mut() {
            current.image = image;
        } else {
            *state = Some(ManifestSnapshot::new(image));
        }
        self.sync_directory()?;
        let state = state.as_mut().unwrap();
        self.journal_file(state)?.set_len(0).map_err(host_errno)?;
        state
            .wal_file
            .as_mut()
            .unwrap()
            .seek(SeekFrom::Start(0))
            .map_err(host_errno)?;
        state.wal_len = 0;
        state.wal_dirty = true;
        state
            .wal_file
            .as_ref()
            .unwrap()
            .sync_all()
            .map_err(host_errno)?;
        state.wal_dirty = false;
        self.wal_bytes.store(0, Ordering::Relaxed);
        self.wal_records.store(0, Ordering::Relaxed);
        self.sync_directory()?;
        self.reclaim_retired()
    }
    fn append_transaction(
        &self,
        state: &mut ManifestSnapshot,
        next: u64,
        limits: StorageLimits,
    ) -> Result<()> {
        use trames_shared::io::{Seek, SeekFrom};
        #[cfg(test)]
        if self.root.join("manifest.wal").is_dir() {
            return Err(Errno(5));
        }
        if self.wal_failed.load(Ordering::Relaxed) {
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
        let end = state
            .wal_len
            .checked_add(state.scratch.len() as u64)
            .ok_or(Errno(75))?;
        let permit = cgroup::admit_io(state.scratch.len() as u64, true).map_err(host_errno)?;
        self.journal_file(state)?;
        let undo = state
            .image
            .apply(state.operations.drain(..), sequence, next, limits)?;
        let start = state.wal_len;
        let result = (|| {
            io_write::write_all(state.wal_file.as_mut().unwrap(), &state.scratch, permit)
                .map_err(host_errno)?;
            #[cfg(test)]
            if self
                .wal_failures
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(Errno(5));
            }
            Ok(())
        })();
        if let Err(error) = result {
            state.image.rollback(undo);
            let file = state.wal_file.as_mut().unwrap();
            #[cfg(test)]
            let forced = self
                .wal_rollback_failures
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok();
            #[cfg(not(test))]
            let forced = false;
            if forced
                || file
                    .set_len(start)
                    .and_then(|_| file.seek(SeekFrom::Start(start)).map(|_| ()))
                    .is_err()
            {
                self.wal_failed.store(true, Ordering::Relaxed);
            }
            return Err(error);
        }
        state.wal_len = end;
        state.wal_dirty = true;
        self.wal_bytes.store(state.wal_len, Ordering::Relaxed);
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
        self.journal_changes(overlay, Some(node))
    }
    pub(crate) fn checkpoint(&self, overlay: Option<&overlay::Overlay>) -> Result<()> {
        self.journal_changes(overlay, None)
    }
    fn journal_changes(
        &self,
        overlay: Option<&overlay::Overlay>,
        node: Option<&Inode>,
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
        let mut checkpoint = disk.checkpoint.lock().unwrap();
        if checkpoint.is_none() {
            drop(checkpoint);
            return self.checkpoint_full(None);
        }
        if disk.wal_bytes.load(Ordering::Relaxed) >= CHECKPOINT_BYTES
            || disk.wal_records.load(Ordering::Relaxed) >= CHECKPOINT_RECORDS
        {
            let bytes = checkpoint.as_ref().unwrap().image.encode()?;
            // Only prior accepted state is compacted; the current namespace
            // mutation can still fail and roll back after an admission wait.
            disk.commit_image(&mut checkpoint, bytes)?;
        }
        let mut pending = self.paths.journal();
        let state = checkpoint.as_mut().unwrap();
        let result = state.changes(self, &pending, node);
        pending.clear();
        result?;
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
        if self.disk.is_some() {
            self.paths.journal().all = true;
        }
        self.checkpoint(overlay)?;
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
        if disk.initializing.load(Ordering::Relaxed) || disk.checkpoint.lock().unwrap().is_none() {
            return;
        }
        // Last canonical filesystem owner, never ordinary guest FD close.
        // Capture final file metadata without requiring a full manifest write;
        // retain the complete WAL for normal recovery/reader consumers.
        let result = (|| {
            let mut checkpoint = disk.checkpoint.lock().unwrap();
            let state = checkpoint.as_mut().unwrap();
            state.operations.clear();
            // Never promote unpublished staged paths on close. Only metadata
            // of already accepted inode identities can enter the final frame.
            let mut seen = alloc::collections::BTreeSet::new();
            for node in self.paths.values() {
                let ino = node.borrow().inode;
                if state.image.nodes.contains_key(&ino) && seen.insert(ino) {
                    state.node(node)?;
                }
            }
            if !state.operations.is_empty() {
                disk.append_transaction(state, state.image.next_inode, state.image.limits)?;
            }
            drop(checkpoint);
            disk.sync_dirty_objects()?;
            disk.flush_namespace()
        })();
        if let Err(error) = result {
            trames_shared::eprintln!("trames: private store close failed: {}", error.0);
        }
    }
}

impl Drop for DiskStore {
    fn drop(&mut self) {
        // A pending orphan job can outlive the canonical filesystem. This is
        // the last store owner, not ordinary close of a guest descriptor.
        if !self.retired.get_mut().unwrap().is_empty()
            && self.checkpoint.get_mut().unwrap().is_some()
        {
            if let Err(error) = self.flush_namespace() {
                trames_shared::eprintln!("trames: final store close failed: {}", error.0);
            }
        }
    }
}
