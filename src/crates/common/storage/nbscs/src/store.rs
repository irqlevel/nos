//! A cs's devices and the chunks on them: the engine nbs-cs.ko runs, each
//! request checked and done against the devices of `format.rs`.
//!
//! What it holds to:
//! - **A fence is durable before it is answered**, on every device of the
//!   cs: a request of an older generation of the volume is refused, after a
//!   crash too.
//! - **An open mark is durable before the first write of a generation** to
//!   a chunk: after a crash, every chunk whose replicas may differ says
//!   open.
//! - **A chunk is held by its number and its incarnation**: a slot of the
//!   chunk its number was before is never written or read for the chunk it
//!   is now, and is freed at the new one's first write.
//! - **A slot is zeros before a chunk takes it**: what was freed is never
//!   read through another chunk.
//! - **A close is durable only after the chunk's data is**: it flushes
//!   first.
//! - **A record whose two copies are both bad is lost**, its slot never
//!   used again, and said.
//! - **A pull moves the chunk's epoch on, durable, before it reads** (N9):
//!   a write of the epoch before is refused here from then on.
//! - **A copy writes no sector a client has** since the join of its set
//!   began: those are marked first, and a copy into a set not joined is
//!   refused.
//! - **Another volume's chunk is read or written only once the host's mds
//!   vouches** that the volume's map names it (N10): a snapshot's or a
//!   clone's map shares the chunks of what it was made of. Written, it is
//!   the writer's volume's from then on, as a reconcile looks for it.
//! - **A chunk the cs does not hold is read as zeros only once the host's
//!   mds vouches** that the volume's map names it (N10): one freed since --
//!   a copy-up done, the old chunk named by no map -- is not a chunk never
//!   written, and a read of it on its way from before is refused.
//! - **A copy-up's chunk is durable before it is answered** (N10), its data
//!   before its record, and never written over once held: what a client
//!   wrote to it since is kept.
//!
//! Its operations are `async fn`s over an asynchronous device (N12): each
//! read, write and flush a future of the device's, the store's tables in
//! cells borrowed between two awaits and never across one, so that the
//! operations of many requests may be in flight at once on one task. Over
//! a device that answers at once, an operation ends at its first poll
//! (`now`). Those in flight together are held to these:
//! - **Turns** (`turns.rs`): a chunk's requests one at a time, in the order
//!   they came; a volume's together, and its fence alone -- after every
//!   request of the volume before it, before every one after, so that no
//!   request of an older generation is done once a newer one's fence is
//!   answered.
//! - **Commit rounds**: a record or a fence changed marks its page; a round
//!   writes copy A of every page marked, on every device, flushes, then
//!   copy B, flushed -- never both copies of a page in flight -- and every
//!   request whose page it took is answered once it is done: the opens,
//!   closes and frees that came together made durable by one write of each
//!   copy and two flushes.
//! - **Counted flushes**: a flush covers what was done before it began --
//!   each device counts its data writes done, and a flush the count it
//!   began at -- so a close, a copy's end or a client's flush waits for a
//!   flush begun after the writes it needs, joining one in flight that did.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::rc::Rc;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::future::poll_fn;
use core::task::Poll;

use nbsmeta::Pieces;

use crate::device::{Device, IoError};
use crate::format::*;
use crate::trace::{self, NbsCsStepStage, Trace};
use crate::turns::Turns;
use crate::{COPY_PIECE, GRANULE, PAGE, SECTOR, SLOT};

/// Why a request was not done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The volume is fenced at a newer generation: this attach is not the
    /// newest.
    Fenced { generation: u64 },
    /// Not fenced at this generation yet -- at `generation`, 0 for none: the
    /// client fences first.
    NotFenced { generation: u64 },
    /// The chunk's number is a newer chunk's here: the request is of the
    /// chunk it was.
    StaleChunk { incarnation: u32 },
    /// The cs knows the chunk at another epoch: one to be checked with its
    /// host's mds.
    Epoch { known: Epoch },
    /// A chunk this cs does not hold, or another volume's (N10): checked
    /// with its host's mds first.
    Unverified,
    /// Every device that takes new chunks is full.
    NoRoom,
    /// Past the chunk, not whole sectors of the device, empty, or a volume
    /// or generation of 0.
    Bad,
    /// The device the chunk is on failed, or its slot's record was lost.
    Failed,
    /// The device failed under this request: every request of its from now
    /// on is refused.
    Io,
    /// A chunk the cs does not hold: a pull's, or a sum's (N9).
    NotHeld,
    /// No memory for what the request needs: asked again.
    NoMemory,
    /// As many fences as a cs keeps.
    TooManyFences,
}

/// A chunk as a request names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkRef {
    pub chunk: u32,
    pub incarnation: u32,
    pub epoch: Epoch,
}

/// Why a device was not taken into the cs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// No superblock, and zeros in its place: to be formatted.
    Blank,
    /// No superblock, and zeros in its place, on a device the metadata has a
    /// format of: wiped or rotten, what it held lost -- never formatted
    /// again unasked. Formatted, it served its replicas as zeros where they
    /// held data, and nothing said a thing (the review of 2026-11).
    Lost,
    /// This cs's device, at another format than the metadata has: formatted
    /// again since, or an old copy of it -- left as it is.
    OtherFormat(u64),
    /// An NBS device, but of another cluster, cs or device number.
    Foreign(Identity),
    /// Something that is not NBS's, or NBS's damaged.
    Corrupt(&'static str),
    /// Too small for a slot of chunks.
    Small,
    /// A request of the device's failed.
    Io,
}

/// A chunk the cs holds, as `holdings` gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Holding {
    pub chunk: u32,
    pub incarnation: u32,
    pub state: SlotState,
    pub volume: u32,
    pub generation: u64,
    pub device: u32,
    /// Its slot on the device.
    pub slot: u32,
    /// The epoch the cs knows it at, and the one it was last written at.
    pub known: Epoch,
    pub written: Epoch,
}

/// A device of the cs's, as `devices` gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub device: u32,
    pub slots: u32,
    pub free: u32,
    pub lost: u32,
    pub failed: bool,
    pub active: bool,
    /// Its format's id, as its superblock has it: what the metadata records
    /// of it (`open_device`'s `recorded`).
    pub format: u64,
}

/// What opening found that was not as the engine leaves it: said, and put
/// right where it can be.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Repairs {
    /// Pages of which one copy was stale or torn, written again from the
    /// other.
    pub pages: u32,
    /// Records neither copy of which is good: their slots never used again.
    pub lost: u32,
    /// Slots of a chunk another slot holds at a newer incarnation: freed.
    pub stale: u32,
}


/// A device of the cs's: the device, where things are on it and what its
/// superblock says -- none of which changes once it is taken in -- and what
/// does, in a cell of its own.
struct Dev<D> {
    d: D,
    layout: Layout,
    sup: Super,
    trace: Option<Arc<dyn Trace>>,
    st: RefCell<DevState>,
}

struct DevState {
    records: Pieces<Record>,
    /// Free slots, the lowest on top.
    free: Pieces<u32>,
    lost: u32,
    /// Data writes done on it, counted; how many of them the flushes done
    /// cover -- those done before a flush began; and the flush in flight,
    /// with the count it began at.
    writes: u64,
    flushed: u64,
    flushing: Option<u64>,
    /// Flushes ended, counted: what a wait for one is polled again for.
    ended: u64,
    failed: bool,
    active: bool,
}

impl<D> Dev<D> {
    fn new(d: D, layout: Layout, sup: Super, records: Pieces<Record>, free: Pieces<u32>, lost: u32,
           trace: Option<Arc<dyn Trace>>) -> Dev<D> {
        Dev { d, layout, sup, trace,
              st: RefCell::new(DevState { records, free, lost, writes: 0, flushed: 0, flushing: None, ended: 0,
                                          failed: false, active: true }) }
    }

    fn record(&self, slot: u32) -> Record {
        self.st.borrow().records.get(slot as usize).copied().unwrap_or_default()
    }

    fn failed(&self) -> bool {
        self.st.borrow().failed
    }

    fn fail(&self) {
        self.st.borrow_mut().failed = true;
    }

    /// Where slot `slot`'s data begins, plus `offset`.
    fn data_at(&self, slot: u32, offset: u64) -> u64 {
        self.layout.data + u64::from(slot) * SLOT + offset
    }

    /// Its table page `p` as its records are now: a lost record written so
    /// that it stays lost.
    fn table_page(&self, p: u64) -> Vec<u8> {
        let mut page = vec![0u8; PAGE as usize];
        let st = self.st.borrow();
        for k in 0..RECORDS_PER_PAGE {
            let slot = p * RECORDS_PER_PAGE as u64 + k as u64;
            let Some(r) = st.records.get(slot as usize) else { break };
            let at = k * RECORD;
            if r.state == SlotState::Lost {
                page[at..at + RECORD].fill(0xFF);
            } else if *r != Record::default() {
                r.encode(self.sup.format, &mut page[at..]);
            }
        }
        page
    }
}

/// A flush in flight on a device, its mark taken off however it ends.
struct Flushing<'a> {
    st: &'a RefCell<DevState>,
}

impl Drop for Flushing<'_> {
    fn drop(&mut self) {
        let mut st = self.st.borrow_mut();
        st.flushing = None;
        st.ended = st.ended.wrapping_add(1);
    }
}

impl<D: Device> Dev<D> {
    /// A data write -- a chunk's, a slot's zeros -- counted once done: what
    /// a flush begun after it covers.
    async fn write_data(&self, at: u64, data: &[u8]) -> Result<(), IoError> {
        let done = self.d.write(at, data).await;
        if done.is_ok() {
            self.st.borrow_mut().writes += 1;
        }
        done
    }

    /// Zeros over `len` bytes from `at`, counted as one data write.
    async fn zero_data(&self, at: u64, len: u64) -> Result<(), IoError> {
        let done = self.d.zero(at, len).await;
        if done.is_ok() {
            self.st.borrow_mut().writes += 1;
        }
        done
    }

    /// A flush of the device, one at a time: the data writes done as it
    /// begins covered once it is done. Failed, the device fails.
    async fn flush_counted(&self) -> Result<(), IoError> {
        poll_fn(|_| if self.st.borrow().flushing.is_none() { Poll::Ready(()) } else { Poll::Pending }).await;
        let mark = {
            let mut st = self.st.borrow_mut();
            st.flushing = Some(st.writes);
            st.writes
        };
        let held = Flushing { st: &self.st };
        let done = self.d.flush().await;
        drop(held);
        let mut st = self.st.borrow_mut();
        match done {
            Ok(()) => st.flushed = st.flushed.max(mark),
            Err(_) => st.failed = true,
        }
        done
    }

