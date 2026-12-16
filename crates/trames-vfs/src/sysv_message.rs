// SPDX-License-Identifier: GPL-3.0-or-later
//! System V message queues owned by the original IPC namespace. The directory
//! protects identity publication only. Transfers and waits use the original queue.
use super::sysv_ipc::Directory;
use super::*;
use crate::sysv_ipc::{now, Permissions};
use trames_shared::{intervals::Index, state::Catalog};
#[cfg(test)]
#[path = "sysv_message_tests.rs"]
mod tests;

pub const MSGMAX: usize = 8192;
pub const MSGMNB: usize = 16384;
pub const MSGMNI: usize = 32000;
#[derive(Default)]
pub(super) struct Messages(Catalog<Directory<Queue>>);
struct Queue {
    id: u32,
    key: i32,
    owner: UserNamespace,
    state: Catalog<State>,
    ready: Arc<Readiness>,
}
#[derive(Clone, Default)]
struct State {
    permissions: Permissions,
    limit: usize,
    bytes: usize,
    messages: Index<Message>,
    next: u64,
    sent: u64,
    received: u64,
    changed: u64,
    sender: u32,
    receiver: u32,
    sender_reference: Option<PidReference>,
    receiver_reference: Option<PidReference>,
    dead: bool,
}
#[derive(Clone)]
struct Message {
    kind: i64,
    data: Arc<Vec<u8>>,
}
/// Accepted operation retains its original queue even if the ID is removed.
/// No directory lookup, guest pointer import or message copy is replayed.
pub struct Request {
    queue: Arc<Queue>,
    credentials: Credentials,
    pid: u32,
    reference: Option<PidReference>,
    operation: Operation,
}
enum Operation {
    Send(Message),
    Receive {
        kind: i64,
        length: usize,
        flags: u32,
    },
}
pub enum Reply {
    Sent,
    Received { kind: i64, data: Vec<u8> },
}
impl State {
    fn select(&self, kind: i64, flags: u32) -> Result<(u64, &Message)> {
        let selected = if flags & 0x4000 != 0 {
            usize::try_from(kind)
                .ok()
                .and_then(|n| self.messages.iter().nth(n))
        } else if kind < 0 {
            self.messages
                .iter()
                .filter(|(_, m)| m.kind <= kind.saturating_neg())
                .min_by_key(|(_, m)| m.kind)
        } else if kind == 0 {
            self.messages.first_key_value()
        } else {
            self.messages
                .iter()
                .find(|(_, m)| (m.kind == kind) != (flags & 0x2000 != 0))
        };
        selected.map(|(&id, m)| (id, m)).ok_or(Errno(42))
    }
}
impl Request {
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.queue.ready.subscribe(signal)
    }
    pub fn attempt(&self) -> Result<Reply> {
        let selected = self.queue.state.edit(|state| {
            if state.dead {
                return Err(Errno(43));
            }
            let result = match &self.operation {
                Operation::Send(message) => {
                    if !state
                        .permissions
                        .allowed(&self.credentials, 2, &self.queue.owner)
                    {
                        return Err(Errno(13));
                    }
                    if state.bytes > state.limit
                        || message.data.len() > state.limit - state.bytes
                        || state.messages.len() >= state.limit
                    {
                        return Err(Errno(11));
                    }
                    state.bytes += message.data.len();
                    if state.messages.is_empty() {
                        state.next = 0;
                    }
                    state.messages.insert(state.next, message.clone());
                    state.next += 1;
                    state.sent = now();
                    state.sender = self.pid;
                    state.sender_reference = self.reference.clone();
                    None
                }
                Operation::Receive {
                    kind,
                    length,
                    flags,
                } => {
                    if !state
                        .permissions
                        .allowed(&self.credentials, 4, &self.queue.owner)
                    {
                        return Err(Errno(13));
                    }
                    let (index, message) = state.select(*kind, *flags)?;
                    if message.data.len() > *length {
                        if flags & 0x1000 == 0 {
                            return Err(Errno(7));
                        }
                        if flags & 0x4000 != 0 {
                            return Err(Errno(22));
                        }
                    }
                    let message = if flags & 0x4000 != 0 {
                        message.clone()
                    } else {
                        let message = state.messages.remove(&index).unwrap();
                        state.bytes -= message.data.len();
                        state.received = now();
                        state.receiver = self.pid;
                        state.receiver_reference = self.reference.clone();
                        message
                    };
                    Some((message, *length))
                }
            };
            Ok(result)
        })?;
        if !matches!(self.operation, Operation::Receive { flags, .. } if flags & 0x4000 != 0) {
            self.queue.ready.notify_locked();
        }
        Ok(match selected {
            None => Reply::Sent,
            Some((message, length)) => {
                let mut data = Arc::unwrap_or_clone(message.data);
                data.truncate(length);
                Reply::Received {
                    kind: message.kind,
                    data,
                }
            }
        })
    }
}
impl DescriptorFactory {
    pub fn message_get(&self, key: i32, flags: u32) -> Result<u32> {
        self.ipc_namespace.messages.0.edit(|directory| {
            if let Some((id, queue)) = directory.find(key, flags)? {
                let bits = ((flags >> 6) | (flags >> 3) | flags) & 7;
                if !queue.state.inspect(|state| {
                    state
                        .permissions
                        .allowed(&self.credentials, bits, &queue.owner)
                }) {
                    return Err(Errno(13));
                }
                return Ok(id);
            }
            directory.create(key, MSGMNI, |id| Queue {
                id,
                key,
                owner: self.ipc_namespace.user_namespace.clone(),
                ready: Arc::default(),
                state: Catalog::new(State {
                    permissions: Permissions::new(&self.credentials, flags),
                    limit: MSGMNB,
                    changed: now(),
                    ..Default::default()
                }),
            })
        })
    }
    fn message_queue(&self, id: u32) -> Result<Arc<Queue>> {
        self.ipc_namespace
            .messages
            .0
            .inspect(|d| d.lookup(id, false).cloned())
    }
    pub fn message_send(&self, id: u32, kind: i64, data: Vec<u8>, pid: u32) -> Result<Request> {
        if data.len() > MSGMAX || kind <= 0 {
            return Err(Errno(22));
        }
        Ok(Request {
            queue: self.message_queue(id)?,
            credentials: self.credentials.clone(),
            pid,
            reference: self.pid_namespace.retain(pid),
            operation: Operation::Send(Message {
                kind,
                data: Arc::new(data),
            }),
        })
    }
    pub fn message_receive(
        &self,
        id: u32,
        kind: i64,
        length: usize,
        flags: u32,
        pid: u32,
    ) -> Result<Request> {
        if length > isize::MAX as usize
            || flags & 0x4000 != 0 && (flags & 0x800 == 0 || flags & 0x2000 != 0)
        {
            return Err(Errno(22));
        }
        Ok(Request {
            queue: self.message_queue(id)?,
            credentials: self.credentials.clone(),
            pid,
            reference: self.pid_namespace.retain(pid),
            operation: Operation::Receive {
                kind,
                length,
                flags,
            },
        })
    }
    /// ABI bytes are imported/exported by Linux; this capability contains no
    /// guest memory or task table. IPC_SET commits all metadata together.
    pub fn message_control(
        &self,
        id: u32,
        command: u32,
        input: Option<&[u8; 120]>,
    ) -> Result<(u64, Vec<u8>)> {
        let command = command & !0x100;
        if matches!(command, 3 | 12) {
            return self.ipc_namespace.messages.0.with_snapshot(|directory| {
                let mut fields = [
                    512000i32,
                    16384,
                    MSGMAX as i32,
                    MSGMNB as i32,
                    MSGMNI as i32,
                    16,
                    16384,
                    65535,
                ];
                if command == 12 {
                    fields[0] = directory.len() as i32;
                    fields[1] = 0;
                    fields[6] = 0;
                    for queue in directory.entries() {
                        let (count, bytes) = queue.state.inspect(|s| (s.messages.len(), s.bytes));
                        fields[1] = fields[1].wrapping_add(count as i32);
                        fields[6] = fields[6].wrapping_add(bytes as i32);
                    }
                }
                Ok((
                    directory.last(),
                    fields.into_iter().flat_map(i32::to_le_bytes).collect(),
                ))
            });
        }
        let directory = &self.ipc_namespace.messages.0;
        let queue = directory.inspect(|d| d.lookup(id, matches!(command, 11 | 13)).cloned())?;
        let c = &self.credentials;
        if command == 0 {
            let discarded = directory.edit_pair(
                &queue.state,
                |d, state| {
                    if state.dead {
                        return Err(Errno(43));
                    }
                    if !state.permissions.controls(c, &queue.owner) {
                        return Err(Errno(1));
                    }
                    d.remove(queue.key, queue.id);
                    state.dead = true;
                    state.bytes = 0;
                    Ok(core::mem::take(&mut state.messages))
                },
                |_| {},
            )?;
            queue.ready.notify_locked();
            drop(discarded);
            return Ok((0, Vec::new()));
        }
        if command == 1 {
            queue.state.edit(|state| {
                if state.dead {
                    return Err(Errno(43));
                }
                if !state.permissions.controls(c, &queue.owner) {
                    return Err(Errno(1));
                }
                let bytes = input.ok_or(Errno(14))?;
                let word = |i| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
                let limit = u64::from_le_bytes(bytes[88..96].try_into().unwrap());
                if limit > MSGMNB as u64 && !c.has_ns_cap(&queue.owner, capabilities::SYS_RESOURCE)
                {
                    return Err(Errno(1));
                }
                let uid = c.mapped_id(false, word(4))?;
                let gid = c.mapped_id(true, word(8))?;
                state.permissions.uid = uid;
                state.permissions.gid = gid;
                state.permissions.mode = word(20) & 0o777;
                state.limit = usize::try_from(limit).map_err(|_| Errno(22))?;
                state.changed = now();
                Ok(())
            })?;
            queue.ready.notify_locked();
            return Ok((0, Vec::new()));
        }
        queue.state.with_snapshot(|state| {
            if state.dead {
                return Err(Errno(43));
            }
            match command {
                2 | 11 | 13 => {
                    if command != 13 && !state.permissions.allowed(c, 4, &queue.owner) {
                        return Err(Errno(13));
                    }
                    let mut bytes = vec![0; 120];
                    for (i, value) in [
                        (0, queue.key as u32),
                        (4, c.local_id(false, state.permissions.uid)),
                        (8, c.local_id(true, state.permissions.gid)),
                        (12, c.local_id(false, state.permissions.cuid)),
                        (16, c.local_id(true, state.permissions.cgid)),
                        (20, state.permissions.mode),
                        (24, queue.id >> 15),
                        (96, self.pid_namespace.local(state.sender)),
                        (100, self.pid_namespace.local(state.receiver)),
                    ] {
                        bytes[i..i + 4].copy_from_slice(&value.to_le_bytes());
                    }
                    for (i, value) in [
                        (48, state.sent),
                        (56, state.received),
                        (64, state.changed),
                        (72, state.bytes as u64),
                        (80, state.messages.len() as u64),
                        (88, state.limit as u64),
                    ] {
                        bytes[i..i + 8].copy_from_slice(&value.to_le_bytes());
                    }
                    Ok((if command == 2 { 0 } else { queue.id as u64 }, bytes))
                }
                _ => Err(Errno(22)),
            }
        })
    }
}
