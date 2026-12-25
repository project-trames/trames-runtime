// SPDX-License-Identifier: GPL-3.0-or-later
//! Message IPC imports arguments once, parks on the original queue, and copies
//! results on its source executor. No CPU slot or namespace directory is held.
use super::*;
use file::FileCopyout;
use trames_vfs::sysv_message::{Reply, Request, MSGMAX};
use trames_vfs::{posix_mq::QueueFd, DescriptorFactory};
#[cfg(test)]
#[path = "message_tests.rs"]
mod tests;

#[derive(Clone)]
enum Accepted {
    Posix(Arc<super::posix_queue::Request>),
    Message(Arc<Request>),
    Semaphore(Arc<trames_vfs::sysv_semaphore::Request>, Option<Instant>),
}
#[derive(Clone)]
pub struct RetainedMessage {
    request: Accepted,
    number: u32,
    args: [u64; 6],
}
impl RetainedMessage {
    // The queue operation ends here. A blocked output owns the reply, never
    // a request to dequeue again, even if another process removes the queue.
    fn attempt(&self) -> Result<FileCopyout, Errno> {
        let reply = match &self.request {
            Accepted::Posix(request) => return request.attempt(self.args),
            Accepted::Message(request) => request.attempt()?,
            Accepted::Semaphore(request, _) => {
                return request.attempt().map(|()| FileCopyout::count(0))
            }
        };
        match reply {
            Reply::Sent => Ok(FileCopyout::count(0)),
            Reply::Received { kind, data } => {
                let mut out = FileCopyout::count(data.len() as u64);
                out.append_scalar(self.args[1], kind.to_le_bytes().to_vec());
                out.append(self.args[1].checked_add(8).ok_or(Errno(14))?, data);
                Ok(out)
            }
        }
    }
    fn waits(&self, error: Errno) -> bool {
        if let Accepted::Posix(request) = &self.request {
            return error.0 == 11 && !request.nonblocking();
        }
        if let Accepted::Semaphore(request, deadline) = &self.request {
            return error.0 == 11
                && request.waiting()
                && !deadline.is_some_and(|d| Instant::now() >= d);
        }
        if self.number == 189 {
            error.0 == 11 && self.args[3] & 0x800 == 0
        } else {
            error.0 == 42 && self.args[4] & 0x800 == 0
        }
    }
}
fn control(
    factory: &trames_vfs::DescriptorFactory,
    number: u32,
    a: [u64; 6],
    memory: &impl CpuMemory,
) -> Result<FileCopyout, Errno> {
    if number == 186 {
        return factory
            .message_get(a[0] as i32, a[1] as u32)
            .map(|id| FileCopyout::count(id.into()));
    }
    let input = if a[1] as u32 & !0x100 == 1 {
        Some(memory.read_array::<120>(a[2]).map_err(|_| Errno(14))?)
    } else {
        None
    };
    let (value, bytes) = factory.message_control(a[0] as u32, a[1] as u32, input.as_ref())?;
    let mut out = FileCopyout::count(value);
    out.append(a[2], bytes);
    Ok(out)
}
fn import(
    factory: &DescriptorFactory,
    queue: &mut Option<QueueFd>,
    number: u32,
    args: [u64; 6],
    memory: &impl CpuMemory,
    pid: u32,
) -> Result<RetainedMessage, Errno> {
    if matches!(number, 182 | 183) {
        return Ok(RetainedMessage {
            request: Accepted::Posix(Arc::new(super::posix_queue::Request::import(
                queue, number, args, memory,
            )?)),
            number,
            args,
        });
    }
    let process = factory.local_sender_credentials()[0];
    let pid = if process == 0 { pid } else { process };
    if number >= 192 {
        let (request, deadline) = super::semaphore::import(factory, number, args, memory, pid)?;
        return Ok(RetainedMessage {
            request: Accepted::Semaphore(Arc::new(request), deadline),
            number,
            args,
        });
    }
    let request = if number == 189 {
        if args[2] > MSGMAX as u64 {
            return Err(Errno(22));
        }
        let kind = i64::from_le_bytes(memory.read_array(args[1]).map_err(|_| Errno(14))?);
        let mut bytes = vec![0; args[2] as usize];
        memory
            .read(args[1].checked_add(8).ok_or(Errno(14))?, &mut bytes)
            .map_err(|_| Errno(14))?;
        factory.message_send(args[0] as u32, kind, bytes, pid)?
    } else {
        factory.message_receive(
            args[0] as u32,
            args[3] as i64,
            usize::try_from(args[2]).map_err(|_| Errno(22))?,
            args[4] as u32,
            pid,
        )?
    };
    Ok(RetainedMessage {
        request: Accepted::Message(Arc::new(request)),
        number,
        args,
    })
}
pub(super) struct Input {
    factory: DescriptorFactory,
    queue: Option<QueueFd>,
    bytes: file_input::Bytes,
}
fn queue(
    factory: &DescriptorFactory,
    number: u32,
    args: [u64; 6],
) -> Result<Option<QueueFd>, Errno> {
    matches!(number, 182 | 183 | 185)
        .then(|| factory.mq_descriptor(args[0] as u32))
        .transpose()
}
fn prepare(
    factory: &DescriptorFactory,
    queue: &mut Option<QueueFd>,
    number: u32,
    args: [u64; 6],
    memory: &impl CpuMemory,
    pid: u32,
) -> Result<Operation, Errno> {
    let out = match number {
        190 | 191 => {
            let group = factory.local_sender_credentials()[0];
            super::semaphore::control(
                factory,
                number,
                args,
                memory,
                if group == 0 { pid } else { group },
            )?
        }
        185 => super::posix_queue::attributes(queue.as_ref().unwrap(), args, memory)?,
        186 | 187 => control(factory, number, args, memory)?,
        _ => return import(factory, queue, number, args, memory, pid).map(Operation::Request),
    };
    Ok(Operation::Reply(out))
}
#[expect(
    clippy::large_enum_variant,
    reason = "Consume the inline reply immediately without allocating a message receipt."
)]
enum Operation {
    Reply(FileCopyout),
    Request(RetainedMessage),
}
pub(crate) fn call(
    factory: &DescriptorFactory,
    number: u32,
    args: [u64; 6],
    memory: &mut impl CpuMemory,
    pid: u32,
) -> Result<u64, Errno> {
    let mut queue = queue(factory, number, args)?;
    let mut out = match prepare(factory, &mut queue, number, args, memory, pid)? {
        Operation::Request(request) => request.attempt()?,
        Operation::Reply(out) => out,
    };
    out.progress(memory).map_err(|_| Errno(14))?
}
impl DirectSyscalls {
    pub(super) fn start_message(
        &self,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> Option<IoAttempt> {
        let factory = self.resources.as_ref()?;
        let queue = match queue(factory, number, args) {
            Ok(q) => q,
            Err(error) => return Some(self.complete(number, args, Err(error))),
        };
        let input = Input {
            factory: factory.clone(),
            queue,
            bytes: Default::default(),
        };
        Some(self.import_message(input, number, args, memory, pid, target))
    }
    pub(super) fn import_message(
        &self,
        mut input: Input,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let operation = if memory.async_faults_possible() {
            let reader = file_input::Reader::new(memory, &input.bytes);
            let result = prepare(&input.factory, &mut input.queue, number, args, &reader, pid);
            if let Some(fault) = reader.fault() {
                return self.park_input(
                    file_input::Accepted::Message(Box::new(input)),
                    fault,
                    number,
                    args,
                    pid,
                    target,
                );
            }
            result
        } else {
            prepare(&input.factory, &mut input.queue, number, args, memory, pid)
        };
        match operation {
            Ok(Operation::Request(message)) => {
                self.start_retained_message(message, memory, pid, target)
            }
            Ok(Operation::Reply(out)) => {
                self.finish_message(out, number, args, memory, pid, target)
            }
            Err(error) => self.complete(number, args, Err(error)),
        }
    }
    fn finish_message(
        &self,
        out: FileCopyout,
        number: u32,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        self.completed.set(self.completed.get() + 1);
        self.deliver_copyout(out, number, args, memory, pid, target)
    }
    pub fn start_retained_message(
        &self,
        message: RetainedMessage,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        match message.attempt() {
            Err(error) if message.waits(error) => {}
            Err(error) => return self.complete(message.number, message.args, Err(error)),
            Ok(out) => {
                return self.finish_message(out, message.number, message.args, memory, pid, target)
            }
        }
        let signal = IoSignal::new(pid, target.clone());
        let (subscription, deadline) = match &message.request {
            Accepted::Posix(r) => (r.file.queue.subscribe(&signal), r.deadline),
            Accepted::Message(r) => (r.subscribe(&signal), None),
            Accepted::Semaphore(r, deadline) => (r.subscribe(&signal), *deadline),
        };
        let subscriptions = vec![subscription];
        // Subscribe before the deciding retry. Queue removal, data arrival and
        // capacity release cannot be lost between EAGAIN and parking.
        match message.attempt() {
            Err(error) if message.waits(error) => {}
            Err(error) => return self.complete(message.number, message.args, Err(error)),
            Ok(out) => {
                return self.finish_message(out, message.number, message.args, memory, pid, target)
            }
        }
        self.park(Parked::new(
            IoCall::new(
                message.number,
                message.args,
                deadline,
                IoRequest::Message(message),
            ),
            signal,
            subscriptions,
        ))
    }
}
