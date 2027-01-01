//! Reliable streams with caller-owned scheduling and lazy receive/send queues.
mod bbr;
mod congestion;
mod control;
mod ecn;
mod fast_open;
pub use fast_open::{FastOpenInfo, FastOpenListener, FastOpenResponder};
mod hystart;
mod input;
mod io;
mod mtu;
mod output;
mod pacing;
mod receive;
mod recovery;
mod sack;
mod timers;
use super::{Binding, ReceiveFilter, Shared};
use crate::{
    device::PacketMeta,
    iface::{Context, SocketHandle},
    time::{Duration, Instant},
    wire::{
        Error, Result, ip,
        transport::{ACK, FIN, Options, PSH, RST, SYN, Tcp, URG},
    },
};
use alloc::{collections::VecDeque, vec::Vec};
pub use bbr::{BbrInfo, BbrPhase};
pub use congestion::CongestionControl;
use congestion::{CongestionEvent, Path};
use core::net::{IpAddr, SocketAddr};
pub use ecn::EcnMode;
pub use mtu::MtuDiscovery;
pub use pacing::PacingMode;
use receive::Receive;
pub use sack::RackOptions;
pub use timers::KeepAlive;

fn same_filter(
    a: &Option<Shared<dyn ReceiveFilter>>,
    b: &Option<Shared<dyn ReceiveFilter>>,
) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Shared::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn sample_us(now: Instant, sent: Instant) -> u64 {
    now.total_micros()
        .saturating_sub(sent.total_micros())
        .clamp(1, 120_000_000)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum State {
    #[default]
    Closed,
    Listen,
    SynSent,
    SynReceived,
    Established,
    CloseWait,
    FinWait1,
    FinWait2,
    LastAck,
    Closing,
    TimeWait,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    HostUnreachable,
    NetworkUnreachable,
    PermissionDenied,
    ProtocolUnreachable,
    ParameterProblem,
    Refused,
    Reset,
    PeerAlreadyClosed,
    TimedOut,
}

/// A read-only snapshot of TCP estimates and queue state. Reading it neither
/// updates the estimators nor schedules work. Byte counts exclude headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TransportMetrics {
    /// Current retransmission timeout, including backoff.
    pub rto: Duration,
    /// Smoothed round-trip time, absent until a sample is available.
    pub smoothed_rtt: Option<Duration>,
    /// Mean deviation used to compute the timeout, zero before sampling.
    pub rtt_variance: Duration,
    /// Current maximum TCP payload per ordinary segment, in bytes.
    pub send_mss: usize,
    /// Controller window before peer window and pacing constraints.
    pub congestion_window_bytes: usize,
    /// Remaining credit in the last advertised receive window.
    pub receive_credit_bytes: usize,
    /// Payload awaiting cumulative acknowledgement, including SACKed
    /// bytes and Fast Open data awaiting the handshake ACK.
    pub unacked_bytes: usize,
    /// Payload queued outside the current flight. Includes any Fast Open
    /// data returned to the ordinary send queue after the handshake.
    pub unsent_bytes: usize,
}

#[derive(Debug, Default)]
struct Transmit {
    data: VecDeque<u8>,
    budget: usize,
    autotune: Option<usize>,
    capacity: usize,
    /// First byte in the send queue. SYN is accounted for separately.
    una: u32,
    flight: usize,
    fin: bool,
    urgent: Option<u32>,
    window: usize,
    scale: u8,
    peer_mss: usize,
    last_window: Option<(u32, u32)>,
    dup: u8,
    recovery: Option<u32>,
    /// After an RTO, bound repairs even for a controller without a cwnd.
    restart_window: usize,
    scoreboard: sack::Scoreboard,
    prr: Option<recovery::Prr>,
    tail: recovery::TailProbe,
    resend: bool,
    resegment: bool,
    rto: Option<Instant>,
    blocked: Option<Instant>,
    stall: Option<Instant>,
    cork_until: Option<Instant>,
    push: Option<u32>,
}
impl Transmit {
    fn set_budget(&mut self, n: usize) {
        if n < self.budget {
            self.data.shrink_to(n);
        }
        self.budget = n;
    }
    fn next(&self) -> u32 {
        self.una
            .wrapping_add(self.flight as u32)
            .wrapping_add(u32::from(self.fin))
    }
    fn pending(&self) -> usize {
        self.data.len() - self.flight
    }
    fn outstanding(&self) -> bool {
        self.flight > 0 || self.fin
    }
}

