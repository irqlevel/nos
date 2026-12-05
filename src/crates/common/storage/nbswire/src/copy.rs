//! A joiner's copy of a set (plans/nbs.md, "How three are kept"; N9): the
//! one copy nbs-cs.ko runs and tests/fuzz/nbs's cluster target's cs's do. It has
//! no I/O of its own: what it sends is handed back, what is answered handed
//! in, and the store it copies into is lent to each call -- `step` and
//! `answer` are `async`, the store's operations awaited among the requests
//! the cs serves meanwhile (N12c); the copy itself is its driver's, one
//! call at a time.
//!
//! - **The set's chunks** a source holds, a page at a time
//!   (`Op::Holdings`), the source an active member of the set.
//! - **Each chunk pulled whole** (`Op::Pull`) into the store
//!   (`Store::copy_in`), where no client has written since the join began.
//!   A member back pulls whole only what it may have missed: a chunk the
//!   source last wrote after the version the member went down at, one at
//!   that version still open here, or one the member does not hold. A closed
//!   chunk at that version can be kept when its SHA-256 is the source's too.
//!   The others -- one it found open when its devices were taken in among
//!   them, its last writes lost -- it holds to the source's by SHA-256 all
//!   the same, copying only what differs: a hash finds what a power cut lost
//!   as it finds a write it missed. Taken out, it kept each chunk at the epoch
//!   it last knew, and a writer since taken over, its view as old, could
//!   write it there -- the members fenced against that writer refuse it,
//!   the member out was not fenced (found by tests/fuzz/nbs's cluster target,
//!   N9d). The hashes move the chunk's epoch on at the source, so that no
//!   writer of the map before the join writes it past them -- and closing
//!   it moves it on here (`Store::close_copy`), so that none writes it here
//!   once the join is done (N13).
//! - **A chunk pulled is held to the source's** by SHA-256 (`Op::Hashes`). A
//!   granule whose hashes differ is pulled again and held to the source's a
//!   sector at a time, the sectors a client has written since the join
//!   began left out -- a hash alone cannot leave them out, and a granule
//!   with one of them would go unchecked. A sector that differs is copied
//!   in and read back; one that does not read back as copied is a round,
//!   and past `ROUNDS_MAX` rounds the join is given up, and said. A chunk
//!   held to its source's is closed (`Store::close_copy`) -- or, one the
//!   source held open as it hashed it, kept open at its writer's
//!   generation, unless that writer has closed it here since: an open
//!   chunk's replicas may differ, and the mark is what has the next
//!   writer's reconcile make them the same, which the source taken out
//!   later would take with it (the review of 2026-11, its question 5).
//! - **What the source has not**: every chunk done, what this cs still
//!   holds of the set at an epoch before its join -- a chunk the source
//!   listed none of, which reads as zeros on the set's members -- dropped
//!   (`Store::drop_stale`). A member back kept a chunk a writer cut off with
//!   it had written there alone, and, made active, read it back where the
//!   others read zeros (found by the review of 2026-11).
//! - **Its end**: then `State::Done`, and the driver asks the joiner's mds
//!   to end the join.
//!
//! A refusal that says the set moved on, or that the join is not the
//! joiner's, stops it until its view is refreshed (`refresh`). A source
//! that fails, or is silent, is left for another of the set's active
//! members.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use ipcwire::bulk_id;
use nbscs::{ChunkRef, Device, Epoch, NbsCopyStage, SlotState, Store, Trace, GRANULE, SLOT};

use crate::{JoinView, Op, Refusal, Reply, Request, DATA_MAX, PAGE};

/// A pull's bytes.
const PULL: u32 = DATA_MAX;
/// Pulls in flight at once.
pub const WINDOW: usize = 4;
/// Chunks worked on at once.
pub const WORK_MAX: usize = 4;
/// How long a request is waited for before everything in flight is sent
/// again, and how many such waits in a row leave a source for another.
pub const ANSWER_NS: u64 = 2_000_000_000;
const SILENT_MAX: u32 = 3;
/// How long a refusal to be asked again later holds the copy back.
pub const AGAIN_NS: u64 = 200_000_000;
/// A copy that has had no answer it could use for this long is given up.
pub const STUCK_NS: u64 = 5 * 60 * 1_000_000_000;
/// The rounds of pulling again a chunk's granules that differ, at most.
pub const ROUNDS_MAX: u32 = 3;
/// A chunk's bytes, as a request's length; a sector of the smallest kind,
/// what a granule is held to its source's by.
const CHUNK: u32 = SLOT as u32;
const SECTOR: usize = nbscs::SECTOR as usize;

