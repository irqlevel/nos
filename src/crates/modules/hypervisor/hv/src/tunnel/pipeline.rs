//! Two bounded queues. Workers prepare batches independently. A single
//! consumer on each side submits them in order so parallel completion never
//! reorders a TCP stream or moves the receive window ahead of an older job.

use super::*;
use super::ordered::Ordered;
use kcore::sync::Event;
use kcore::task::{self, TaskHandle};

const GROUP: usize = 32;
const MAX_SEGMENTS: usize = 64;
const TX_DEPTH: usize = 24;
const RX_DEPTH: usize = 80;
// Four receive workers can have a run of completed jobs queued behind
// one unscheduled worker. Keep the extra scratch space off small hosts.
const RX_BURST_DEPTH: usize = 128;
const _: () = assert!(TX_DEPTH * MAX_SEGMENTS < vnetwire::WINDOW as usize);
const MAX_WORKERS: usize = 8;

trait Job: Sized + Send + 'static {
    const DEPTH: usize;
    const BURST_DEPTH: usize = Self::DEPTH;
    fn new() -> Option<Self>;
    fn prepare(&mut self, tunnel: &Tunnel);
    fn finish(&mut self, tunnel: &Tunnel, gro: &mut Option<crate::net::GroBatch>);
}

struct Inner<J> {
    queue: Ordered<J>,
    waiting: u32,
    consumer: bool,
}

struct Pipe<J> {
    // Poll these hints while active instead of having all idle workers
    // contend for the queue lock. The locked recheck is mandatory before
    // parking so a submit between the hint and the wait cannot be lost.
    work: AtomicBool,
    result: AtomicBool,
    inner: IrqSpinLock<Inner<J>>,
    ready: Vec<Event>,
    depth: usize,
    finished: Event,
    submitted: AtomicU64,
    completed: AtomicU64,
}

impl<J: Job> Pipe<J> {
    fn new(workers: usize) -> Option<Arc<Self>> {
        let mut ready = Vec::new();
        ready.try_reserve_exact(workers).ok()?;
        for _ in 0..workers {
            ready.push(Event::new()?);
        }
        let mut depth = if workers >= 4 { J::BURST_DEPTH } else { J::DEPTH };
        let queue = Ordered::new(depth, J::new).or_else(|| {
            if depth == J::DEPTH { return None; }
            depth = J::DEPTH;
            Ordered::new(depth, J::new)
        })?;
        let inner = Inner { queue, waiting: 0, consumer: false };
        Some(Arc::new(Self {
            work: AtomicBool::new(false), result: AtomicBool::new(false),
            inner: IrqSpinLock::new(inner), ready, depth, finished: Event::new()?,
            submitted: AtomicU64::new(0), completed: AtomicU64::new(0),
        }))
    }

    fn take(&self) -> Option<J> {
        self.inner.lock().queue.take()
    }

    fn submit(&self, job: J) {
        let wake = {
            let mut s = self.inner.lock();
            s.queue.submit(job);
            self.work.store(true, Ordering::Release);
            let i = s.waiting.trailing_zeros();
            s.waiting &= s.waiting.wrapping_sub(1);
            i as usize
        };
        self.submitted.fetch_add(1, Ordering::Relaxed);
        if let Some(event) = self.ready.get(wake) {
            event.signal();
        }
    }

