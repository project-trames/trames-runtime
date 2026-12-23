// SPDX-License-Identifier: GPL-3.0-or-later
//! The accepted result and copy cursor survive guest page waits. Retrying a
//! copy never re-runs its file operation or revisits its numeric descriptor.
use super::*;
use alloc::collections::VecDeque;
use core::ops::Range;
use trames_kernel::files::iovec;
use trames_memory::{MemoryError, PageFault, PAGE_SIZE};

struct Part {
    address: u64,
    bytes: Bytes,
    range: Range<usize>,
    copied: usize,
    scalar: bool,
}
enum Bytes {
    Owned(Vec<u8>),
    Buffered(trames_vfs::ReadBuffer),
    Shared(Arc<[u8]>),
    Word([u8; 8]),
    Zero,
}
impl Bytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Buffered(bytes) => bytes,
            Self::Shared(bytes) => bytes,
            Self::Word(bytes) => bytes,
            Self::Zero => &[0; PAGE_SIZE as usize],
        }
    }
}
/// Inline the two ABI offsets just like a single read or stat. Only real
/// scatter output needs a dynamically sized queue.
enum Parts {
    ZeroVectors {
        base: u64,
        count: u64,
        import: iovec::Import,
    },
    Entropy(crate::entropy::Output),
    Data {
        first: Option<Part>,
        second: Option<Part>,
    },
    Vector(VecDeque<Part>),
    Stat {
        address: u64,
        bytes: crate::stat_abi::Bytes,
        copied: usize,
    },
}
impl Default for Parts {
    fn default() -> Self {
        Self::Data {
            first: None,
            second: None,
        }
    }
}
impl Parts {
    fn is_empty(&self) -> bool {
        match self {
            Self::Data { first, .. } => first.is_none(),
            Self::Vector(parts) => parts.is_empty(),
            _ => false,
        }
    }
    fn push_back(&mut self, part: Part) {
        match self {
            Self::Data { first, second } => {
                if first.is_none() {
                    *first = Some(part);
                } else if second.is_none() {
                    *second = Some(part);
                } else {
                    *self = Self::Vector(VecDeque::from([
                        first.take().unwrap(),
                        second.take().unwrap(),
                        part,
                    ]));
                }
            }
            Self::Vector(parts) => parts.push_back(part),
            _ => unreachable!("a stat or entropy output has one body"),
        }
    }
    fn front_mut(&mut self) -> Option<&mut Part> {
        match self {
            Self::Data { first, .. } => first.as_mut(),
            Self::Vector(parts) => parts.front_mut(),
            Self::Stat { .. } | Self::Entropy(_) | Self::ZeroVectors { .. } => None,
        }
    }
    fn pop_front(&mut self) {
        match self {
            Self::Data { first, second } => *first = second.take(),
            Self::Vector(parts) => {
                parts.pop_front();
            }
            _ => unreachable!("inline stat or entropy cursor"),
        }
    }
    fn clear(&mut self) {
        *self = Self::default();
    }
}
#[cfg(test)]
#[test]
fn two_offset_replies_stay_inline_and_long_vectors_preserve_order() {
    let mut parts = Parts::default();
    for address in 0..9 {
        parts.push_back(Part {
            address,
            bytes: Bytes::Word(address.to_le_bytes()),
            range: 0..8,
            copied: 0,
            scalar: false,
        });
        assert_eq!(matches!(parts, Parts::Data { .. }), address < 2);
    }
    for address in 0..9 {
        assert_eq!(parts.front_mut().unwrap().address, address);
        parts.pop_front();
    }
    assert!(parts.is_empty());
}