    /// Every data write done on the device before now durable: a flush in
    /// flight that began after them waited for, or one begun now -- after
    /// the one in flight, where that began before them.
    async fn durable(&self) -> Result<(), IoError> {
        let since = trace::step_since(self.trace.as_ref());
        trace::step(self.trace.as_ref(), 0, 0, 0, 0, NbsCsStepStage::FlushStart, 0);
        let need = self.st.borrow().writes;
        loop {
            let flushing = {
                let st = self.st.borrow();
                if st.failed {
                    return Err(IoError);
                }
                if st.flushed >= need {
                    trace::step(self.trace.as_ref(), 0, 0, 0, 0, NbsCsStepStage::FlushDone, since);
                    return Ok(());
                }
                st.flushing
            };
            match flushing {
                Some(mark) => {
                    poll_fn(|_| if self.st.borrow().flushing != Some(mark) { Poll::Ready(()) } else { Poll::Pending })
                        .await
                }
                None => self.flush_counted().await?,
            }
        }
    }

    /// Its table page `p`, in copy `copy`, as its records are now.
    async fn write_table_page(&self, p: u64, copy: usize) -> Result<(), IoError> {
        let page = self.table_page(p);
        self.d.write(self.layout.table[copy] + p * PAGE, &page).await
    }

    /// Its fence page `p`, in copy `copy`, from `fences`.
    async fn write_fence_page(&self, fences: &[Fence], p: u64, copy: usize) -> Result<(), IoError> {
        let page = fence_page(fences, self.sup.format, p);
        self.d.write((FENCE_AT[copy] + p) * PAGE, &page).await
    }
}

/// Fence page `p` of `fences`, as a device of format `format` holds it.
fn fence_page(fences: &[Fence], format: u64, p: u64) -> Vec<u8> {
    let mut page = vec![0u8; PAGE as usize];
    for k in 0..FENCES_PER_PAGE {
        let f = fences[p as usize * FENCES_PER_PAGE + k];
        if f.volume != 0 {
            f.encode(format, &mut page[k * FENCE..]);
        }
    }
    page
}

/// A device's fences `theirs`, each in its place, joined with the cs's table
/// `s`: the newer generation of each volume; a volume the cs has not, in
/// the device's own place for it where that is free -- so that the table
/// read back from the cs's first device moves nothing -- else in the lowest
/// free one. Every place's sequence is kept at least what the device has
/// there, and raised past it where the place is to be written: a page of
/// the table written over a device's copy that holds another volume at a
/// place, then cut by a power failure before its other copy is written,
/// leaves the newer fence at every place. (The table read back from a
/// device used to take the lowest free places, with each fence's sequence
/// from the place it came from: the first device's own table, a volume
/// taken off below others, was written again moved down, and a cut between
/// its two copies lost a fence -- found by the review of 2026-11.)
///
/// The pages to write: those whose places changed, where the cs has other
/// devices (`others`), and those whose places this device holds otherwise.
/// None where the table has no room for a volume of the device's: nothing
/// changed then.
fn join_fences(s: &mut State, theirs: &[Fence], others: bool) -> Option<BTreeSet<u64>> {
    let mut table = s.fences.clone();
    let mut of = s.fence_of.clone();
    let mut homeless = Vec::new();
    for (j, f) in theirs.iter().enumerate().filter(|(_, f)| f.volume != 0) {
        match of.get(&f.volume).copied() {
            Some(i) => {
                let cur = &mut table[i as usize];
                cur.generation = cur.generation.max(f.generation);
            }
            None if table[j].volume == 0 => {
                table[j] = Fence { volume: f.volume, generation: f.generation, seq: table[j].seq };
                of.insert(f.volume, j as u32);
            }
            None => homeless.push(*f),
        }
    }
    for f in homeless {
        if let Some(&i) = of.get(&f.volume) {
            let cur = &mut table[i as usize];
            cur.generation = cur.generation.max(f.generation);
            continue;
        }
        let i = (0..FENCES_MAX).find(|&i| table[i].volume == 0)?;
        table[i] = Fence { volume: f.volume, generation: f.generation, seq: table[i].seq };
        of.insert(f.volume, i as u32);
    }
    let mut pages = BTreeSet::new();
    for (j, t) in table.iter_mut().enumerate() {
        let (mine, was) = (theirs[j], s.fences[j]);
        t.seq = t.seq.max(mine.seq);
        let changed = (t.volume, t.generation) != (was.volume, was.generation);
        let differs = (t.volume, t.generation) != (mine.volume, mine.generation);
        if (changed && others) || differs {
            t.seq += 1;
            pages.insert((j / FENCES_PER_PAGE) as u64);
        }
    }
    s.fences = table;
    s.fence_of = of;
    s.fence_free = (0..FENCES_MAX as u32).rev().filter(|&i| s.fences[i as usize].volume == 0).collect();
    Some(pages)
}

/// A cs: its devices, every chunk on them, every volume's fence.
pub struct Store<D: Device> {
    devs: RefCell<Vec<Rc<Dev<D>>>>,
    s: RefCell<State>,
    /// A chunk's turn, by its number; a volume's, by its number.
    chunk_turns: Turns,
    volume_turns: Turns,
    commits: RefCell<Commits>,
    trace: Option<Arc<dyn Trace>>,
}

/// The records and fences on their way to the devices: the pages marked
/// since the round running began, and the rounds -- the next to begin,
/// and the last done.
struct Commits {
    table: BTreeMap<usize, BTreeSet<u64>>,
    fences: BTreeSet<u64>,
    next: u64,
    done: u64,
    running: bool,
    /// Rounds ended, done or not, counted.
    ended: u64,
}

/// A round running: its pages marked again and the round let go, where it
/// ends before it is done -- dropped mid-way.
struct Round<'a> {
    commits: &'a RefCell<Commits>,
    round: u64,
    table: BTreeMap<usize, BTreeSet<u64>>,
    fences: BTreeSet<u64>,
    finished: bool,
}

impl Drop for Round<'_> {
    fn drop(&mut self) {
        let mut c = self.commits.borrow_mut();
        c.running = false;
        c.ended = c.ended.wrapping_add(1);
        if self.finished {
            c.done = c.done.max(self.round);
        } else {
            for (dv, pages) in core::mem::take(&mut self.table) {
                c.table.entry(dv).or_default().extend(pages);
            }
            c.fences.extend(core::mem::take(&mut self.fences));
        }
    }
}

struct State {
    /// Each chunk held: on which device, in which slot.
    at: BTreeMap<u32, (usize, u32)>,
    /// The fence table, the same on every device: a place a volume.
    fences: Vec<Fence>,
    fence_of: BTreeMap<u32, u32>,
    /// The table's places no volume has, the lowest on top.
    fence_free: Vec<u32>,
    /// The chunks found open when their device was taken in -- each at its
    /// incarnation and the generation that wrote it last -- and not written
    /// again since: what this cs held of them in its device's write cache
    /// may be gone (`found_open`).
    found: BTreeMap<u32, (u32, u64)>,
    /// The sets this cs joins (N9), each with its join's `since`: their
    /// clients' writes marked, and a copy into them written only where no
    /// write is.
    joining: BTreeMap<u32, u32>,
    marks: BTreeMap<u32, Marks>,
    /// The chunks of the sets this cs joins that a client has closed here
    /// since the join began, each at the newest generation it was closed
    /// at: a copy keeps open what its source held open only where the
    /// writer has not closed it here already (`close_copy`).
    closes: BTreeMap<u32, Closed>,
    /// The joins of each set this cs has begun, counted, those over among
    /// them (`joins_begun`).
    begun: BTreeMap<u32, u64>,
}

/// A chunk a client closed on a joiner, as the join's marks keep it: in
/// memory alone, dropped with the join. By the writer of `volume`: another
/// volume's writer -- a reconcile's mend of a chunk a snapshot shares --
/// closes nothing of the writer whose mark the source holds.
#[derive(Clone, Copy)]
struct Closed {
    set: u32,
    incarnation: u32,
    volume: u32,
    generation: u64,
}

/// The sectors of a chunk that clients have written since the join of its
/// set began (N9): a bit a sector, in memory alone -- a joiner started
/// again gives its joins up, so nothing of a copy outlives its run.
struct Marks {
    set: u32,
    incarnation: u32,
    bits: Vec<u64>,
}

/// A chunk's marks: a bit for each sector of the smallest kind.
const MARK_WORDS: usize = (SLOT / SECTOR) as usize / 64;

/// The chunks a list of the cs's gives at most (`holdings_from`, `open_of`,
/// `holdings_in`, `stale_in`): a page of them, well under the most the
/// kernel's heap gives at once -- what a cs holds is never listed whole.
pub const PAGE_OF_CHUNKS: usize = 4096;

impl<D: Device> Default for Store<D> {
    fn default() -> Self {
        Store::new()
    }
}

/// Whether epoch `e` is one before `known`, a chunk's as the cs knows it:
/// refused, vouched for or not. The mds vouches for the epoch that is the
/// set's now, but the cs keeps what it vouched for, and a write in flight
/// comes after the epoch has moved on -- a pull's for a joiner, a replica
/// taken out (found by tests/fuzz/nbs's join target: such a write taken moved the
/// chunk's epoch back, and a writer of the map before the join wrote past
/// the joiner).
fn older(e: Epoch, known: Epoch) -> bool {
    e.set != known.set || e.version < known.version
}

/// A slot's place in its table's pages.
fn page_of(slot: u32) -> u64 {
    u64::from(slot) / RECORDS_PER_PAGE as u64
}

/// A slot taken off a device's free list for a copy-up: given back where
/// the copy ends before its record is written.
struct Held<'a, D> {
    dev: &'a Dev<D>,
    slot: Option<u32>,
}

impl<D> Drop for Held<'_, D> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.dev.st.borrow_mut().free.push(slot);
        }
    }
}

impl<D: Device> Store<D> {
    pub fn new() -> Store<D> {
        Store {
            devs: RefCell::new(Vec::new()),
            s: RefCell::new(State {
                at: BTreeMap::new(),
                fences: vec![Fence::default(); FENCES_MAX],
                fence_of: BTreeMap::new(),
                fence_free: (0..FENCES_MAX as u32).rev().collect(),
                found: BTreeMap::new(),
                joining: BTreeMap::new(),
                begun: BTreeMap::new(),
                marks: BTreeMap::new(),
                closes: BTreeMap::new(),
            }),
            chunk_turns: Turns::default(),
            volume_turns: Turns::default(),
            commits: RefCell::new(Commits { table: BTreeMap::new(), fences: BTreeSet::new(), next: 1, done: 0,
                                            running: false, ended: 0 }),
            trace: None,
        }
    }

    /// Tracing for the store, its turns and devices taken in after this call.
    pub fn set_tracer(&mut self, tracer: Arc<dyn Trace>) {
        self.chunk_turns.set_tracer(tracer.clone());
        self.volume_turns.set_tracer(tracer.clone());
        self.trace = Some(tracer);
    }

    pub fn tracer(&self) -> Option<&Arc<dyn Trace>> {
        self.trace.as_ref()
    }

    /// Turns held or waited for, and rounds running: none once every
    /// operation is over.
    pub fn busy(&self) -> usize {
        self.chunk_turns.in_use() + self.volume_turns.in_use() + usize::from(self.commits.borrow().running)
    }

    /// What has moved in the store, counted: a turn let go, a round ended,
    /// a flush ended -- all that an operation waiting in the store waits
    /// for. An executor that polls its operations again until this and its
    /// devices' own moves stay put has polled every one that could go on.
    pub fn moves(&self) -> u64 {
        let devices = self.devs.borrow().iter().fold(0u64, |n, d| n.wrapping_add(d.st.borrow().ended));
        self.chunk_turns.released().wrapping_add(self.volume_turns.released())
            .wrapping_add(self.commits.borrow().ended).wrapping_add(devices)
    }

