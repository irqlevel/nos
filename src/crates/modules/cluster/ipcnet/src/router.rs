//! The router: the mailbox the channel hands everything for another host
//! (docs/ipc.md, "Between hosts: the router"), and the task that takes it.
//!
//! A message for a peer -- `TAG_ROUTE`, its payload the route head and then
//! the message's own bytes -- goes into the queue of its connection: control
//! without TAG_BULK, the first bulk lane ordinarily, or the striped
//! reference's lane, and is bounced back
//! to its sender (`Unsent`) when the peer is not up any more or its queue
//! is full: what waits to go to a host has its cap, and a sender hears when
//! it was met. A monitor of a mailbox there is asked of the peer -- a
//! `Monitor` frame -- and a Down of a monitor this host's router holds for
//! a peer goes back to it as a `Down` frame. Received in pieces, so that a
//! message of a megabyte costs no block of the heap larger than a piece.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use ipcwire::{route, Dest, Frame, To};
use kcore::ipc::{Addr, Bounce, Reason, RemoteTo, SharedPieces, TAG_BULK, TAG_DOWN, TAG_ROUTE, TAG_STRIPE};
use kcore::time::Duration;
use kcore::trace::IpcnetWhy;

use super::link::{byte, push_frame};
use super::peer::{add, OutMsg, Peer, BULK, BULK_QUEUE_BYTES, CONTROL, QUEUE_BYTES};
use super::records;
use super::server::Shared;

/// How long a receive waits at a time: how soon a stop is seen when the
/// wake is missed.
const WAIT_MS: u64 = 250;

/// The router's task.
pub fn router_main(shared: Arc<Shared>) {
    while !shared.stop.load(Ordering::Acquire) {
        let Some(m) = shared.router.recv_shared(Duration::from_millis(WAIT_MS)) else { continue };
        match m.tag {
            TAG_ROUTE => route(&shared, m),
            TAG_DOWN => down(&shared, &m),
            _ => add(&shared.counters.stray, 1),
        }
    }
}

/// The peer whose number `number` is now.
fn peer_by_number(shared: &Shared, number: u16) -> Option<Arc<Peer>> {
    if number == 0 {
        return None;
    }
    shared.peers.with(|v| v.iter().find(|p| p.number_now.load(Ordering::Acquire) == number).cloned())
}

fn route(shared: &Shared, m: SharedPieces) {
    let Some(first) = m.pieces.first() else {
        add(&shared.counters.bad_route, 1);
        return;
    };
    /* The head is the channel's, whole in the first piece: a piece is far
     * larger than it */
    let head = match route::decode(first) {
        Ok(h) => h,
        Err(_) => {
            add(&shared.counters.bad_route, 1);
            return;
        }
    };
    let peer = peer_by_number(shared, head.peer);
    match head.kind {
        route::SEND => {
            let to = match head.to {
                To::Addr(a) => Dest::Addr(a),
                To::Name(n) => Dest::Name(n.to_vec()),
            };
            let (tag, reference, peer_number) = (head.tag, head.reference, head.peer);
            let class = if tag & TAG_BULK == 0 {
                CONTROL
            } else if tag & TAG_STRIPE != 0 {
                BULK + ipcwire::bulk_lane(reference)
            } else {
                BULK
            };
            let len = m.len.saturating_sub(route::HEAD);
            let msg = OutMsg { from: m.from.0, to, tag, reference, pieces: m.pieces, skip: route::HEAD, len };
            let left = match &peer {
                Some(p) => p.out[class].with(|o| {
                    if o.number != peer_number {
                        return Err((msg, IpcnetWhy::Down, o.bytes));
                    }
                    let bulk_full = class != CONTROL && p.bulk_bytes.load(Ordering::Relaxed) + len > BULK_QUEUE_BYTES;
                    if o.bytes + len > QUEUE_BYTES[class] || bulk_full || o.msgs.try_reserve(1).is_err() {
                        return Err((msg, IpcnetWhy::Full, o.bytes));
                    }
                    o.bytes += len;
                    o.msgs.push_back(msg);
                    if class != CONTROL {
                        p.bulk_bytes.fetch_add(len, Ordering::Relaxed);
                    }
                    Ok((o.waker, o.bytes))
                }),
                None => Err((msg, IpcnetWhy::Down, 0)),
            };
            match left {
                /* Its connection's task told, out of the lock */
                Ok((waker, queue)) => {
                    records::queued(peer_number, class != CONTROL, reference, len, queue);
                    if let Some(w) = waker {
                        w.wake();
                    }
                }
                Err((msg, why, queue)) => {
                    records::bounced(peer_number, class != CONTROL, reference, len, queue, why);
                    unsent(shared, peer.as_deref(), peer_number, &msg)
                }
            }
        }
        route::MONITOR => {
            let To::Addr(target) = head.to else { return };
            let asked = peer.as_ref().is_some_and(|p| push_frame(p, CONTROL, &Frame::Monitor { id: head.reference,
                                                                                              target }));
            if !asked {
                /* The monitor's record here ends now, rather than wait for
                 * a Down nobody was asked to send */
                let _ = shared.router.remote_down(head.peer, head.reference, Reason::HostLost);
            }
        }
        route::DEMONITOR => {
            if let Some(p) = &peer {
                push_frame(p, CONTROL, &Frame::Demonitor { id: head.reference });
            }
        }
        _ => add(&shared.counters.bad_route, 1),
    }
}

/// A message for the peer `number` that will not go: bounced to its sender.
fn unsent(shared: &Shared, peer: Option<&Peer>, number: u16, msg: &OutMsg) {
    let to = match &msg.to {
        Dest::Addr(a) => RemoteTo::Addr(Addr(*a)),
        Dest::Name(n) => match core::str::from_utf8(n) {
            Ok(n) => RemoteTo::Name(n),
            Err(_) => return,
        },
    };
    let told = shared.router.bounced(number, Addr(msg.from), to, msg.tag, msg.reference, Bounce::Unsent).is_ok();
    match peer {
        Some(p) if told => add(&p.counts.bounced_out, 1),
        Some(p) => add(&p.counts.dropped, 1),
        None => add(&shared.counters.unrouted, 1),
    }
}

/// A Down of a monitor the router holds for a peer: told to the peer, under
/// the id it gave.
fn down(shared: &Shared, m: &SharedPieces) {
    let mut reason = [0u8; 4];
    let mut at = 0;
    for p in &m.pieces {
        for &b in p.iter() {
            if at < reason.len() {
                reason[at] = b;
            }
            at += 1;
        }
    }
    let reason = Reason::from_code(u32::from_le_bytes(reason)).unwrap_or(Reason::HostLost);
    let peers: Vec<Arc<Peer>> = shared.peers.with(|v| v.clone());
    for p in peers {
        let remote = p.st.with(|st| {
            let i = st.monitors.iter().position(|&(_, local)| local == m.reference)?;
            Some(st.monitors.swap_remove(i).0)
        });
        if let Some(id) = remote {
            push_frame(&p, CONTROL, &Frame::Down { id, reason: byte(reason.code()) });
            return;
        }
    }
}