#[derive(Debug)]
pub struct Socket {
    state: State,
    failure: Option<Failure>,
    local: Option<SocketAddr>,
    peer: Option<SocketAddr>,
    binding: Binding,
    pub(crate) rank: u64,
    pub(crate) device: u32,
    pub(crate) specific: bool,
    pub(crate) queued: bool,
    backlog: usize,
    complete: bool,
    defer: u32,
    accept_at: Option<Instant>,
    observer: Option<SocketHandle>,
    low_water: usize,
    filter: Option<Shared<dyn ReceiveFilter>>,
    mark: u32,
    hops: u8,
    class: [u8; 2],
    df: bool,
    ack_delay: Option<Duration>,
    ack_due: Option<Instant>,
    immediate: bool,
    quick: bool,
    nagle: bool,
    cork: bool,
    no_reader: bool,
    reset: bool,
    // Moves with the connection, even when an established socket is loaned.
    challenges: crate::iface::Bucket<2, 500_000>,
    passive_order: u64,
    // Assigned once on listener overflow. Never indexed by remote tuple.
    pub(crate) cookie_scope: u64,
    syn_count: u16,
    fast_open: Option<alloc::boxed::Box<fast_open::Open>>,
    syn_retries: u8,
    syn_timeout: Duration,
    handshake_until: Option<Instant>,
    user_timeout: Option<Duration>,
    live: timers::Liveness,
    last_rx: Instant,
    close_at: Option<Instant>,
    ts_clock: bool,
    ts_generator: Option<fn() -> u32>,
    ts_peer: Option<u32>,
    ts_updated: Instant,
    last_ack_sent: u32,
    sack: bool,
    scale_enabled: bool,
    max_segment: Option<u16>,
    mtu: usize,
    link_mtu: usize,
    search: mtu::Search,
    learned_mtu: Option<(usize, Instant)>,
    soft_error: Option<Failure>,
    ecn: ecn::Ecn,
    pacer: pacing::Pacer,
    path: Path,
    tx: Transmit,
    rx: Receive,
}
/// An active open was rejected before changing the socket or sending a SYN.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectError {
    InUse,
    InvalidLocalPort,
    InvalidRemoteAddress,
    NoSourceAddress,
    AddressFamilyMismatch,
}

/// Initial and maximum logical payload bytes for one TCP direction.
/// Pass to [Socket::with_buffer_budgets] before the handshake so that
/// receive scaling accounts for the maximum. No payload is preallocated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferBudget {
    initial: usize,
    maximum: usize,
}

impl BufferBudget {
    /// Initial logical payload budget in bytes.
    pub const fn initial_bytes(self) -> usize {
        self.initial
    }
    /// Upper bound after automatic growth.
    pub const fn maximum_bytes(self) -> usize {
        self.maximum
    }
    pub const fn fixed(bytes: usize) -> Self {
        Self {
            initial: bytes,
            maximum: bytes,
        }
    }

    /// Reject an inverted range instead of silently exceeding the maximum.
    /// Equal endpoints select a fixed budget.
    pub const fn autotuned(initial: usize, maximum: usize) -> Result<Self> {
        if initial > maximum {
            return Err(Error::Invalid);
        }
        Ok(Self { initial, maximum })
    }
}