/// What the copy asks its driver to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
    /// Request `bytes` sent to the cs on host `host`.
    Send { host: String, bytes: Vec<u8> },
    /// A line said.
    Say(String),
}

/// Where the copy is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Copying,
    /// The set moved on, or the join may be over, or every source failed:
    /// nothing sent until its view is refreshed.
    Stale,
    /// Every chunk copied and held to its source's: the join's end to be
    /// asked.
    Done,
    /// Given up, and why.
    Failed(String),
}

/// What it has done.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Chunks copied and held to their source's; of them, chunks a member
    /// back held that its hashes found the source's.
    pub chunks: u64,
    pub kept: u64,
    pub bytes: u64,
    /// Granules pulled again for differing from the source's.
    pub again: u64,
    /// Chunks this cs held of the set from before the join that the source
    /// had not: dropped.
    pub dropped: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    List,
    Pull { chunk: u32, offset: u32, len: u32, version: u32 },
    /// A granule held to the source's a sector at a time.
    Verify { chunk: u32, offset: u32, len: u32, version: u32, rounds: u32 },
    Hashes { chunk: u32 },
}

impl Ask {
    fn chunk(&self) -> Option<u32> {
        match self {
            Ask::Pull { chunk, .. } | Ask::Verify { chunk, .. } | Ask::Hashes { chunk } => Some(*chunk),
            Ask::List => None,
        }
    }
}

#[derive(Clone, Copy)]
struct Sent {
    ask: Ask,
    at: u64,
    source: usize,
}

/// The chunk being copied.
struct Work {
    chunk: u32,
    incarnation: u32,
    volume: u32,
    source: usize,
    /// Pulled up to `next`; ranges to pull again; granules to hold to the
    /// source's, each with its rounds so far.
    next: u32,
    again: Vec<(u32, u32)>,
    verify: Vec<(u32, u32, u32)>,
    /// A chunk a member back holds: not pulled, held to the source's by
    /// its hashes.
    held: bool,
    /// Its hashes compared: the granules that differed held to the source's
    /// a sector at a time, and then it is closed.
    summed: bool,
    /// Its hashes asked.
    checking: bool,
    /// The source's hashes of the pulled granules.
    source_pulled: Vec<Option<[u8; 32]>>,
    /// The generation the source held it open at as it hashed it, if it
    /// did: kept open here at it as the copy closes it (`close_copy`).
    open: Option<u64>,
}

/// One join's copy.
pub struct Copy {
    view: JoinView,
    me: u32,
    source: usize,
    silent: u32,
    from: u32,
    listed: bool,
    page: VecDeque<(u32, u32, u32, u32)>,
    works: BTreeMap<u32, Work>,
    sent: BTreeMap<u64, Sent>,
    hold_until: u64,
    progress_at: u64,
    state: State,
    trace: Option<Arc<dyn Trace>>,
    pub stats: Stats,
}

/// The sectors of this cs's copy of chunk `c` at `offset` that differ from
/// `theirs`, those a client has written since the join began left out: read
/// into `mine`.
async fn differing<D: Device>(store: &Store<D>, c: ChunkRef, offset: u32, mine: &mut [u8], theirs: &[u8])
    -> Result<u64, nbscs::Error> {
    store.own_read(c, offset, mine).await?;
    Ok(mine.chunks(SECTOR).zip(theirs.chunks(SECTOR)).enumerate()
        .filter(|(k, (a, b))| a != b && !store.marked(&c, offset + (k * SECTOR) as u32, SECTOR as u32))
        .count() as u64)
}

/// The joiner fenced at every volume of join `view`'s set at its newest
/// writer's generation, durable, before its join's marks begin and again as
/// its view is refreshed (N13): false where one could not be had -- no room
/// in the fence table, a device failed -- the join not begun then, looked
/// at again next time. A writer taken over while this cs was out holds its
/// fence still; its view as new as the join, its writes would be taken
/// here alone -- unasked, at the epoch the copy moved the chunks on to --
/// the members its successor fenced refusing them.
pub async fn fence_for<D: Device>(store: &Store<D>, view: &JoinView) -> bool {
    for &(volume, generation) in &view.fences {
        if store.fence_of(volume) >= generation {
            continue;
        }
        if store.fence(volume, generation).await.is_err() {
            return false;
        }
    }
    true
}

