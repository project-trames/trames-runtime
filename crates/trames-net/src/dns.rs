// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident requests shared by the gateway and direct DNS endpoints. The
//! endpoint owns cancellation. Only a typed question crosses the I/O boundary.
use alloc::sync::Arc;
pub use trames_kernel_net::dns::*;
use trames_shared::prelude::*;
use trames_shared::{
    queue::{Prepared, Registration, Requests},
    state::Slot,
    Readiness,
};
use trames_tcpip_core::wire::dns as wire;
#[cfg(not(target_os = "none"))]
mod host;

type Completion = Box<dyn FnOnce(u64, Response) + Send>;
struct Work {
    id: u64,
    question: Question,
    complete: Slot<Option<Completion>>,
    registration: trames_shared::Published<Registration<Work>>,
}
/// A consumed job has one completion. An abandoned I/O request fails the
/// original query, unless its endpoint has already withdrawn the ticket.
#[must_use]
pub struct Lookup(Arc<Work>);
impl Lookup {
    pub fn question(&self) -> &Question {
        &self.0.question
    }
    pub fn complete(self, response: Response) {
        let response = match response {
            Response::Wire(ref packet) if !self.matches_reply(packet) => {
                Response::Addresses(Vec::new(), 2)
            }
            other => other,
        };
        if let Some(send) = self.0.complete.replace(None) {
            send(self.0.id, response);
        }
    }
    // A reused transaction ID does not identify the question. Apply the
    // same check to Hosted and Guest completions. A TC reply may end in
    // the middle of an answer, so only inspect its header and question.
    fn matches_reply(&self, packet: &[u8]) -> bool {
        let request = &self.question().packet;
        wire::Question::single(request).is_ok_and(|(q, _)| {
            q.matches_reply(u16::from_be_bytes([request[0], request[1]]), packet)
        })
    }
}
impl Drop for Lookup {
    fn drop(&mut self) {
        if let Some(send) = self.0.complete.replace(None) {
            send(self.0.id, Response::Addresses(Vec::new(), 2));
        }
    }
}
pub(crate) struct Ticket {
    work: Arc<Work>,
}
impl Ticket {
    pub fn id(&self) -> u64 {
        self.work.id
    }
    pub fn packet(&self) -> &[u8] {
        &self.work.question.packet
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        drop(self.work.complete.replace(None));
    }
}
#[derive(Default)]
pub struct Queue {
    jobs: Requests<Work>,
    ready: Arc<Readiness>,
}
impl Queue {
    pub fn readiness(&self) -> Arc<Readiness> {
        self.ready.clone()
    }
    pub fn pop(&self) -> Option<Lookup> {
        self.jobs.pop().map(Lookup)
    }
}

/// An executor can drain this queue into its existing device transport.
/// There is no blocking call or dedicated worker in the Guest.
#[cfg(any(target_os = "none", test))]
pub fn guest_queue() -> &'static Arc<Queue> {
    static QUEUE: trames_shared::Published<Arc<Queue>> = trames_shared::Published::new();
    QUEUE.get_or_publish(Arc::default)
}

pub(crate) struct Resolver {
    queue: Arc<Queue>,
    next: core::sync::atomic::AtomicU64,
    #[cfg(not(target_os = "none"))]
    pool: Option<std::sync::OnceLock<host::Pool>>,
}

pub(crate) type Kick = Box<dyn FnOnce() + Send>;
type Submission = Result<Option<Kick>, ()>;
impl Resolver {
    pub fn new() -> Self {
        #[cfg(target_os = "none")]
        return Self::resident(guest_queue().clone());
        #[cfg(not(target_os = "none"))]
        Self {
            queue: Arc::default(),
            next: core::sync::atomic::AtomicU64::new(1),
            pool: Some(std::sync::OnceLock::new()),
        }
    }
    #[cfg(any(target_os = "none", test))]
    pub fn resident(queue: Arc<Queue>) -> Self {
        Self {
            queue,
            next: core::sync::atomic::AtomicU64::new(1),
            #[cfg(not(target_os = "none"))]
            pool: None,
        }
    }
    /// Prepare ownership before publishing work. The endpoint can link its
    /// receipt first, so even a worker already draining the queue sees it.
    pub fn prepare(
        &self,
        question: Question,
    ) -> Option<(Ticket, impl FnOnce(Completion) -> Submission + '_)> {
        use core::sync::atomic::Ordering::Relaxed;
        let id = self
            .next
            .try_update(Relaxed, Relaxed, |id| id.checked_add(1))
            .ok()?;
        let work = Arc::new(Work {
            id,
            question,
            complete: Slot::default(),
            registration: Default::default(),
        });
        Some((Ticket { work: work.clone() }, move |complete| {
            self.submit(work, complete)
        }))
    }
    fn submit(&self, work: Arc<Work>, complete: Completion) -> Submission {
        drop(work.complete.replace(Some(complete)));
        let registration = self
            .queue
            .jobs
            .submit_if(&mut Prepared::new(&work), || true)
            .ok_or(())?;
        work.registration.set(registration).map_err(|_| ())?;
        #[cfg(not(target_os = "none"))]
        if let Some(pool) = &self.pool {
            return pool
                .get_or_init(|| host::Pool::new(self.queue.clone()))
                .wake()
                .then_some(None)
                .ok_or(());
        }
        let ready = self.queue.readiness();
        Ok(Some(Box::new(move || ready.notify_atomic())))
    }
    pub fn query_notify(
        &self,
        question: Question,
        complete: Completion,
    ) -> Option<(Ticket, Option<Kick>)> {
        let (ticket, submit) = self.prepare(question)?;
        let kick = submit(complete).ok()?;
        Some((ticket, kick))
    }
}