impl Socket {
    /// Configure both directions before opening or listening.
    ///
    /// ```
    /// use trames_tcpip_core::socket::tcp::{BufferBudget, Socket};
    /// let rx = BufferBudget::autotuned(4096, 65536)?;
    /// let socket = Socket::with_buffer_budgets(rx, BufferBudget::fixed(8192));
    /// assert_eq!(socket.buffer_limit(true), 4096);
    /// assert_eq!(socket.buffer_ceiling(true), 65536);
    /// # Ok::<(), trames_tcpip_core::wire::Error>(())
    /// ```
    pub fn with_buffer_budgets(receive: BufferBudget, send: BufferBudget) -> Self {
        let mut socket = Self::new(receive.initial, send.initial);
        socket.set_buffer_autotune(true, Some(receive.maximum));
        socket.set_buffer_autotune(false, Some(send.maximum));
        socket
    }

    /// Limits are in bytes. The initial queues own no payload storage.
    pub fn new(receive: usize, send: usize) -> Self {
        Self {
            state: State::Closed,
            failure: None,
            local: None,
            peer: None,
            binding: Binding::default(),
            rank: 0,
            device: 0,
            specific: false,
            queued: false,
            backlog: 0,
            complete: false,
            defer: 0,
            accept_at: None,
            observer: None,
            low_water: 0,
            filter: None,
            mark: 0,
            hops: 64,
            class: [0; 2],
            df: true,
            ack_delay: Some(Duration::from_millis(10)),
            ack_due: None,
            immediate: false,
            quick: false,
            nagle: true,
            cork: false,
            no_reader: false,
            reset: false,
            challenges: Default::default(),
            passive_order: 0,
            cookie_scope: 0,
            syn_count: 0,
            fast_open: None,
            syn_retries: 6,
            syn_timeout: Duration::from_secs(60),
            handshake_until: None,
            user_timeout: None,
            live: timers::Liveness::default(),
            last_rx: Instant::ZERO,
            close_at: None,
            ts_clock: false,
            ts_generator: None,
            ts_peer: None,
            ts_updated: Instant::ZERO,
            last_ack_sent: 0,
            sack: false,
            scale_enabled: false,
            max_segment: None,
            mtu: 1500,
            link_mtu: 1500,
            search: mtu::Search::default(),
            learned_mtu: None,
            soft_error: None,
            ecn: ecn::Ecn::default(),
            pacer: pacing::Pacer::default(),
            path: Path::default(),
            tx: Transmit {
                budget: send,
                capacity: send,
                ..Default::default()
            },
            rx: Receive::new(receive),
        }
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn failure(&self) -> Option<Failure> {
        self.failure
    }
    pub fn take_failure(&mut self) -> Option<Failure> {
        self.failure.take()
    }
    // A passive child keeps its original binding until accepted. Detached
    // forwarder entries and simultaneous active opens have no such binding.
    pub(crate) fn passive_since(&self) -> Option<(Instant, u64)> {
        (self.state == State::SynReceived && self.binding.port != 0)
            .then_some((self.last_rx, self.passive_order))
    }
    pub fn is_listening(&self) -> bool {
        self.state == State::Listen
    }
    pub fn is_active(&self) -> bool {
        !matches!(self.state, State::Closed | State::Listen)
    }
    pub fn local_endpoint(&self) -> Option<SocketAddr> {
        self.local
    }
    pub fn remote_endpoint(&self) -> Option<SocketAddr> {
        self.peer
    }
    pub fn listen_endpoint(&self) -> Binding {
        self.binding
    }
    pub fn listen(&mut self, local: impl Into<Binding>) -> Result<()> {
        let b = local.into();
        if b.port == 0
            || self.local.is_some()
            || !(self.state == State::Closed || self.is_listening() && self.binding == b)
        {
            return Err(Error::Invalid);
        }
        if !self.is_listening() {
            self.cookie_scope = 0;
        }
        self.binding = b;
        self.state = State::Listen;
        self.specific = b.addr.is_some_and(|a| !a.is_unspecified());
        Ok(())
    }
    // A forwarded stream represents one tuple. On timeout or reset there
    // is no listening slot to restore.
    pub(crate) fn detach_listener(&mut self) {
        self.binding = Binding::default();
        self.queued = false;
    }
    pub fn listen_queued(&mut self, local: SocketAddr, capacity: usize) -> Result<()> {
        let specific = self.specific;
        self.listen(local)?;
        self.specific = specific;
        self.queued = true;
        self.backlog = capacity;
        Ok(())
    }
    /// Scope a stream to a device, assign the listener's stable affinity
    /// key, and preserve specificity across wildcard expansion.
    pub fn set_bind_priority(&mut self, device: u32, rank: u64, specific: bool) {
        if (self.device, self.rank, self.specific) != (device, rank, specific) {
            self.cookie_scope = 0;
        }
        self.device = device;
        self.rank = rank;
        self.specific = specific;
    }
    pub fn accepts_device(&self, index: u32) -> bool {
        self.device == 0 || self.device == index
    }
    pub fn listens_on_address(&self, destination: IpAddr) -> bool {
        self.binding.addr.is_none_or(|a| {
            a == destination
                || a.is_ipv4() == destination.is_ipv4()
                    && (a.is_unspecified()
                        || !self.specific && a.is_loopback() && destination.is_loopback())
        })
    }
    pub fn accept_ready(&self) -> bool {
        self.queued
            && self.complete
            && (self.accept_at.is_none()
                || self.can_recv()
                || self.rx.finished()
                || self.failure.is_some())
    }
    pub fn accept_endpoints(&self) -> Option<(SocketAddr, SocketAddr)> {
        if self.accept_ready() {
            Some((self.local?, self.peer?))
        } else {
            None
        }
    }
    pub fn leave_accept_queue(&mut self) {
        self.cookie_scope = 0;
        self.queued = false;
        self.accept_at = None;
        self.binding = Binding::default();
    }
    pub fn set_defer_accept(&mut self, seconds: u32) {
        self.defer = seconds;
        if seconds == 0 {
            self.accept_at = None;
        }
    }
    pub fn connect(
        &mut self,
        cx: &mut Context,
        remote: impl Into<SocketAddr>,
        local: impl Into<Binding>,
    ) -> Result<()> {
        self.try_connect(cx, remote, local)
            .map_err(|_| Error::Invalid)
    }
    /// Start an active open, reporting the failed precondition. Success
    /// enters SYN-SENT. Keep driving the interface to finish the handshake.
    pub fn try_connect(
        &mut self,
        cx: &mut Context,
        remote: impl Into<SocketAddr>,
        local: impl Into<Binding>,
    ) -> core::result::Result<(), ConnectError> {
        let remote = remote.into();
        let local = local.into();
        if self.state != State::Closed || self.local.is_some() {
            return Err(ConnectError::InUse);
        }
        if local.port == 0 {
            return Err(ConnectError::InvalidLocalPort);
        }
        if remote.ip().is_unspecified() || remote.ip().is_multicast() {
            return Err(ConnectError::InvalidRemoteAddress);
        }
        let addr = local
            .addr
            .filter(|a| !a.is_unspecified())
            .or_else(|| cx.source_for(remote.ip()))
            .ok_or(ConnectError::NoSourceAddress)?;
        if remote.is_ipv4() != addr.is_ipv4() {
            return Err(ConnectError::AddressFamilyMismatch);
        }
        let local = SocketAddr::new(addr, local.port);
        self.fast_open = None;
        self.local = Some(local);
        self.peer = Some(remote);
        self.tx.una = cx.initial_sequence(local, remote).wrapping_add(1);
        self.state = State::SynSent;
        self.sack = cx.sack;
        self.last_rx = cx.now;
        // The interface clock reflects its last poll. An idle interface
        // may not have needed a turn for much longer than the SYN timeout.
        self.handshake_until = None;
        cx.counters.active_opens += 1;
        Ok(())
    }
    pub(crate) fn awaiting_syn(&self, seq: u32) -> bool {
        self.state == State::SynSent && self.tx.una == seq.wrapping_add(1)
    }
    pub fn fail_unresolved_syn(
        &mut self,
        cx: &mut Context,
        local: SocketAddr,
        remote: SocketAddr,
        seq: u32,
    ) -> bool {
        if !self.awaiting_syn(seq) || self.local != Some(local) || self.peer != Some(remote) {
            return false;
        }
        self.fail(cx, Failure::HostUnreachable);
        true
    }
    pub fn close(&mut self) {
        if self.fast_open.is_some() {
            match self.state {
                State::SynReceived => return self.abort(),
                State::SynSent | State::Listen => self.fast_open = None,
                _ => {}
            }
        }
        self.state = match self.state {
            State::Established | State::SynReceived => State::FinWait1,
            State::CloseWait => State::LastAck,
            State::Listen | State::SynSent => State::Closed,
            state => state,
        };
    }
    pub fn close_final(&mut self) {
        self.no_reader = true;
        self.close();
    }
    pub fn abort(&mut self) {
        self.fast_open = None;
        self.reset = self.is_active() && self.state != State::SynSent;
        self.state = State::Closed;
    }
    pub fn abort_with_context(&mut self, cx: &mut Context) {
        if self.is_active() {
            cx.counters.estab_resets += 1;
        }
        self.abort();
        self.notify(cx);
    }
    pub fn loopback_reuse_sequence(&self, now: Instant) -> Option<u32> {
        (self.state == State::TimeWait
            && self.timestamp_enabled()
            && self.local?.ip().is_loopback()
            && now - self.last_rx >= Duration::from_secs(1))
        .then(|| self.tx.next().wrapping_add(65537))
    }
    pub fn inherit_time_wait_sequence(&mut self, seq: u32) {
        self.tx.una = seq.wrapping_add(1);
    }
    pub fn timeout(&self) -> Option<Duration> {
        matches!(self.state, State::SynSent | State::SynReceived).then_some(self.syn_timeout)
    }
    pub fn set_syn_retries(&mut self, n: u8) {
        self.syn_retries = n;
    }
    pub fn set_handshake_timeout(&mut self, d: Duration) {
        self.syn_timeout = d;
    }
    pub fn set_user_timeout(&mut self, t: Option<Duration>) {
        self.user_timeout = t.filter(|d| !d.is_zero());
    }
    pub fn set_nagle_enabled(&mut self, enabled: bool) {
        self.nagle = enabled;
    }
    pub fn set_cork(&mut self, enabled: bool) {
        self.cork = enabled;
        if !enabled {
            self.tx.cork_until = None;
        }
    }
    pub fn push_corked(&mut self, _now: Instant) {
        self.tx.push = Some(self.tx.una.wrapping_add(self.send_queue() as u32));
        self.tx.cork_until = None;
    }
    pub fn set_quick_ack(&mut self, enabled: bool) {
        self.quick = enabled;
        if enabled && self.ack_due.is_some() {
            self.immediate = true;
        }
    }
    pub fn quick_ack(&self) -> bool {
        self.quick
    }
    pub fn set_ack_delay(&mut self, d: Option<Duration>) {
        self.ack_delay = d;
    }
    pub fn set_mark(&mut self, m: u32) {
        self.mark = m;
    }
    pub fn set_hop_limit(&mut self, limit: Option<u8>) {
        self.hops = limit.unwrap_or(64);
    }
    pub fn set_traffic_class(&mut self, v6: bool, class: u8) {
        self.class[usize::from(v6)] = class;
    }
    pub fn set_ipv4_dont_fragment(&mut self, df: bool) {
        self.df = df;
    }
    pub fn set_max_segment(&mut self, mss: Option<u16>) {
        self.max_segment = mss.filter(|n| *n != 0);
    }
    pub fn set_tsval_generator(&mut self, f: Option<fn() -> u32>) {
        self.ts_clock = f.is_some();
        self.ts_generator = f;
    }
    /// Use the interface monotonic millisecond clock for TCP timestamps.
    /// Set before connecting or listening. A custom generator replaces it.
    pub fn set_timestamps(&mut self, enabled: bool) {
        self.ts_clock = enabled;
        self.ts_generator = None;
    }
    pub fn timestamp_enabled(&self) -> bool {
        self.ts_clock && self.ts_peer.is_some()
    }
    pub fn sack_negotiated(&self) -> bool {
        self.sack && !matches!(self.state, State::SynSent | State::Listen)
    }
    pub fn set_congestion_control(&mut self, mode: CongestionControl) {
        if mode != self.path.mode {
            self.path.set_mode(mode);
            self.pacer.reset(&self.path);
        }
    }
    pub fn congestion_control(&self) -> CongestionControl {
        self.path.mode
    }
    pub fn set_receive_filter(&mut self, filter: Option<Shared<dyn ReceiveFilter>>) {
        if !same_filter(&self.filter, &filter) {
            self.cookie_scope = 0;
        }
        self.filter = filter;
    }
    pub(crate) fn listener_group(&self) -> impl Fn(&Self) -> bool + use<> {
        let binding = (self.binding, self.device, self.specific, self.rank);
        let filter = self.filter.clone();
        move |s| {
            s.queued
                && binding == (s.binding, s.device, s.specific, s.rank)
                && same_filter(&filter, &s.filter)
        }
    }
    pub fn receive_filter(&self) -> Option<Shared<dyn ReceiveFilter>> {
        self.filter.clone()
    }
    pub fn observe_io(&mut self, h: Option<SocketHandle>) {
        self.observer = h;
        if h.is_none() {
            self.low_water = 0;
        }
    }
    pub fn wait_for_readable_bytes(&mut self, n: usize) {
        if n > self.recv_queue() && (self.low_water == 0 || n < self.low_water) {
            self.low_water = n;
        }
    }
    fn notify(&self, cx: &mut Context) {
        if let Some(h) = self.observer {
            cx.ready(h);
        }
    }
    fn readiness(&self) -> (State, bool, bool, bool, bool, bool) {
        (
            self.state,
            self.can_send(),
            self.can_recv(),
            self.low_water > 0 && self.recv_queue() >= self.low_water,
            self.urgent_pending(),
            self.accept_ready(),
        )
    }
    fn check_ready(&mut self, old: (State, bool, bool, bool, bool, bool), cx: &mut Context) {
        let new = self.readiness();
        if old != new {
            self.notify(cx);
        }
        if new.3 {
            self.low_water = 0;
        }
    }
    pub fn enable_receive_timestamps(&mut self, enabled: bool) {
        self.rx.timestamping(enabled);
    }
    pub fn receive_timestamp(&self, n: usize) -> Option<u64> {
        self.rx.timestamp(n)
    }
    pub fn receive_queue_hint(&self) -> i32 {
        (self.recv_queue() + usize::from(self.rx.finished())).min(i32::MAX as usize) as i32
    }
    pub fn recv_capacity(&self) -> usize {
        self.rx.capacity()
    }
    pub fn send_capacity(&self) -> usize {
        self.tx.capacity
    }
    pub fn recv_queue(&self) -> usize {
        self.rx.data.len()
    }
    pub fn send_queue(&self) -> usize {
        self.tx.data.len()
    }
    /// Allow TCP to grow a queue up to a caller-supplied byte limit.
    /// Configure the receive side before opening to negotiate sufficient
    /// window scale. Explicit resizes disable tuning for that direction.
    pub fn set_buffer_autotune(&mut self, receive: bool, maximum: Option<usize>) {
        if receive {
            self.rx.autotune(maximum);
        } else {
            self.tx.autotune = maximum.filter(|&n| n > self.tx.budget);
        }
    }
    /// Current receive payload budget in bytes.
    pub fn recv_buffer_limit(&self) -> usize {
        self.rx.limit()
    }
    /// Current send payload budget in bytes.
    pub fn send_buffer_limit(&self) -> usize {
        self.tx.budget
    }
    /// Current byte budget, independent of lazy payload allocation.
    pub fn buffer_limit(&self, receive: bool) -> usize {
        if receive {
            self.recv_buffer_limit()
        } else {
            self.send_buffer_limit()
        }
    }
    /// Maximum logical budget attainable through automatic growth, or
    /// the current limit when tuning is disabled. This does not measure
    /// allocated memory or the advertised receive window.
    pub fn buffer_ceiling(&self, receive: bool) -> usize {
        if receive {
            self.rx.ceiling()
        } else {
            self.tx.autotune.unwrap_or(self.tx.budget)
        }
    }
    fn tune_send(&mut self) {
        if let Some(limit) = self.tx.autotune
            && self.tx.data.len() >= self.tx.budget.div_ceil(2)
        {
            let target = self.path.cwnd.saturating_mul(2).min(limit);
            self.tx.budget = self.tx.budget.max(target);
            self.tx.capacity = self.tx.capacity.max(self.tx.budget);
            if self.tx.budget == limit {
                self.tx.autotune = None;
            }
        }
    }
    pub fn resize_owned_buffer(&mut self, receive: bool, bytes: usize) {
        self.set_buffer_autotune(receive, None);
        if receive {
            self.rx.resize(bytes);
        } else {
            self.tx.capacity = bytes;
            self.tx.set_budget(bytes);
        }
    }
    pub fn set_owned_buffer_budget(&mut self, receive: bool, bytes: usize) {
        self.set_buffer_autotune(receive, None);
        if receive {
            self.rx.budget(bytes);
        } else {
            self.tx.set_budget(bytes);
            self.tx.capacity = self.tx.capacity.min(bytes);
        }
    }
    pub fn set_receive_window_limit(&mut self, n: usize) {
        self.rx.set_limit(n);
    }
    pub fn window_to_update(&self) -> bool {
        self.may_recv() && !self.rx.finished() && self.rx.window_update(self.send_mss())
    }
    pub fn may_send(&self) -> bool {
        matches!(self.state, State::Established | State::CloseWait)
    }
    pub fn may_recv(&self) -> bool {
        self.can_recv()
            || matches!(
                self.state,
                State::Established | State::FinWait1 | State::FinWait2
            )
    }
    pub fn can_send(&self) -> bool {
        self.may_send() && self.send_queue() < self.tx.budget
    }
    pub fn can_recv(&self) -> bool {
        !self.rx.data.is_empty()
    }
    pub fn mark_last_sent_urgent(&mut self) {
        if self.send_queue() != 0 {
            self.tx.urgent = Some(self.tx.una.wrapping_add(self.send_queue() as u32));
        }
    }
    pub fn urgent_offset(&self) -> Option<usize> {
        self.rx.urgent_offset()
    }
    pub fn urgent_consumed(&self) -> bool {
        self.rx.urgent_read
    }
    pub fn urgent_pending(&self) -> bool {
        !self.urgent_consumed() && self.urgent_offset().is_some_and(|p| p < self.recv_queue())
    }
    pub fn urgent_byte(&mut self, peek: bool) -> Option<u8> {
        if !self.urgent_pending() {
            return None;
        }
        let b = *self.rx.data.get(self.urgent_offset()?)?;
        if !peek {
            self.rx.urgent_read = true;
        }
        Some(b)
    }
    pub fn peek_after_urgent(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.recv_queue().saturating_sub(1));
        for (to, from) in out[..n].iter_mut().zip(self.rx.data.iter().skip(1)) {
            *to = *from;
        }
        n
    }
    pub fn send_slice(&mut self, data: &[u8]) -> Result<usize> {
        if !self.may_send() {
            return Err(Error::Invalid);
        }
        let n = data
            .len()
            .min(self.tx.budget.saturating_sub(self.send_queue()));
        self.tx.data.extend(&data[..n]);
        self.tx.capacity = self.tx.capacity.max(self.send_queue());
        Ok(n)
    }
    pub fn peek(&mut self, size: usize) -> Result<&[u8]> {
        let n = size.min(self.recv_queue());
        Ok(&self.rx.data.make_contiguous()[..n])
    }
    pub fn peek_slice(&self, bytes: &mut [u8]) -> Result<usize> {
        let (a, b) = self.peek_slices(bytes.len());
        let n = a.len() + b.len();
        bytes[..a.len()].copy_from_slice(a);
        bytes[a.len()..n].copy_from_slice(b);
        Ok(n)
    }
    pub fn discard_received(&mut self, n: usize) -> Result<usize> {
        let count = n.min(self.recv_queue());
        self.rx.consume(count);
        // A full receive buffer can stop arrivals while the application
        // is still draining requests. Reads have no clock argument. Use
        // the last accepted packet as a lower bound on the read time.
        self.receive_progress(self.last_rx, count);
        Ok(count)
    }
    pub fn recv_slice(&mut self, out: &mut [u8]) -> Result<usize> {
        let n = self.peek_slice(out)?;
        self.discard_received(n)
    }
    fn local_mss(&self) -> usize {
        self.mss_for(self.mtu, self.local.is_some_and(|l| l.is_ipv6()))
    }
    fn mss_for(&self, mtu: usize, v6: bool) -> usize {
        mtu.saturating_sub(if v6 { 60 } else { 40 })
            .min(self.max_segment.unwrap_or(u16::MAX) as usize)
            .max(1)
    }
    pub fn send_mss(&self) -> usize {
        let n = if self.tx.peer_mss == 0 {
            self.local_mss()
        } else {
            self.local_mss().min(self.tx.peer_mss)
        };
        n.saturating_sub(if self.timestamp_enabled() { 12 } else { 0 })
            .max(1)
    }
    /// Inspect the transport without allocating or mutating this socket.
    /// `unacked_bytes + unsent_bytes` equals [`Self::send_queue`].
    pub fn transport_metrics(&self) -> TransportMetrics {
        // SYN and SYN-ACK payloads are tracked separately until the
        // handshake ACK. Afterwards FastOpenInfo holds historical counts.
        let unacked_bytes = match self.state {
            State::SynSent | State::SynReceived => self.fast_open_info().sent,
            _ => self.tx.flight,
        };
        TransportMetrics {
            rto: self.path.rto(),
            smoothed_rtt: (self.path.srtt_us != 0)
                .then(|| Duration::from_micros(self.path.srtt_us)),
            rtt_variance: Duration::from_micros(self.path.variance_us),
            send_mss: self.send_mss(),
            congestion_window_bytes: self.path.cwnd,
            receive_credit_bytes: self.rx.credit,
            unacked_bytes,
            unsent_bytes: self.send_queue() - unacked_bytes,
        }
    }
    /// Compatibility array of RTO, smoothed RTT (zero if absent), RTT
    /// deviation, send MSS, congestion window and remaining receive credit.
    /// The first three entries are microseconds, the last three are bytes.
    /// Prefer [`Self::transport_metrics`] for named, full-width values.
    pub fn transport_info(&self) -> [u32; 6] {
        let m = self.transport_metrics();
        [
            m.rto.as_micros() as u32,
            m.smoothed_rtt.unwrap_or_default().as_micros() as u32,
            m.rtt_variance.as_micros() as u32,
            m.send_mss as u32,
            m.congestion_window_bytes as u32,
            m.receive_credit_bytes as u32,
        ]
    }
}
