//! Send queue submission and retirement. Run under the per-lane TX lock.
use super::*;

impl Tx {
    pub fn flush(&mut self, queue: &mut TxQueue<'_>, port: &crate::Port) {
        let mut completed = 0u64;
        while self.retired != self.pc && !self.broken {
            let Some(e) = self.cq.next() else { break };
            let counter = e.be16(cqe::WQE_COUNTER);
            let op = e.u8(cqe::OP_OWN) >> 4;
            if op != cqe::OP_REQ || self.retired != counter {
                alarm!("mlx5: TX CQ opcode {op:#x}, counter {counter}, expected {}, syndrome {:#x}/{:#x}",
                    self.retired, e.u8(cqe::ERR_SYNDROME), e.u8(cqe::ERR_VENDOR));
                self.broken = true;
                break;
            }
            let Posted { first, mut rest, blocks } = self.posted[usize::from(counter) % TX_SLOTS]
                .take().expect("mlx5: completion without a frame");
            self.retired = self.retired.wrapping_add(blocks);
            completed += 1 + rest.len() as u64;
            queue.done(first);
            while let Some(frame) = rest.pop() {
                queue.done(frame);
            }
        }
        if completed != 0 {
            dma_wmb();
            self.dbr.set_be32(DBR_TX_CQ, self.cq.cc & 0x00ff_ffff);
        }
        let mut last = None;
        let mut checksums = 0;
        let mut posted = 0u64;
        let mut requests = 0u64;
        let mut groups = 0u64;
        let mut bulk = 0u64;
        let mut segments = 0u64;
        use core::sync::atomic::Ordering::Relaxed;
        let tso = port.tso.load(Relaxed);
        while !self.broken && usize::from(self.pc.wrapping_sub(self.retired)) + wqe::MAX / wqe::WQEBB <= TX_SLOTS {
            // A TCP-built request cannot be split at the end of a ring
            // or reinterpreted as ordinary SENDs after a mode change.
            let n = queue.front_count();
            let free = TX_SLOTS - usize::from(self.pc.wrapping_sub(self.retired));
            if n > 1 && lso::blocks(n) > free { break; }
            let Some(frame) = queue.dequeue() else { break };
            let bytes = frame.bytes();
            if (14..=MAX_FRAME).contains(&bytes.len()) {
                let slot = usize::from(self.pc) % TX_SLOTS;
                let mut w = [0u8; lso::MAX];
                let mut rest = FrameQueue::new();
                let mut blocks = None;
                if n > 1 {
                    let mut run = lso::Run::new(bytes, n, self.lso_bytes, free).expect("prepared TCP header");
                    for _ in 1..n {
                        let f = queue.dequeue().expect("TCP payload");
                        run.add_payload(&mut w, f.len(), self.lkey, f.data_phys());
                        rest.push(f);
                    }
                    blocks = Some(run.finish(&mut w, self.pc, self.sqn, self.lkey, frame.data_phys()));
                    groups += 1;
                    bulk += 1;
                    segments += n as u64;
                } else if tso != 0 && frame.tcp_segment() {
                    if let Some(mut run) = lso::Run::new(bytes, tso, self.lso_bytes, free) {
                        while queue.peek_segment().is_some_and(|b| run.accepts(b)) {
                            let next = queue.dequeue().expect("peeked segment");
                            run.add(&mut w, next.len(), self.lkey, next.data_phys());
                            rest.push(next);
                        }
                        if !rest.is_empty() {
                            blocks = Some(run.finish(&mut w, self.pc, self.sqn, self.lkey, frame.data_phys()));
                            groups += 1;
                            segments += 1 + rest.len() as u64;
                        }
                    }
                }
                let count = blocks.unwrap_or_else(|| {
                    let ordinary: &mut [u8; wqe::MAX] = (&mut w[..wqe::MAX]).try_into().unwrap();
                    let n = wqe::send(ordinary, self.pc, self.sqn, bytes, self.lkey, frame.data_phys());
                    if frame.needs_tcp_checksum() { wqe::tcp_checksum(ordinary); }
                    n
                });
                if frame.needs_tcp_checksum() { checksums += 1 + rest.len(); }
                for block in 0..count {
                    let at = (slot + block) % TX_SLOTS;
                    let start = block * wqe::WQEBB;
                    self.sq_buf.put_block(at, w[start..start + wqe::WQEBB].try_into().unwrap());
                }
                assert!(self.posted[slot].is_none());
                requests += 1;
                posted += 1 + rest.len() as u64;
                self.posted[slot] = Some(Posted { first: frame, rest, blocks: count as u16 });
                self.pc = self.pc.wrapping_add(count as u16);
                last = Some(u64::from_le_bytes(w[..8].try_into().unwrap()));
            } else {
                queue.done(frame);
            }
        }
        // PRM 7.4.3.1: publish the next free block once, then ring with
        // the first eight bytes of the last WQE, even across a wrap.
        if let Some(db) = last {
            dma_wmb();
            self.dbr.set_be32(DBR_SQ, u32::from(self.pc));
            self.dbr.set_be32(DBR_SQ + 4, u32::from(self.pc));
            dma_wmb();
            self.uar.region().write64(UAR_BF[self.bf], db);
            self.bf ^= 1;
        }
        // One TX lock serializes updates to these counters.
        let lane = &port.sent[self.lane];
        if !self.broken && queue.pending() {
            lane.stalls.store(lane.stalls.load(Relaxed).wrapping_add(1), Relaxed);
        }
        if bulk > 0 {
            lane.bulk.store(lane.bulk.load(Relaxed).wrapping_add(bulk), Relaxed);
        }
        if groups > 0 {
            lane.lso.store(lane.lso.load(Relaxed).wrapping_add(groups), Relaxed);
            lane.segments.store(lane.segments.load(Relaxed).wrapping_add(segments), Relaxed);
        }
        if posted > 0 {
            lane.requests.store(lane.requests.load(Relaxed).wrapping_add(requests), Relaxed);
            lane.frames.store(lane.frames.load(Relaxed).wrapping_add(posted), Relaxed);
            lane.bells.store(lane.bells.load(Relaxed).wrapping_add(1), Relaxed);
        }
        if completed != 0 {
            lane.completions.store(lane.completions.load(Relaxed).wrapping_add(completed), Relaxed);
        }
        if checksums > 0 {
            port.tx_offloaded.fetch_add(checksums, core::sync::atomic::Ordering::Relaxed);
        }
        if !self.broken && self.retired != self.pc {
            queue.request_reap();
        }
    }
}