/// Completions remain owned by the submitting gateway until delivery,
/// cancellation or expiry. No result channel can block a resolver worker.
#[derive(Default)]
pub(crate) struct Results {
    finished: Requests<Answer>,
    pub ready: Arc<crate::LinkSignal>,
}
#[derive(Default)]
pub(crate) struct Answer {
    value: Slot<Option<(u64, Response)>>,
    registration: Slot<Option<Registration<Answer>>>,
}
impl Results {
    pub fn prepare(self: &Arc<Self>) -> (Arc<Answer>, Completion) {
        let answer = Arc::<Answer>::default();
        let target = Arc::downgrade(&answer);
        let results = self.clone();
        (
            answer,
            Box::new(move |id, response| {
                let Some(answer) = target.upgrade() else {
                    return;
                };
                answer.value.replace(Some((id, response)));
                let registration = results
                    .finished
                    .submit_if(&mut Prepared::new(&answer), || true);
                answer.registration.replace(registration);
                results.ready.wake();
            }),
        )
    }
    pub fn pop(&self) -> Option<(u64, Response)> {
        self.finished.pop()?.value.replace(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn query(kind: u16, class: u16) -> Vec<u8> {
        let mut q = vec![
            0x12, 0x34, 1, 0x20, 0, 1, 0, 0, 0, 0, 0, 0, 9, b'l', b'o', b'c', b'a', b'l', b'h',
            b'o', b's', b't', 0,
        ];
        q.extend_from_slice(&kind.to_be_bytes());
        q.extend_from_slice(&class.to_be_bytes());
        q
    }
    #[test]
    fn resident_wire_completion_matches_the_question_and_preserves_truncation() {
        let queue = Arc::<Queue>::default();
        let resolver = Resolver::resident(queue.clone());
        let results = Arc::<Results>::default();
        let request = query(wire::rr::TXT, wire::IN);
        let complete = |packet: Vec<u8>| {
            let (_answer, callback) = results.prepare();
            let (ticket, kick) = resolver
                .query_notify(parse(&request, false).unwrap(), callback)
                .unwrap();
            if let Some(kick) = kick {
                kick()
            }
            queue.pop().unwrap().complete(Response::Wire(packet));
            let (id, response) = results.pop().unwrap();
            assert_eq!(id, ticket.id());
            response.answer(&request, 512)
        };
        let mut reply = request.clone();
        reply[2] |= 0x82;
        reply[7] = 1;
        reply[13] = b'L';
        reply.extend_from_slice(&[0xc0, 12, 0]);
        assert_eq!(complete(reply.clone()), reply);
        for index in [0, 2, 5, 14, request.len() - 3, request.len() - 1] {
            let mut other = reply.clone();
            other[index] ^= if index == 2 { 8 } else { 1 };
            let failure = complete(other);
            assert_eq!(failure[3] & 15, 2);
            assert_eq!(&failure[12..], &request[12..]);
        }
        assert_eq!(complete(reply[..14].to_vec())[3] & 15, 2);
        assert_eq!(complete(vec![0; 2])[3] & 15, 2);
    }
    #[test]
    fn native_udp_and_tcp_return_local_nodata_with_matchable_replies() {
        for stream in [false, true] {
            let network = crate::Network::new(crate::NetworkMode::Outbound);
            let socket = network.socket(2, if stream { 1 } else { 2 }, 0).unwrap();
            socket.connect(crate::direct_dns::ROUTABLE_ADDRESS).unwrap();
            let q = query(65, 1);
            let mut request = Vec::new();
            if stream {
                request.extend_from_slice(&(q.len() as u16).to_be_bytes());
            }
            request.extend_from_slice(&q);
            socket.send(&request, 0, None).unwrap();
            let r = socket.recv(512, 0).unwrap().data;
            let packet = if stream {
                assert_eq!(u16::from_be_bytes([r[0], r[1]]) as usize, r.len() - 2);
                &r[2..]
            } else {
                &r[..]
            };
            assert_eq!(packet.len(), q.len());
            assert_eq!(&packet[12..], &q[12..]);
            assert_eq!(&packet[4..6], &[0, 1]);
            assert_eq!(packet[3] & 15, 0);
            assert_eq!(&packet[6..12], &[0; 6]);
        }
    }
}