    fn process((pipe, tunnel, worker): (Arc<Self>, Arc<Tunnel>, usize)) {
        let mut gro = if worker == pipe.ready.len() { crate::net::GroBatch::new() } else { None };
        let mut last = 0;
        while !task::stopping() {
            let consumer = worker == pipe.ready.len();
            let now = kcore::time::boot_time_ns();
            let park = now.saturating_sub(last) >= 50_000;
            let hint = if consumer { &pipe.result } else { &pipe.work };
            if !park && !hint.load(Ordering::Acquire) {
                core::hint::spin_loop();
                continue;
            }
            let item = {
                let mut s = pipe.inner.lock();
                if consumer {
                    let job = s.queue.next();
                    pipe.result.store(s.queue.has_result(), Ordering::Release);
                    s.consumer = job.is_none() && park;
                    job.map(|j| (0, j))
                } else {
                    let job = s.queue.claim();
                    pipe.work.store(s.queue.has_work(), Ordering::Release);
                    s.waiting &= !(1 << worker);
                    if job.is_none() && park {
                        s.waiting |= 1 << worker;
                    }
                    job
                }
            };
            let Some((index, mut job)) = item else {
                if park {
                    let event = if consumer { &pipe.finished } else { &pipe.ready[worker] };
                    event.wait_for(Duration::from_millis(100));
                } else {
                    core::hint::spin_loop();
                }
                continue;
            };
            if consumer {
                job.finish(&tunnel, &mut gro);
                pipe.inner.lock().queue.recycle(job);
                pipe.completed.fetch_add(1, Ordering::Relaxed);
            } else {
                job.prepare(&tunnel);
                let wake = {
                    let mut s = pipe.inner.lock();
                    if s.queue.complete(index, job) {
                        pipe.result.store(true, Ordering::Release);
                        s.consumer
                    } else {
                        false
                    }
                };
                if wake {
                    pipe.finished.signal();
                }
            }
            last = kcore::time::boot_time_ns();
        }
    }

    fn start(self: &Arc<Self>, crew: &mut Crew, tunnel: &Arc<Tunnel>, cpus: kcore::cpu::CpuSet,
             worker: &str, consumer: &str) -> Option<()> {
        for i in 0..=self.ready.len() {
            let name = if i == self.ready.len() { consumer } else { worker };
            let ctx = (self.clone(), tunnel.clone(), i);
            crew.tasks.push(task::spawn_on_with(name, cpus, ctx, Self::process)?);
        }
        Some(())
    }

    fn wake(&self) {
        self.finished.signal();
        for e in &self.ready {
            e.signal();
        }
    }
}

struct Tx {
    data: Vec<u8>,
    layout: Option<hv::offload::Tcp4>,
    peer: Option<SendPeer>,
    vni: u32,
    count: usize,
    batch: Box<SendBatch>,
}

impl Job for Tx {
    const DEPTH: usize = TX_DEPTH;

    fn new() -> Option<Self> {
        let mut data = Vec::new();
        data.try_reserve_exact(hv::offload::MAX_SEND).ok()?;
        Some(Self { data, layout: None, peer: None, vni: 0, count: 0, batch: SendBatch::try_boxed()? })
    }

    fn prepare(&mut self, tunnel: &Tunnel) {
        let Some(peer) = self.peer.take() else { return };
        let generation = self.batch.generation;
        if generation != tunnel.generation.load(Ordering::Acquire) {
            tunnel.counts.no_hop.fetch_add(self.count as u64, Ordering::Relaxed);
            return;
        }
        // A private batch holds this entire send. prepare() never hands
        // frames to the NIC here. Only the ordered consumer may flush them.
        self.batch.nic = Some(peer.nic);
        self.batch.room = SEND_BATCH;
        for index in 0..self.count {
            let packet = match self.layout {
                Some(layout) => OutPacket::Tcp4 { frame: &self.data, layout, index },
                None => OutPacket::Ip(&self.data),
            };
            tunnel.send_to_gather(peer, index, Kind::PortToPort, self.vni, packet, &mut self.batch, generation);
        }
    }

    fn finish(&mut self, tunnel: &Tunnel, _: &mut Option<crate::net::GroBatch>) {
        while !self.batch.frames.is_empty() {
            let generation = tunnel.generation.load(Ordering::Acquire);
            self.batch.finish(&tunnel.counts, generation);
            if self.batch.stale || task::stopping() {
                tunnel.counts.no_hop.fetch_add(self.batch.frames.len() as u64, Ordering::Relaxed);
                self.batch.frames.clear();
                self.batch.stale = false;
                break;
            }
            if !self.batch.frames.is_empty() {
                task::sleep_ms(1);
            }
        }
        self.batch.bytes = 0;
        self.batch.id = 0;
        self.batch.nic = None;
    }
}

