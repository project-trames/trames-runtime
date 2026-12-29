//! Overflow handshakes (RFC 4987 section 3.6). No per-SYN storage or timers.
use super::{protection::tuple_hash, table::Key, *};
use crate::{
    socket::tcp,
    wire::transport::{ACK, ECE, Options, SYN, Tcp},
};
use core::hash::Hasher;

// The low four bits carry a conservative peer MSS and SACK permission.
// Authenticate these as well as the tuple. Never round a small offer up.
const MSS: [u16; 8] = [1, 64, 256, 536, 1220, 1360, 1440, 1460];
const SACK: u8 = 8;
const PROFILE: u32 = 15;

// With the built-in clock the echoed SYN-ACK timestamp can carry both
// window shifts and classic ECN without taking bits away from the ISN tag.
// 15 means no scale option. Round toward the past so that the next TSval
// stays monotonic, including across u32 wrap. Never rewrite a custom clock.
#[derive(Clone, Copy)]
struct Offer {
    bits: u8,
    stamp: Option<u32>,
}
impl Offer {
    fn reply(self, syn: Tcp<'_>, seq: u32) -> Tcp<'static> {
        let mut options = Options {
            sack_permitted: self.bits & SACK != 0,
            ..Default::default()
        };
        let mut flags = SYN | ACK;
        if let Some(stamp) = self.stamp {
            options.timestamp = Some((stamp, syn.options.timestamp.unwrap().0));
            if stamp & 15 != 15 {
                options.scale = Some(((stamp >> 4) & 15) as u8);
            }
            if stamp & 256 != 0 {
                flags |= ECE;
            }
        }
        Tcp {
            seq,
            ack: syn.seq.wrapping_add(1),
            flags,
            options,
            ..Default::default()
        }
    }
}

fn profile(syn: Tcp<'_>, v6: bool, sack: bool) -> u8 {
    let offered = syn
        .options
        .mss
        .filter(|&m| m != 0)
        .unwrap_or(if v6 { 1220 } else { 536 });
    let index = MSS.partition_point(|&m| m <= offered) - 1;
    index as u8
        | if sack && syn.options.sack_permitted {
            SACK
        } else {
            0
        }
}

fn epoch(now: Instant) -> u64 {
    now.total_millis() / 32_000
}

#[derive(Default)]
pub(super) struct Cookies {
    last: Option<u64>,
    serial: u64,
    link: u64,
    replies: Bucket<256, 1_000>,
}

impl Cookies {
    #[cfg(any(feature = "routing", feature = "ethernet"))]
    pub(super) fn reset_link(&mut self) {
        self.last = None;
        self.link = self.link.wrapping_add(1);
    }

    // Skip listener lookup entirely on unmatched ACKs outside overflow periods.
    pub(super) fn recent(&self, now: Instant) -> bool {
        self.last
            .is_some_and(|last| epoch(now).wrapping_sub(last) <= 1)
    }

    fn sign(
        &self,
        cx: &Context,
        flow: Flow,
        scope: u64,
        seq: u32,
        period: u64,
        offer: Offer,
    ) -> u32 {
        let mut h = tuple_hash(&cx.isn_key, flow.destination, flow.source);
        // The ISN hash ends immediately after the tuple.
        h.write(b"trames/syn-cookie/v2");
        h.write(&self.link.to_be_bytes());
        h.write(&scope.to_be_bytes());
        h.write(&flow.meta.ingress_index.to_be_bytes());
        h.write(&seq.to_be_bytes());
        h.write(&period.to_be_bytes());
        h.write(&[offer.bits]);
        if let Some(stamp) = offer.stamp {
            h.write(&stamp.to_be_bytes());
        }
        (h.finish() as u32 & !PROFILE) | u32::from(offer.bits)
    }
}

impl SocketSet<'_> {
    // Queue growth can provide an idle slot between SYN and ACK. Only slots
    // belonging to the same binding, reuse group member and receive filter
    // can share the original listener's nonce. Removing the listener retires it.
    pub(super) fn cookie_scope(&self, handle: SocketHandle) -> u64 {
        let slot = self.get::<tcp::Socket>(handle);
        if slot.cookie_scope != 0 || !slot.queued {
            return slot.cookie_scope;
        }
        let member = slot.listener_group();
        self.candidates(Key::Listener(slot.listen_endpoint().port))
            .map(|h| self.get::<tcp::Socket>(h))
            .find(|s| s.cookie_scope != 0 && member(s))
            .map_or(0, |s| s.cookie_scope)
    }
    // A single accept must not invalidate outstanding cookies on other
    // slots. Set the group nonce once without touching timers or readiness.
    fn share_scope(&mut self, handle: SocketHandle, scope: u64) {
        let slot = self.get::<tcp::Socket>(handle);
        if !slot.queued {
            self.get_mut::<tcp::Socket>(handle).cookie_scope = scope;
            return;
        }
        let member = slot.listener_group();
        self.deliver(Key::Listener(slot.listen_endpoint().port), |s| {
            if let Socket::Tcp(s) = s
                && member(s)
            {
                s.cookie_scope = scope;
            }
        });
    }
}