pub(crate) struct FileCopyout {
    parts: Parts,
    directory: Option<(
        u64,
        trames_vfs::fuse::DirectoryReply,
        crate::path_queries::DirentLayout,
    )>,
    outcome: Result<u64, Errno>,
    finished: Option<Result<u64, Errno>>,
    pub signal_owner: bool,
    waiting: Option<Arc<trames_memory::PageWait>>,
    read_position: Option<trames_vfs::ReadPosition>,
    copied: usize,
    partial_read: bool,
    continue_errors: bool,
    resources: trames_vfs::FileResources,
}
impl FileCopyout {
    /// Zero-producing character devices have no payload to stage. Import the
    /// entire vector before writing any bytes: the table can alias the output.
    pub(crate) fn zeroes(
        number: u32,
        args: [u64; 6],
        position: Result<trames_vfs::ReadPosition, Errno>,
        memory: &impl CpuMemory,
    ) -> Self {
        let mut copy = Self::empty();
        copy.partial_read = true;
        copy.outcome = (|| {
            copy.read_position = Some(position?);
            if number == 286 {
                crate::file_calls::vector_flags(args[5])?;
            }
            if (matches!(number, 67 | 69) || number == 286 && args[3] != u64::MAX)
                && args[3] > i64::MAX as u64
            {
                if number == 67 {
                    Linux::read_parameters(args, memory)?;
                }
                return Err(Errno(22));
            }
            if matches!(number, 63 | 67) {
                let count = args[2].min(iovec::MAX_RW_COUNT as u64);
                Self::zero_range(memory, args[1], count)?;
                copy.push_zeroes(args[1], count as usize);
                return Ok(count);
            }
            if args[2] > iovec::MAX_IOV {
                return Err(Errno(22));
            }
            Self::zero_range(memory, args[1], args[2] * 16)?;
            copy.parts = Parts::ZeroVectors {
                base: args[1],
                count: args[2],
                import: Default::default(),
            };
            Ok(0)
        })();
        copy
    }
    fn zero_range(memory: &impl CpuMemory, at: u64, len: u64) -> Result<(), Errno> {
        if at > trames_memory::ADDRESS_LIMIT || len > trames_memory::ADDRESS_LIMIT - at {
            return Err(Errno(14));
        }
        memory
            .check_user_range(at, len as usize)
            .map_err(|_| Errno(14))
    }
    fn push_zeroes(&mut self, address: u64, len: usize) {
        if len != 0 {
            self.parts.push_back(Part {
                address,
                range: 0..len,
                bytes: Bytes::Zero,
                copied: 0,
                scalar: false,
            });
        }
    }
    pub(in crate::direct) fn entropy(output: crate::entropy::Output) -> Self {
        let mut copy = Self::empty();
        copy.parts = Parts::Entropy(output);
        copy.partial_read = true;
        copy
    }
    pub(in crate::direct) fn count(value: u64) -> Self {
        Self {
            outcome: Ok(value),
            ..Self::empty()
        }
    }
    pub(in crate::direct) fn append_shared(&mut self, address: u64, bytes: Arc<[u8]>) {
        self.push_bytes(address, Bytes::Shared(bytes));
    }
    pub(in crate::direct) fn append(&mut self, address: u64, bytes: Vec<u8>) {
        self.push(address, bytes);
    }
    pub(in crate::direct) fn append_scalar(&mut self, address: u64, bytes: Vec<u8>) {
        let len = bytes.len();
        self.parts.push_back(Part {
            address,
            bytes: Bytes::Owned(bytes),
            range: 0..len,
            copied: 0,
            scalar: true,
        });
    }
    pub(in crate::direct) fn continue_errors(&mut self) {
        self.continue_errors = true;
    }
    fn empty() -> Self {
        Self {
            parts: Parts::default(),
            directory: None,
            outcome: Ok(0),
            finished: None,
            signal_owner: false,
            waiting: None,
            read_position: None,
            copied: 0,
            partial_read: false,
            continue_errors: false,
            resources: Default::default(),
        }
    }
    pub fn new(output: &FileOutput, result: Result<trames_vfs::FileValue, Errno>) -> Self {
        let mut copy = Self::empty();
        if let FileOutput::Sendfile { address, original } = *output {
            let (outcome, position) = match result {
                Ok(trames_vfs::FileValue::Transfer { count, from, .. }) => (Ok(count), from),
                Err(e) => (Err(e), original),
                _ => unreachable!("sendfile result"),
            };
            copy.outcome = outcome;
            copy.parts.push_back(Part {
                address,
                bytes: Bytes::Word(position.to_le_bytes()),
                range: 0..8,
                copied: 0,
                scalar: true,
            });
            return copy;
        }
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                copy.outcome = Err(error);
                return copy;
            }
        };
        use trames_vfs::FileValue as Value;
        match value {
            Value::LocalConnection(_) | Value::LocalDatagram(_) => {
                unreachable!("pathname transport result is resumed before copyout")
            }
            Value::Read(reply) => {
                let direct = match output {
                    FileOutput::Scalar(address) => Some((*address, None)),
                    FileOutput::Vectors(parts) if parts.len() == 1 => {
                        Some((parts[0].0, Some(parts[0].1)))
                    }
                    _ => None,
                };
                if let Some((address, limit)) = direct {
                    let (mut bytes, position) = reply.into_buffered_parts();
                    let count = bytes.len();
                    if let Some(limit) = limit {
                        bytes.truncate(limit);
                    }
                    copy.partial_read = true;
                    copy.outcome = Ok(count as u64);
                    copy.push_bytes(address, Bytes::Buffered(bytes));
                    copy.read_position = Some(position);
                } else {
                    let (bytes, position) = reply.into_parts();
                    copy = Self::new(output, Ok(Value::Bytes(bytes)));
                    copy.read_position = Some(position);
                }
            }
            Value::Count(count) => copy.outcome = Ok(count),
            Value::Transfer { count, from, to } => {
                let FileOutput::CopyOffsets {
                    from: input,
                    to: output,
                    range,
                } = output
                else {
                    unreachable!("accepted copy output")
                };
                if *range {
                    // Both stores are attempted after a nonempty range,
                    // including when only the first pointer is read-only.
                    copy.continue_errors();
                }
                if !*range || count != 0 {
                    if *input != 0 {
                        copy.push_bytes(*input, Bytes::Word(from.to_le_bytes()));
                    }
                    if let Some(to) = to.filter(|_| *output != 0) {
                        copy.push_bytes(*output, Bytes::Word(to.to_le_bytes()));
                    }
                }
                copy.outcome = Ok(count);
            }
            Value::Directory(reply) => {
                let FileOutput::Directory(address, layout) = output else {
                    unreachable!("accepted directory output")
                };
                copy.directory = Some((*address, reply, *layout));
            }
            Value::Bytes(mut bytes) => {
                let count = bytes.len();
                copy.partial_read =
                    matches!(output, FileOutput::Scalar(_) | FileOutput::Vectors(_));
                copy.outcome = Ok(count as u64);
                match output {
                    FileOutput::Scalar(address) => copy.push(*address, bytes),
                    FileOutput::Readlink(address, capacity) => {
                        let count = count.min(*capacity as usize);
                        bytes.truncate(count);
                        copy.push(*address, bytes);
                        copy.outcome = Ok(count as u64);
                    }
                    FileOutput::MountQuery { address, list } => {
                        copy.push(*address, bytes);
                        copy.outcome = Ok(if *list { (count / 8) as u64 } else { 0 });
                    }
                    FileOutput::Vectors(parts) => {
                        if count == 0 {
                            return copy;
                        }
                        if let [(address, length)] = parts.as_slice() {
                            bytes.truncate(*length);
                            copy.push(*address, bytes);
                            return copy;
                        }
                        let bytes: Arc<[u8]> = bytes.into();
                        let mut offset = 0;
                        for &(address, length) in parts {
                            let take = length.min(count - offset);
                            if take != 0 {
                                copy.parts.push_back(Part {
                                    address,
                                    bytes: Bytes::Shared(bytes.clone()),
                                    range: offset..offset + take,
                                    copied: 0,
                                    scalar: false,
                                });
                            }
                            offset += take;
                            if offset == count {
                                break;
                            }
                        }
                    }
                    FileOutput::Buffer {
                        address,
                        capacity,
                        query_size,
                        zero,
                    } => {
                        if !(*query_size && *capacity == 0) {
                            if *capacity < count as u64 {
                                copy.outcome = Err(Errno(34));
                                return copy;
                            }
                            copy.push(*address, bytes);
                        }
                        copy.outcome = Ok(if *zero { 0 } else { count as u64 });
                    }
                    _ => unreachable!("accepted read output"),
                }
            }
            Value::Stat(stat) => {
                let FileOutput::Stat(address) = output else {
                    unreachable!("accepted stat output")
                };
                copy.push_stat(*address, stat);
            }
            Value::FuseStat(stat, mount) => match output {
                FileOutput::Stat(address) => copy.push_stat(*address, stat),
                FileOutput::FuseStat(number, args) if *number == 291 => {
                    copy.push(args[4], Linux::statx_bytes(*args, stat, mount).to_vec());
                }
                FileOutput::FuseStat(number, args) => {
                    copy.push_stat(if *number == 80 { args[1] } else { args[2] }, stat);
                }
                _ => unreachable!("FUSE metadata output"),
            },
        }
        copy
    }
    pub fn retain(mut self, resources: trames_vfs::FileResources) -> Self {
        self.resources = resources;
        self
    }
    fn push(&mut self, address: u64, bytes: Vec<u8>) {
        self.push_bytes(address, Bytes::Owned(bytes));
    }
    fn push_stat(&mut self, address: u64, bytes: [u8; 128]) {
        self.parts = Parts::Stat {
            address,
            bytes: crate::stat_abi::encode(bytes),
            copied: 0,
        };
    }
    fn push_bytes(&mut self, address: u64, bytes: Bytes) {
        let len = bytes.as_slice().len();
        if len != 0 {
            self.parts.push_back(Part {
                address,
                bytes,
                range: 0..len,
                copied: 0,
                scalar: false,
            });
        }
    }
    fn finish(&mut self, result: Result<u64, Errno>) -> Result<Result<u64, Errno>, PageFault> {
        self.parts.clear();
        self.directory = None;
        self.read_position = None;
        self.resources = Default::default();
        self.finished = Some(result);
        Ok(result)
    }
    fn failed(&mut self, error: Errno) -> Result<Result<u64, Errno>, PageFault> {
        self.finish(self.failed_result(error))
    }
    fn failed_result(&self, error: Errno) -> Result<u64, Errno> {
        let prefix = self.directory.as_ref().map_or_else(
            || if self.partial_read { self.copied } else { 0 },
            |(_, reply, _)| reply.copied(),
        );
        if prefix != 0 {
            Ok(prefix as u64)
        } else {
            Err(error)
        }
    }
    pub(in crate::direct) fn faulted(&mut self) -> Result<u64, Errno> {
        self.waiting = None;
        self.failed(Errno(14))
            .expect("finishing an accepted copy cannot fault")
    }
    pub fn progress(
        &mut self,
        memory: &mut impl CpuMemory,
    ) -> Result<Result<u64, Errno>, PageFault> {
        if let Some(result) = self.finished {
            return Ok(result);
        }
        self.waiting = None;
        if let Parts::ZeroVectors {
            base,
            count,
            import,
        } = &mut self.parts
        {
            let mut pending = None;
            let vector = import.read(
                *base,
                *count,
                iovec::MAX_RW_COUNT,
                |at, bytes| {
                    memory.read(at, bytes).map_err(|error| {
                        if let MemoryError::Pending(fault) = error {
                            pending = Some(fault);
                        }
                        Errno(14)
                    })
                },
                |at, len, take| Self::zero_range(memory, at, len).map(|()| take),
            );
            if let Some(fault) = pending {
                self.waiting = Some(fault.wait.clone());
                return Err(fault);
            }
            let vector = match vector {
                Ok(vector) => vector,
                Err(error) => return self.failed(error),
            };
            self.parts.clear();
            self.outcome = Ok(vector.total as u64);
            for (base, count) in vector.parts {
                self.push_zeroes(base, count);
            }
        }
        if let Parts::Entropy(output) = &mut self.parts {
            let result = output.progress(memory);
            self.copied = output.copied();
            return match result {
                Ok(result) => self.finish(result),
                Err(fault) => {
                    self.waiting = Some(fault.wait.clone());
                    Err(fault)
                }
            };
        }
        while let Parts::Stat {
            address,
            bytes,
            copied,
        } = &mut self.parts
        {
            if *copied == bytes.len() {
                return self.finish(self.outcome);
            }
            let Some(at) = address.checked_add(*copied as u64) else {
                return self.failed(Errno(14));
            };
            let count = (bytes.len() - *copied).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
            match memory.write(at, &bytes[*copied..*copied + count]) {
                Ok(()) => *copied += count,
                Err(MemoryError::Pending(fault)) => {
                    self.waiting = Some(fault.wait.clone());
                    return Err(fault);
                }
                Err(_) => return self.failed(Errno(14)),
            }
        }
        loop {
            if self.parts.is_empty() {
                if let Some((address, reply, layout)) = &self.directory {
                    match reply.next_entry() {
                        Ok(Some(mut bytes)) => {
                            layout.encode(&mut bytes);
                            let Some(at) = address.checked_add(reply.copied() as u64) else {
                                return self.failed(Errno(14));
                            };
                            self.push(at, bytes);
                        }
                        Ok(None) => {
                            let count = reply.copied() as u64;
                            return self.finish(Ok(count));
                        }
                        Err(error) => return self.failed(error),
                    }
                } else {
                    return self.finish(self.outcome);
                }
            }
            let part = self.parts.front_mut().unwrap();
            let Some(at) = part.address.checked_add(part.copied as u64) else {
                if self.continue_errors {
                    self.outcome = Err(Errno(14));
                    self.parts.pop_front();
                    continue;
                }
                return self.failed(Errno(14));
            };
            let count = if part.scalar {
                part.range.len() - part.copied
            } else {
                (part.range.len() - part.copied).min((PAGE_SIZE - at % PAGE_SIZE) as usize)
            };
            let zero = matches!(part.bytes, Bytes::Zero);
            let offset = if zero {
                0
            } else {
                part.range.start + part.copied
            };
            match memory.write(at, &part.bytes.as_slice()[offset..offset + count]) {
                Ok(()) => {
                    part.copied += count;
                    self.copied += count;
                    if let Some(position) = &mut self.read_position {
                        position.record(count);
                        if zero
                            && self.copied / 65536 != (self.copied - count) / 65536
                            && position.interrupted()
                        {
                            return self.finish(Ok(self.copied as u64));
                        }
                    }
                    if part.copied == part.range.len() {
                        self.parts.pop_front();
                        if let Some((_, reply, _)) = &mut self.directory {
                            reply.commit_entry();
                        }
                    }
                }
                Err(MemoryError::Pending(fault)) => {
                    self.waiting = Some(fault.wait.clone());
                    return Err(fault);
                }
                Err(_) => {
                    if !self.continue_errors {
                        return self.failed(Errno(14));
                    }
                    self.outcome = Err(Errno(14));
                    self.parts.pop_front();
                }
            }
        }
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        let Some(wait) = self.waiting.as_ref() else {
            return Vec::new();
        };
        let subscription = wait.subscribe(signal);
        if wait.ready() {
            signal.notify();
        }
        subscription
    }
}