// A candidate run contains only segments with identical L2/L3/L4
// addresses, peer and network. Keep the original frames through admission.
// If any segment fails the second window check, use only the admitted
// originals. A candidate never reaches the switch before this check.
struct Run {
    first: usize,
    end: usize,
    start: usize,
    len: usize,
    layout: hv::offload::Tcp4,
}

pub(super) struct Rx {
    frames: Vec<NetFrame>,
    envelopes: Vec<(NetFrame, Envelope, Lookup)>,
    opened: Vec<Opened>,
    original: Vec<u8>,
    runs: Vec<Run>,
    data: Vec<u8>,
}

impl Rx {
    fn segment(&mut self, i: usize) -> Option<(u64, u32, &[u8])> {
        let info = self.opened.get(i)?;
        if info.header.kind != Kind::PortToPort || info.packet.len() < IP_HDR_LEN {
            return None;
        }
        let buf = &mut self.original[info.packet.start - ETH_HDR_LEN..info.packet.end];
        let packet = &buf[ETH_HDR_LEN..];
        let to = crate::net::vnet_mac(ip::dst(packet));
        let from = crate::net::vnet_mac(ip::src(packet));
        eth::write(buf, &to, &from, ETH_TYPE_IP);
        Some((info.node, info.header.network, buf))
    }

    fn collect(&mut self) {
        use hv::offload::{finish_gro, gro_appendable, gro_last, parse_gro};
        let mut i = 0;
        // Move the scratch space out so a borrowed frame and the buffer
        // are independent. At most GROUP ordinary frames can be appended.
        let mut data = core::mem::take(&mut self.data);
        data.clear();
        self.runs.clear();
        while i + 1 < self.opened.len() {
            let first = i;
            i += 1;
            let Some((node, vni, frame)) = self.segment(first) else { continue };
            let Some(part) = parse_gro(frame) else { continue };
            if gro_last(part.flags) {
                continue;
            }
            let layout = part.layout;
            let mut flags = part.flags;
            let mut seq = part.sequence.wrapping_add(part.payload.len() as u32);
            let mut id = part.id.wrapping_add(1);
            let start = data.len();
            data.extend_from_slice(frame);
            while let Some((other, network, frame)) = self.segment(i) {
                if node != other || network != vni {
                    break;
                }
                let Some(next) = parse_gro(frame) else { break };
                if data.len() - start + next.payload.len() > hv::offload::MAX_SEND
                    || !gro_appendable(&data[start..], layout, frame, &next, seq, id)
                {
                    break;
                }
                data.extend_from_slice(next.payload);
                i += 1;
                flags = next.flags;
                if gro_last(flags) || next.payload.len() != layout.mss() {
                    break;
                }
                seq = seq.wrapping_add(next.payload.len() as u32);
                id = id.wrapping_add(1);
            }
            if i > first + 1 && finish_gro(&mut data[start..], layout, flags) {
                self.runs.push(Run { first, end: i, start, len: data.len() - start, layout });
            } else {
                data.truncate(start);
            }
        }
        self.data = data;
    }
}

impl Job for Rx {
    const DEPTH: usize = RX_DEPTH;
    const BURST_DEPTH: usize = RX_BURST_DEPTH;

    fn new() -> Option<Self> {
        let mut frames = Vec::new();
        let mut envelopes = Vec::new();
        envelopes.try_reserve_exact(GROUP).ok()?;
        let mut opened = Vec::new();
        let mut original = Vec::new();
        opened.try_reserve_exact(GROUP).ok()?;
        // A retained frame is at most 2048 bytes, including the envelope.
        original.try_reserve_exact(GROUP * 2048).ok()?;
        let mut runs = Vec::new();
        let mut data = Vec::new();
        frames.try_reserve_exact(GROUP).ok()?;
        runs.try_reserve_exact(GROUP / 2).ok()?;
        data.try_reserve_exact(GROUP * hv::offload::MAX_FRAME).ok()?;
        Some(Self { frames, envelopes, opened, original, runs, data })
    }