impl Interface {
    pub(super) fn issue_cookie(
        &mut self,
        sockets: &mut SocketSet<'_>,
        handle: SocketHandle,
        flow: Flow,
        syn: Tcp<'_>,
        wire: &[u8],
    ) -> Option<Output> {
        let cookies = self.cookies.as_mut()?;
        sockets.get::<tcp::Socket>(handle).filtered(syn, wire)?;
        let cx = &mut self.cx;
        if !cookies.replies.allow(cx.now) {
            cx.protection.syn_cookies_limited += 1;
            return None;
        }
        let mut scope = sockets.get::<tcp::Socket>(handle).cookie_scope;
        if scope == 0 {
            scope = sockets.cookie_scope(handle);
            if scope == 0 {
                cookies.serial = cookies.serial.checked_add(1)?;
                scope = cookies.serial;
            }
            sockets.share_scope(handle, scope);
        }
        let bits = profile(syn, flow.source.is_ipv6(), cx.sack);
        let period = epoch(cx.now);
        let slot = sockets.get::<tcp::Socket>(handle);
        let stamp = slot.cookie_settings(syn).map(|(local, ecn)| {
            let now = cx.now.total_millis() as u32;
            let code = u32::from(syn.options.scale.unwrap_or(15))
                | (u32::from(local) << 4)
                | (u32::from(ecn) << 8);
            now.wrapping_sub(now.wrapping_sub(code) & 511)
        });
        let offer = Offer { bits, stamp };
        let seq = cookies.sign(cx, flow, scope, syn.seq, period, offer);
        let reply = slot.cookie_reply(cx, flow, offer.reply(syn, seq))?;
        cookies.last = Some(period);
        cx.counters.out_segs += 1;
        cx.protection.syn_cookies_sent += 1;
        Some(reply)
    }

    pub(super) fn accept_cookie(
        &mut self,
        sockets: &mut SocketSet<'_>,
        handle: SocketHandle,
        flow: Flow,
        ack: Tcp<'_>,
        wire: &[u8],
        class: u8,
    ) {
        let Some(cookies) = &self.cookies else { return };
        let scope = sockets.cookie_scope(handle);
        let cx = &mut self.cx;
        let seq = ack.ack.wrapping_sub(1);
        let bits = (seq & PROFILE) as u8;
        let period = epoch(cx.now);
        let stamp = ack.options.timestamp.map(|(_, echo)| echo);
        let offer = Offer { bits, stamp };
        let valid = |at| cookies.sign(cx, flow, scope, ack.seq.wrapping_sub(1), at, offer) == seq;
        if scope == 0 || !(valid(period) || period.checked_sub(1).is_some_and(valid)) {
            cx.protection.syn_cookies_invalid += 1;
            return;
        }
        let options = Options {
            mss: Some(MSS[usize::from(bits & !SACK)]),
            sack_permitted: bits & SACK != 0,
            timestamp: ack.options.timestamp,
            scale: stamp.map(|ts| (ts & 15) as u8).filter(|&s| s != 15),
            ..Default::default()
        };
        let slot = sockets.get_mut::<tcp::Socket>(handle);
        if let Some(ack) = slot.filtered(ack, wire) {
            slot.complete_cookie(cx, flow, ack, options, class);
        }
    }
}
