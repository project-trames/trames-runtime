//! Opt-in TCP Fast Open, RFC 7413. SYN payload remains in the send
//! queue until acknowledged. Only the first SYN can carry early data.
use super::*;
use crate::{iface::FastOpenPath, wire::transport::FastOpen};
use alloc::boxed::Box;

mod listener;
pub use listener::{FastOpenListener, FastOpenResponder};

/// Counts exclude ordinary post-handshake bytes. Sent data may fall back
/// to ordinary delivery. Only the acknowledged prefix leaves the queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FastOpenInfo {
    pub sent: usize,
    pub acknowledged: usize,
    pub received: usize,
}

#[derive(Debug, Default)]
pub(super) struct Open {
    server: Option<FastOpenListener>,
    permit: Option<listener::Permit>,
    path: Option<FastOpenPath>,
    option: Option<FastOpen>,
    info: FastOpenInfo,
}

impl Socket {
    /// Open a connection and queue a prefix of `data` up to the send
    /// budget. Applications must tolerate replay. The first open requests
    /// a cookie. Reusing the interface allows subsequent SYNs to carry data.
    /// A plain SYN-ACK causes normal delivery of any unacknowledged suffix.
    pub fn connect_fast_open(
        &mut self,
        cx: &mut Context,
        remote: impl Into<SocketAddr>,
        local: impl Into<Binding>,
        data: &[u8],
    ) -> Result<usize> {
        self.connect(cx, remote, local)?;
        self.fast_open = Some(Box::default());
        let n = data.len().min(self.tx.budget);
        self.tx.data.extend(&data[..n]);
        self.tx.capacity = self.tx.capacity.max(n);
        Ok(n)
    }
    /// Enable early reception for replay-safe requests. Configure each
    /// slot before its first SYN. A listener can read accepted SYN data
    /// before the final ACK. Normal accept readiness still requires the ACK.
    pub fn set_fast_open_listener(&mut self, listener: Option<FastOpenListener>) -> Result<()> {
        if !matches!(self.state, State::Closed | State::Listen) || self.local.is_some() {
            return Err(Error::Invalid);
        }
        self.fast_open = listener.map(|server| {
            Box::new(Open {
                server: Some(server),
                ..Default::default()
            })
        });
        Ok(())
    }
    pub fn fast_open_info(&self) -> FastOpenInfo {
        self.fast_open
            .as_ref()
            .map_or(FastOpenInfo::default(), |f| f.info)
    }
    fn fast_path(&self) -> FastOpenPath {
        FastOpenPath {
            source: self.local.unwrap().ip(),
            peer: self.peer.unwrap(),
            device: self.device,
            mark: self.mark,
        }
    }
    pub(super) fn fast_receive(&mut self, cx: &Context, t: Tcp<'_>) {
        let Some(cookie) = t.options.fast_open else {
            return;
        };
        let Some(f) = self.fast_open.as_mut() else {
            return;
        };
        let Some(server) = &f.server else { return };
        if server.full() {
            return;
        }
        let local = self.local.unwrap();
        let peer = self.peer.unwrap();
        let hour = cx.now.total_millis() / 3_600_000;
        let current = server.cookie(local, peer, hour);
        if cookie.is_request()
            || (current != cookie && (hour == 0 || server.cookie(local, peer, hour - 1) != cookie))
        {
            f.option = Some(current);
            return;
        }
        let n = t.payload.len();
        if n == 0 || n > usize::from(self.rx.initial_window()) || t.has(URG) {
            return;
        }
        let Some(permit) = server.reserve() else {
            return;
        };
        f.permit = Some(permit);
        f.info.received = n;
        if let Some(respond) = server.responder {
            let limit = self
                .tx
                .budget
                .min(self.tx.window)
                .min(self.tx.peer_mss)
                .min(self.local_mss());
            // The application may only commit initialized bytes within
            // the offer. Unsent bytes follow the handshake as usual.
            let mut reply = alloc::vec![0; limit];
            if let Some(written) =
                respond(local, peer, t.payload, &mut reply).filter(|&w| w <= limit)
            {
                self.rx.early_consumed(n);
                reply.truncate(written);
                if written != 0 {
                    self.tx.data = reply.into();
                }
                self.tx.capacity = self.tx.capacity.max(written);
                return;
            }
        }
        let stamp = if self.rx.timestamps {
            (cx.config.receive_clock)()
        } else {
            0
        };
        self.rx.early_data(t.payload, stamp);
    }
    pub(super) fn fast_syn(&mut self, cx: &mut Context, options: &mut Options) -> usize {
        if self.fast_open.is_none() {
            return 0;
        }
        let active = self.state == State::SynSent;
        if self.syn_count != 0 {
            if active && self.syn_count == 1 {
                self.fast_negative(cx);
            }
            return 0;
        }
        let local_mss = self.local_mss();
        let (option, limit, path) = if active {
            let path = self.fast_path();
            let Some((cookie, limit)) = cx.fast_offer(path) else {
                return 0;
            };
            (Some(cookie), limit, Some(path))
        } else {
            let f = self.fast_open.as_ref().unwrap();
            (f.option, self.tx.peer_mss, None)
        };
        options.fast_open = option;
        if options.size() > local_mss {
            options.fast_open = None;
            return 0;
        }
        let window = if active { usize::MAX } else { self.tx.window };
        let count = self
            .tx
            .data
            .len()
            .min(window)
            .min(local_mss.min(limit).saturating_sub(options.size()));
        let f = self.fast_open.as_mut().unwrap();
        f.path = path;
        f.option = option;
        f.info.sent = count;
        count
    }
    pub(super) fn fast_negative(&mut self, cx: &mut Context) {
        if let Some(path) = self.fast_open.as_mut().and_then(|f| f.path.take()) {
            cx.fast_learn(path, None, true);
        }
    }
    pub(super) fn handshake_ack(&self, ack: u32) -> bool {
        ack.wrapping_sub(self.tx.una) as usize <= self.fast_open_info().sent
    }
    pub(super) fn fast_complete(&mut self, cx: &mut Context, t: Tcp<'_>) {
        let Some(f) = self.fast_open.as_mut() else {
            return;
        };
        let acked = t.ack.wrapping_sub(self.tx.una) as usize;
        if self.state == State::SynSent {
            if let Some(path) = f.path.take() {
                let value = t.options.fast_open.filter(|v| !v.is_request());
                let rejected = acked < f.info.sent;
                if value.is_some() || rejected || f.option == Some(FastOpen::REQUEST) {
                    cx.fast_learn(
                        path,
                        value.map(|cookie| (cookie, self.tx.peer_mss)),
                        rejected,
                    );
                }
            }
            f.info.received = t.payload.len().min(self.rx.credit);
        }
        f.option = None;
        f.permit = None;
        f.server = None;
        f.info.acknowledged = acked;
        self.tx.data.drain(..acked);
        self.tx.una = t.ack;
        if f.info == FastOpenInfo::default() {
            self.fast_open = None;
        }
    }
    pub(super) fn fast_reset(&mut self) {
        if let Some(f) = self.fast_open.as_mut() {
            if f.info.received != 0 {
                self.rx.reset_early();
                self.tx.data = VecDeque::new();
            }
            f.permit = None;
            f.info = FastOpenInfo::default();
            f.option = None;
        }
    }
}