    fn prepare(&mut self, tunnel: &Tunnel) {
        // Release frame references in the workers. The consumer only
        // visits contiguous storage and has no per-packet pool traffic.
        self.original.clear();
        self.opened.clear();
        for frame in self.frames.drain(..) {
            if let Some(env) = tunnel.envelope(&frame) {
                self.envelopes.push((frame, env, Err(false)));
            }
        }
        // One lock per group. No frame access, authentication, logging or
        // release under it. The consumer still admits each counter once.
        {
            let peers = tunnel.peers.lock();
            for (_, env, found) in &mut self.envelopes {
                *found = Tunnel::lookup(&peers, env);
            }
        }
        for (mut frame, env, found) in self.envelopes.drain(..) {
            let Some(mut info) = tunnel.authenticate(&mut frame, env, found) else { continue };
            let start = self.original.len() + ETH_HDR_LEN;
            let end = start + info.packet.len();
            if end > self.original.capacity() {
                tunnel.counts.no_room.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            self.original.resize(start, 0);
            self.original.extend_from_slice(&frame.data()[info.packet]);
            info.packet = start..end;
            self.opened.push(info);
        }
        self.collect();
    }

    fn finish(&mut self, tunnel: &Tunnel, gro: &mut Option<crate::net::GroBatch>) {
        let mut accepted = [false; GROUP];
        let mut count = 0;
        let mut plain_ok = 0;
        {
            let mut peers = tunnel.peers.lock();
            for (info, ok) in self.opened.iter().zip(&mut accepted) {
                *ok = Tunnel::admit(&mut peers, info.node, &info.header);
                count += u64::from(*ok);
                if *ok && info.plain {
                    plain_ok += 1;
                }
            }
        }
        tunnel.counts.received.fetch_add(count, Ordering::Relaxed);
        if plain_ok != 0 {
            tunnel.counts.plain_received.fetch_add(plain_ok, Ordering::Relaxed);
        }
        let mut runs = self.runs.iter().peekable();
        let mut skip = 0;
        for (i, info) in self.opened.drain(..).enumerate() {
            if i < skip {
                continue;
            }
            let candidate = runs.next_if(|r| r.first == i);
            if !accepted[i] {
                tunnel.duplicate(&info);
                continue;
            }
            if let Some(run) = candidate {
                if accepted[i..run.end].iter().all(|ok| *ok) {
                    if let Some(g) = gro.as_mut() {
                        tunnel.switch.finish_tunnel_batch(g);
                    }
                    let data = &self.data[run.start..run.start + run.len];
                    let src = ip::src(&data[ETH_HDR_LEN..]);
                    let vni = info.header.network;
                    if tunnel.elsewhere(vni, src) == Some(info.node)
                        && tunnel.switch.from_tunnel_whole(vni, data, run.layout)
                    {
                        skip = run.end;
                        continue;
                    }
                }
            }
            tunnel.accepted(&self.original, info, gro.as_mut());
        }
        if let Some(g) = gro {
            tunnel.switch.finish_tunnel_batch(g);
        }
    }
}

pub(super) struct Pair {
    tx: Arc<Pipe<Tx>>,
    rx: Arc<Pipe<Rx>>,
    node: usize,
    over: AtomicU64,
}

impl Pair {
    pub fn room(&self) -> bool {
        self.tx.inner.lock().queue.available() > 1
    }

    pub fn send(&self, peer: SendPeer, generation: u64, vni: u32, data: &[u8],
                layout: Option<hv::offload::Tcp4>, count: usize) -> bool {
        if count > MAX_SEGMENTS || data.len() > hv::offload::MAX_SEND {
            return false;
        }
        let Some(mut job) = self.tx.take() else { return false };
        job.data.clear();
        job.data.extend_from_slice(data);
        job.layout = layout;
        job.vni = vni;
        job.peer = Some(peer);
        job.count = count;
        job.batch.generation = generation;
        self.tx.submit(job);
        true
    }