impl Copy {
    /// The copy of join `view` by cs `me`, begun at `now`. The driver has
    /// fenced the store (`fence_for`) and had it mark the set's writes
    /// first (`Store::join`).
    pub fn new(view: JoinView, me: u32, now: u64) -> Copy {
        Copy { view, me, source: 0, silent: 0, from: 0, listed: false,
               page: VecDeque::new(), works: BTreeMap::new(), sent: BTreeMap::new(), hold_until: 0, progress_at: now,
               state: State::Copying, trace: None, stats: Stats::default() }
    }

    pub fn set(&self) -> u32 {
        self.view.set
    }

    fn trace_since(&self) -> u64 {
        self.trace.as_ref().filter(|t| t.copy_enabled()).map(|t| t.now()).unwrap_or(0)
    }

    fn trace_step(&self, chunk: u32, count: usize, stage: NbsCopyStage, since: u64) {
        if let Some(t) = self.trace.as_ref().filter(|t| t.copy_enabled()) {
            let source = if chunk == 0 {
                self.view.sources.get(self.source).map(|s| s.0).unwrap_or(0)
            } else {
                self.works.get(&chunk).and_then(|w| self.view.sources.get(w.source).map(|s| s.0)).unwrap_or(0)
            };
            t.copy(self.view.set, chunk, source, u32::try_from(count).unwrap_or(u32::MAX), stage, since);
        }
    }

