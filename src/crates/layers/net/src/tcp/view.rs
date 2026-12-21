//! A bulk receive ring may have gaps backed by immutable RX frames.
//! They consume ordinary window credit. Each gap starts at an absolute
//! ring offset, so a wrap, a copied packet or an out-of-order arrival
//! needs no special handling on the write path.
use super::{Input, Ring, ETH_HDR_LEN, IP_HDR_LEN, seg};
use crate::frame::{RxView, ViewCredits};
use alloc::collections::VecDeque;

const HEADER: usize = ETH_HDR_LEN + IP_HDR_LEN + seg::HDR_LEN;
const MAX_PENDING: usize = 192;
const READ_BATCH: usize = 12;

struct Part {
    at: usize,
    frame: RxView,
    start: u16,
    end: u16,
}

impl Part {
    fn bytes(&self) -> &[u8] {
        &self.frame.bytes()[usize::from(self.start)..usize::from(self.end)]
    }
}

pub(super) struct Queue(VecDeque<Part>);

impl Queue {
    /// Reserve alongside the bulk window, before taking any lock.
    /// No room for descriptors just leaves the ordinary copy path.
    pub(super) fn new(enable: bool) -> Self {
        let mut parts = VecDeque::new();
        if enable && parts.try_reserve_exact(MAX_PENDING).is_err() {
            return Self(VecDeque::new());
        }
        Self(parts)
    }
}

/// Whole frames move to the reader. A short final fragment can stay
/// queued, so copy just that fragment before unlocking the connection.
pub(super) struct Read {
    parts: [Option<Part>; READ_BATCH],
    pub(super) len: usize,
}

impl Read {
    pub(super) fn copy(self, dst: &mut [u8]) {
        let mut offset = 0;
        let lane = self.parts[0].as_ref().and_then(|part| part.frame.lane());
        let mut returned = ViewCredits::default();
        let mut batch = [const { None }; READ_BATCH];
        for (i, part) in self.parts.into_iter().map_while(|p| p).enumerate() {
            let bytes = part.bytes();
            dst[offset..offset + bytes.len()].copy_from_slice(bytes);
            offset += bytes.len();
            let frame = part.frame.finish(&mut returned);
            if lane.is_some() { batch[i] = Some(frame); }
        }
        // A short final fragment stays with the connection. Mixed
        // lanes and buffers still owned by dispatch fall back to Drop.
        if let Some(lane) = lane { lane.put(&mut batch); }
    }
}

impl Ring {
    /// Only reserve for free descriptor slots. The global budget may
    /// still force a copied suffix, even in a single GRO run.
    pub(super) fn view_credits(&self, count: usize) -> ViewCredits {
        let Some(bulk) = &self.bulk else { return ViewCredits::default() };
        let queue = &bulk.views.0;
        ViewCredits::reserve(count.min(queue.capacity() - queue.len()))
    }

    /// The caller has validated this whole GRO prefix, including the
    /// fixed IPv4/TCP headers, and will commit every byte of it.
    pub(super) fn hold(&mut self, pending: usize, packet: Input<'_>, credits: &mut ViewCredits) -> bool {
        let Some(bulk) = &mut self.bulk else { return false };
        let queue = &mut bulk.views.0;
        if queue.len() == queue.capacity() { return false; }
        let Some(frame) = packet.frame.and_then(|f| credits.hold(f)) else { return false };
        let end = HEADER + packet.payload.len();
        debug_assert_eq!(packet.payload.as_ptr(), frame.bytes()[HEADER..end].as_ptr());
        queue.push_back(Part {
            at: self.tail + pending, frame, start: HEADER as u16, end: end as u16,
        });
        true
    }

    /// The raw ring may be read only up to the next frame-backed gap.
    pub(super) fn copied_prefix(&self) -> usize {
        match self.bulk.as_ref().and_then(|b| b.views.0.front()) {
            Some(part) => part.at - self.head,
            None => self.used(),
        }
    }

    pub(super) fn take_views(&mut self, dst: &mut [u8]) -> Read {
        let queue = &mut self.bulk.as_mut().expect("TCP view ring").views.0;
        let mut read = Read { parts: [const { None }; READ_BATCH], len: 0 };
        for slot in &mut read.parts {
            let Some(front) = queue.front_mut() else { break };
            if front.at != self.head + read.len || read.len == dst.len() { break; }
            let left = dst.len() - read.len;
            // The descriptor has the length. Leave the frame header
            // and payload to the copy outside Inner for every whole part.
            let len = usize::from(front.end - front.start);
            if len > left {
                dst[read.len..].copy_from_slice(&front.bytes()[..left]);
                front.start += left as u16;
                front.at += left;
                read.len += left;
                break;
            }
            read.len += len;
            *slot = queue.pop_front();
        }
        self.consume(read.len);
        read
    }
}