    pub fn receive(self: &Arc<Self>, slot: &mut Option<Pending>, frame: Lent<'_>) {
        if slot.is_none() {
            let Some(job) = self.rx.take() else {
                self.over.fetch_add(1, Ordering::Relaxed);
                return;
            };
            *slot = Some(Pending(self.clone(), job));
        }
        let Some(p) = slot else { return };
        p.1.frames.push(frame.retain());
        if p.1.frames.len() == GROUP {
            submit(slot);
        }
    }

    pub fn report(&self, out: &mut dyn Write) {
        let load = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let _ = writeln!(out, "  workers {} each way on node {}, tx batches {}/{}, rx batches {}/{}, rx full {}, rx depth {}",
            self.tx.ready.len(), self.node, load(&self.tx.completed), load(&self.tx.submitted),
            load(&self.rx.completed), load(&self.rx.submitted), load(&self.over), self.rx.depth);
    }
}

pub(super) struct Pending(Arc<Pair>, Rx);

pub(super) fn submit(slot: &mut Option<Pending>) {
    if let Some(Pending(pair, job)) = slot.take() {
        pair.rx.submit(job);
    }
}

/// Held by the tunnel's task alone. No worker holds its own join handle.
/// A failed start stops and joins the workers already made.
pub(super) struct Crew {
    pair: Arc<Pair>,
    tasks: Vec<TaskHandle>,
}

impl Crew {
    pub fn start(tunnel: &Arc<Tunnel>, cpu: u32) -> Option<Self> {
        let node = kcore::numa::cpu_node(cpu);
        let cpus = kcore::numa::node_cpus(node) & kcore::cpu::online_mask();
        let workers = (cpus.count_ones() as usize / 4).min(MAX_WORKERS);
        if workers < 2 {
            return None;
        }
        let pair = Arc::new(Pair { node, tx: Pipe::new(workers)?, rx: Pipe::new(workers)?,
                                  over: AtomicU64::new(0) });
        let mut crew = Self { pair: pair.clone(), tasks: Vec::new() };
        crew.tasks.try_reserve_exact(2 * (workers + 1)).ok()?;
        pair.tx.start(&mut crew, tunnel, cpus, "hv/seal", "hv/submit")?;
        pair.rx.start(&mut crew, tunnel, cpus, "hv/open", "hv/deliver")?;
        *tunnel.pipeline.lock() = Some(pair);
        Some(crew)
    }
}

impl Drop for Crew {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.request_stop();
        }
        self.pair.tx.wake();
        self.pair.rx.wake();
    }
}

// The host-side model can complete batches in the exact opposite order
// from submission, without depending on the host's thread scheduling.
#[cfg(test)]
impl Tunnel {
    pub(crate) fn model_workers(&self) {
        let pair = Pair {
            tx: Pipe::new(2).unwrap(), rx: Pipe::new(2).unwrap(),
            node: 0, over: AtomicU64::new(0),
        };
        *self.pipeline.lock() = Some(Arc::new(pair));
    }

    pub(crate) fn model_finish(&self) -> (usize, usize) {
        fn reverse<J: Job>(q: &Pipe<J>, tunnel: &Tunnel) -> usize {
            let mut list = Vec::new();
            while let Some(item) = q.inner.lock().queue.claim() {
                list.push(item);
            }
            let n = list.len();
            for (i, mut job) in list.into_iter().rev() {
                job.prepare(tunnel);
                q.inner.lock().queue.complete(i, job);
            }
            let mut gro = crate::net::GroBatch::new();
            loop {
                let item = q.inner.lock().queue.next();
                let Some(mut job) = item else { break };
                job.finish(tunnel, &mut gro);
                q.inner.lock().queue.recycle(job);
            }
            assert_eq!(q.inner.lock().queue.available(), J::DEPTH);
            n
        }
        let pair = self.pipeline.lock().clone().unwrap();
        (reverse(&pair.tx, self), reverse(&pair.rx, self))
    }
}