    /// What is held, in words: for a report of a wait that never ends.
    pub fn held(&self) -> alloc::string::String {
        let c = self.commits.borrow();
        let flushing: Vec<Option<u64>> = self.devs.borrow().iter().map(|d| d.st.borrow().flushing).collect();
        alloc::format!("chunk turns {}, volume turns {}, rounds next {} done {} running {}, pages marked {:?} \
                        fences {:?}, flushes in flight {:?}", self.chunk_turns.held(), self.volume_turns.held(), c.next,
                       c.done, c.running, c.table, c.fences, flushing)
    }

    /* ---- commit rounds ---- */

    /// Until round `round` is done: run here where no round runs, and
    /// waited for where one does.
    async fn committed(&self, round: u64) {
        loop {
            let (done, running) = {
                let c = self.commits.borrow();
                (c.done, c.running)
            };
            if done >= round {
                return;
            }
            if running {
                poll_fn(|_| {
                    let c = self.commits.borrow();
                    if c.done >= round || !c.running { Poll::Ready(()) } else { Poll::Pending }
                }).await;
            } else {
                self.commit_round().await;
            }
        }
    }

    /// A round: copy A of every page marked, on every device there was as
    /// it began, each device flushed; then copy B, flushed. A device whose
    /// write or flush fails is taken as failed.
    async fn commit_round(&self) {
        let since = trace::step_since(self.trace.as_ref());
        trace::step(self.trace.as_ref(), 0, 0, 0, 0, NbsCsStepStage::CommitStart, 0);
        let mut round = {
            let mut c = self.commits.borrow_mut();
            c.running = true;
            let round = c.next;
            c.next += 1;
            Round { commits: &self.commits, round, table: core::mem::take(&mut c.table),
                    fences: core::mem::take(&mut c.fences), finished: false }
        };
        let devs = self.dev_count();
        for copy in 0..2 {
            for dv in 0..devs {
                let dev = self.dev(dv);
                let pages: Vec<u64> = round.table.get(&dv).map(|p| p.iter().copied().collect()).unwrap_or_default();
                if dev.failed() || (pages.is_empty() && round.fences.is_empty()) {
                    continue;
                }
                let mut ok = true;
                for p in pages {
                    ok = ok && dev.write_table_page(p, copy).await.is_ok();
                }
                let fences: Vec<u64> = round.fences.iter().copied().collect();
                for p in fences {
                    let page = fence_page(&self.s.borrow().fences, dev.sup.format, p);
                    ok = ok && dev.d.write((FENCE_AT[copy] + p) * PAGE, &page).await.is_ok();
                }
                ok = ok && dev.flush_counted().await.is_ok();
                if !ok {
                    dev.fail();
                }
            }
        }
        round.finished = true;
        trace::step(self.trace.as_ref(), 0, 0, 0, 0, NbsCsStepStage::CommitDone, since);
    }

    /// Device `dv`.
    fn dev(&self, dv: usize) -> Rc<Dev<D>> {
        self.devs.borrow()[dv].clone()
    }

    fn dev_count(&self) -> usize {
        self.devs.borrow().len()
    }

    /* ---- the devices ---- */

    /// Device `d`, formatted as `identity`'s, its format's id `format`, and
    /// taken in: whatever was on it is gone. Its fences are the cs's.
    pub async fn format_device(&self, d: D, identity: Identity, format: u64) -> Result<usize, (D, Error)> {
        let Some(layout) = layout(d.bytes()) else { return Err((d, Error::Bad)) };
        if !(d.sector() == SECTOR || d.sector() == PAGE) || format == 0 {
            return Err((d, Error::Bad));
        }
        let sup = Super { identity, sector: d.sector() as u32, slots: layout.slots, records: layout.records, format,
                          seq: 1 };
        let pages = u64::from(layout.slots).div_ceil(RECORDS_PER_PAGE as u64);
        /* The superblock's pages zeros first: a format cut short leaves a
           device that is blank, never one half another's */
        let mut wiped = d.zero(0, 2 * PAGE).await;
        if wiped.is_ok() {
            wiped = d.flush().await;
        }
        if wiped.is_ok() {
            wiped = d.zero(FENCE_AT[0] * PAGE, 2 * FENCE_PAGES * PAGE).await;
        }
        if wiped.is_ok() {
            wiped = d.zero(layout.table[0], pages * PAGE).await;
        }
        if wiped.is_ok() {
            wiped = d.zero(layout.table[1], pages * PAGE).await;
        }
        if wiped.is_err() {
            return Err((d, Error::Io));
        }
        let mut records = Pieces::new();
        for _ in 0..layout.slots {
            records.push(Record::default());
        }
        let mut free = Pieces::new();
        for s in (0..layout.slots).rev() {
            free.push(s);
        }
        let dev = Dev::new(d, layout, sup, records, free, 0, self.trace.clone());
        /* The cs's fences onto it, then the superblock: A, then B */
        let fences = self.s.borrow().fences.clone();
        let mut ok = true;
        for p in 0..FENCE_PAGES {
            ok = ok && dev.write_fence_page(&fences, p, 0).await.is_ok() && dev.write_fence_page(&fences, p, 1).await.is_ok();
        }
        ok = ok && dev.d.flush().await.is_ok();
        let mut page = vec![0u8; PAGE as usize];
        sup.encode(&mut page);
        for copy in SUPER_PAGES {
            ok = ok && dev.d.write(copy * PAGE, &page).await.is_ok() && dev.d.flush().await.is_ok();
        }
        if !ok {
            return Err((dev.d, Error::Io));
        }
        let index = {
            let mut devs = self.devs.borrow_mut();
            devs.push(Rc::new(dev));
            devs.len() - 1
        };
        /* A fence answered while the device was formatted -- after its table
           was taken for it, by a round begun before it was pushed, which
           wrote the others alone -- written onto it too: answered, it is on
           every device of the cs (found by the review of 2026-11) */
        let changed: BTreeSet<u64> = {
            let s = self.s.borrow();
            (0..FENCE_PAGES).filter(|&p| {
                let at = p as usize * FENCES_PER_PAGE..(p as usize + 1) * FENCES_PER_PAGE;
                fences[at.clone()] != s.fences[at]
            }).collect()
        };
        if !changed.is_empty() {
            let round = {
                let mut c = self.commits.borrow_mut();
                c.fences.extend(changed.iter().copied());
                c.next
            };
            self.committed(round).await;
        }
        Ok(index)
    }

    /// Device `d`, which says it is `expect`'s, read and taken in: its
    /// records, each the good one of its copies, the stale copies written
    /// again; its fences joined with the cs's. `recorded`: the format the
    /// metadata has of the device, 0 for none -- a device blank where it has
    /// one is `Lost`, not `Blank`, and one of another format refused.
    ///
    /// Nothing of the cs's changes until the device is sure to be taken in:
    /// its fences are joined with the cs's -- which refuses a device whose
    /// fences the table has no room for -- before it holds any chunk (one
    /// refused once its chunks were held left them naming a device the cs
    /// had not: the next look at them a panic, the next try of the device a
    /// release of its own chunks as stale -- found by the review of
    /// 2026-11). And no list of every slot or chunk is made: a device's in
    /// one block was past what the kernel's heap gives at 8,192 chunks, and
    /// the cs's every start a panic (the same review).
    pub async fn open_device(&self, d: D, expect: Identity, recorded: u64) -> Result<(usize, Repairs), (D, OpenError)> {
        let Some(layout) = layout(d.bytes()) else { return Err((d, OpenError::Small)) };
        let mut a = vec![0u8; PAGE as usize];
        let mut b = vec![0u8; PAGE as usize];
        if d.read(SUPER_PAGES[0] * PAGE, &mut a).await.is_err() || d.read(SUPER_PAGES[1] * PAGE, &mut b).await.is_err()
        {
            return Err((d, OpenError::Io));
        }
        let sup = match holds(&a, &b) {
            Holds::Nbs(s) => s,
            /* Zeros where the superblock goes: a blank device, or one whose
               format was cut short -- or, where the metadata has a format of
               it, one wiped or rotten */
            Holds::Nothing if recorded != 0 => return Err((d, OpenError::Lost)),
            Holds::Nothing => return Err((d, OpenError::Blank)),
            Holds::Other => {
                return Err((d, OpenError::Corrupt("its first pages are neither an NBS superblock nor zeros: \
                                                   something else's")));
            }
        };
        if sup.identity != expect {
            return Err((d, OpenError::Foreign(sup.identity)));
        }
        if recorded != 0 && sup.format != recorded {
            return Err((d, OpenError::OtherFormat(sup.format)));
        }
        if u64::from(sup.sector) != d.sector() || sup.slots != layout.slots || sup.records != layout.records {
            return Err((d, OpenError::Corrupt("formatted for a device of another size or sector")));
        }
        /* A copy of the superblock that is not the one taken -- a format cut
           after copy A, a copy rotted -- written again below: left as it was,
           the one good copy is all that keeps the device from reading as
           blank, which a cs formats (found by the review of 2026-11) */
        let super_stale = Super::decode(&a) != Decoded::Valid(sup) || Super::decode(&b) != Decoded::Valid(sup);
        let mut repairs = Repairs::default();

        /* Its fences, each in its place; a page of which one copy is stale or
           torn written again below, as the table's are -- left as it was, a
           cut in the next write of its other copy would leave neither good
           (found by tests/fuzz/nbs's cs target) */
        let mut fences = vec![Fence::default(); FENCES_MAX];
        let mut fences_stale = BTreeSet::new();
        for p in 0..FENCE_PAGES {
            if d.read((FENCE_AT[0] + p) * PAGE, &mut a).await.is_err()
                || d.read((FENCE_AT[1] + p) * PAGE, &mut b).await.is_err()
            {
                return Err((d, OpenError::Io));
            }
            for k in 0..FENCES_PER_PAGE {
                let at = k * FENCE;
                let fa = Fence::decode(&a[at..], sup.format);
                let fb = Fence::decode(&b[at..], sup.format);
                match choose(fa, fb, |f: &Fence| f.seq) {
                    Some(Decoded::Valid(f)) if f.volume != 0 => fences[p as usize * FENCES_PER_PAGE + k] = f,
                    Some(Decoded::Empty) => {}
                    /* A fence lost is a stale writer let in: not opened */
                    _ => return Err((d, OpenError::Corrupt("a fence of which neither copy is good"))),
                }
            }
            if a != b {
                fences_stale.insert(p);
            }
        }

        /* Its table of slots; the pages of which one copy is stale kept in
           pieces, as the records are */
        let pages = u64::from(layout.slots).div_ceil(RECORDS_PER_PAGE as u64);
        let mut stale_pages: Pieces<u64> = Pieces::new();
        let mut records = Pieces::new();
        let mut lost = 0;
        for p in 0..pages {
            if d.read(layout.table[0] + p * PAGE, &mut a).await.is_err()
                || d.read(layout.table[1] + p * PAGE, &mut b).await.is_err()
            {
                return Err((d, OpenError::Io));
            }
            for k in 0..RECORDS_PER_PAGE {
                let slot = p * RECORDS_PER_PAGE as u64 + k as u64;
                if slot >= u64::from(layout.slots) {
                    break;
                }
                let at = k * RECORD;
                let r = match choose(Record::decode(&a[at..], sup.format), Record::decode(&b[at..], sup.format),
                                     |r: &Record| r.seq) {
                    Some(Decoded::Valid(r)) => r,
                    Some(Decoded::Empty) => Record::default(),
                    _ => {
                        lost += 1;
                        repairs.lost += 1;
                        Record { state: SlotState::Lost, ..Record::default() }
                    }
                };
                records.push(r);
            }
            if a != b {
                stale_pages.push(p);
            }
        }
        let mut free = Pieces::new();
        for s in (0..layout.slots).rev() {
            if records.get(s as usize).is_some_and(|r| r.state == SlotState::Free) {
                free.push(s);
            }
        }
        let dev = Dev::new(d, layout, sup, records, free, lost, self.trace.clone());
        /* The stale copies made the good ones again, a copy at a time -- the
           superblock's too, A then B -- while no request of the cs's can
           reach the device */
        for &p in stale_pages.iter() {
            for copy in 0..2 {
                if dev.write_table_page(p, copy).await.is_err() || dev.d.flush().await.is_err() {
                    return Err((dev.d, OpenError::Io));
                }
            }
            repairs.pages += 1;
        }
        if super_stale {
            let mut page = vec![0u8; PAGE as usize];
            sup.encode(&mut page);
            for copy in SUPER_PAGES {
                if dev.d.write(copy * PAGE, &page).await.is_err() || dev.d.flush().await.is_err() {
                    return Err((dev.d, OpenError::Io));
                }
            }
            repairs.pages += 1;
        }

        /* Its fences joined with the cs's: refused, nothing changed, where
           the table has no room for them */
        let others = self.dev_count() > 0;
        let Some(mut write) = join_fences(&mut self.s.borrow_mut(), &fences, others) else {
            return Err((dev.d, OpenError::Corrupt("more fences than a cs keeps")));
        };
        write.extend(fences_stale);
        let index = {
            let mut devs = self.devs.borrow_mut();
            devs.push(Rc::new(dev));
            devs.len() - 1
        };
        let dev = self.dev(index);
        /* Its chunks, a slot at a time: one held twice kept at its newer
           incarnation; one held open found so, as it was when the cs
           stopped */
        for slot in 0..dev.layout.slots {
            if !matches!(dev.record(slot).state, SlotState::Open | SlotState::Written) {
                continue;
            }
            let chunk = dev.record(slot).chunk;
            let _turn = self.chunk_turns.take(chunk, true).await;
            /* Read again under the chunk's turn */
            let r = dev.record(slot);
            if !matches!(r.state, SlotState::Open | SlotState::Written) || r.chunk != chunk {
                continue;
            }
            let other = self.s.borrow().at.get(&chunk).copied();
            match other {
                /* Taken by a request since the device was pushed: not one
                   found here */
                Some(at) if at == (index, slot) => {}
                Some((dv, s)) if self.record(dv, s).incarnation >= r.incarnation => {
                    let _ = self.release(index, slot).await;
                    repairs.stale += 1;
                }
                Some((dv, s)) => {
                    let _ = self.release(dv, s).await;
                    repairs.stale += 1;
                    self.take_in(index, slot, r);
                }
                None => self.take_in(index, slot, r),
            }
        }
        /* The fence table's pages it changed onto every device -- this one
           among them where its own differs -- by a round, which no other
           write of the table's runs beside */
        if !write.is_empty() {
            repairs.pages += write.len() as u32;
            let round = {
                let mut c = self.commits.borrow_mut();
                c.fences.extend(write.iter().copied());
                c.next
            };
            self.committed(round).await;
        }
        Ok((index, repairs))
    }