    pub fn since(&self) -> u32 {
        self.view.since
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// Whether request `id` is one of this copy's in flight.
    pub fn sent(&self, id: u64) -> bool {
        self.sent.contains_key(&id)
    }

    /// The host of the source request `id` was sent to: whose answer alone
    /// is this copy's.
    pub fn source_host(&self, id: u64) -> Option<&str> {
        let sent = self.sent.get(&id)?;
        self.view.sources.get(sent.source).map(|(_, h)| h.as_str())
    }

    /// Whether the set's chunks have all been listed.
    pub fn listed(&self) -> bool {
        self.listed
    }

    /// A chunk being copied, if any is.
    pub fn working(&self) -> Option<u32> {
        self.works.keys().next().copied()
    }

    /// A chunk whose hashes are asked: pulled whole, its check to come.
    pub fn summing(&self) -> Option<u32> {
        self.works.values().find(|w| w.next >= CHUNK && !w.held && !w.summed).map(|w| w.chunk)
    }

    /// Its view refreshed -- the same join, the set's version now and its
    /// active members now: what was in flight is asked again at the new
    /// version.
    pub fn refresh(&mut self, view: JoinView) {
        self.view = view;
        self.requeue();
        if self.source >= self.view.sources.len() {
            self.source = 0;
        }
        for work in self.works.values_mut() {
            if work.source >= self.view.sources.len() {
                work.source = 0;
            }
        }
        if self.state == State::Stale && !self.view.sources.is_empty() {
            self.state = State::Copying;
        }
        self.trace_step(0, self.works.len(), NbsCopyStage::Refresh, 0);
    }

    /// What it asks now: each turn, and after an answer.
    pub async fn step<D: Device>(&mut self, store: &Store<D>, now: u64, next_id: &mut u64, out: &mut Vec<Out>) {
        if self.trace.is_none() {
            self.trace = store.tracer().cloned();
        }
        if !matches!(self.state, State::Copying | State::Stale) {
            return;
        }
        if now >= self.progress_at + STUCK_NS {
            self.fail("no answer it could use in five minutes".into(), out);
            return;
        }
        if self.state != State::Copying {
            return;
        }
        /* What in flight has not been answered in time: everything sent
           again, and a source silent too often left for another */
        if self.sent.values().any(|s| now >= s.at + ANSWER_NS) {
            self.silent += 1;
            self.requeue_late(now);
            if self.silent >= SILENT_MAX {
                self.next_source();
            }
        }
        if now < self.hold_until || self.state != State::Copying {
            return;
        }
        if self.works.len() < WORK_MAX {
            self.next_chunk(store);
        }
        if !self.listed && self.page.is_empty() && !self.sent.values().any(|s| s.ask == Ask::List) {
            let op = Op::Holdings { set: self.view.set, from: self.from, joiner: self.me,
                                    version: self.view.version, index: self.view.index };
            self.send(self.source, op, Ask::List, now, next_id, out);
        }
        if self.works.is_empty() {
            if self.listed && self.sent.is_empty() && self.sweep(store, out).await {
                self.trace_step(0, 0, NbsCopyStage::Done, 0);
                self.state = State::Done;
            }
            return;
        }
        /* One range per chunk in turn, so that every chunk makes progress:
           the window is shared, each chunk's requests keep their order. */
        let mut requests = Vec::new();
        let mut direct = Vec::new();
        let mut closing = None;
        for (&chunk, w) in self.works.iter_mut() {
            let pulls = self.sent.values().filter(|s| matches!(s.ask, Ask::Pull { .. } | Ask::Verify { .. })).count();
            if pulls >= WINDOW {
                break;
            }
            let idle = !self.sent.values().any(|s| s.ask.chunk() == Some(chunk));
            if idle && w.again.is_empty() && w.verify.is_empty() && w.next >= CHUNK {
                if w.summed {
                    closing.get_or_insert(chunk);
                    continue;
                }
                if !w.checking {
                    w.checking = true;
                    /* A full pull carries the source's hashes already;
                       the joiner's copy is still read back, rot included. */
                    if !w.held && w.source_pulled.iter().all(|h| h.is_some()) {
                        direct.push((chunk, w.source_pulled.iter().filter_map(|h| *h).collect::<Vec<_>>()));
                    } else {
                        let c = ChunkRef { chunk, incarnation: w.incarnation,
                                           epoch: Epoch { set: self.view.set, version: self.view.version } };
                        requests.push((w.source, Op::Hashes { chunk: c, joiner: self.me, index: self.view.index,
                                                             offset: 0, len: CHUNK }, Ask::Hashes { chunk }));
                    }
                    continue;
                }
            }
            let version = self.view.version;
            let (offset, len, ask) = if let Some((offset, len, rounds)) = w.verify.pop() {
                (offset, len, Ask::Verify { chunk, offset, len, version, rounds })
            } else if let Some((offset, len)) = w.again.pop() {
                (offset, len, Ask::Pull { chunk, offset, len, version })
            } else if w.next < CHUNK {
                let (offset, len) = (w.next, PULL.min(CHUNK - w.next));
                w.next += len;
                (offset, len, Ask::Pull { chunk, offset, len, version })
            } else {
                continue;
            };
            let c = ChunkRef { chunk, incarnation: w.incarnation, epoch: Epoch { set: self.view.set, version } };
            requests.push((w.source, Op::Pull { chunk: c, joiner: self.me, index: self.view.index, offset, len }, ask));
        }
        for (source, op, ask) in requests {
            self.send(source, op, ask, now, next_id, out);
        }
        for (chunk, hashes) in direct {
            self.check(store, chunk, &hashes, out).await;
        }
        if let Some(chunk) = closing {
            self.close(store, chunk, out).await;
        }
    }

    /// Request `id`'s answer, `reply`.
    pub async fn answer<D: Device>(&mut self, store: &Store<D>, id: u64, reply: &Reply<'_>, now: u64,
                                   out: &mut Vec<Out>) {
        /* A request sent again since, or of a source left: dropped */
        let Some(sent) = self.sent.remove(&id) else { return };
        if !matches!(self.state, State::Copying | State::Stale) {
            return;
        }
        self.silent = 0;
        if let Reply::Refused(why) = reply {
            self.refused(sent.ask, *why, now, out);
            return;
        }
        match (sent.ask, reply) {
            (Ask::List, Reply::Chunks(list)) => {
                self.progress_at = now;
                self.page.extend(list.iter().copied());
                match list.last() {
                    Some(&(c, ..)) if list.len() >= PAGE && c < u32::MAX => self.from = c + 1,
                    _ => self.listed = true,
                }
            }
            (Ask::Pull { chunk, offset, len, version }, Reply::Pulled { data: d, hashes, open })
                if d.len() == len as usize =>
            {
                let Some(w) = self.works.get(&chunk) else { return };
                let c = ChunkRef { chunk, incarnation: w.incarnation,
                                   epoch: Epoch { set: self.view.set, version } };
                match store.copy_in(w.volume, c, offset, d).await {
                    Ok(()) => {
                        let first = offset as usize / GRANULE as usize;
                        let Some(w) = self.works.get_mut(&chunk) else { return };
                        for (k, hash) in hashes.iter().enumerate() {
                            w.source_pulled[first + k] = Some(*hash);
                        }
                        w.open = w.open.or(*open);
                        self.progress_at = now;
                        self.stats.bytes += u64::from(len);
                    }
                    /* A client wrote the chunk here at a newer version: the
                       range pulled again once the view has it */
                    Err(nbscs::Error::Epoch { .. }) => {
                        self.again(chunk, offset, len);
                        self.state = State::Stale;
                    }
                    Err(nbscs::Error::NoMemory) => {
                        self.again(chunk, offset, len);
                        self.hold_until = now + AGAIN_NS;
                    }
                    Err(e) => self.fail(alloc::format!("chunk {} not copied in: {:?}", c.chunk, e), out),
                }
            }
            (Ask::Verify { chunk, offset, len, version, rounds }, Reply::Pulled { data: d, .. })
                if d.len() == len as usize =>
            {
                self.progress_at = now;
                self.verify(store, chunk, offset, d, version, rounds, out).await;
            }
            (Ask::Hashes { chunk }, Reply::Hashes { hashes: theirs, open }) => {
                self.progress_at = now;
                if let Some(w) = self.works.get_mut(&chunk) {
                    w.open = *open;
                }
                self.check(store, chunk, theirs, out).await;
            }
            /* An answer that is not the request's: the source left */
            _ => {
                self.requeue_one(sent.ask);
                out.push(Out::Say(alloc::format!("nbs-cs: set {}'s source answered a {:?} with another answer",
                                                 self.view.set, sent.ask)));
                self.next_source();
            }
        }
    }

    /* ---- its parts ---- */

    /// The next chunk of the page taken up: whether there was one.
    fn next_chunk<D: Device>(&mut self, store: &Store<D>) -> bool {
        let Some((chunk, incarnation, volume, written)) = self.page.pop_front() else { return false };
        let held = store.holding(chunk).is_some_and(|h| {
            h.incarnation == incarnation && h.volume == volume && h.state != SlotState::Lost
                && (written < self.view.until || (written == self.view.until && h.state == SlotState::Written))
        });
        let held = self.view.own && held;
        let source = if self.view.sources.is_empty() { 0 } else { chunk as usize % self.view.sources.len() };
        self.works.insert(chunk, Work { chunk, incarnation, volume, source, next: if held { CHUNK } else { 0 },
                                       again: Vec::new(), verify: Vec::new(), held, summed: false, checking: false,
                                       source_pulled: vec![None; (SLOT / u64::from(GRANULE)) as usize], open: None });
        self.trace_step(chunk, self.works.len(), NbsCopyStage::Work, 0);
        true
    }

    fn chunk_ref(&self, chunk: u32) -> ChunkRef {
        let incarnation = self.works.get(&chunk).map_or(0, |w| w.incarnation);
        ChunkRef { chunk, incarnation, epoch: Epoch { set: self.view.set, version: self.view.version } }
    }

    /// The chunk pulled held to the source's hashes `theirs`: closed where
    /// every granule no client has written is the same, those that are
    /// not pulled again.
    async fn check<D: Device>(&mut self, store: &Store<D>, chunk: u32, theirs: &[[u8; 32]], out: &mut Vec<Out>) {
        let since = self.trace_since();
        self.trace_step(chunk, 0, NbsCopyStage::CheckStart, 0);
        let c = self.chunk_ref(chunk);
        let mine = match store.own_hashes(c, 0, CHUNK).await {
            Ok(m) => m,
            Err(e) => return self.fail(alloc::format!("chunk {}'s copy not read back: {:?}", c.chunk, e), out),
        };
        if mine.len() != theirs.len() {
            return self.fail(alloc::format!("chunk {}: {} hashes from the source, {} here", c.chunk, theirs.len(),
                                            mine.len()), out);
        }
        let differ: Vec<(u32, u32, u32)> = mine.iter().zip(theirs.iter()).enumerate()
            .filter(|(_, (a, b))| a != b).map(|(k, _)| (k as u32 * GRANULE, GRANULE, 0)).collect();
        self.trace_step(chunk, differ.len(), NbsCopyStage::CheckDone, since);
        let Some(w) = self.works.get_mut(&chunk) else { return };
        w.summed = true;
        if differ.is_empty() {
            if w.held {
                self.stats.kept += 1;
            }
            self.close(store, chunk, out).await;
            return;
        }
        /* Held to the source's a sector at a time, and then closed */
        w.verify = differ;
    }

    /// What this cs holds of the set at an epoch before its join, dropped as
    /// the copy ends: every chunk the copy took it moved on to the join's
    /// epoch, and a client writes the joiner at that epoch or after, so what
    /// is left before it the source listed none of. Whether it was done.
    async fn sweep<D: Device>(&mut self, store: &Store<D>, out: &mut Vec<Out>) -> bool {
        let (set, since) = (self.view.set, self.view.since);
        let mut from = 0u32;
        loop {
            let page = store.stale_in(set, since, from, PAGE);
            let Some(&last) = page.last() else { return true };
            for &c in &page {
                match store.drop_stale(c, set, since).await {
                    Ok(true) => self.stats.dropped += 1,
                    Ok(false) => {}
                    Err(e) => {
                        self.fail(alloc::format!("chunk {}, the source's none, not dropped: {:?}", c, e), out);
                        return false;
                    }
                }
            }
            if page.len() < PAGE || last == u32::MAX {
                return true;
            }
            from = last + 1;
        }
    }

    /// The chunk copied and held to its source's: closed -- or kept open at
    /// the generation the source held it open at -- and the next one.
    async fn close<D: Device>(&mut self, store: &Store<D>, chunk: u32, out: &mut Vec<Out>) {
        let since = self.trace_since();
        self.trace_step(chunk, 0, NbsCopyStage::CloseStart, 0);
        let c = self.chunk_ref(chunk);
        let open = self.works.get(&chunk).and_then(|w| w.open);
        if let Err(e) = store.close_copy(c, open).await {
            return self.fail(alloc::format!("chunk {}'s copy not closed: {:?}", c.chunk, e), out);
        }
        self.trace_step(chunk, 0, NbsCopyStage::CloseDone, since);
        self.stats.chunks += 1;
        self.works.remove(&chunk);
    }

    /// A granule of the chunk at `offset` held to the source's data `theirs`
    /// a sector at a time, those a client has written since the join began
    /// left out: one that differs copied in and read back. One that does not
    /// read back as copied is a round, asked again; past `ROUNDS_MAX`, the
    /// join is given up.
    async fn verify<D: Device>(&mut self, store: &Store<D>, chunk: u32, offset: u32, theirs: &[u8], version: u32,
                               rounds: u32, out: &mut Vec<Out>) {
        let Some(w) = self.works.get(&chunk) else { return };
        let volume = w.volume;
        let c = ChunkRef { chunk, incarnation: w.incarnation, epoch: Epoch { set: self.view.set, version } };
        let mut mine = Vec::new();
        if mine.try_reserve_exact(theirs.len()).is_err() {
            self.verify_again(chunk, offset, theirs.len() as u32, rounds);
            return;
        }
        mine.resize(theirs.len(), 0);
        let before = match differing(store, c, offset, &mut mine, theirs).await {
            Ok(n) => n,
            Err(e) => return self.fail(alloc::format!("chunk {}'s copy not read back: {:?}", c.chunk, e), out),
        };
        if before == 0 {
            return;
        }
        self.stats.again += before;
        match store.copy_in(volume, c, offset, theirs).await {
            Ok(()) => {}
            /* A client wrote the chunk here at a newer version: held again
               once the view has it */
            Err(nbscs::Error::Epoch { .. }) => {
                self.verify_again(chunk, offset, theirs.len() as u32, rounds);
                self.state = State::Stale;
                return;
            }
            Err(nbscs::Error::NoMemory) => {
                self.verify_again(chunk, offset, theirs.len() as u32, rounds);
                return;
            }
            Err(e) => return self.fail(alloc::format!("chunk {} not copied in again: {:?}", c.chunk, e), out),
        }
        match differing(store, c, offset, &mut mine, theirs).await {
            Ok(0) => {}
            Ok(n) if rounds + 1 >= ROUNDS_MAX => {
                self.fail(alloc::format!("chunk {}: {} sectors at {} do not read back as copied, {} times", c.chunk,
                                         n, offset, ROUNDS_MAX), out);
            }
            Ok(_) => self.verify_again(chunk, offset, theirs.len() as u32, rounds + 1),
            Err(e) => self.fail(alloc::format!("chunk {}'s copy not read back: {:?}", c.chunk, e), out),
        }
    }

    fn verify_again(&mut self, chunk: u32, offset: u32, len: u32, rounds: u32) {
        if let Some(w) = self.works.get_mut(&chunk) {
            w.verify.push((offset, len, rounds));
        }
    }

    fn refused(&mut self, ask: Ask, why: Refusal, now: u64, out: &mut Vec<Out>) {
        self.requeue_one(ask);
        match why {
            /* The set moved on, or the join is over: the view refreshed */
            Refusal::Epoch { .. } | Refusal::NotTheJoiner => self.state = State::Stale,
            Refusal::Behind { .. } | Refusal::NotReady | Refusal::NoMds => self.hold_until = now + AGAIN_NS,
            /* The chunk freed, or its number another's now: nothing to copy --
               and its asks still in flight dropped, so that their answers are
               of none: taken for the next chunk's, a late refusal dropped that
               one too, and a late pull's data would be written into it (found
               by tests/fuzz/nbs's cluster target, N10c: the source's garbage pass
               freed a chunk a copy-up had left, under the join) */
            Refusal::NotHeld | Refusal::StaleChunk { .. } if ask != Ask::List => {
                self.progress_at = now;
                if let Some(chunk) = ask.chunk() {
                    self.works.remove(&chunk);
                    self.sent.retain(|_, s| s.ask.chunk() != Some(chunk));
                }
            }
            _ => {
                out.push(Out::Say(alloc::format!("nbs-cs: set {}'s source refused the copy: {}", self.view.set,
                                                 why.says())));
                self.next_source();
            }
        }
    }

    fn again(&mut self, chunk: u32, offset: u32, len: u32) {
        if let Some(w) = self.works.get_mut(&chunk) {
            w.again.push((offset, len));
        }
    }

    /// An ask not answered put back, to be asked again.
    fn requeue_one(&mut self, ask: Ask) {
        match ask {
            Ask::Pull { chunk, offset, len, .. } => self.again(chunk, offset, len),
            Ask::Verify { chunk, offset, len, rounds, .. } => self.verify_again(chunk, offset, len, rounds),
            Ask::Hashes { chunk } => {
                if let Some(w) = self.works.get_mut(&chunk) {
                    w.checking = false;
                }
            }
            Ask::List => {}
        }
    }

    /// Everything in flight put back.
    fn requeue(&mut self) {
        for (_, s) in core::mem::take(&mut self.sent) {
            self.requeue_one(s.ask);
        }
    }

    /// Only the requests whose answers are late put back.
    fn requeue_late(&mut self, now: u64) {
        let late: Vec<Ask> = self.sent.values().filter(|s| now >= s.at + ANSWER_NS).map(|s| s.ask).collect();
        self.sent.retain(|_, s| now < s.at + ANSWER_NS);
        for ask in late {
            self.requeue_one(ask);
        }
    }

    /// The next of the set's active members as the source; past the last,
    /// the view refreshed first.
    fn next_source(&mut self) {
        self.silent = 0;
        self.requeue();
        self.source += 1;
        for work in self.works.values_mut() {
            work.source += 1;
            if work.source >= self.view.sources.len() {
                work.source = 0;
            }
        }
        if self.source >= self.view.sources.len() {
            self.source = 0;
            self.state = State::Stale;
        }
        self.trace_step(0, self.works.len(), NbsCopyStage::Source, 0);
    }

    fn fail(&mut self, why: String, out: &mut Vec<Out>) {
        self.trace_step(0, 0, NbsCopyStage::Fail, 0);
        out.push(Out::Say(alloc::format!("nbs-cs: the join of set {} given up: {}", self.view.set, why)));
        self.sent.clear();
        self.state = State::Failed(why);
    }

    fn send(&mut self, source: usize, op: Op<'_>, ask: Ask, now: u64, next_id: &mut u64, out: &mut Vec<Out>) {
        let Some((_, host)) = self.view.sources.get(source) else {
            self.state = State::Stale;
            return;
        };
        let key = match &op {
            Op::Pull { chunk, .. } | Op::Hashes { chunk, .. } => u64::from(chunk.chunk),
            Op::Holdings { set, .. } => u64::from(*set),
            _ => 0,
        };
        let id = bulk_id(*next_id, key);
        *next_id = id + 1;
        let bytes = Request { id, volume: 0, generation: 0, op }.encode();
        self.sent.insert(id, Sent { ask, at: now, source });
        out.push(Out::Send { host: host.clone(), bytes });
    }
}