    /// Chunk `r.chunk`, in slot `slot` of device `dv` as the device is taken
    /// in: held, and found open where its record is.
    fn take_in(&self, dv: usize, slot: u32, r: Record) {
        let mut s = self.s.borrow_mut();
        s.at.insert(r.chunk, (dv, slot));
        if r.state == SlotState::Open {
            s.found.insert(r.chunk, (r.incarnation, r.generation));
        }
    }

    /// Whether the device takes new chunks: false to drain it.
    pub fn set_active(&self, dv: usize, active: bool) {
        if let Some(d) = self.devs.borrow().get(dv) {
            d.st.borrow_mut().active = active;
        }
    }

    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.devs.borrow().iter().map(|d| {
            let st = d.st.borrow();
            DeviceInfo { device: d.sup.identity.device, slots: d.layout.slots, free: st.free.len() as u32,
                         lost: st.lost, failed: st.failed, active: st.active, format: d.sup.format }
        }).collect()
    }

    /// The device of the cs's that is the metadata's device `device`.
    pub fn device_index(&self, device: u32) -> Option<usize> {
        self.devs.borrow().iter().position(|d| d.sup.identity.device == device)
    }

    /* ---- fences ---- */

    /// The volume's fence: 0 for none.
    pub fn fence_of(&self, volume: u32) -> u64 {
        let s = self.s.borrow();
        s.fence_of.get(&volume).map_or(0, |&i| s.fences[i as usize].generation)
    }

    /// Volume `volume` fenced at `generation`: written to every device and
    /// flushed before it is answered -- with the fence there is now. The
    /// volume's turn alone: every request of it before the fence done.
    pub async fn fence(&self, volume: u32, generation: u64) -> Result<u64, Error> {
        if volume == 0 || generation == 0 {
            return Err(Error::Bad);
        }
        let _turn = self.volume_turns.take(volume, true).await;
        let cur = self.fence_of(volume);
        if cur > generation {
            return Err(Error::Fenced { generation: cur });
        }
        if cur == generation {
            return Ok(cur);
        }
        let index = {
            let mut s = self.s.borrow_mut();
            let index = match s.fence_of.get(&volume) {
                Some(&i) => i,
                None => s.fence_free.pop().ok_or(Error::TooManyFences)?,
            };
            let seq = s.fences[index as usize].seq + 1;
            s.fences[index as usize] = Fence { volume, generation, seq };
            s.fence_of.insert(volume, index);
            index
        };
        self.fence_round(u64::from(index) / FENCES_PER_PAGE as u64).await?;
        Ok(generation)
    }

    /// Volume `volume`'s fence taken off: the volume is gone.
    pub async fn drop_fence(&self, volume: u32) -> Result<(), Error> {
        let _turn = self.volume_turns.take(volume, true).await;
        let index = {
            let mut s = self.s.borrow_mut();
            let Some(index) = s.fence_of.remove(&volume) else { return Ok(()) };
            let seq = s.fences[index as usize].seq + 1;
            s.fences[index as usize] = Fence { volume: 0, generation: 0, seq };
            s.fence_free.push(index);
            index
        };
        self.fence_round(u64::from(index) / FENCES_PER_PAGE as u64).await
    }

    /// The volumes fenced.
    pub fn fenced_volumes(&self) -> Vec<(u32, u64)> {
        let s = self.s.borrow();
        s.fence_of.iter().map(|(&v, &i)| (v, s.fences[i as usize].generation)).collect()
    }

    /// A request of `volume` at `generation`: the newest attach's.
    fn check_fence(&self, volume: u32, generation: u64) -> Result<(), Error> {
        if volume == 0 || generation == 0 {
            return Err(Error::Bad);
        }
        let cur = self.fence_of(volume);
        if cur > generation {
            return Err(Error::Fenced { generation: cur });
        }
        if cur < generation {
            return Err(Error::NotFenced { generation: cur });
        }
        Ok(())
    }

    /// The fence table's page `p` onto every device by the next round: a
    /// device whose write fails is taken as failed; none left that took it,
    /// an error.
    async fn fence_round(&self, p: u64) -> Result<(), Error> {
        let round = {
            let mut c = self.commits.borrow_mut();
            c.fences.insert(p);
            c.next
        };
        self.committed(round).await;
        let devs = self.devs.borrow();
        if !devs.is_empty() && devs.iter().all(|d| d.failed()) {
            return Err(Error::Io);
        }
        Ok(())
    }

    /* ---- chunks ---- */

    fn record(&self, dv: usize, slot: u32) -> Record {
        self.devs.borrow().get(dv).map(|d| d.record(slot)).unwrap_or_default()
    }

    /// Slot `slot` of device `dv` holding `r`, its page durable by the
    /// round that takes it -- copy A of it written, flushed, then copy B.
    async fn put(&self, dv: usize, slot: u32, r: Record) -> Result<(), Error> {
        let since = trace::step_since(self.trace.as_ref());
        trace::step(self.trace.as_ref(), r.volume, r.chunk, slot, 0, NbsCsStepStage::PutStart, 0);
        /* Written again in this run: no longer as it was found -- the chunk
           the slot held, and the one it holds now -- where this slot is the
           one the chunk is held in: a stale copy of a chunk released, or a
           slot being taken for one, takes nothing off the mark of the copy
           that is held (found by the review of 2026-11) */
        let old = self.record(dv, slot);
        {
            let mut s = self.s.borrow_mut();
            for c in [(old.state != SlotState::Free).then_some(old.chunk), (r.state != SlotState::Free).then_some(r.chunk)]
                .into_iter().flatten()
            {
                if s.at.get(&c) == Some(&(dv, slot)) {
                    s.found.remove(&c);
                }
            }
        }
        let dev = self.dev(dv);
        if let Some(cur) = dev.st.borrow_mut().records.get_mut(slot as usize) {
            *cur = r;
        }
        let round = {
            let mut c = self.commits.borrow_mut();
            c.table.entry(dv).or_default().insert(page_of(slot));
            c.next
        };
        self.committed(round).await;
        trace::step(self.trace.as_ref(), r.volume, r.chunk, slot, 0, NbsCsStepStage::PutDone, since);
        if dev.failed() {
            return Err(Error::Io);
        }
        Ok(())
    }

    /// A slot given back: its record free, the slot on the free list.
    async fn release(&self, dv: usize, slot: u32) -> Result<(), Error> {
        let old = self.record(dv, slot);
        if old.state == SlotState::Lost {
            return Ok(());
        }
        self.put(dv, slot, Record { seq: old.seq + 1, ..Record::default() }).await?;
        self.dev(dv).st.borrow_mut().free.push(slot);
        Ok(())
    }

    /// Where the chunk is, its record as a request finds it.
    fn find(&self, c: &ChunkRef) -> Result<Option<(usize, u32, Record)>, Error> {
        let Some((dv, slot)) = self.s.borrow().at.get(&c.chunk).copied() else { return Ok(None) };
        let r = self.record(dv, slot);
        if r.incarnation > c.incarnation {
            return Err(Error::StaleChunk { incarnation: r.incarnation });
        }
        if r.incarnation < c.incarnation {
            /* The chunk its number was: to be freed */
            return Ok(None);
        }
        if self.dev(dv).failed() || r.state == SlotState::Lost {
            return Err(Error::Failed);
        }
        Ok(Some((dv, slot, r)))
    }

    /// `offset` and `len` inside a chunk, whole sectors of the device.
    fn span(&self, dv: Option<usize>, offset: u32, len: usize) -> Result<(), Error> {
        let sector = dv.and_then(|i| self.devs.borrow().get(i).map(|d| d.d.sector())).unwrap_or(SECTOR);
        let end = u64::from(offset) + len as u64;
        if len == 0 || end > SLOT || u64::from(offset) % sector != 0 || len as u64 % sector != 0 {
            return Err(Error::Bad);
        }
        Ok(())
    }

    /// The device a new chunk goes onto: one that takes new chunks, with
    /// the most slots free.
    fn pick(&self) -> Option<usize> {
        let devs = self.devs.borrow();
        devs.iter().enumerate().filter_map(|(i, d)| {
            let st = d.st.borrow();
            (st.active && !st.failed && !st.free.is_empty()).then_some((i, st.free.len()))
        }).max_by_key(|&(i, free)| (free, usize::MAX - i)).map(|(i, _)| i)
    }

    /// Chunk `c`'s data written: `data` at `offset` in it, by `volume`'s
    /// attach at `generation`. `verified`: the chunk, its incarnation and
    /// epoch checked with the host's mds -- needed for a chunk the cs does
    /// not hold yet, and for an epoch other than the one it knows.
    pub async fn write(&self, volume: u32, generation: u64, c: ChunkRef, offset: u32, data: &[u8], verified: bool)
        -> Result<(), Error> {
        self.write_marked(volume, generation, c, offset, data, verified).await.map(|_| ())
    }

    /// `write`, and the joins of `c`'s set this cs had begun as the write
    /// was marked (`joins_begun`): one begun after it, as its data went to
    /// the device, did not mark it, and its copy may write over it (N13).
    pub async fn write_marked(&self, volume: u32, generation: u64, c: ChunkRef, offset: u32, data: &[u8],
                              verified: bool) -> Result<u64, Error> {
        let _volume = self.volume_turns.take(volume, false).await;
        let _chunk = self.chunk_turns.take(c.chunk, true).await;
        self.check_fence(volume, generation)?;
        /* A joiner takes no write of an epoch before its join: one from a
           view that old -- a writer taken over since among them, which the
           members fenced against it refuse -- would be marked, and the copy
           keep it over the set's (found by tests/fuzz/nbs's cluster target, N9d).
           Its writer reads its map again, and writes at the join's epoch */
        if let Some(since) = self.s.borrow().joining.get(&c.epoch.set).copied() {
            if c.epoch.version < since {
                return Err(Error::Epoch { known: Epoch { set: c.epoch.set, version: since } });
            }
        }
        let found = self.find(&c)?;
        let (dv, slot) = match found {
            Some((dv, slot, r)) => {
                self.span(Some(dv), offset, data.len())?;
                /* Another volume's (N10): a clone's chunk that its image, deleted,
                   named before -- written once the mds vouches that this
                   volume's map names it */
                if r.volume != volume && !verified {
                    return Err(Error::Unverified);
                }
                if r.known != c.epoch && (!verified || older(c.epoch, r.known)) {
                    return Err(Error::Epoch { known: r.known });
                }
                /* The first write of this generation or epoch, or of this
                   volume's: the open mark durable before it -- the writer's
                   volume's, which its reconcile asks of the cs, and its flush
                   is held to (`found_open_in`) */
                if r.state != SlotState::Open || r.generation != generation || r.written != c.epoch
                    || r.known != c.epoch || r.volume != volume
                {
                    let open = Record { state: SlotState::Open, known: c.epoch, written: c.epoch, volume, generation,
                                        seq: r.seq + 1, ..r };
                    self.put(dv, slot, open).await?;
                }
                (dv, slot)
            }
            None => {
                if !verified {
                    return Err(Error::Unverified);
                }
                self.take_slot(volume, generation, &c, offset, data.len()).await?
            }
        };
        /* Marked before it is written, where its set is joined: a copy must
           not write over it, and a mark that cannot be kept refuses it */
        self.mark(&c, offset, data.len())?;
        let joins = self.joins_begun(c.epoch.set);
        let dev = self.dev(dv);
        let since = trace::step_since(self.trace.as_ref());
        trace::step(self.trace.as_ref(), volume, c.chunk, offset, u32::try_from(data.len()).unwrap_or(u32::MAX),
                    NbsCsStepStage::WriteStart, 0);
        if dev.write_data(dev.data_at(slot, u64::from(offset)), data).await.is_err() {
            dev.fail();
            return Err(Error::Io);
        }
        trace::step(self.trace.as_ref(), volume, c.chunk, offset, u32::try_from(data.len()).unwrap_or(u32::MAX),
                    NbsCsStepStage::WriteDone, since);
        Ok(joins)
    }

    /// A slot taken for chunk `c`, which the cs does not hold, open for
    /// `volume`'s `generation` at `c`'s epoch -- a client's first write's,
    /// or a copy's (N9).
    async fn take_slot(&self, volume: u32, generation: u64, c: &ChunkRef, offset: u32, len: usize)
        -> Result<(usize, u32), Error> {
        /* The slot of the chunk its number was -- the mds says this is the
           number's chunk now -- given back first */
        let was = self.s.borrow().at.get(&c.chunk).copied();
        if let Some((odv, oslot)) = was {
            self.release(odv, oslot).await?;
            self.s.borrow_mut().at.remove(&c.chunk);
        }
        let dv = self.pick().ok_or(Error::NoRoom)?;
        self.span(Some(dv), offset, len)?;
        let dev = self.dev(dv);
        let slot = dev.st.borrow_mut().free.pop().ok_or(Error::NoRoom)?;
        /* Given back where the request ends before its record is written --
           dropped mid-way, as at the cs's stop -- as a copy-up's is */
        let mut held = Held { dev: &dev, slot: Some(slot) };
        /* Zeros, flushed before the record that takes the slot is written: a
           device keeps or loses what it holds unflushed in any order, and a
           record kept with its zeros lost would read what the slot held
           through this chunk -- another volume's data. (Found by tests/fuzz/nbs's
           cs target.) */
        let since = trace::step_since(self.trace.as_ref());
        trace::step(self.trace.as_ref(), volume, c.chunk, offset, u32::try_from(len).unwrap_or(u32::MAX),
                    NbsCsStepStage::ZeroStart, 0);
        if dev.zero_data(dev.data_at(slot, 0), SLOT).await.is_err() || dev.durable().await.is_err() {
            dev.fail();
            return Err(Error::Io);
        }
        trace::step(self.trace.as_ref(), volume, c.chunk, offset, u32::try_from(len).unwrap_or(u32::MAX),
                    NbsCsStepStage::ZeroDone, since);
        held.slot = None;
        let old = self.record(dv, slot);
        let open = Record { state: SlotState::Open, chunk: c.chunk, incarnation: c.incarnation, known: c.epoch,
                            written: c.epoch, volume, generation, seq: old.seq + 1 };
        self.put(dv, slot, open).await?;
        self.s.borrow_mut().at.insert(c.chunk, (dv, slot));
        Ok((dv, slot))
    }

    /// Chunk `c`'s data at `offset`, into `buf`: zeros where nothing was
    /// written -- a chunk the cs does not hold, once the mds vouches that the
    /// volume's map names it (N10): one freed since is not one never written.
    /// `generation` 0 for a read-only attach, which no fence holds to.
    pub async fn read(&self, volume: u32, generation: u64, c: ChunkRef, offset: u32, buf: &mut [u8], verified: bool)
        -> Result<(), Error> {
        let _volume = if generation != 0 { Some(self.volume_turns.take(volume, false).await) } else { None };
        let _chunk = self.chunk_turns.take(c.chunk, true).await;
        if generation != 0 {
            self.check_fence(volume, generation)?;
        }
        let Some((dv, slot, r)) = self.find(&c)? else {
            if !verified {
                return Err(Error::Unverified);
            }
            self.span(None, offset, buf.len())?;
            buf.fill(0);
            return Ok(());
        };
        self.span(Some(dv), offset, buf.len())?;
        /* Another volume's -- a snapshot's or a clone's map shares it (N10)
           -- read once the mds vouches that this volume's map names it:
           nothing of one volume's is read through another's otherwise */
        if r.volume != volume && !verified {
            return Err(Error::Unverified);
        }
        if r.known != c.epoch && (!verified || older(c.epoch, r.known)) {
            return Err(Error::Epoch { known: r.known });
        }
        self.read_at(dv, slot, offset, buf).await
    }

    /// Slot `slot` of device `dv` read at `offset` into `buf`.
    async fn read_at(&self, dv: usize, slot: u32, offset: u32, buf: &mut [u8]) -> Result<(), Error> {
        let dev = self.dev(dv);
        if dev.d.read(dev.data_at(slot, u64::from(offset)), buf).await.is_err() {
            dev.fail();
            return Err(Error::Io);
        }
        Ok(())
    }

    /// Everything written so far durable, for `volume`'s attach at
    /// `generation`: refused to an older one the fence has taken the volume
    /// from -- its flush done would tell its writer that what it wrote is
    /// durable where a newer writer's reconcile may have put other data
    /// (found by tests/fuzz/nbs's cluster target).
    pub async fn flush_for(&self, volume: u32, generation: u64) -> Result<(), Error> {
        let _volume = self.volume_turns.take(volume, false).await;
        self.check_fence(volume, generation)?;
        self.flush().await
    }

    /// Everything written so far, durable: on each device, a flush begun
    /// after its writes done by now. Refused where a device has failed --
    /// before or under it: what was written to it may be gone, and a flush
    /// done would say that it is durable (found by the review of 2026-11:
    /// answered done with nothing flushed). The others are flushed all the
    /// same.
    pub async fn flush(&self) -> Result<(), Error> {
        let mut failed = false;
        for dv in 0..self.dev_count() {
            let dev = self.dev(dv);
            if dev.failed() {
                failed = true;
                continue;
            }
            if dev.durable().await.is_err() {
                dev.fail();
                failed = true;
            }
        }
        if failed { Err(Error::Io) } else { Ok(()) }
    }

    /// Chunk `c` closed by `volume`'s attach at `generation`: its data
    /// flushed, then its record no longer open. Whether it was open.
    ///
    /// Its epoch held as a write's is (the review of 2026-11, its question
    /// 5): a close by a view older than the chunk's is refused -- a join's
    /// copy has moved it on, and the joiner may hold it open as this cs
    /// did (`close_copy`), which its writer, its map read again, closes
    /// too -- and one by an epoch this cs does not know, or of a chunk it
    /// holds none of in a set it is joining no join of, is done only once
    /// its host's mds has vouched for it (`verified`): a joiner not told
    /// of its join yet learns it so first, and keeps the close in mind
    /// (`closes`) before its copy of the chunk ends.
    pub async fn close(&self, volume: u32, generation: u64, c: ChunkRef, verified: bool) -> Result<bool, Error> {
        let _volume = self.volume_turns.take(volume, false).await;
        let _chunk = self.chunk_turns.take(c.chunk, true).await;
        self.check_fence(volume, generation)?;
        let joining = self.s.borrow().joining.get(&c.epoch.set).copied();
        if let Some(since) = joining.filter(|&since| since > c.epoch.version) {
            return Err(Error::Epoch { known: Epoch { set: c.epoch.set, version: since } });
        }
        let Some((dv, slot, r)) = self.find(&c)? else {
            if joining.is_none() && !verified {
                return Err(Error::Unverified);
            }
            self.closed_here(volume, &c, generation);
            return Ok(false);
        };
        if r.known != c.epoch && (!verified || older(c.epoch, r.known)) {
            return Err(Error::Epoch { known: r.known });
        }
        self.closed_here(volume, &c, generation);
        if r.state != SlotState::Open || r.volume != volume || r.generation != generation {
            return Ok(false);
        }
        /* Its data -- every write of it done, its turn this close's --
           durable before the record that closes it */
        let dev = self.dev(dv);
        if dev.durable().await.is_err() {
            dev.fail();
            return Err(Error::Io);
        }
        self.put(dv, slot, Record { state: SlotState::Written, seq: r.seq + 1, ..r }).await?;
        Ok(true)
    }

    /// Chunk `chunk`'s slot given back as the metadata has it gone -- freed,
    /// its number another chunk's since `incarnation`, or of a set this cs
    /// is no replica of -- once the cs found it at `known`: whether it held
    /// one, at that incarnation or older. One at that incarnation known at
    /// another epoch since is kept: a copy's or a client's write has taken
    /// it at its join's epoch since the metadata was asked -- this cs made
    /// the set's joiner meanwhile -- and is no stale copy (the review of
    /// 2026-11, where a replica taken out came to keep its chunks for good).
    pub async fn free(&self, chunk: u32, incarnation: u32, known: Epoch) -> Result<bool, Error> {
        let _chunk = self.chunk_turns.take(chunk, true).await;
        let Some((dv, slot)) = self.s.borrow().at.get(&chunk).copied() else { return Ok(false) };
        let r = self.record(dv, slot);
        if r.incarnation > incarnation || (r.incarnation == incarnation && r.known != known) || self.dev(dv).failed() {
            return Ok(false);
        }
        self.release(dv, slot).await?;
        self.s.borrow_mut().at.remove(&chunk);
        Ok(true)
    }

    /// Chunk `chunk` of set `set`, which this cs holds at an epoch before
    /// its join of the set began (`since`), dropped as the join's copy ends:
    /// whether it was. Every chunk the copy took -- pulled, or held to its
    /// source's by sums -- it moved on to the join's epoch, and a client
    /// writes the joiner at that epoch or after: a chunk of the set known
    /// before it is one the source listed none of, and reads as zeros on
    /// the set's members. Kept, a member back made active held what a writer
    /// cut off with it wrote unasked, and its next writer's reconcile could
    /// have it copied onto every member (found by the review of 2026-11).
    /// One a client has written since the join began is kept.
    pub async fn drop_stale(&self, chunk: u32, set: u32, since: u32) -> Result<bool, Error> {
        let _chunk = self.chunk_turns.take(chunk, true).await;
        let Some((dv, slot)) = self.s.borrow().at.get(&chunk).copied() else { return Ok(false) };
        let r = self.record(dv, slot);
        let marked = self.s.borrow().marks.get(&chunk).is_some_and(|m| m.incarnation == r.incarnation);
        if r.known.set != set || r.known.version >= since || marked || self.dev(dv).failed() {
            return Ok(false);
        }
        self.release(dv, slot).await?;
        self.s.borrow_mut().at.remove(&chunk);
        Ok(true)
    }

    /// The chunks of set `set` this cs knows at an epoch before `since`,
    /// from chunk number `from` on, `max` at most (`PAGE_OF_CHUNKS`): what a
    /// join's copy drops as it ends (`drop_stale`).
    pub fn stale_in(&self, set: u32, since: u32, from: u32, max: usize) -> Vec<u32> {
        let s = self.s.borrow();
        s.at.range(from..).filter_map(|(&chunk, &(dv, slot))| {
            let r = self.record(dv, slot);
            (r.known.set == set && r.known.version < since).then_some(chunk)
        }).take(max.min(PAGE_OF_CHUNKS)).collect()
    }

    /* ---- joins (N9) ---- */

    /// Clients' writes to set `set`'s chunks marked from now on, as this cs
    /// joins it -- the join begun at `since`: a copy into the set writes only
    /// where no client has. The marks of a join before it dropped: written
    /// while this cs was the joiner of none, the source may have newer
    /// data than they kept.
    pub fn join(&self, set: u32, since: u32) {
        if self.s.borrow().joining.get(&set) != Some(&since) {
            self.leave(set);
            let mut s = self.s.borrow_mut();
            s.joining.insert(set, since);
            *s.begun.entry(set).or_insert(0) += 1;
        }
    }

    /// How many joins of set `set` this cs has begun -- those over, done or
    /// given up, among them. A client's write applied here before the last
    /// began was not marked by it, and its copy may have written the
    /// source's data over it since: one that comes again is to be written
    /// again, not taken as applied (nbswire's relayed writes, N13).
    pub fn joins_begun(&self, set: u32) -> u64 {
        self.s.borrow().begun.get(&set).copied().unwrap_or(0)
    }

    /// The join of set `set` over -- done, or given up: its marks dropped.
    pub fn leave(&self, set: u32) {
        let mut s = self.s.borrow_mut();
        s.joining.remove(&set);
        s.marks.retain(|_, m| m.set != set);
        s.closes.retain(|_, x| x.set != set);
    }

    /// A close of chunk `c` by `volume`'s writer at `generation` kept in
    /// mind, where its set is joined: the newest generation it was closed at
    /// here.
    fn closed_here(&self, volume: u32, c: &ChunkRef, generation: u64) {
        let mut s = self.s.borrow_mut();
        if !s.joining.contains_key(&c.epoch.set) {
            return;
        }
        let now = Closed { set: c.epoch.set, incarnation: c.incarnation, volume, generation };
        let x = s.closes.entry(c.chunk).or_insert(now);
        if x.incarnation != c.incarnation || x.set != c.epoch.set || x.volume != volume {
            *x = now;
        }
        x.generation = x.generation.max(generation);
    }

    /// The newest generation `volume`'s writer has closed chunk `c` at here
    /// since the join of its set began.
    fn closed_since_join(&self, volume: u32, c: &ChunkRef) -> Option<u64> {
        self.s.borrow().closes.get(&c.chunk)
            .filter(|x| x.incarnation == c.incarnation && x.set == c.epoch.set && x.volume == volume)
            .map(|x| x.generation)
    }

    /// The join of set `set` this cs marks for: its `since`.
    pub fn joins(&self, set: u32) -> Option<u32> {
        self.s.borrow().joining.get(&set).copied()
    }

    /// The sets this cs marks for, each with its join's `since`.
    pub fn joined(&self) -> Vec<(u32, u32)> {
        self.s.borrow().joining.iter().map(|(&s, &since)| (s, since)).collect()
    }

    /// Whether a client has written a sector of chunk `c` from `offset` for
    /// `len` bytes since the join of its set began: what a copy leaves as
    /// it is, and its check leaves out.
    pub fn marked(&self, c: &ChunkRef, offset: u32, len: u32) -> bool {
        let s = self.s.borrow();
        let Some(m) = s.marks.get(&c.chunk).filter(|m| m.incarnation == c.incarnation) else { return false };
        let first = offset as usize / SECTOR as usize;
        (first..first + len as usize / SECTOR as usize)
            .any(|s| m.bits.get(s / 64).is_some_and(|w| w & (1 << (s % 64)) != 0))
    }

    /// A client's write of `len` bytes at `offset` in chunk `c` marked,
    /// where its set is joined.
    fn mark(&self, c: &ChunkRef, offset: u32, len: usize) -> Result<(), Error> {
        let mut s = self.s.borrow_mut();
        if !s.joining.contains_key(&c.epoch.set) {
            return Ok(());
        }
        if !s.marks.get(&c.chunk).is_some_and(|m| m.incarnation == c.incarnation) {
            let mut bits = Vec::new();
            bits.try_reserve_exact(MARK_WORDS).map_err(|_| Error::NoMemory)?;
            bits.resize(MARK_WORDS, 0);
            s.marks.insert(c.chunk, Marks { set: c.epoch.set, incarnation: c.incarnation, bits });
        }
        let Some(m) = s.marks.get_mut(&c.chunk) else { return Err(Error::NoMemory) };
        let first = offset as usize / SECTOR as usize;
        for s in first..first + len / SECTOR as usize {
            if let Some(w) = m.bits.get_mut(s / 64) {
                *w |= 1 << (s % 64);
            }
        }
        Ok(())
    }

    /// Chunk `c`'s known epoch moved on to `c`'s -- durable -- before a pull
    /// or a sum reads it: a write of the epoch before is refused here from
    /// then on, and its writer, its map read again, writes the joiner too.
    /// An epoch older than the one the cs knows is refused, as a request's
    /// is.
    async fn advance(&self, c: &ChunkRef) -> Result<(usize, u32), Error> {
        let Some((dv, slot, r)) = self.find(c)? else { return Err(Error::NotHeld) };
        if r.known.set != c.epoch.set || r.known.version > c.epoch.version {
            return Err(Error::Epoch { known: r.known });
        }
        if r.known != c.epoch {
            /* A chunk found open never comes here (`not_found_open`): the
               record written would take its mark off (found by tests/fuzz/nbs's
               cluster target, N9d: a joiner's pull did, and the writer went
               on with a replica short of a write it had done) */
            self.put(dv, slot, Record { known: c.epoch, seq: r.seq + 1, ..r }).await?;
        }
        Ok((dv, slot))
    }

    /// Chunk `c`'s data at `offset`, into `buf`, and each granule's SHA-256:
    /// for its set's joiner, its epoch moved on first (`advance`), and the
    /// generation its record is open at, if it is. The caller has had the
    /// joiner vouched for by its host's mds.
    pub async fn pull(&self, c: ChunkRef, offset: u32, buf: &mut [u8]) -> Result<(Vec<[u8; 32]>, Option<u64>), Error> {
        let since = trace::step_since(self.trace.as_ref());
        trace::step(self.trace.as_ref(), 0, c.chunk, offset, u32::try_from(buf.len()).unwrap_or(u32::MAX),
                    NbsCsStepStage::HashStart, 0);
        let result = async {
            let _chunk = self.chunk_turns.take(c.chunk, true).await;
            self.not_found_open(&c)?;
            let (dv, slot) = self.advance(&c).await?;
            self.span(Some(dv), offset, buf.len())?;
            let r = self.record(dv, slot);
            let open = (r.state == SlotState::Open).then_some(r.generation);
            self.read_at(dv, slot, offset, buf).await?;
            Ok((buf.chunks(GRANULE as usize).map(crate::granule_hash).collect(), open))
        }.await;
        trace::step(self.trace.as_ref(), 0, c.chunk, offset, u32::try_from(buf.len()).unwrap_or(u32::MAX),
                    NbsCsStepStage::HashDone, since);
        result
    }

    /// The CRC-32C of each `GRANULE` of chunk `c` from `offset` for `len`
    /// bytes -- the last shorter where `len` ends inside one -- for its set's
    /// joiner, its epoch moved on first as a pull's is; and the generation
    /// its record is open at, if it is -- what the joiner's copy keeps open
    /// there too (`close_copy`).
    pub async fn sums(&self, c: ChunkRef, offset: u32, len: u32) -> Result<(Vec<u32>, Option<u64>), Error> {
        let _chunk = self.chunk_turns.take(c.chunk, true).await;
        self.not_found_open(&c)?;
        let (dv, slot) = self.advance(&c).await?;
        let r = self.record(dv, slot);
        let open = (r.state == SlotState::Open).then_some(r.generation);
        Ok((self.sums_at(dv, slot, offset, len).await?, open))
    }

    /// The SHA-256 of each `GRANULE` of chunk `c` from `offset` for `len`
    /// bytes -- the last shorter where `len` ends inside one -- for its set's
    /// joiner, its epoch moved on first as a pull's is; and the generation
    /// its record is open at, if it is.
    pub async fn hashes(&self, c: ChunkRef, offset: u32, len: u32) -> Result<(Vec<[u8; 32]>, Option<u64>), Error> {
        let since = trace::step_since(self.trace.as_ref());
        trace::step(self.trace.as_ref(), 0, c.chunk, offset, len, NbsCsStepStage::HashStart, 0);
        let result = async {
            let _chunk = self.chunk_turns.take(c.chunk, true).await;
            self.not_found_open(&c)?;
            let (dv, slot) = self.advance(&c).await?;
            let r = self.record(dv, slot);
            let open = (r.state == SlotState::Open).then_some(r.generation);
            Ok((self.hashes_at(dv, slot, offset, len).await?, open))
        }.await;
        trace::step(self.trace.as_ref(), 0, c.chunk, offset, len, NbsCsStepStage::HashDone, since);
        result
    }

    /// Chunk `c` no source of a copy where it was found open: it may lack
    /// what its writer wrote since its last flush, which a joiner would take
    /// as the set's (found by tests/fuzz/nbs's cluster target, N9d: a joiner
    /// copied from such a replica, and once it was active held a write done
    /// as it was before). Refused as failed: the copy takes another source,
    /// or waits for the writer to take this one out, or for a writer's
    /// reconcile to make the chunk the same, which ends the mark.
    fn not_found_open(&self, c: &ChunkRef) -> Result<(), Error> {
        if self.found_open(c.chunk, c.incarnation).is_some() {
            return Err(Error::Failed);
        }
        Ok(())
    }

    /// The same of this cs's own copy of chunk `c`: what a joiner holds its
    /// copy to its source's by.
    pub async fn own_sums(&self, c: ChunkRef, offset: u32, len: u32) -> Result<Vec<u32>, Error> {
        let _chunk = self.chunk_turns.take(c.chunk, true).await;
        let Some((dv, slot, _)) = self.find(&c)? else { return Err(Error::NotHeld) };
        self.sums_at(dv, slot, offset, len).await
    }

    /// The SHA-256 of each `GRANULE` of this cs's own copy of chunk `c`.
    pub async fn own_hashes(&self, c: ChunkRef, offset: u32, len: u32) -> Result<Vec<[u8; 32]>, Error> {
        let since = trace::step_since(self.trace.as_ref());
        trace::step(self.trace.as_ref(), 0, c.chunk, offset, len, NbsCsStepStage::HashStart, 0);
        let result = async {
            let _chunk = self.chunk_turns.take(c.chunk, true).await;
            let Some((dv, slot, _)) = self.find(&c)? else { return Err(Error::NotHeld) };
            self.hashes_at(dv, slot, offset, len).await
        }.await;
        trace::step(self.trace.as_ref(), 0, c.chunk, offset, len, NbsCsStepStage::HashDone, since);
        result
    }

    /// What the leader's scrub holds chunk `c`'s replicas alike by (N9e):
    /// whether its record is open, the version of the epoch it was last
    /// written at, and the CRC-32C of each `GRANULE` of the whole chunk --
    /// read as a joiner's sums are, but with no epoch moved on: a writer of
    /// now is refused nothing for it. The chunk is the one its number and
    /// incarnation name, as `find` holds every request to.
    pub async fn scrub(&self, c: ChunkRef) -> Result<(bool, u32, Vec<u32>), Error> {
        let _chunk = self.chunk_turns.take(c.chunk, true).await;
        let Some((dv, slot, r)) = self.find(&c)? else { return Err(Error::NotHeld) };
        /* Open, it is in flight and compared with nothing: not read */
        if r.state == SlotState::Open {
            return Ok((true, r.written.version, Vec::new()));
        }
        let sums = self.sums_at(dv, slot, 0, SLOT as u32).await?;
        Ok((false, r.written.version, sums))
    }

    /// This cs's own copy of chunk `c` at `offset`, into `buf`: what a
    /// joiner holds a granule that differs to its source's by, a sector at a
    /// time.
    pub async fn own_read(&self, c: ChunkRef, offset: u32, buf: &mut [u8]) -> Result<(), Error> {
        let _chunk = self.chunk_turns.take(c.chunk, true).await;
        let Some((dv, slot, _)) = self.find(&c)? else { return Err(Error::NotHeld) };
        self.span(Some(dv), offset, buf.len())?;
        self.read_at(dv, slot, offset, buf).await
    }

    async fn granules<T>(&self, dv: usize, slot: u32, offset: u32, len: u32, hash: fn(&[u8]) -> T)
        -> Result<Vec<T>, Error> {
        self.span(Some(dv), offset, len as usize)?;
        let mut sums = Vec::new();
        sums.try_reserve_exact(len.div_ceil(GRANULE) as usize).map_err(|_| Error::NoMemory)?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(GRANULE.min(len) as usize).map_err(|_| Error::NoMemory)?;
        let end = offset + len;
        let mut at = offset;
        while at < end {
            let n = GRANULE.min(end - at);
            buf.resize(n as usize, 0);
            self.read_at(dv, slot, at, &mut buf).await?;
            sums.push(hash(&buf));
            at += n;
        }
        Ok(sums)
    }

    async fn sums_at(&self, dv: usize, slot: u32, offset: u32, len: u32) -> Result<Vec<u32>, Error> {
        self.granules(dv, slot, offset, len, crc::crc32c::checksum).await
    }

    async fn hashes_at(&self, dv: usize, slot: u32, offset: u32, len: u32) -> Result<Vec<[u8; 32]>, Error> {
        self.granules(dv, slot, offset, len, crate::granule_hash).await
    }

    /// `data` copied into chunk `c` at `offset` for the join of its set,
    /// held as `volume`'s: written where no client's write has marked a
    /// sector -- the client's is newer, and the source has it or will. A
    /// chunk the cs does not hold taken in as a first write takes it, open
    /// at no writer's generation; one it holds opened at the copy's epoch,
    /// held as whichever volume's it was -- the source's data is the set's,
    /// and another volume's chunk is the next write's to vouch for (N10).
    /// Refused where the set is not joined: with no marks kept, a copy could
    /// write over a client's write.
    pub async fn copy_in(&self, volume: u32, c: ChunkRef, offset: u32, data: &[u8]) -> Result<(), Error> {
        let _chunk = self.chunk_turns.take(c.chunk, true).await;
        if !self.s.borrow().joining.contains_key(&c.epoch.set) || volume == 0 {
            return Err(Error::Bad);
        }
        let (dv, slot) = match self.find(&c)? {
            Some((dv, slot, r)) => {
                self.span(Some(dv), offset, data.len())?;
                if r.known.set != c.epoch.set || r.known.version > c.epoch.version {
                    return Err(Error::Epoch { known: r.known });
                }
                if r.state != SlotState::Open || r.known != c.epoch {
                    /* A client's open mark kept at its generation, for
                       `close_copy` to leave or close; a closed chunk opened
                       at none, for `close_copy` to close */
                    let generation = if r.state == SlotState::Open { r.generation } else { 0 };
                    self.put(dv, slot, Record { state: SlotState::Open, known: c.epoch, written: c.epoch, generation,
                                                seq: r.seq + 1, ..r }).await?;
                }
                (dv, slot)
            }
            None => self.take_slot(volume, 0, &c, offset, data.len()).await?,
        };
        /* The runs of sectors no client has written */
        let sector = SECTOR as usize;
        let first = offset as usize / sector;
        let n = data.len() / sector;
        let mut runs: Vec<(usize, usize)> = Vec::new();
        {
            let s = self.s.borrow();
            let marks = s.marks.get(&c.chunk).filter(|m| m.incarnation == c.incarnation);
            let marked = |s: usize| marks.is_some_and(|m| m.bits.get(s / 64).is_some_and(|w| w & (1 << (s % 64)) != 0));
            let mut k = 0;
            while k < n {
                if marked(first + k) {
                    k += 1;
                    continue;
                }
                let start = k;
                while k < n && !marked(first + k) {
                    k += 1;
                }
                runs.try_reserve(1).map_err(|_| Error::NoMemory)?;
                runs.push((start, k));
            }
        }
        let dev = self.dev(dv);
        for (from, to) in runs {
            let at = dev.data_at(slot, u64::from(offset) + (from * sector) as u64);
            if dev.write_data(at, &data[from * sector..to * sector]).await.is_err() {
                dev.fail();
                return Err(Error::Io);
            }
        }
        Ok(())
    }

    /// Chunk `from` copied into chunk `to` of its set, for `volume`'s writer
    /// at `generation`, before it writes a chunk others share (N10): `to`
    /// held as the volume's, closed, written at its epoch -- so that a member
    /// back copies it -- and durable before the answer, its data before its
    /// record. `to` held already, the copy was done: what it holds is kept,
    /// a client's writes since among it. `from` held by none here -- never
    /// written -- the copy is zeros, as `to` reads held by none.
    /// `verified`: the copy-up checked with the host's mds, needed for a
    /// `to` the cs does not hold. Refused where `from` was found open: it
    /// may lack what its writer wrote since its last flush, which the copy
    /// would keep for good.
    pub async fn copy_up(&self, volume: u32, generation: u64, from: ChunkRef, to: ChunkRef, verified: bool)
        -> Result<(), Error> {
        /* The fence looked at under the volume's turn, which no fence takes
           while it is held */
        let _volume = self.volume_turns.take(volume, false).await;
        self.check_fence(volume, generation)?;
        if from.epoch != to.epoch || from.chunk == to.chunk {
            return Err(Error::Bad);
        }
        /* Both chunks' turns, the lower number's first: two copy-ups of a
           pair never wait for each other */
        let (first, second) = (from.chunk.min(to.chunk), from.chunk.max(to.chunk));
        let _first = self.chunk_turns.take(first, true).await;
        let _second = self.chunk_turns.take(second, true).await;
        if self.find(&to)?.is_some() {
            return Ok(());
        }
        if !verified {
            return Err(Error::Unverified);
        }
        self.not_found_open(&from)?;
        let Some((fdv, fslot, r)) = self.find(&from)? else { return Ok(()) };
        if older(from.epoch, r.known) {
            return Err(Error::Epoch { known: r.known });
        }
        /* The slot of the chunk `to`'s number was given back first, as a
           first write's is */
        let was = self.s.borrow().at.get(&to.chunk).copied();
        if let Some((odv, oslot)) = was {
            self.release(odv, oslot).await?;
            self.s.borrow_mut().at.remove(&to.chunk);
        }
        let dv = self.pick().ok_or(Error::NoRoom)?;
        let dev = self.dev(dv);
        /* Taken off the free list for the copy -- no other request takes it
           meanwhile -- and given back where the copy fails before its record
           is written: what it wrote there no chunk's */
        let slot = dev.st.borrow_mut().free.pop().ok_or(Error::NoRoom)?;
        let mut held = Held { dev: &dev, slot: Some(slot) };
        let mut buf = Vec::new();
        buf.try_reserve_exact(COPY_PIECE as usize).map_err(|_| Error::NoMemory)?;
        let mut at = 0;
        while at < SLOT {
            let n = (SLOT - at).min(COPY_PIECE);
            buf.resize(n as usize, 0);
            self.read_at(fdv, fslot, at as u32, &mut buf).await?;
            if dev.write_data(dev.data_at(slot, at), &buf).await.is_err() {
                dev.fail();
                return Err(Error::Io);
            }
            at += n;
        }
        /* The data durable before the record that names it: a device keeps
           or loses what it holds unflushed in any order */
        if dev.durable().await.is_err() {
            dev.fail();
            return Err(Error::Io);
        }
        let old = self.record(dv, slot);
        self.put(dv, slot, Record { state: SlotState::Written, chunk: to.chunk, incarnation: to.incarnation,
                                    known: to.epoch, written: to.epoch, volume, generation: 0, seq: old.seq + 1 })
            .await?;
        held.slot = None;
        self.s.borrow_mut().at.insert(to.chunk, (dv, slot));
        Ok(())
    }

    /// Chunk `c`'s copy done: its data flushed, then its record closed where
    /// no client has written it since the join began -- one a client has,
    /// at its generation, is that client's to close -- and its epoch moved
    /// on to the copy's, `c`'s, where it was older.
    ///
    /// `open`: the generation the source held the chunk open at as it was
    /// summed for the copy, if it did. The copy keeps it open here at that
    /// generation, where its writer has not closed it here since the join
    /// began: what the source held open its writer may have written to it
    /// alone, or a power cut on the way taken from another replica, and a
    /// mark is what has the next writer's reconcile make the replicas the
    /// same. Closed by the copy, the source taken out later took the last
    /// mark with it, and the replicas left apart stayed so (found by
    /// tests/fuzz/nbs's cluster target, seed 14649, past the gate's range after
    /// the review of 2026-11 -- its question 5).
    pub async fn close_copy(&self, c: ChunkRef, open: Option<u64>) -> Result<(), Error> {
        let _chunk = self.chunk_turns.take(c.chunk, true).await;
        let Some((dv, slot, r)) = self.find(&c)? else { return Ok(()) };
        /* What the copy took in durable, whatever the record: one a client
           wrote meanwhile stays open at the writer's generation, as any
           chunk it writes, but the join's end makes this cs a member, and a
           power cut after must not take the copy's sectors with it (found
           by tests/fuzz/nbs's cluster target, N9d: the record left open, the
           flush was left out with it) */
        let dev = self.dev(dv);
        if dev.durable().await.is_err() {
            dev.fail();
            return Err(Error::Io);
        }
        /* Open at a writer's generation, the chunk that client's to close
           where a client has written it since the join began. A mark from
           before the join -- this cs a member then, taken out with the chunk
           open, its writer closing it on the members it had left -- is
           nobody's but the copy's, whether the copy wrote the chunk or found
           it the source's already (found by tests/fuzz/nbs's cluster target, N9d:
           kept, the joiner's crash made the chunk found open, and as its
           set's last member it was no source for the joiner after it) */
        let written = self.s.borrow().marks.get(&c.chunk).is_some_and(|m| m.incarnation == c.incarnation);
        let close = r.state == SlotState::Open && !(r.generation != 0 && written);
        /* Known at the copy's epoch from now on, as the source knows it once
           the copy has pulled or summed it: a member back keeps the chunks
           its sums found the same at the epoch it last knew them at, and,
           the join done, a writer taken over while it was out -- whose new
           writer's fence never reached it -- would write them there
           unfenced, by its view of before, which the members fenced
           against it refuse (found by tests/fuzz/nbs's cluster target, N13: a
           chain passed such a write on to it). An epoch newer than the
           copy's, a client's write since, is kept */
        let known = if r.known.set == c.epoch.set && r.known.version < c.epoch.version { c.epoch } else { r.known };
        /* The source's mark kept, at its generation -- unless a client's
           own is here, to be closed by it, or its writer, or one after it,
           has closed the chunk here since the join began */
        let clients = r.state == SlotState::Open && !close;
        let kept = open.filter(|&g| !clients && self.closed_since_join(r.volume, &c).is_none_or(|closed| closed < g));
        if let Some(g) = kept {
            if r.state == SlotState::Open && r.generation == g && r.known == known {
                return Ok(());
            }
            return self.put(dv, slot, Record { state: SlotState::Open, generation: g, known, seq: r.seq + 1, ..r })
                .await;
        }
        if !close && known == r.known {
            return Ok(());
        }
        let state = if close { SlotState::Written } else { r.state };
        self.put(dv, slot, Record { state, known, seq: r.seq + 1, ..r }).await
    }

    /// The chunks of set `set` the cs holds, from chunk number `from` on,
    /// `max` at most (`PAGE_OF_CHUNKS`): each's number, incarnation, volume
    /// and the version it was last written at -- what its joiner copies, from
    /// a cs that holds all it was given (`whole`).
    pub fn holdings_in(&self, set: u32, from: u32, max: usize) -> Vec<(u32, u32, u32, u32)> {
        let s = self.s.borrow();
        s.at.range(from..).filter_map(|(&chunk, &(dv, slot))| {
            let r = self.record(dv, slot);
            (r.known.set == set).then_some((chunk, r.incarnation, r.volume, r.written.version))
        }).take(max.min(PAGE_OF_CHUNKS)).collect()
    }

    /// The chunks the cs holds, from chunk number `from` on, `max` at most
    /// (`PAGE_OF_CHUNKS`). A page at a time, never every one: they were one
    /// block, which past 10,922 chunks -- 43 GiB of them on a host -- is
    /// more than the kernel's heap gives, and the cs's look at them once a
    /// second a panic (found by the review of 2026-11).
    pub fn holdings_from(&self, from: u32, max: usize) -> Vec<Holding> {
        let s = self.s.borrow();
        s.at.range(from..).take(max.min(PAGE_OF_CHUNKS)).map(|(&chunk, &(dv, slot))| self.holding_at(chunk, dv, slot))
            .collect()
    }

    /// The chunks of volume `volume` the cs holds open, from chunk number
    /// `from` on, `max` at most (`PAGE_OF_CHUNKS`): each's number,
    /// incarnation and the generation that wrote it last -- what a writer's
    /// start reconciles, a page at a time.
    pub fn open_of(&self, volume: u32, from: u32, max: usize) -> Vec<(u32, u32, u64)> {
        let s = self.s.borrow();
        s.at.range(from..).filter_map(|(&chunk, &(dv, slot))| {
            let r = self.record(dv, slot);
            (r.volume == volume && r.state == SlotState::Open).then_some((chunk, r.incarnation, r.generation))
        }).take(max.min(PAGE_OF_CHUNKS)).collect()
    }

    /// How many chunks the cs holds, and how many of them are open.
    pub fn counts(&self) -> (u64, u64) {
        let s = self.s.borrow();
        let open = s.at.values().filter(|&&(dv, slot)| self.record(dv, slot).state == SlotState::Open).count();
        (s.at.len() as u64, open as u64)
    }

    /// Whether the cs holds every chunk it was given whole: no device of its
    /// failed, no slot's record lost. One that does not is no source of a
    /// join's copy -- its list of the set's chunks would leave out what it
    /// lost, and the joiner, made a member, hold none of it (found by the
    /// review of 2026-11: a source's chunks on its failed device left out,
    /// the copy done at once).
    pub fn whole(&self) -> bool {
        self.devs.borrow().iter().all(|d| {
            let st = d.st.borrow();
            !st.failed && st.lost == 0
        })
    }

    fn holding_at(&self, chunk: u32, dv: usize, slot: u32) -> Holding {
        let r = self.record(dv, slot);
        Holding { chunk, incarnation: r.incarnation, state: r.state, volume: r.volume, generation: r.generation,
                  device: self.dev(dv).sup.identity.device, slot, known: r.known, written: r.written }
    }

    /// The generation of chunk `chunk`'s writer at incarnation `incarnation`
    /// where its record was open when its device was taken in, and has not
    /// been written since. Its data written but not flushed when the cs
    /// stopped may be gone where the replicas that stayed up have it: a
    /// request of that same writer's is not to be done with it (nbswire's
    /// `serve` refuses it as `Failed`); a newer writer's reconcile makes the
    /// replicas the same.
    pub fn found_open(&self, chunk: u32, incarnation: u32) -> Option<u64> {
        self.s.borrow().found.get(&chunk).filter(|(i, _)| *i == incarnation).map(|&(_, g)| g)
    }

    /// `found_open`, where the chunk's record is `volume`'s: the generation
    /// of that volume's writer that left it open. Generations are counted
    /// by volume -- a clone's writer may be at the very one another
    /// volume's left a chunk open at, and is not that writer (N10d). The
    /// record is as it was found while the chunk is: a write takes it out.
    pub fn found_open_by(&self, volume: u32, chunk: u32, incarnation: u32) -> Option<u64> {
        let g = self.found_open(chunk, incarnation)?;
        let (dv, slot) = self.s.borrow().at.get(&chunk).copied()?;
        (self.record(dv, slot).volume == volume).then_some(g)
    }

    /// Whether some chunk of `volume`'s is found open at `generation` (as
    /// `found_open`): that writer's flush cannot make durable what may be
    /// gone here.
    pub fn found_open_in(&self, volume: u32, generation: u64) -> bool {
        self.any_unrepaired(volume, generation, |_| true)
    }

    /// Visit the epochs that still bar a writer's flush. The caller must
    /// drop the borrow before asking the MDS and recheck after that await.
    pub fn any_unrepaired(&self, volume: u32, generation: u64, mut blocks: impl FnMut(Epoch) -> bool) -> bool {
        let s = self.s.borrow();
        s.found.iter().any(|(&chunk, &(incarnation, g))| {
            g == generation && s.at.get(&chunk).is_some_and(|&(dv, slot)| {
                let r = self.record(dv, slot);
                /* Not one of a set this cs joins: its copy takes every chunk
                   it found open from the set's source, and the writer's
                   flush here is of what it wrote here since -- refused, the
                   joiner was asked out at every flush and its join dropped
                   (found by the review of 2026-11) */
                r.volume == volume && r.incarnation == incarnation && !s.joining.contains_key(&r.known.set)
                    && blocks(r.known)
            })
        })
    }

    /// The chunk's record, where the cs holds it at this incarnation.
    pub fn holding(&self, chunk: u32) -> Option<Holding> {
        let (dv, slot) = self.s.borrow().at.get(&chunk).copied()?;
        Some(self.holding_at(chunk, dv, slot))
    }
}
