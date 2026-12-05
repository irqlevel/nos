//! NBS's client (plans/nbs.md, "The client, in hv"; step N8): a volume
//! attached on this host, read and written through the cs's that hold its
//! chunks, as a state machine. It is fed what comes -- its host's mds's
//! answers, the cs's -- and the time, and says what to send and which of
//! its driver's operations are done; the driver is hv's `nbs:` disk, `nbs
//! io` or nbsload over ipc, or tests/fuzz/nbs's cluster target over a network of
//! its own. No kernel in it.
//!
//! A session's life:
//! 1. **Attach** at the host's mds: for writing at a new generation --
//!    `force` takes the volume from a writer elsewhere -- or read-only.
//! 2. **The map**, read from the mds at the attach's entry or later: each
//!    place's chunk, its incarnation, its set; each set's cs's and their
//!    states; each cs's host.
//! 3. **Fences**: every cs of the volume's sets fenced at the generation, so
//!    that an older writer's requests are refused from here on.
//! 4. **Reconcile**: a chunk left open on any replica -- by a writer that
//!    stopped uncleanly -- made the same on all of them, read from one and
//!    written to every one, then closed (rule 6).
//! 5. **Serve**, until **stop**: flush, every chunk written closed, detach.
//!
//! What it holds to (plans/nbs.md, "Replication: the rules"):
//! - A write is done only once every replica of its chunk's set that is
//!   not out has it. One that has not answered in 0.5 s is asked out at the
//!   mds, whose leader takes it out once the cs does not answer it either;
//!   the write is done when the mds says it is out -- never on a set the mds
//!   would not vouch for. Meanwhile the request is sent again every second.
//! - Two writes that overlap are never out at once: the second waits.
//! - The bytes of the reads and writes out at once are `WINDOW_BYTES` at
//!   most -- half what a link holds waiting for a peer -- or those of one
//!   alone: the rest wait their turn here, sent as those out are done, and
//!   nothing goes past the link's queue to bounce and go again in a moment.
//! - A flush waits for every write before it, then asks every cs that has
//!   acknowledged a write since the last flush began to make its writes
//!   durable; it is done once they have, and once every flush before it is
//!   -- which flushes what was acknowledged before that one began. One that
//!   failed fails those after it that were out with it.
//! - A read goes to one active replica, this host's where it has one, and
//!   to another when that one does not answer.
//! - A chunk written and flushed, and not written since for a while, is
//!   closed on every replica, so that a crash leaves few chunks to
//!   reconcile. A close of the driver's flushes, as a flush does, then
//!   closes every chunk written before it, `CLOSING_MAX` places at a time.
//! - An operation not done in a minute fails, said -- a stalled disk is
//!   reported, not left hanging. A write that so fails, a piece of it not
//!   done sent to a replica, may be on some of its replicas and not on
//!   others: the session attaches anew then, every operation out failing
//!   with the old generation, and the new one's reconcile makes the chunks
//!   it left open the same on their replicas, as a crashed writer's, before
//!   it serves again.
//! - A write to a place whose chunk is shared -- a snapshot's or a clone's
//!   too, as a copy-up pending's is -- is held while the chunk is copied up
//!   (N10): a new chunk asked of the mds (`CopyUp`), each active member of
//!   the set asked to copy the old one into it, and the mds told
//!   (`CopyDone`), after which the map names the new one and the write goes
//!   to it. A member that refuses as failed, or is silent, is asked out as
//!   for a write; a view behind the set, or a copy-up given up meanwhile --
//!   a join of the set begun -- has the copy-up asked again from its start
//!   once the map is read again: each step of it does nothing done before.
//! - A snapshot of the volume taken while it is attached pauses its writer
//!   (N10c2): asked by this host's mds, the session sends nothing new,
//!   closes every chunk it wrote -- each once the writes out to it are done,
//!   each close durable after its data -- and answers: a read, a flush or a
//!   close still out changes nothing the snapshot holds. Told to go on, it
//!   reads its map anew, at the entry the snapshot was applied at or after,
//!   before it writes: every chunk shared then. With no word in `PAUSE_NS`
//!   of having answered, it attaches anew (`Reattach`) -- a snapshot of its
//!   pause applied late would share chunks it went on writing, and the
//!   metadata refuses one at a generation no writer has. Its own attach
//!   only: one taken over meanwhile is refused, and fails, rather than take
//!   the volume back from the writer after it. A stop asked while paused is
//!   begun once the pause is over, as one asked while starting is: nothing
//!   let go of while the pause's snapshot may still be applied.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use ipcwire::bulk_id;
use nbscs::{ChunkRef, Epoch, NbsClientKind, NbsWaitReason, Trace, SLOT};
use nbsmeta::Pieces;
use nbswire::{Answer, Ask, Asking, Hop, Op, Refusal, Relay, Reply, ReplicaState, Request, Said, Saying, DATA_MAX,
              MAP_MAX};

/// How long a replica may be silent before it is asked out (decision 6).
pub const SILENT_NS: u64 = 500_000_000;
/// How often a request not answered is sent again.
pub const RESEND_NS: u64 = 1_000_000_000;
/// How long before an ask refused for now is asked again.
pub const AGAIN_NS: u64 = 200_000_000;
/// Places being closed at once, at most. A stop, a pause or a close of the
/// driver's closes every chunk written, and every replica's answer comes to
/// the session's mailbox: a random writer's stop over 8 GiB closed some
/// 2,000 chunks on three replicas at once, the mailbox's 1,024 places
/// overflowed, the answers past them lost, and the replicas that sent them
/// were asked out as silent -- the writer's own host's cs, the head of every
/// chain, taken out (N13b, the EX44). The next places go as these are done.
#[cfg(not(feature = "small_windows"))]
const CLOSING_MAX: usize = 128;
/// The fuzzer's: two at a time, its volumes a few chunks each.
#[cfg(feature = "small_windows")]
const CLOSING_MAX: usize = 2;

/// How long a replica a write was passed along to is waited for, once the
/// replica before it in the chain has answered, before it is sent the piece
/// directly (N13): a link down between two replicas, or no memory there to
/// pass it on, is gone around before SILENT_NS -- which counts from the
/// direct send -- could ask a live replica out. From the answer before it,
/// not from the piece's leaving: a chain slow all along, its replicas'
/// devices or its links, is waited for as it goes, not sent each piece
/// twice -- what the chain is there to spare. One whose replica before it
/// is taken out of the piece unanswered is sent it at once.
pub const CHAIN_WAIT_NS: u64 = 250_000_000;
/// The bytes of the driver's reads and writes a session has out at once, at
/// most: the rest wait their turn in it (`pump`), sent as those out are done
/// -- one alone goes whatever its size. A guest keeps up to 64 requests of
/// 248 KiB in flight, 16 MiB, and all of it went at once, past what ipcnet
/// holds waiting for a peer (4 MiB a class, its `QUEUE_BYTES`): the rest
/// bounced, went again AGAIN_NS on, bounced again, the link idle between --
/// writes of 1.5 s at 10 MiB/s on the demo stand, whose links carry 69 MB/s
/// and answer in a millisecond. Half that queue, so that two volumes written
/// from one host at once fit it; and well above what keeps a link busy, its
/// bandwidth times a chain's round trip.
#[cfg(not(feature = "small_windows"))]
pub const WINDOW_BYTES: u64 = 2 << 20;
/// The fuzzer's, unless its target sets another (`set_window`): eight
/// blocks, its operations one to four blocks each, six out at most -- full
/// often, yet with room for a few at once. At two blocks a client had one
/// out nearly always, and the cluster target's chains, which need a second
/// write out, fell to a seventh; the target gives a session two on some
/// seeds, where an operation larger than the window has to go alone.
#[cfg(feature = "small_windows")]
pub const WINDOW_BYTES: u64 = 8 * BLOCK;
/// How long an operation may take before it fails.
pub const DEADLINE_NS: u64 = 60_000_000_000;
/// How long before that its wait is first recorded (`nbs_cs_step`).
const WAIT_TRACE_NS: u64 = 5_000_000_000;
const PIECE_WAITING_SHIFT: u32 = 2;
const PIECE_SUBS_SHIFT: u32 = 8;
const PIECE_COUNT_SHIFT: u32 = 14;
const PIECE_STALE: u32 = 1 << 19;
const PIECE_READING: u32 = 1 << 20;
const PIECE_MDS: u32 = 1 << 21;
/// How long the attach is asked for before the session fails: a session
/// that could not attach in that long asks no more, so that an attach of
/// its arriving late never takes the volume from a writer since.
pub const ATTACH_NS: u64 = 10_000_000_000;
/// How long a chunk written and flushed stays open with nothing written to it.
pub const CLOSE_IDLE_NS: u64 = 3_000_000_000;
/// How often a writer serving tells its host's mds it is there (`Ask::Here`):
/// an mds started again knows the session a snapshot pauses within it.
pub const HERE_NS: u64 = 5_000_000_000;
/// The entries of each of its tables a report says by name, at most: the
/// rest counted -- a report past what the kernel's heap gives at once was a
/// panic on the path that says why a session is stuck (the review of
/// 2026-11).
const REPORT_NAMED: usize = 16;
/// How long a session paused for a snapshot waits for word, once it has
/// answered, before it attaches again (N10c2).
pub const PAUSE_NS: u64 = 10_000_000_000;
/// What an operation's offset and length are whole multiples of.
pub const BLOCK: u64 = 4096;
/// Tags of the session's own operations -- a reconcile's reads and writes.
/// A driver's tag leaves the bit clear: `submit` and `stop` refuse one set.
const INTERNAL: u64 = 1 << 63;
/// Why a session fails when a chunk's last active replica refuses it: the
/// replica restarted with the chunk open at this attach's generation, so
/// what was written to it since the last flush may be gone, and no other
/// replica has it. Going on would read back as written what may not be;
/// an attach of its own reconciles the chunk from what the replica holds.
pub const LOST_LAST: &str = "a chunk's last active replica restarted and may have lost what was written to it since \
                             the last flush -- the volume is to be attached again";
const REPLICAS: usize = nbsmeta::REPLICAS;

/// Where a message goes: this host's mds (`TAG_ASK`), or a cs by its number
/// (`TAG_REQUEST`, bulk), on the host `host_of` names. A cs's request goes
/// with its id as the message's reference, so that a bounce of it is told
/// apart (`on_bounce`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    Mds,
    Cs(u32),
}

/// What the session asks its driver to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Out {
    Send { to: To, id: u64, bytes: Vec<u8> },
    /// Operation `tag` done, well or not.
    Done { tag: u64, ok: bool },
    /// A line for the log: a replica taken out, the session failed.
    Say(String),
}

/// An operation of the driver's: `tag` is its own, and names its buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserOp {
    Read { tag: u64, offset: u64, len: u32 },
    Write { tag: u64, offset: u64, len: u32 },
    Flush { tag: u64 },
    /// A flush, then every chunk written closed on its replicas: the
    /// volume attached still.
    Close { tag: u64 },
}

/// The driver's buffers, by an operation's tag: a write's data, and where
/// a read's goes.
pub trait Buffers {
    fn data(&self, tag: u64) -> &[u8];
    fn fill(&mut self, tag: u64, at: usize, bytes: &[u8]);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Attaching,
    Mapping,
    Fencing,
    Reconciling,
    Serving,
    Stopping,
    Detached,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SetInfo {
    version: u32,
    cs: [u32; REPLICAS],
    replicas: [ReplicaState; REPLICAS],
    /// The cs being copied onto (N9): written, not read.
    joiner: Option<u32>,
    /// Behind the set: a Down answer came past the version after this view,
    /// so changes between are missing from it (N9d). No write is sent by
    /// it, nor done, until the map is read again.
    stale: bool,
}

/// A place's copy-up (N10): the writes to it held while the mds gives a new
/// chunk, each active member of the set copies the old one into it, and the
/// mds is told it done.
#[derive(Default)]
struct CopyUp {
    /// The ask of the mds out: `CopyUp`, or -- `done` -- `CopyDone`.
    ask: Option<CopyAsk>,
    /// The new chunk and its incarnation, once told.
    to: Option<(u32, u32)>,
    /// The members asked to copy, not answered; and those that have copied.
    waiting: BTreeSet<u32>,
    copied: BTreeSet<u32>,
    /// To be asked again from its start once the map is read again.
    after_map: bool,
    /// The write pieces held for it.
    held: Vec<u64>,
}

struct CopyAsk {
    id: u64,
    bytes: Vec<u8>,
    sent: u64,
    again: Option<u64>,
    done: bool,
}

/// A pause for a snapshot of the volume (N10c2), as this host's mds asked
/// it: its number, where it is, and its answer, once sent -- and when.
struct Pause {
    pause: u64,
    stage: PauseStage,
    ask: Option<CopyAsk>,
    since: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PauseStage {
    /// Every chunk written closing, nothing new sent.
    Closing,
    /// Answered: told to go on, or attached again past `PAUSE_NS`.
    Answered,
    /// Told to go on: the map read anew first, asked at the snapshot's entry
    /// or after -- a read under way at its ask's.
    Map,
}

impl SetInfo {
    /// Its replicas that are written: the active members, and the joiner --
    /// a write it missed would be missing from what its copy takes over.
    fn written(&self) -> impl Iterator<Item = u32> + '_ {
        (0..REPLICAS).filter(|&i| self.replicas[i] != ReplicaState::Down).map(|i| self.cs[i]).chain(self.joiner)
    }

    fn active(&self, cs: u32) -> bool {
        (0..REPLICAS).any(|i| self.cs[i] == cs && self.replicas[i] == ReplicaState::Active)
    }

    fn written_to(&self, cs: u32) -> bool {
        self.joiner == Some(cs) || (0..REPLICAS).any(|i| self.cs[i] == cs && self.replicas[i] != ReplicaState::Down)
    }
}

/// A volume's map, as the mds told it.
#[derive(Default)]
struct Map {
    volume: u32,
    size: u64,
    /// Each place's chunk, its incarnation, its set: in pieces, as the
    /// metadata keeps a map -- in one block it was past what the kernel's
    /// heap gives at the 32,769th place, and a volume past 128 GiB a panic of
    /// every host that attached it (found by the review of 2026-11).
    places: Pieces<(u32, u32, u32)>,
    sets: BTreeMap<u32, SetInfo>,
    hosts: BTreeMap<u32, String>,
    /// The places whose chunk is shared (N10).
    shared: BTreeSet<u32>,
}

impl Map {
    fn chunk(&self, place: u32) -> Option<ChunkRef> {
        let &(chunk, incarnation, set) = self.places.get(place as usize)?;
        let s = self.sets.get(&set)?;
        Some(ChunkRef { chunk, incarnation, epoch: Epoch { set, version: s.version } })
    }

    fn set_of(&self, place: u32) -> Option<(u32, SetInfo)> {
        let &(_, _, set) = self.places.get(place as usize)?;
        Some((set, *self.sets.get(&set)?))
    }

    /// Every cs some set of the volume writes to.
    fn written_cs(&self) -> BTreeSet<u32> {
        self.sets.values().flat_map(|s| s.written().collect::<Vec<u32>>()).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Read,
    Write,
    Flush,
    /// A flush, then the closes.
    Close,
}

impl Kind {
    /// Ordered, failed and done as a flush is.
    fn flushes(self) -> bool {
        matches!(self, Kind::Flush | Kind::Close)
    }
}

struct OpState {
    tag: u64,
    kind: Kind,
    offset: u64,
    len: u32,
    /// Its pieces not done yet; a flush's cs's not answered.
    pieces: u32,
    waiting: BTreeSet<u32>,
    ok: bool,
    started: u64,
    /// Out to the cs's: neither queued behind an overlap nor parked.
    out: bool,
    /// A close's places being closed, once its flush is done.
    closing: Option<BTreeSet<u32>>,
    wait_reported: bool,
}

/// An operation's part inside one chunk, and at most what a request
/// carries.
struct Piece {
    op: u64,
    place: u32,
    inside: u32,
    len: u32,
    /// Where in the operation's buffer.
    at: u32,
    /// A write's replicas still to answer; a read's one asked now.
    waiting: BTreeSet<u32>,
    /// A read's replicas tried.
    tried: BTreeSet<u32>,
    /// Sent to a replica: a write's, not done, may be on some of its
    /// replicas and not on others. One held for a copy-up or parked all its
    /// life has reached none, and one done is on every replica.
    left: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    Piece(u64),
    Fence,
    Flush(u64),
    /// The volume's chunks the cs holds open, from chunk number this on: a
    /// page of them (`nbswire::PAGE`), the next asked until one is short.
    Held(u32),
    Close(u32),
    /// A member's copy of a place's chunk into its copy-up's (N10).
    CopyUp(u32),
}

/// A request to a cs out: no bytes of it kept -- a piece's would be 256 KiB
/// a replica -- but what makes it again as it first went: its stamp, and
/// the piece's data, the driver's until the operation is done.
struct Sub {
    cs: u32,
    what: What,
    stamp: Stamp,
    sent: u64,
    /// When it first went: the cs is silent from then on.
    first: u64,
    /// Whether it has gone at all: one with no memory for it yet has not,
    /// and its cs is not silent for that.
    went: bool,
    /// When it is to go again: a refusal for now, a bounce, or no memory.
    again: Option<u64>,
    /// Passed along by the replica before it in its write's chain (N13),
    /// not sent by this session yet: sent directly CHAIN_WAIT_NS after that
    /// replica answered where not answered itself by then, and not silent
    /// before that.
    chained: bool,
    /// While chained, the request of the replica before it in the chain,
    /// not answered yet: 0 once it has, the wait counted from then.
    after: u64,
    /// Of a chain: sent again, it goes with its mark, so that the replica
    /// applies it once whichever way it comes first.
    relayed: bool,
}

/// What a request to a cs is made at, kept with it so that it goes again
/// as it first went though the map is read again meanwhile: the session's
/// generation, the map's index, and the chunks it names.
#[derive(Clone, Copy)]
struct Stamp {
    generation: u64,
    index: u64,
    chunk: Option<ChunkRef>,
    to: Option<ChunkRef>,
}

/// Why a request was not made: what it is of is gone -- its piece, or the
/// data of it -- or there is no memory for it now.
enum Unmade {
    Gone,
    NoMemory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MdsWant {
    Attach,
    Map,
    Detach,
}

/// The ask of the mds the session's phase waits on.
struct MdsAsk {
    id: u64,
    want: MdsWant,
    bytes: Vec<u8>,
    sent: u64,
    again: Option<u64>,
}

/// A replica asked out, of its set at `version` as the view had it.
struct DownAsk {
    id: u64,
    bytes: Vec<u8>,
    sent: u64,
    again: Option<u64>,
    version: u32,
    /// Asked out as refusing this attach, not as silent.
    refused: bool,
    /// Its refusal said in the log already.
    said: bool,
}

/// A chunk being made the same on its replicas: its place, the piece being
/// copied, and whether that piece is being read or written.
struct Mend {
    place: u32,
    piece: u32,
    writing: bool,
    op: Option<u64>,
    /// Closes out, once its pieces are copied.
    closing: BTreeSet<u32>,
}

pub struct Session {
    name: String,
    me: String,
    /// This session's mailbox, by name and host, for a write's replicas to
    /// answer it at (N13): none, writes sent to each replica directly.
    answer: Option<String>,
    /// A write piece's request id at each replica it goes to (N13): one for
    /// the piece's life, however often and whichever way it is sent -- the
    /// first send, the chain's, the direct one when the chain is slow, those
    /// again when the map is read again -- so that the replica, which keeps
    /// the ids it applied, applies the piece once: a copy along a chain may
    /// come after the session's close of the chunk, or its next write of the
    /// blocks. Let go once the piece is over, or the replica out of it.
    piece_ids: BTreeMap<(u64, u32), u64>,
    writable: bool,
    force: bool,
    /// A handover's attach (`expect_writer`): the writer's generation the
    /// volume is taken from, 0 for none -- its first attach's alone.
    expect: u64,
    /// That attach refused: the writer was not of that generation -- the
    /// other side of the handover took it first (`writer_was_another`).
    not_the_writer: bool,
    /// The session's own, made by its driver: what its attach asked again is
    /// known by.
    token: u64,
    /// When the attach was first asked.
    attach_from: u64,
    phase: Phase,
    generation: u64,
    /// A read-only session's: the generation a writer would have been given
    /// as it attached, which its reads carry -- a writer attached since
    /// fences them (the review of 2026-11, its question 4). 0 for a writer.
    as_of: u64,
    /// The metadata's entry the map was read at, at least: what every
    /// request carries.
    index: u64,
    map: Map,
    /// A map being read, page by page.
    reading: Option<Map>,
    next_id: u64,
    mds: Option<MdsAsk>,
    downs: BTreeMap<(u32, u32), DownAsk>,
    subs: BTreeMap<u64, Sub>,
    pieces: BTreeMap<u64, Piece>,
    next_piece: u64,
    ops: BTreeMap<u64, OpState>,
    next_op: u64,
    /// Operations waiting their turn, in order.
    queue: VecDeque<u64>,
    /// Pieces waiting for the map read again.
    parked: Vec<u64>,
    fenced: BTreeSet<u32>,
    /// The start's reconcile: whether each cs has told every chunk of the
    /// volume it holds open -- a page at a time -- and those told, each by
    /// number and incarnation.
    held: BTreeMap<u32, bool>,
    held_chunks: BTreeSet<(u32, u32)>,
    /// The cs's written to since the last flush began.
    dirty: BTreeSet<u32>,
    /// Places written and not closed: when last written, and whether a
    /// flush since has made them durable.
    open: BTreeMap<u32, (u64, bool)>,
    /// Closes out for places idle: place -> cs's not answered.
    closing: BTreeMap<u32, BTreeSet<u32>>,
    /// Places whose close a cs refused as no replica of the chunk's set any
    /// more: not taken for closed until the map is read, which sends the
    /// close to the one that took that cs's place (`closes_to_view`).
    close_moved: BTreeSet<u32>,
    /// Places written again while their close was out: each write to one
    /// goes to every replica directly, behind that close on the way, and the
    /// close is sent no more -- until the place is closed again, when every
    /// close of before has come. Along a chain the write could pass the
    /// close, and a close sent again could come after it: either closed the
    /// chunk over the write, and a writer taken over before its next close
    /// found the chunk open nowhere, its reconcile leaving the replicas apart
    /// (found by tests/fuzz/nbs's cluster target after the review of 2026-11).
    direct: BTreeSet<u32>,
    /// Places the reconcile mends whether or not a replica holds their
    /// chunk open: those of the writes out when the session attached anew
    /// (N13c).
    mend_too: BTreeSet<u32>,
    mend: BTreeSet<u32>,
    mending: Option<Mend>,
    scratch: Vec<u8>,
    /// The operation `stop` was asked by, once it is.
    stop: Option<u64>,
    /// Read pieces each cs has answered, for a person: where a read went.
    reads: BTreeMap<u32, u64>,
    stop_flush: Option<u64>,
    /// The copy-ups under way, by place (N10).
    copies: BTreeMap<u32, CopyUp>,
    /// A pause for a snapshot, while one is (N10c2).
    pausing: Option<Pause>,
    /// Whether a request found no memory, since one last went: said once.
    starved: bool,
    /// Requests to send once the session serves again, or its map is read
    /// again: each with a stamp made then (`resend_later`, `reattach`).
    after_map: Vec<(u32, What)>,
    /// The attach under way is the session's own anew (`reattach`): it may
    /// take the volume from nobody, and is asked for as long as it takes;
    /// and when it was last said that it is.
    reattaching: bool,
    said_attach: u64,
    /// When the writer last told its host's mds it is there (`Ask::Here`).
    here_at: u64,
    /// The volume's first attach for writing, made empty and no clone: all
    /// of it reads as zeros (`fresh`).
    fresh: bool,
    /// The reconcile's pieces done, counted (`progress`).
    mended: u64,
    /// The fuzzer's (#97): a write's request made until then finds no
    /// memory.
    #[cfg(feature = "starve")]
    starve_until: u64,
    /// Its window, `WINDOW_BYTES` unless set (`set_window`).
    window: u64,
    trace: Option<Arc<dyn Trace>>,
}

impl Session {
    /// A session of volume `name` on host `me`, `token` its own -- 64 random
    /// bits, never 0: started by `start`.
    pub fn new(name: &str, me: &str, writable: bool, force: bool, token: u64) -> Session {
        Session {
            name: String::from(name), me: String::from(me), answer: None, piece_ids: BTreeMap::new(), writable, force,
            expect: 0, not_the_writer: false, token, attach_from: 0,
            phase: Phase::Attaching, generation: 0, as_of: 0,
            index: 0, map: Map::default(), reading: None, next_id: 1, mds: None, downs: BTreeMap::new(),
            subs: BTreeMap::new(), pieces: BTreeMap::new(), next_piece: 1, ops: BTreeMap::new(), next_op: 1,
            queue: VecDeque::new(), parked: Vec::new(), fenced: BTreeSet::new(), held: BTreeMap::new(),
            held_chunks: BTreeSet::new(),
            dirty: BTreeSet::new(), open: BTreeMap::new(), closing: BTreeMap::new(), close_moved: BTreeSet::new(),
            direct: BTreeSet::new(),
            mend_too: BTreeSet::new(),
            mend: BTreeSet::new(),
            mending: None, scratch: Vec::new(), stop: None, stop_flush: None, reads: BTreeMap::new(),
            copies: BTreeMap::new(), pausing: None, starved: false, after_map: Vec::new(), reattaching: false,
            said_attach: 0, here_at: 0, fresh: false, mended: 0,
            #[cfg(feature = "starve")]
            starve_until: 0,
            window: WINDOW_BYTES,
            trace: None,
        }
    }

    pub fn set_tracer(&mut self, tracer: Arc<dyn Trace>) {
        self.trace = Some(tracer);
    }

    /// Its writes passed along their replicas from now on (N13), each
    /// replica answering the driver's mailbox registered as `mailbox` for
    /// the cluster -- on this host, `me`. Without it a write goes to each
    /// replica directly.
    pub fn answer_at(&mut self, mailbox: &str) {
        self.answer = Some(alloc::format!("{}@{}", mailbox, self.me));
    }

    /// The places being closed now: never more than `CLOSING_MAX`.
    pub fn closing(&self) -> usize {
        self.closing.len()
    }

    /// Whether its writes go along chains (N13): a name to be answered at.
    pub fn chains(&self) -> bool {
        self.answer.is_some()
    }

    /// The fuzzer's (#97): every write's request made until `until` finds no
    /// memory, as a kernel's heap may refuse one.
    #[cfg(feature = "starve")]
    pub fn starve_until(&mut self, until: u64) {
        self.starve_until = until;
    }

    /// The session's window of reads and writes out, in bytes -- one smaller
    /// than its operations has to go alone (`pump`).
    pub fn set_window(&mut self, bytes: u64) {
        self.window = bytes;
    }

    /// The bytes of reads and writes the session lets out at once:
    /// `WINDOW_BYTES`, or its own.
    fn window(&self) -> u64 {
        self.window
    }

    /// Whether a request of `what` finds no memory now: the fuzzer's write
    /// starved (`starve_until`), and nothing else.
    #[cfg(feature = "starve")]
    fn starved_at(&self, what: What, now: u64) -> bool {
        now < self.starve_until
            && matches!(what, What::Piece(pid) if self.pieces.get(&pid).and_then(|p| self.ops.get(&p.op))
                .is_some_and(|o| o.kind == Kind::Write))
    }

    #[cfg(not(feature = "starve"))]
    fn starved_at(&self, _what: What, _now: u64) -> bool {
        false
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    /// The volume's size in bytes, once its map is read.
    pub fn size(&self) -> u64 {
        self.map.size
    }

    pub fn volume(&self) -> u32 {
        self.map.volume
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether its handover's attach (`expect_writer`) was refused because
    /// the volume's writer was not of the generation it named -- final, as
    /// a migration's decision needs it: asked again, it is refused again.
    /// False for any other failure, which may be no answer at all.
    pub fn writer_was_another(&self) -> bool {
        self.not_the_writer
    }

    /// Whether this is the volume's first attach for writing, the volume
    /// made empty and no clone: every byte of it reads as zeros, which a
    /// pour onto it leaves out. A generation of 1 said so before the
    /// cluster's generations were counted together; a clone's first
    /// attach -- its origin's data under it -- never is (the review of
    /// 2026-11: a pour onto a clone left the image's zeros out, the
    /// origin's bytes showing through).
    pub fn fresh(&self) -> bool {
        self.fresh
    }

    /// The host cs `cs` is on.
    pub fn host_of(&self, cs: u32) -> Option<&str> {
        self.map.hosts.get(&cs).map(|h| h.as_str())
    }

    /// Whether host `name` has a cs of the volume's map: one whose answers
    /// its driver takes as a cs's.
    pub fn knows_host(&self, name: &str) -> bool {
        self.map.hosts.values().chain(self.reading.iter().flat_map(|r| r.hosts.values())).any(|h| h == name)
    }

    /// The start's moves: each piece of the reconcile's done counts one, so
    /// that its driver waits for a start that goes on, however long.
    pub fn progress(&self) -> u64 {
        self.mended
    }

    /// Read pieces each cs has answered, by the cs's number.
    pub fn reads(&self) -> &BTreeMap<u32, u64> {
        &self.reads
    }

    /// Operations not done yet.
    pub fn busy(&self) -> usize {
        self.ops.values().filter(|o| o.tag & INTERNAL == 0).count()
    }

    /// The driver's reads and writes out -- their bytes, and how many --
    /// which the window holds to `WINDOW_BYTES`, or to one alone (`pump`).
    pub fn in_flight(&self) -> (u64, usize) {
        self.ops.values().filter(|o| o.out && matches!(o.kind, Kind::Read | Kind::Write) && o.tag & INTERNAL == 0)
            .fold((0, 0), |(bytes, n), o| (bytes + u64::from(o.len), n + 1))
    }

    /// Whether it is paused for a snapshot (N10c2).
    pub fn paused(&self) -> bool {
        self.pausing.is_some()
    }

    /// Whether some set of the volume, as the session's view has it, writes
    /// cs `cs`: an active member of it, or its joiner.
    pub fn writes(&self, cs: u32) -> bool {
        self.map.written_cs().contains(&cs)
    }

    /// Whether set `set`, as the session's view has it, writes cs `cs`.
    pub fn writes_in(&self, set: u32, cs: u32) -> bool {
        self.map.sets.get(&set).is_some_and(|s| s.written_to(cs))
    }

    /// The session's view of the volume's sets, for a person: each set's
    /// version, its members and their states, its joiner, and whether the
    /// view is behind it.
    pub fn view(&self) -> String {
        let mut said = String::new();
        for (id, s) in &self.map.sets {
            let members: Vec<String> = (0..REPLICAS).map(|i| alloc::format!("{}{}", s.cs[i],
                if s.replicas[i] == ReplicaState::Active { "" } else { " down" })).collect();
            let _ = core::fmt::Write::write_fmt(&mut said, format_args!(
                "[set {} v{}: {}{}{}] ", id, s.version, members.join(", "),
                s.joiner.map_or(String::new(), |j| alloc::format!("; joiner {}", j)),
                if s.stale { "; behind" } else { "" }));
        }
        said
    }

    /// What the session waits on, for a person: its operations, requests,
    /// closes and asks out.
    ///
    /// Each table's first `REPORT_NAMED` entries are named, the rest counted:
    /// a session stuck with thousands of places open said them all, past
    /// what the kernel's heap gives at once (found by the review of 2026-11).
    pub fn report(&self) -> String {
        fn more(s: &mut String, n: usize) {
            if n > REPORT_NAMED {
                *s += &alloc::format!(" ... and {} more", n - REPORT_NAMED);
            }
        }
        let (flying, many) = self.in_flight();
        let mut s = alloc::format!("{:?}, generation {}: {} operations, {} reads and writes out of {} bytes, the \
                                    window {}", self.phase, self.generation, self.ops.len(), many, flying,
                                   self.window());
        for (id, o) in self.ops.iter().take(REPORT_NAMED) {
            s += &alloc::format!(" [#{} {:?} {}+{} pieces {} waiting {:?} out {}]", id, o.kind, o.offset, o.len,
                                 o.pieces, o.waiting, o.out);
        }
        more(&mut s, self.ops.len());
        s += &alloc::format!("; pieces {:?}", self.pieces.iter().take(REPORT_NAMED).map(|(id, p)| (*id, p.op, p.place))
            .collect::<Vec<_>>());
        more(&mut s, self.pieces.len());
        s += &alloc::format!("; queue {:?}", self.queue.iter().take(REPORT_NAMED).collect::<Vec<_>>());
        more(&mut s, self.queue.len());
        s += &alloc::format!("; parked {:?}", self.parked.iter().take(REPORT_NAMED).collect::<Vec<_>>());
        more(&mut s, self.parked.len());
        s += "; requests";
        for (id, sub) in self.subs.iter().take(REPORT_NAMED) {
            s += &alloc::format!(" [#{} cs {} {:?}]", id, sub.cs, sub.what);
        }
        more(&mut s, self.subs.len());
        s += &alloc::format!("; open {:?}", self.open.iter().take(REPORT_NAMED).collect::<Vec<_>>());
        more(&mut s, self.open.len());
        s += &alloc::format!("; closing {:?}", self.closing.iter().take(REPORT_NAMED).collect::<Vec<_>>());
        more(&mut s, self.closing.len());
        s += &alloc::format!("; asked out {:?}", self.downs.keys().take(REPORT_NAMED).collect::<Vec<_>>());
        more(&mut s, self.downs.len());
        s += &alloc::format!("; stop {:?}/{:?}; mds {:?}", self.stop, self.stop_flush, self.mds.as_ref().map(|m| m.want));
        if let Some(p) = &self.pausing {
            s += &alloc::format!("; paused for snapshot {} ({:?}) since {}", p.pause, p.stage, p.since);
        }
        for (place, c) in self.copies.iter().take(REPORT_NAMED) {
            s += &alloc::format!("; copy-up of place {}: to {:?}, members {:?}, held {} pieces, asking {:?}{}", place,
                                 c.to, c.waiting, c.held.len(), c.ask.as_ref().map(|a| if a.done { "done" } else { "up" }),
                                 if c.after_map { ", after the map" } else { "" });
        }
        more(&mut s, self.copies.len());
        s
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// A cs request's id on its chunk's bulk lane. The map place, not the
    /// chunk number, so a copy-up keeps the lane too; everything that orders
    /// the volume as a whole stays on the first. A retry keeps this id, and a
    /// cs's answer carries it back as its reference.
    fn take_id_for(&mut self, what: What) -> u64 {
        let key = match what {
            What::Close(place) | What::CopyUp(place) => u64::from(place),
            What::Piece(pid) => self.pieces.get(&pid).map_or(0, |p| u64::from(p.place)),
            What::Fence | What::Held(_) | What::Flush(_) => 0,
        };
        let id = bulk_id(self.next_id, key);
        self.next_id = id + 1;
        id
    }

    /* ---- the mds ---- */

    fn ask_mds(&mut self, want: MdsWant, ask: Ask, now: u64, out: &mut Vec<Out>) {
        let id = self.take_id();
        let bytes = Asking { id, ask }.encode();
        out.push(Out::Send { to: To::Mds, id, bytes: bytes.clone() });
        self.mds = Some(MdsAsk { id, want, bytes, sent: now, again: None });
    }

    /// Its attach, before `start`, a handover's (plans/vm-migration.md):
    /// the volume taken for writing from the writer of `generation` alone,
    /// and the session failed -- refused, `NotTheWriter` -- where the writer
    /// is another by then.
    pub fn expect_writer(&mut self, generation: u64) {
        if self.writable {
            self.expect = generation;
        }
    }

    /// The session started: the volume attached.
    pub fn start(&mut self, now: u64, out: &mut Vec<Out>) {
        self.attach_from = now;
        let ask = Ask::Attach { name: self.name.clone(), writable: self.writable, force: self.force,
                                token: self.token, expect: self.expect };
        self.ask_mds(MdsWant::Attach, ask, now, out);
    }

    fn ask_map(&mut self, from: u32, now: u64, out: &mut Vec<Out>) {
        let ask = Ask::Map { name: self.name.clone(), from, count: MAP_MAX, index: self.index };
        self.ask_mds(MdsWant::Map, ask, now, out);
    }

    /// What this host's mds said.
    pub fn on_mds(&mut self, bytes: &[u8], now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        /* Detached or failed: an answer to an ask of before means nothing */
        if matches!(self.phase, Phase::Detached | Phase::Failed(_)) {
            return;
        }
        let Some(s) = Saying::decode(bytes) else { return };
        /* A pause for a snapshot (N10c2): asked unasked, and its end */
        match s.said {
            Said::Pause { pause } => return self.on_pause(pause, now, bufs, out),
            Said::GoOn { pause, index } => return self.on_go_on(pause, index, now, bufs, out),
            _ => {}
        }
        if self.mds.as_ref().is_some_and(|m| m.id == s.id) {
            self.on_mds_ask(s.said, now, bufs, out);
            return;
        }
        let copy = self.copies.iter().find(|(_, c)| c.ask.as_ref().is_some_and(|a| a.id == s.id)).map(|(&p, _)| p);
        if let Some(place) = copy {
            self.on_copy_said(place, s.said, now, bufs, out);
            return;
        }
        let Some(&key) = self.downs.iter().find(|(_, d)| d.id == s.id).map(|(k, _)| k) else { return };
        let (refused, said) = self.downs.get(&key).map_or((false, false), |d| (d.refused, d.said));
        match s.said {
            Said::Down { version, index } => {
                self.downs.remove(&key);
                self.index = self.index.max(index);
                self.taken_out(key.0, key.1, version, now, bufs, out);
            }
            /* Asked again in a moment -- while there is still a reason to:
               the replica answered since, nothing waits for it, and the ask
               is let go of. Kept for the session's life, it was asked every
               200 ms, a look of the leader's at the replica every 2 s, and
               the first look a moment late took a replica out that nothing
               waited for (found by the review of 2026-11) */
            Said::NotNow(_) | Said::Behind { .. } => {
                if !refused && !self.waits_for(key.0, key.1, now) {
                    self.downs.remove(&key);
                } else if let Some(d) = self.downs.get_mut(&key) {
                    d.again = Some(now + AGAIN_NS);
                }
            }
            Said::NotTheWriter => {
                /* Attached elsewhere since: what this one writes is fenced */
                self.fail("the volume was attached elsewhere: this attach is fenced", out);
            }
            Said::LastReplica if refused => {
                /* It refuses this attach, and nothing else has the chunk */
                out.push(Out::Say(alloc::format!("nbs: cs {}, set {}'s last active replica, refuses volume {}'s \
                                                  attach at generation {}", key.1, key.0, self.name,
                                                 self.generation)));
                self.fail(LOST_LAST, out);
            }
            Said::LastReplica | Said::Refused(_) => {
                /* Silent, and its set's last active replica: it stays in, the
                   request goes on being sent, and it is asked about again a
                   second on. Refused otherwise -- no replica of the set as the
                   mds has it, its place joined by another since (N9), or the
                   set no longer the volume's -- the view is behind: the map
                   read again, which drops the ask, and what waits for the cs
                   is done as it comes due, by a view that no longer writes
                   it there (found by tests/fuzz/nbs's cluster target, N9d: a cs
                   lost for good, its places joined by others, and the
                   writer's stop waited for it for good) */
                if !said {
                    let why = match &s.said {
                        Said::Refused(why) => why.as_str(),
                        _ => "the set's last active replica: writes wait for it",
                    };
                    out.push(Out::Say(alloc::format!("nbs: cs {} of set {} not taken out: {}", key.1, key.0, why)));
                }
                if let Some(d) = self.downs.get_mut(&key) {
                    d.again = Some(now + RESEND_NS);
                    d.said = true;
                }
                if matches!(s.said, Said::Refused(_)) {
                    self.refresh(now, out);
                }
            }
            _ => {}
        }
    }

    fn on_mds_ask(&mut self, said: Said, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some(want) = self.mds.as_ref().map(|m| m.want) else { return };
        match (want, said) {
            (_, Said::NotNow(_)) | (_, Said::Behind { .. }) => {
                if let Some(m) = self.mds.as_mut() {
                    m.again = Some(now + AGAIN_NS);
                }
            }
            /* A handover's attach refused: the writer is not of the
               generation it named -- the other side's take landed first
               (plans/vm-migration.md). Final, and said so: the driver tells
               it from an attach that had no answer */
            (MdsWant::Attach, Said::NotTheWriter) => {
                self.mds = None;
                self.not_the_writer = true;
                self.fail("not the volume's writer: attached elsewhere since", out);
            }
            (MdsWant::Attach, Said::Attached { generation, index, first }) => {
                self.mds = None;
                /* A handover's is its first attach's alone */
                self.expect = 0;
                if !self.reattaching {
                    self.fresh = first;
                }
                if self.writable {
                    self.generation = generation;
                } else {
                    self.as_of = generation;
                }
                self.index = index;
                self.phase = Phase::Mapping;
                self.reading = Some(Map::default());
                self.ask_map(0, now, out);
            }
            (MdsWant::Map, Said::Map { volume, size_mib, places, index, from, map, hosts }) => {
                self.mds = None;
                self.index = self.index.max(index);
                let r = self.reading.get_or_insert_with(Map::default);
                if from as usize != r.places.len() {
                    /* A page not the next: read again from the start */
                    *r = Map::default();
                    self.ask_map(0, now, out);
                    return;
                }
                r.volume = volume;
                r.size = size_mib << 20;
                for p in &map {
                    if p.shared {
                        r.shared.insert(r.places.len() as u32);
                    }
                    r.places.push((p.chunk.chunk, p.chunk.incarnation, p.chunk.epoch.set));
                    r.sets.insert(p.chunk.epoch.set, SetInfo { version: p.chunk.epoch.version, cs: p.cs,
                                                               replicas: p.replicas, joiner: p.joiner,
                                                               stale: false });
                }
                for (cs, host) in hosts {
                    r.hosts.insert(cs, host);
                }
                if (r.places.len() as u32) < places && !map.is_empty() {
                    let next = r.places.len() as u32;
                    self.ask_map(next, now, out);
                    return;
                }
                let read = self.reading.take().unwrap_or_default();
                let before: BTreeMap<u32, u32> = self.map.sets.iter().map(|(&id, s)| (id, s.version)).collect();
                self.map = read;
                self.mapped(&before, now, bufs, out);
            }
            (MdsWant::Detach, Said::Detached { .. }) => {
                self.mds = None;
                self.phase = Phase::Detached;
                if let Some(tag) = self.stop.take() {
                    out.push(Out::Done { tag, ok: true });
                }
            }
            (_, Said::Refused(why)) => {
                self.mds = None;
                if want == MdsWant::Detach {
                    /* Let go of already, or never had: detached all the same */
                    self.phase = Phase::Detached;
                    if let Some(tag) = self.stop.take() {
                        out.push(Out::Done { tag, ok: true });
                    }
                    return;
                }
                self.fail(&why, out);
            }
            _ => {}
        }
    }

    /// The map read -- `before`, each set's version in the view before it:
    /// on with the session's start, or the parked pieces sent again, and the
    /// writes out by a view of their set that changed.
    fn mapped(&mut self, before: &BTreeMap<u32, u32>, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        match self.phase {
            Phase::Mapping => {
                self.phase = Phase::Fencing;
                if !self.writable {
                    /* A read-only attach fences nothing, writes nothing */
                    self.serve(now, bufs, out);
                    return;
                }
                for cs in self.map.written_cs() {
                    self.send(cs, What::Fence, now, bufs, out);
                }
                self.fences_done(now, bufs, out);
            }
            _ => {
                /* A cs the view writes now that the start has not fenced -- a
                   member joined meanwhile -- fenced: the start waits for it */
                if self.phase == Phase::Fencing && self.writable {
                    self.fence_unfenced(now, bufs, out);
                    self.fences_done(now, bufs, out);
                }
                /* A write out by a view of its set the map read finds changed:
                   sent again by the view now, waiting for the replicas it has
                   in -- a member or a joiner come since among them, one gone
                   not -- so that taking one out never leaves it done with
                   fewer than the set's view has */
                let changed: Vec<u64> = self.pieces.iter()
                    .filter(|(pid, p)| !self.parked.contains(pid)
                            && self.ops.get(&p.op).is_some_and(|o| o.kind != Kind::Read)
                            && self.map.set_of(p.place).is_some_and(|(set, s)| before.get(&set) != Some(&s.version)))
                    .map(|(&id, _)| id).collect();
                for pid in changed {
                    self.subs.retain(|_, s| s.what != What::Piece(pid));
                    self.send_piece(pid, now, bufs, out);
                }
                let parked = core::mem::take(&mut self.parked);
                for pid in parked {
                    self.send_piece(pid, now, bufs, out);
                }
                self.send_after_map(now, bufs, out);
                self.closes_to_view(before, now, bufs, out);
                self.moved_closes_done(now, bufs, out);
                /* An ask to take a cs out of a set the view no longer writes it
                   in dropped: asked again, it would be refused for as long as
                   the session lives. What waits for that cs is settled as it
                   comes due: a request to a cs no set writes done as silent
                   (`ask_out`), a close it is not in the chunk's set for done
                   as refused so. One of a set at another version now dropped
                   too: the metadata refuses it as stale, and a replica still
                   silent is asked out again, of the set as it is */
                let map = &self.map;
                self.downs.retain(|&(set, cs), d| map.sets.get(&set).is_some_and(|s| s.written_to(cs)
                                                                                  && s.version == d.version));
                /* Copy-ups that waited for the map: asked again from their
                   start -- or, their chunk shared no longer as the map says
                   now, over */
                let again: Vec<u32> = self.copies.iter().filter(|(_, c)| c.after_map).map(|(&p, _)| p).collect();
                for place in again {
                    if let Some(c) = self.copies.get_mut(&place) {
                        c.after_map = false;
                    }
                    if self.map.shared.contains(&place) {
                        self.ask_copy(place, false, now, out);
                    } else if let Some(&(chunk, incarnation, _)) = self.map.places.get(place as usize) {
                        self.copied(place, chunk, incarnation, now, bufs, out);
                    }
                }
                /* Paused for a snapshot and told to go on: on, the map read
                   anew at the snapshot's entry or after */
                if self.pausing.as_ref().is_some_and(|p| p.stage == PauseStage::Map) {
                    self.unpause(now, bufs, out);
                }
            }
        }
    }

    /// The closes out -- the driver's and the reconcile's -- of places whose
    /// set the map read finds at another version, sent to every replica the
    /// view writes now that the close waits on no answer from: a joiner
    /// come since among them, which may hold the chunk open as the source
    /// it copied it from did (`Store::close_copy`), and is closed only by
    /// the writer whose mark it is. Sent by the view before alone, the
    /// close was done and the joiner's mark left open at the writer's own
    /// generation; a source refuses a close by a view older than its chunk,
    /// so that its writer reads its map and comes here (the review of
    /// 2026-11, its question 5). A replica that has closed the chunk already
    /// closes nothing again.
    fn closes_to_view(&mut self, before: &BTreeMap<u32, u32>, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let changed = |map: &Map, place: u32| -> Option<BTreeSet<u32>> {
            map.set_of(place).filter(|(set, s)| before.get(set) != Some(&s.version)).map(|(_, s)| s.written().collect())
        };
        let mut sends: Vec<(u32, u32)> = Vec::new();
        for (&place, waiting) in self.closing.iter_mut() {
            for cs in changed(&self.map, place).unwrap_or_default() {
                if waiting.insert(cs) {
                    sends.push((cs, place));
                }
            }
        }
        if let Some(m) = self.mending.as_mut().filter(|m| !m.closing.is_empty()) {
            for cs in changed(&self.map, m.place).unwrap_or_default() {
                if m.closing.insert(cs) {
                    sends.push((cs, m.place));
                }
            }
        }
        for (cs, place) in sends {
            self.send(cs, What::Close(place), now, bufs, out);
        }
    }

    /// A fence sent to every cs the view writes that has none, and none on
    /// its way: one come into the view since the start's fences went.
    /// Whether one is still not fenced.
    fn fence_unfenced(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) -> bool {
        let need: Vec<u32> = self.map.written_cs().into_iter().filter(|cs| !self.fenced.contains(cs)).collect();
        for &cs in &need {
            if !self.subs.values().any(|s| s.cs == cs && s.what == What::Fence) {
                self.send(cs, What::Fence, now, bufs, out);
            }
        }
        !need.is_empty()
    }

    /// Asked again where a page of it was refused: the map, from the start.
    fn refresh(&mut self, now: u64, out: &mut Vec<Out>) {
        if self.mds.is_some() {
            return;
        }
        self.reading = Some(Map::default());
        self.ask_map(0, now, out);
    }

    /* ---- requests to cs's ---- */

    /// What a request of `what` is made at now: None where what it names
    /// is not in the map, or gone.
    fn stamp(&self, what: What) -> Option<Stamp> {
        let (chunk, to) = match what {
            What::Fence | What::Held(_) | What::Flush(_) => (None, None),
            What::Close(place) => (Some(self.map.chunk(place)?), None),
            What::CopyUp(place) => {
                let from = self.map.chunk(place)?;
                let (chunk, incarnation) = self.copies.get(&place)?.to?;
                (Some(from), Some(ChunkRef { chunk, incarnation, epoch: from.epoch }))
            }
            What::Piece(pid) => (Some(self.map.chunk(self.pieces.get(&pid)?.place)?), None),
        };
        Some(Stamp { generation: if self.writable { self.generation } else { 0 }, index: self.index, chunk, to })
    }

    /// The bytes of a request of `what` made at `stamp`, its id left 0: a
    /// write's data from its operation's buffer -- the driver's, or the
    /// session's own for a reconcile's copy.
    fn request(&self, what: What, stamp: &Stamp, bufs: &dyn Buffers, relay: Option<&Relay<'_>>)
        -> Result<Vec<u8>, Unmade> {
        let (volume, generation, index) = (self.map.volume, stamp.generation, stamp.index);
        let named = |c: Option<ChunkRef>| c.ok_or(Unmade::Gone);
        let op = match what {
            What::Fence => Op::Fence { index },
            What::Held(from) => Op::Held { from },
            What::Flush(_) => Op::Flush,
            What::Close(place) => Op::Close { chunk: named(stamp.chunk)?, position: place, index },
            What::CopyUp(place) => Op::CopyUp { from: named(stamp.chunk)?, to: named(stamp.to)?, position: place, index },
            What::Piece(pid) => {
                let p = self.pieces.get(&pid).ok_or(Unmade::Gone)?;
                let o = self.ops.get(&p.op).ok_or(Unmade::Gone)?;
                let chunk = named(stamp.chunk)?;
                match o.kind {
                    Kind::Read => Op::Read { chunk, position: p.place, index, offset: p.inside, len: p.len,
                                             as_of: if self.writable { 0 } else { self.as_of } },
                    _ => {
                        let all = if o.tag & INTERNAL != 0 { &self.scratch[..] } else { bufs.data(o.tag) };
                        let data = all.get(p.at as usize..(p.at + p.len) as usize).ok_or(Unmade::Gone)?;
                        let op = Op::Write { chunk, position: p.place, index, offset: p.inside, data };
                        let req = Request { id: 0, volume, generation, op };
                        let made = match relay {
                            Some(r) => req.try_encode_relayed(r),
                            None => req.try_encode(),
                        };
                        return made.ok_or(Unmade::NoMemory);
                    }
                }
            }
        };
        Ok(Request { id: 0, volume, generation, op }.encode())
    }

    /// A request to cs `cs` made and sent -- or, with no memory for it now,
    /// sent in a moment.
    fn send(&mut self, cs: u32, what: What, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some(stamp) = self.stamp(what) else { return };
        /* A write of a session whose writes go along chains goes with its
           mark however it is sent -- to one replica again after a refusal,
           to each where its chain could not be had: sent without it, it
           would be written as often as it came, and a copy of it late by
           another way than a newer write of its blocks put older data over
           that one (found by the cluster target, N13: a piece sent again
           after a `NotFenced`, late behind a chain's newer one) */
        let chained = matches!(what, What::Piece(pid) if self.chained_write(pid));
        let id = match what {
            What::Piece(pid) if chained => self.piece_id(pid, cs),
            _ => self.take_id_for(what),
        };
        self.subs.insert(id, Sub { cs, what, stamp, sent: now, first: now, went: false, again: None, chained: false,
                                   after: 0, relayed: chained });
        self.transmit(id, now, bufs, out);
    }

    /// Request `id` made again as it first was, and sent: its bytes the
    /// send's alone, kept by nobody once the driver has handed them on.
    fn transmit(&mut self, id: u64, now: u64, bufs: &dyn Buffers, out: &mut Vec<Out>) {
        let Some(s) = self.subs.get(&id) else { return };
        let (cs, what, stamp, relayed) = (s.cs, s.what, s.stamp, s.relayed);
        let made = if self.starved_at(what, now) {
            Err(Unmade::NoMemory)
        } else if let (true, Some(answer)) = (relayed, self.answer.as_deref()) {
            /* A write of a chain sent directly: with its mark, for the
               replica to apply it once */
            let relay = Relay { answer, mark: self.mark_for(cs), next: Vec::new() };
            self.request(what, &stamp, bufs, Some(&relay))
        } else {
            self.request(what, &stamp, bufs, None)
        };
        match made {
            Ok(mut bytes) => {
                /* The id is the request's first eight bytes */
                bytes[..8].copy_from_slice(&id.to_le_bytes());
                out.push(Out::Send { to: To::Cs(cs), id, bytes });
                if let Some(s) = self.subs.get_mut(&id) {
                    s.sent = now;
                    s.again = None;
                    s.chained = false;
                    if !s.went {
                        s.went = true;
                        s.first = now;
                    }
                }
                self.left(what);
                self.starved = false;
            }
            Err(Unmade::Gone) => {
                self.subs.remove(&id);
            }
            Err(Unmade::NoMemory) => {
                if let Some(s) = self.subs.get_mut(&id) {
                    s.again = Some(now + AGAIN_NS);
                }
                if !self.starved {
                    self.starved = true;
                    out.push(Out::Say(alloc::format!("nbs: volume {}: no memory for a request to cs {} -- sent \
                                                      again in a moment", self.name, cs)));
                }
            }
        }
    }

    /// Write piece `pid` sent once, along its replicas `to` (N13): its own
    /// host's first where they have one, then the others in the set's
    /// order; each replica passes it on to the next as it takes it and
    /// answers this session's mailbox by name. Each hop a request of its own
    /// -- its id, its sub -- the first sent now, the others chained. Whether
    /// it went so: not where the session has no name to be answered at, a
    /// replica's host is not known, or there is no memory for it now -- the
    /// piece then sent to each replica directly, as before.
    fn send_chain(&mut self, pid: u64, to: &[u32], now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) -> bool {
        let what = What::Piece(pid);
        let Some(answer) = self.answer.clone() else { return false };
        let Some(stamp) = self.stamp(what) else { return false };
        if self.starved_at(what, now) {
            return false;
        }
        let mut chain: Vec<u32> = to.iter().copied().filter(|cs| self.map.hosts.get(cs) == Some(&self.me)).collect();
        chain.extend(to.iter().copied().filter(|cs| self.map.hosts.get(cs) != Some(&self.me)));
        let Some(hosts) = chain[1..].iter().map(|cs| self.map.hosts.get(cs).cloned()).collect::<Option<Vec<String>>>()
        else {
            return false;
        };
        let ids: Vec<u64> = chain.iter().map(|&cs| self.piece_id(pid, cs)).collect();
        for (k, &cs) in chain.iter().enumerate() {
            let head = k == 0;
            let after = if head { 0 } else { ids[k - 1] };
            self.subs.insert(ids[k], Sub { cs, what, stamp, sent: now, first: now, went: head, again: None,
                                           chained: !head, after, relayed: true });
        }
        /* Each hop's mark taken with its own request out: none of its ids
           at or above it is answered */
        let marks: Vec<u64> = chain.iter().map(|&cs| self.mark_for(cs)).collect();
        let next: Vec<Hop<'_>> = (1..chain.len()).map(|k| Hop { id: ids[k], mark: marks[k], host: &hosts[k - 1] })
            .collect();
        let relay = Relay { answer: &answer, mark: marks[0], next };
        let made = self.request(what, &stamp, bufs, Some(&relay));
        drop(relay);
        let Ok(mut bytes) = made else {
            for id in &ids {
                self.subs.remove(id);
            }
            return false;
        };
        /* The id is the request's first eight bytes */
        bytes[..8].copy_from_slice(&ids[0].to_le_bytes());
        out.push(Out::Send { to: To::Cs(chain[0]), id: ids[0], bytes });
        self.left(what);
        self.starved = false;
        true
    }

    /// A request of `what` sent: a piece's has reached a replica.
    fn left(&mut self, what: What) {
        if let What::Piece(pid) = what {
            if let Some(p) = self.pieces.get_mut(&pid) {
                p.left = true;
            }
        }
    }

    /// Request `id` answered, whatever it says: the replica after it in its
    /// write's chain, passed the piece as it was taken, waited for from now
    /// (N13).
    fn answered_before(&mut self, id: u64, now: u64) {
        for s in self.subs.values_mut().filter(|s| s.chained && s.after == id) {
            s.after = 0;
            s.sent = now;
        }
    }

    /// Requests `gone` let go of unanswered -- their replicas out of the
    /// piece: those after them in their chains sent directly now, as nobody
    /// may have passed them on (N13).
    fn chain_broken(&mut self, gone: &[u64], now: u64, bufs: &dyn Buffers, out: &mut Vec<Out>) {
        let next: Vec<u64> = self.subs.iter().filter(|(_, s)| s.chained && s.after != 0 && gone.contains(&s.after))
            .map(|(&id, _)| id).collect();
        for id in next {
            self.transmit(id, now, bufs, out);
        }
    }

    /// The mark of the session's requests to cs `cs` (N13): every one of
    /// them below it answered, and no write piece's id there below it to be
    /// sent again -- the lowest of those out and of the pieces' it is in,
    /// or the next.
    fn mark_for(&self, cs: u32) -> u64 {
        let out = self.subs.iter().filter(|(_, s)| s.cs == cs).map(|(&id, _)| id);
        let pieces = self.piece_ids.iter().filter(|(&(_, c), _)| c == cs).map(|(_, &id)| id);
        out.chain(pieces).min().unwrap_or(self.next_id)
    }

    /// Whether write piece `pid`'s operation is the only write out: no
    /// piece of another's sent to a replica and not done (`Piece.left`). Its
    /// pieces go to each replica directly then, a chain's hops one after
    /// another being all its time at depth 1 (N13c).
    fn alone(&self, pid: u64) -> bool {
        let Some((op, place)) = self.pieces.get(&pid).map(|p| (p.op, p.place)) else { return false };
        /* Behind a close of before (`direct`) */
        if self.direct.contains(&place) {
            return true;
        }
        !self.pieces.values().any(|q| {
            q.op != op && q.left && self.ops.get(&q.op).is_some_and(|o| o.kind == Kind::Write)
        })
    }

    /// Whether piece `pid` is a write of a session whose writes go along
    /// chains: its ids the piece's (`piece_ids`).
    fn chained_write(&self, pid: u64) -> bool {
        self.answer.is_some()
            && self.pieces.get(&pid).and_then(|p| self.ops.get(&p.op)).is_some_and(|o| o.kind != Kind::Read)
    }

    /// Write piece `pid`'s request id at cs `cs`: the one it has, or a new
    /// one, kept for the piece's life.
    fn piece_id(&mut self, pid: u64, cs: u32) -> u64 {
        if let Some(&id) = self.piece_ids.get(&(pid, cs)) {
            return id;
        }
        let id = self.take_id_for(What::Piece(pid));
        self.piece_ids.insert((pid, cs), id);
        id
    }

    fn send_piece(&mut self, pid: u64, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some(p) = self.pieces.get(&pid) else { return };
        let Some(o) = self.ops.get(&p.op) else { return };
        let Some((_, set)) = self.map.set_of(p.place) else {
            self.piece_done(pid, false, now, bufs, out);
            return;
        };
        match o.kind {
            Kind::Read => {
                /* This host's active replica, or the first one not tried */
                let mut pick = None;
                for cs in set.cs.iter().copied().filter(|&c| set.active(c)) {
                    if self.map.hosts.get(&cs).is_some_and(|h| *h == self.me) && !p.tried.contains(&cs) {
                        pick = Some(cs);
                        break;
                    }
                }
                let pick = pick.or_else(|| set.cs.iter().copied().find(|&c| set.active(c) && !p.tried.contains(&c)))
                    .or_else(|| set.cs.iter().copied().find(|&c| set.active(c)));
                /* No active replica in the view: it is behind the set, whose
                   last active member is never taken out -- a joiner become a
                   member since, its last one taken out of it meanwhile. The
                   read waits for the map read again, rather than fail (found
                   by the cluster target with joins, N9d: a reconcile's read
                   failed so, and the session with it); its deadline holds */
                let Some(cs) = pick else {
                    if !self.parked.contains(&pid) {
                        self.parked.push(pid);
                    }
                    self.refresh(now, out);
                    return;
                };
                if let Some(p) = self.pieces.get_mut(&pid) {
                    p.tried.insert(cs);
                    p.waiting = BTreeSet::from([cs]);
                }
                self.send(cs, What::Piece(pid), now, bufs, out);
            }
            _ => {
                /* A chunk shared, or a copy-up pending there (N10): the write
                   held while it is copied up. The reconcile's own writes
                   apart: what they write is what one of the chunk's replicas
                   holds already, the same for every map that names it -- a
                   snapshot's too, whose replicas it makes the same as well --
                   and held for a copy-up, which waits for any join of the
                   set, a join stuck failed the session at their deadline
                   (found by tests/fuzz/nbs's cluster target, N13c: a reconcile
                   after a pause given up, the set's one source's device
                   failed under its joiner) */
                let place = p.place;
                if self.map.shared.contains(&place) && o.tag & INTERNAL == 0 {
                    self.hold_for_copy(pid, place, now, out);
                    return;
                }
                for c in self.copies.values_mut() {
                    c.held.retain(|&x| x != pid);
                }
                /* A view behind its set may lack a joiner: the write waits for
                   the map */
                if set.stale {
                    if !self.parked.contains(&pid) {
                        self.parked.push(pid);
                    }
                    return;
                }
                let to: Vec<u32> = set.written().collect();
                if let Some(p) = self.pieces.get_mut(&pid) {
                    p.waiting = to.iter().copied().collect();
                }
                /* Along a chain where another write is out with it: one
                   copy leaves this host. A write alone goes to each replica
                   directly, with its mark as a chain's sent directly does:
                   its time the slowest replica's, not the chain's hops one
                   after another -- at depth 1 the chain halved a 256 KiB
                   write's speed, its middle replica taking the whole piece
                   before it passed it on (N13b) */
                if to.len() > 1 && !self.alone(pid) && self.send_chain(pid, &to, now, bufs, out) {
                    return;
                }
                for cs in to {
                    self.send(cs, What::Piece(pid), now, bufs, out);
                }
            }
        }
    }

    /// A cs's answer to a request.
    pub fn on_cs(&mut self, bytes: &[u8], now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        /* Detached or failed: an answer to a request of before means
           nothing, as the mds's does not -- a copy-up's member refusing its
           copy as `NotAttached` once the stop had let the volume go failed
           a session detached (found by tests/fuzz/nbs's cluster target, N13c) */
        if matches!(self.phase, Phase::Detached | Phase::Failed(_)) {
            return;
        }
        let Some(a) = Answer::decode(bytes) else { return };
        let Some(sub) = self.subs.get(&a.id) else { return };
        let (cs, what) = (sub.cs, sub.what);
        self.answered_before(a.id, now);
        if let Reply::Refused(why) = a.reply {
            self.refused(a.id, cs, what, why, now, bufs, out);
            return;
        }
        self.subs.remove(&a.id);
        match (what, a.reply) {
            (What::Piece(pid), Reply::Done) => {
                /* Dirty from its answer on: a flush launched before it came
                   took the cs's then, and one launched after flushes this */
                self.dirty.insert(cs);
                self.replica_has(pid, cs, now, bufs, out);
            }
            (What::Piece(pid), Reply::Data(d)) => {
                let Some(p) = self.pieces.get(&pid) else { return };
                let Some(o) = self.ops.get(&p.op) else { return };
                if d.len() != p.len as usize {
                    self.piece_done(pid, false, now, bufs, out);
                    return;
                }
                let (tag, at) = (o.tag, p.at as usize);
                *self.reads.entry(cs).or_default() += 1;
                if tag & INTERNAL != 0 {
                    if let Some(to) = self.scratch.get_mut(at..at + d.len()) {
                        to.copy_from_slice(d);
                    }
                } else {
                    bufs.fill(tag, at, d);
                }
                self.piece_done(pid, true, now, bufs, out);
            }
            (What::Fence, Reply::Fenced { generation }) => {
                if generation != self.generation {
                    self.fail("the volume is fenced at a newer generation: attached elsewhere", out);
                    return;
                }
                self.fenced.insert(cs);
                self.fences_done(now, bufs, out);
            }
            (What::Held(_), Reply::Held(list)) => {
                self.held_chunks.extend(list.iter().map(|&(c, i, _)| (c, i)));
                match list.last() {
                    Some(&(last, ..)) if list.len() >= nbswire::PAGE && last < u32::MAX => {
                        self.send(cs, What::Held(last + 1), now, bufs, out);
                    }
                    _ => {
                        self.held.insert(cs, true);
                        self.helds_done(now, bufs, out);
                    }
                }
            }
            (What::Flush(op), Reply::Done) => {
                if let Some(o) = self.ops.get_mut(&op) {
                    o.waiting.remove(&cs);
                }
                self.flush_progress(op, now, bufs, out);
            }
            (What::Close(place), Reply::Closed(_)) => self.closed(place, cs, now, bufs, out),
            (What::CopyUp(place), Reply::Done) => {
                if let Some(c) = self.copies.get_mut(&place) {
                    c.waiting.remove(&cs);
                    c.copied.insert(cs);
                }
                self.copy_progress(place, now, out);
            }
            _ => {}
        }
    }

    /// A request the channel gave back, by the id it went with: a cs that is
    /// not there is as one that does not answer -- asked out at once.
    pub fn on_bounce(&mut self, id: u64, gone: bool, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        /* Detached or failed: nothing of before to send again, nor any cs
           to ask out */
        if matches!(self.phase, Phase::Detached | Phase::Failed(_)) {
            return;
        }
        let Some(sub) = self.subs.get_mut(&id) else { return };
        sub.again = Some(now + AGAIN_NS);
        if gone {
            let (cs, what) = (sub.cs, sub.what);
            sub.first = sub.first.min(now.saturating_sub(SILENT_NS));
            self.silent(cs, what, now, bufs, out);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn refused(&mut self, id: u64, cs: u32, what: What, why: Refusal, now: u64, bufs: &mut dyn Buffers,
               out: &mut Vec<Out>) {
        match why {
            Refusal::Fenced { .. } | Refusal::NotAttached => {
                self.fail("the volume was attached elsewhere: this attach is fenced", out);
            }
            Refusal::NotFenced { .. } => {
                /* Fenced first, then this again: in that order on the one way
                   to the cs */
                self.subs.remove(&id);
                self.send(cs, What::Fence, now, bufs, out);
                self.send(cs, what, now, bufs, out);
            }
            Refusal::Epoch { .. } | Refusal::StaleChunk { .. } | Refusal::NotTheMap | Refusal::NotHere => {
                self.subs.remove(&id);
                match what {
                    What::Piece(pid) => {
                        if !self.parked.contains(&pid) {
                            self.parked.push(pid);
                        }
                    }
                    /* The cs in the chunk's set neither as an active member
                       nor as its joiner, as the mds has it at the view's index
                       or after -- taken out, its place another's since:
                       nothing of the chunk there is to close (found by
                       tests/fuzz/nbs's cluster target, N9d: the close sent again on
                       each map read and refused each time, and the writer's
                       stop waited for good) */
                    /* And the place not taken for closed until the map is
                       read: the cs that took that one's place -- a joiner
                       made a member -- may hold the chunk open as the
                       source it copied it from did, and only the map read
                       sends it the close (`closes_to_view`). Taken for
                       closed at once, the close sent by the view before
                       left that mark open at the writer's own generation
                       (found by tests/fuzz/nbs's cluster target, seed 18153, once
                       a copy kept its source's mark) */
                    What::Close(place) if matches!(why, Refusal::NotHere) => {
                        self.close_moved.insert(place);
                        self.closed(place, cs, now, bufs, out)
                    }
                    /* A copy-up's member by a view behind the set, or the
                       copy-up given up meanwhile: asked again from its start
                       once the map is read again */
                    What::CopyUp(place) => self.restart_copy(place),
                    other => self.resend_later(cs, other, now, bufs, out),
                }
                self.refresh(now, out);
            }
            Refusal::Behind { .. } | Refusal::NotReady | Refusal::NoMds => {
                if let Some(s) = self.subs.get_mut(&id) {
                    s.again = Some(now + AGAIN_NS);
                }
            }
            /* A member with no slot free yet for a chunk the metadata counted
               room for -- a copy-up's, or a write's first of its chunk: its
               slots of chunks gone are given back as it looks for them (N10).
               A write's failed at once before, its piece on the replicas
               that took it, though the room was only not given back yet
               (found by the review of 2026-11); asked again, its deadline
               holds -- and attaches anew where its replicas are apart */
            Refusal::NoRoom if matches!(what, What::CopyUp(_) | What::Piece(_)) => {
                if let Some(s) = self.subs.get_mut(&id) {
                    s.again = Some(now + RESEND_NS);
                }
            }
            Refusal::Failed | Refusal::Io => {
                /* The device the chunk is on failed there, or the cs lost what
                   it was given of it: asked out as the cs's own refusal */
                if let Some(s) = self.subs.get_mut(&id) {
                    s.again = Some(now + RESEND_NS);
                }
                self.ask_out(cs, what, true, now, bufs, out);
            }
            /* A joiner's (N9), or a cs's of no room for what is no write: as a
               request the cs found bad */
            Refusal::NoRoom | Refusal::Bad | Refusal::TooManyFences | Refusal::NotHeld | Refusal::NotTheJoiner => {
                self.subs.remove(&id);
                out.push(Out::Say(alloc::format!("nbs: cs {} refused a request of volume {}: {}", cs, self.name,
                                                 why.says())));
                match what {
                    What::Piece(pid) => self.piece_done(pid, false, now, bufs, out),
                    What::Flush(op) => self.flush_failed(op, now, bufs, out),
                    _ => self.fail(why.says(), out),
                }
            }
        }
    }

    /// `what` sent to `cs` again once the map is read again, made by it
    /// then. Sent at once, by the view it was refused by, it was refused
    /// again as fast as the cs answered until the map came (found by the
    /// review of 2026-11).
    fn resend_later(&mut self, cs: u32, what: What, _now: u64, _bufs: &mut dyn Buffers, _out: &mut Vec<Out>) {
        if !self.after_map.contains(&(cs, what)) {
            self.after_map.push((cs, what));
        }
    }

    /// The requests that waited for the map, or for the session to serve
    /// again, sent: each by the view there is now.
    fn send_after_map(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        for (cs, what) in core::mem::take(&mut self.after_map) {
            if !self.subs.values().any(|s| s.cs == cs && s.what == what) {
                self.send(cs, what, now, bufs, out);
            }
        }
    }

    /// Replica `cs` has piece `pid`'s write.
    fn replica_has(&mut self, pid: u64, cs: u32, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some(p) = self.pieces.get_mut(&pid) else { return };
        p.waiting.remove(&cs);
        /* Parked, it is sent again by the map read: done then, by its view */
        if p.waiting.is_empty() && !self.parked.contains(&pid) {
            self.piece_done(pid, true, now, bufs, out);
        }
    }

    /* ---- a replica that does not answer ---- */

    /// Cs `cs` silent on a request: asked out of every set it is the
    /// request's -- a piece's chunk's, or for a cs-wide one every set of the
    /// volume it is written in.
    fn silent(&mut self, cs: u32, what: What, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        self.ask_out(cs, what, false, now, bufs, out);
    }

    /// Cs `cs` asked out of the sets `what` is of: silent, or -- `refused`
    /// -- refusing as failed.
    #[allow(clippy::too_many_arguments)]
    fn ask_out(&mut self, cs: u32, what: What, refused: bool, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let sets: Vec<u32> = match what {
            What::Piece(pid) => match self.pieces.get(&pid).and_then(|p| self.map.set_of(p.place)) {
                Some((set, info)) if info.written_to(cs) => alloc::vec![set],
                _ => Vec::new(),
            },
            What::CopyUp(place) => match self.map.set_of(place) {
                Some((set, info)) if info.written_to(cs) => alloc::vec![set],
                _ => Vec::new(),
            },
            _ => self.map.sets.iter().filter(|(_, s)| s.written_to(cs)).map(|(&id, _)| id).collect(),
        };
        /* A copy-up's member the view has out of the set: not waited on */
        if let (true, What::CopyUp(place)) = (sets.is_empty(), what) {
            self.drop_subs(cs, what);
            if let Some(c) = self.copies.get_mut(&place) {
                c.waiting.remove(&cs);
            }
            self.copy_progress(place, now, out);
            return;
        }
        /* A cs-wide request to a cs no set writes now: done, not waited on */
        if sets.is_empty() && !matches!(what, What::Piece(_)) {
            self.cs_wide_done(cs, now, bufs, out);
            return;
        }
        /* A read moves to another replica meanwhile */
        if let What::Piece(pid) = what {
            let read = self.pieces.get(&pid).and_then(|p| self.ops.get(&p.op)).is_some_and(|o| o.kind == Kind::Read);
            if read && self.pieces.get(&pid).is_some_and(|p| p.waiting.contains(&cs)) {
                let others = self.pieces.get(&pid).and_then(|p| self.map.set_of(p.place))
                    .is_some_and(|(_, s)| s.cs.iter().any(|&c| c != cs && s.active(c)));
                if others {
                    self.drop_subs(cs, what);
                    self.send_piece(pid, now, bufs, out);
                }
            }
        }
        /* A read-only session asks nobody out: a replica is taken out only by
           the volume's writer of now, and the metadata refuses one of no
           generation as not the writer -- which failed the session as
           fenced, its reads with it, at the first replica 0.5 s late (found
           by the review of 2026-11). Its reads go to another replica */
        if !self.writable {
            return;
        }
        for set in sets {
            /* Asked already -- but one asked as silent is asked again as
               refusing, which the leader need not look at */
            if self.downs.get(&(set, cs)).is_some_and(|d| d.refused || !refused) {
                continue;
            }
            let version = self.map.sets.get(&set).map_or(0, |s| s.version);
            let id = self.take_id();
            let ask = Ask::Down { set, cs, refused, name: self.name.clone(), generation: self.generation, version };
            let bytes = Asking { id, ask }.encode();
            out.push(Out::Send { to: To::Mds, id, bytes: bytes.clone() });
            self.downs.insert((set, cs), DownAsk { id, bytes, sent: now, again: None, version, refused, said: false });
        }
    }

    /// Whether a request to cs `cs` of set `set` -- or one of every set the
    /// cs is written in, a fence, a flush, the open chunks asked -- is still
    /// silent past `SILENT_NS`: the reason an ask of it out stands.
    fn waits_for(&self, set: u32, cs: u32, now: u64) -> bool {
        self.subs.values().any(|s| {
            let of_set = match s.what {
                What::Piece(pid) => self.pieces.get(&pid).and_then(|p| self.map.set_of(p.place)).map(|(id, _)| id),
                What::Close(place) | What::CopyUp(place) => self.map.set_of(place).map(|(id, _)| id),
                What::Fence | What::Flush(_) | What::Held(_) => None,
            };
            s.cs == cs && s.went && now >= s.first + SILENT_NS && of_set.is_none_or(|id| id == set)
        })
    }

    fn drop_subs(&mut self, cs: u32, what: What) {
        self.subs.retain(|_, s| !(s.cs == cs && s.what == what));
    }

    /// Replica `cs` of set `set` out, the set at `version`: nothing more of
    /// that set waits for it.
    #[allow(clippy::too_many_arguments)]
    fn taken_out(&mut self, set: u32, cs: u32, version: u32, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some(at) = self.map.sets.get(&set).map(|s| s.version) else { return };
        /* As old as the view or older: the view has what was done then */
        if version <= at {
            self.cs_wide_done(cs, now, bufs, out);
            return;
        }
        if let Some(s) = self.map.sets.get_mut(&set) {
            /* Its join dropped where it was the joiner -- a member back
               whose copy is given up stays down */
            if s.joiner == Some(cs) {
                s.joiner = None;
            } else {
                for i in 0..REPLICAS {
                    if s.cs[i] == cs {
                        s.replicas[i] = ReplicaState::Down;
                    }
                }
            }
            /* Each change raises a set's version by one: one past the view is
               this taking out alone. Further, the view lacks changes between
               -- a join begun -- and a write by it, at the version answered,
               taken where the copy has the chunk already, would miss the
               joiner: the set is read again, its writes held until then */
            if version == at + 1 {
                s.version = version;
            } else {
                s.stale = true;
            }
        }
        if self.map.sets.get(&set).is_some_and(|s| s.stale) {
            let writes: Vec<u64> = self.pieces.iter()
                .filter(|(_, p)| self.map.set_of(p.place).is_some_and(|(s, _)| s == set)
                        && self.ops.get(&p.op).is_some_and(|o| o.kind != Kind::Read))
                .map(|(&id, _)| id).collect();
            for pid in writes {
                if !self.parked.contains(&pid) {
                    self.parked.push(pid);
                }
            }
            self.refresh(now, out);
        }
        out.push(Out::Say(alloc::format!("nbs: cs {} of set {} taken out of volume {}'s chunks there (version {})",
                                         cs, set, self.name, version)));
        /* Pieces of that set waiting for it */
        let waiting: Vec<u64> = self.pieces.iter()
            .filter(|(_, p)| p.waiting.contains(&cs) && self.map.set_of(p.place).is_some_and(|(s, _)| s == set))
            .map(|(&id, _)| id).collect();
        for pid in waiting {
            let gone: Vec<u64> = self.subs.iter().filter(|(_, s)| s.cs == cs && s.what == What::Piece(pid))
                .map(|(&id, _)| id).collect();
            self.subs.retain(|_, s| !(s.cs == cs && s.what == What::Piece(pid)));
            self.chain_broken(&gone, now, &*bufs, out);
            self.piece_ids.remove(&(pid, cs));
            let read = self.pieces.get(&pid).and_then(|p| self.ops.get(&p.op)).is_some_and(|o| o.kind == Kind::Read);
            if read {
                self.send_piece(pid, now, bufs, out);
            } else {
                self.replica_has(pid, cs, now, bufs, out);
            }
        }
        /* Copy-ups of that set waiting for it: done without it, which copies
           the new chunk when it comes back, as any chunk written while it was
           out (N10) -- ended only once every member the view has active then
           has copied (`copy_progress`): by a view behind the set, the members
           it asked may not be the set's, and one it lacks has copied nothing
           (found by tests/fuzz/nbs's cluster target, N10c: the one member asked,
           down, taken out, and the copy-up done by none, the new chunk zeros
           under the writes after) */
        let copies: Vec<u32> = self.copies.iter()
            .filter(|(&place, c)| c.waiting.contains(&cs) && self.map.set_of(place).is_some_and(|(s, _)| s == set))
            .map(|(&place, _)| place).collect();
        for place in copies {
            self.drop_subs(cs, What::CopyUp(place));
            if let Some(c) = self.copies.get_mut(&place) {
                c.waiting.remove(&cs);
            }
            self.copy_progress(place, now, out);
        }
        self.cs_wide_done(cs, now, bufs, out);
    }

    /// The cs-wide requests to `cs` done, where no set of the volume writes it
    /// any more -- taken out before they went, or after: none is needed of a
    /// cs out of every set, and one no answer comes to would wait for good,
    /// no set being left to ask it out of.
    fn cs_wide_done(&mut self, cs: u32, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if self.map.written_cs().contains(&cs) {
            return;
        }
        let cs_wide: Vec<(u64, What)> = self.subs.iter()
            .filter(|(_, s)| s.cs == cs && !matches!(s.what, What::Piece(_)))
            .map(|(&id, s)| (id, s.what)).collect();
        for (id, what) in cs_wide {
            self.subs.remove(&id);
            match what {
                What::Fence => {
                    self.fences_done(now, bufs, out);
                }
                What::Held(_) => {
                    self.held.insert(cs, true);
                    self.helds_done(now, bufs, out);
                }
                What::Flush(op) => {
                    if let Some(o) = self.ops.get_mut(&op) {
                        o.waiting.remove(&cs);
                    }
                    self.flush_progress(op, now, bufs, out);
                }
                /* As a close refused as no replica's: the place waits for
                   the map read, which sends the close to the cs that took
                   that one's place (found by tests/fuzz/nbs's cluster target,
                   seed 25047: the cs taken out, its close done, and the
                   joiner made a member left open) */
                What::Close(place) => {
                    self.close_moved.insert(place);
                    self.refresh(now, out);
                    self.closed(place, cs, now, bufs, out)
                }
                What::CopyUp(place) => {
                    if let Some(c) = self.copies.get_mut(&place) {
                        c.waiting.remove(&cs);
                    }
                    self.copy_progress(place, now, out);
                }
                What::Piece(_) => {}
            }
        }
    }

    /* ---- copy-ups (N10) ---- */

    /// Write piece `pid` held for its place's copy-up -- begun, where none is
    /// under way.
    fn hold_for_copy(&mut self, pid: u64, place: u32, now: u64, out: &mut Vec<Out>) {
        let c = self.copies.entry(place).or_default();
        if !c.held.contains(&pid) {
            c.held.push(pid);
        }
        if c.ask.is_none() && c.to.is_none() && !c.after_map {
            self.ask_copy(place, false, now, out);
        }
    }

    /// Place `place`'s copy-up asked of the mds: a new chunk for it, or --
    /// `done` -- the copy done.
    fn ask_copy(&mut self, place: u32, done: bool, now: u64, out: &mut Vec<Out>) {
        let (name, generation) = (self.name.clone(), self.generation);
        let ask = match self.copies.get(&place).and_then(|c| c.to) {
            Some((chunk, incarnation)) if done => Ask::CopyDone { name, place, generation, chunk, incarnation },
            _ => Ask::CopyUp { name, place, generation },
        };
        let id = self.take_id();
        let bytes = Asking { id, ask }.encode();
        out.push(Out::Send { to: To::Mds, id, bytes: bytes.clone() });
        if let Some(c) = self.copies.get_mut(&place) {
            c.ask = Some(CopyAsk { id, bytes, sent: now, again: None, done });
        }
    }

    /// The mds is alive and answering this copy-up: its wait and the operations
    /// queued behind it are not an unresponsive replica's failure.
    fn copy_alive(&mut self, now: u64) {
        for c in self.copies.values() {
            for pid in &c.held {
                if let Some(op) = self.pieces.get(pid).map(|p| p.op) {
                    if let Some(o) = self.ops.get_mut(&op) {
                        o.started = now;
                    }
                }
            }
        }
        for o in self.ops.values_mut().filter(|o| !o.out) {
            o.started = now;
        }
    }

    /// What the mds said of place `place`'s copy-up.
    fn on_copy_said(&mut self, place: u32, said: Said, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let done = self.copies.get(&place).and_then(|c| c.ask.as_ref()).is_some_and(|a| a.done);
        match said {
            Said::Chunk { chunk, incarnation, index } => {
                self.index = self.index.max(index);
                let at = self.map.places.get(place as usize).map(|&(c, i, _)| (c, i));
                if done || at == Some((chunk, incarnation)) {
                    /* Done -- or the chunk shared no longer: written as it is */
                    self.copied(place, chunk, incarnation, now, bufs, out);
                    return;
                }
                if let Some(c) = self.copies.get_mut(&place) {
                    c.ask = None;
                    c.to = Some((chunk, incarnation));
                }
                self.copy_members(place, now, bufs, out);
            }
            /* No leader, the mds behind, or the set being joined: asked again */
            Said::NotNow(_) | Said::Behind { .. } => {
                self.copy_alive(now);
                if let Some(a) = self.copies.get_mut(&place).and_then(|c| c.ask.as_mut()) {
                    a.again = Some(now + AGAIN_NS);
                }
            }
            Said::NotTheWriter => self.fail("the volume was attached elsewhere: this attach is fenced", out),
            /* Its copy-up given up meanwhile -- a join of the set begun: asked
               again from its start */
            Said::Refused(_) if done => {
                if let Some(c) = self.copies.get_mut(&place) {
                    c.ask = None;
                    c.to = None;
                }
                self.ask_copy(place, false, now, out);
            }
            /* No room for a new chunk, or none of the volume's: the writes held
               fail, said */
            Said::Refused(why) => {
                out.push(Out::Say(alloc::format!("nbs: volume {}: place {}'s chunk not copied up: {}", self.name,
                                                 place, why)));
                let held = self.copies.remove(&place).map(|c| c.held).unwrap_or_default();
                for pid in held {
                    self.piece_done(pid, false, now, bufs, out);
                }
            }
            _ => {}
        }
    }

    /// Each active member of place `place`'s set, as the view has it, asked to
    /// copy the place's chunk into its copy-up's: a view behind the set, or
    /// with none, has it asked again once the map is read again.
    fn copy_members(&mut self, place: u32, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let members: Vec<u32> = match self.map.set_of(place) {
            Some((_, set)) if !set.stale => set.cs.iter().copied().filter(|&c| set.active(c)).collect(),
            _ => Vec::new(),
        };
        if members.is_empty() {
            self.restart_copy(place);
            self.refresh(now, out);
            return;
        }
        if let Some(c) = self.copies.get_mut(&place) {
            c.waiting = members.iter().copied().collect();
            c.copied.clear();
        }
        for cs in members {
            self.send(cs, What::CopyUp(place), now, bufs, out);
        }
    }

    /// Place `place`'s copy-up told done to the mds once every member asked
    /// has copied, or is out -- and every member the view has active now has
    /// copied, by a view not behind the set: one the view made active since
    /// its members were asked -- a join done as the map was read again for
    /// another reason -- has copied nothing, and neither has a member a view
    /// behind the set lacks; the copy-up is asked again from its start then,
    /// the map read first. A member asked and taken out would otherwise end
    /// it copied by none, the new chunk zeros under the writes after (found
    /// by tests/fuzz/nbs's cluster target: N10c, a take-out past the view; N12c, a
    /// clone's copy-up asked of the one member active at its view, which
    /// crashed, its view read again for another copy-up with two members
    /// joined since, the one asked taken out at the next version).
    fn copy_progress(&mut self, place: u32, now: u64, out: &mut Vec<Out>) {
        let Some(c) = self.copies.get(&place) else { return };
        if c.to.is_some() && c.ask.is_none() && c.waiting.is_empty() && !c.after_map {
            let unasked = match self.map.set_of(place) {
                Some((_, set)) if !set.stale => set.cs.iter().any(|&m| set.active(m) && !c.copied.contains(&m)),
                _ => true,
            };
            if unasked {
                self.restart_copy(place);
                self.refresh(now, out);
                return;
            }
            self.ask_copy(place, true, now, out);
        }
    }

    /// Place `place`'s copy-up to be asked again from its start once the map
    /// is read again: its members' copies of now dropped.
    fn restart_copy(&mut self, place: u32) {
        self.subs.retain(|_, s| s.what != What::CopyUp(place));
        if let Some(c) = self.copies.get_mut(&place) {
            c.ask = None;
            c.to = None;
            c.waiting.clear();
            c.copied.clear();
            c.after_map = true;
        }
    }

    /// Place `place`'s copy-up over, chunk `chunk` the place's now: the map
    /// names it, shared no longer, and the writes held go to it.
    fn copied(&mut self, place: u32, chunk: u32, incarnation: u32, now: u64, bufs: &mut dyn Buffers,
              out: &mut Vec<Out>) {
        if let Some(p) = self.map.places.get_mut(place as usize) {
            p.0 = chunk;
            p.1 = incarnation;
        }
        self.map.shared.remove(&place);
        self.subs.retain(|_, s| s.what != What::CopyUp(place));
        let held = self.copies.remove(&place).map(|c| c.held).unwrap_or_default();
        for pid in held {
            self.send_piece(pid, now, bufs, out);
        }
    }

    /* ---- the start ---- */

    /// Every cs written to fenced -- or out: on to the reconcile.
    fn fences_done(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if self.phase != Phase::Fencing {
            return;
        }
        let need = self.map.written_cs();
        if !need.iter().all(|cs| self.fenced.contains(cs)) {
            return;
        }
        self.phase = Phase::Reconciling;
        self.held_chunks.clear();
        for &cs in &need {
            self.held.insert(cs, false);
        }
        for cs in need {
            self.send(cs, What::Held(0), now, bufs, out);
        }
        self.helds_done(now, bufs, out);
    }

    /// Every cs's open chunks of the volume told: each one open on any of
    /// them mended.
    fn helds_done(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if self.phase != Phase::Reconciling || self.mending.is_some() || !self.mend.is_empty() {
            return;
        }
        if self.held.values().any(|&told| !told) {
            return;
        }
        /* Every chunk told open looked up by one walk of the map, not a walk
           of it for each */
        let mut places = core::mem::take(&mut self.mend_too);
        let held = core::mem::take(&mut self.held_chunks);
        if !held.is_empty() {
            for (p, &(c, i, _)) in self.map.places.iter().enumerate() {
                if held.contains(&(c, i)) {
                    places.insert(p as u32);
                }
            }
        }
        self.held.clear();
        self.mend = places;
        if self.mend.is_empty() {
            self.serve(now, bufs, out);
            return;
        }
        out.push(Out::Say(alloc::format!("nbs: volume {}: {} chunks left open by its last writer, made the same on \
                                          their replicas", self.name, self.mend.len())));
        if self.scratch.try_reserve_exact(DATA_MAX as usize).is_err() {
            self.fail("no memory to mend the volume's open chunks", out);
            return;
        }
        self.scratch.resize(DATA_MAX as usize, 0);
        self.next_mend(now, bufs, out);
    }

    /// The next piece of the chunk being mended, or the next chunk.
    fn next_mend(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let pieces = (SLOT / u64::from(DATA_MAX)) as u32;
        loop {
            let Some(m) = self.mending.as_mut() else {
                let Some(place) = self.mend.pop_first() else {
                    self.scratch = Vec::new();
                    self.serve(now, bufs, out);
                    return;
                };
                self.mending = Some(Mend { place, piece: 0, writing: false, op: None, closing: BTreeSet::new() });
                continue;
            };
            if m.op.is_some() || !m.closing.is_empty() {
                return;
            }
            if m.piece < pieces {
                let offset = u64::from(m.place) * SLOT + u64::from(m.piece) * u64::from(DATA_MAX);
                let tag = INTERNAL | u64::from(m.piece);
                let kind = if m.writing { Kind::Write } else { Kind::Read };
                let op = self.begin(tag, kind, offset, DATA_MAX, now);
                if let Some(m) = self.mending.as_mut() {
                    m.op = Some(op);
                }
                self.launch(op, now, bufs, out);
                return;
            }
            /* Copied: closed on every replica written to */
            let place = m.place;
            let to: BTreeSet<u32> = self.map.set_of(place).map(|(_, s)| s.written().collect()).unwrap_or_default();
            if to.is_empty() {
                self.mending = None;
                continue;
            }
            if let Some(m) = self.mending.as_mut() {
                m.closing = to.clone();
            }
            for cs in to {
                self.send(cs, What::Close(place), now, bufs, out);
            }
            return;
        }
    }

    /// The reconcile's own operation done: on to its next step.
    fn mended_step(&mut self, ok: bool, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if !ok {
            self.fail("a chunk left open could not be made the same on its replicas", out);
            return;
        }
        self.mended += 1;
        if let Some(m) = self.mending.as_mut() {
            m.op = None;
            if m.writing {
                m.writing = false;
                m.piece += 1;
            } else {
                m.writing = true;
            }
        }
        self.next_mend(now, bufs, out);
    }

    /// Serving: the operations that waited for it started -- or the stop
    /// asked for meanwhile begun.
    fn serve(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if matches!(self.phase, Phase::Failed(_)) {
            return;
        }
        self.phase = Phase::Serving;
        self.reattaching = false;
        /* What was out as the session attached anew, sent again by the view
           it serves by */
        let parked = core::mem::take(&mut self.parked);
        for pid in parked {
            self.send_piece(pid, now, bufs, out);
        }
        self.send_after_map(now, bufs, out);
        self.pump(now, bufs, out);
        if let Some(tag) = self.stop.take() {
            self.stop(tag, now, bufs, out);
        }
    }

    /* ---- the driver's operations ---- */

    fn begin(&mut self, tag: u64, kind: Kind, offset: u64, len: u32, now: u64) -> u64 {
        let id = self.next_op;
        self.next_op += 1;
        self.ops.insert(id, OpState { tag, kind, offset, len, pieces: 0, waiting: BTreeSet::new(), ok: true,
                                      started: now, out: false, closing: None, wait_reported: false });
        id
    }

    /// An operation of the driver's: done at once where it cannot be --
    /// past the volume, not whole blocks, a write read-only -- or started in
    /// its turn.
    pub fn submit(&mut self, op: UserOp, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let (tag, kind, offset, len) = match op {
            UserOp::Read { tag, offset, len } => (tag, Kind::Read, offset, len),
            UserOp::Write { tag, offset, len } => (tag, Kind::Write, offset, len),
            UserOp::Flush { tag } => (tag, Kind::Flush, 0, 0),
            UserOp::Close { tag } => (tag, Kind::Close, 0, 0),
        };
        if tag & INTERNAL != 0 || matches!(self.phase, Phase::Failed(_) | Phase::Detached | Phase::Stopping) {
            out.push(Out::Done { tag, ok: false });
            return;
        }
        if !kind.flushes() {
            let bad = len == 0 || offset % BLOCK != 0 || u64::from(len) % BLOCK != 0
                || (self.phase == Phase::Serving && offset.checked_add(u64::from(len)).is_none_or(|e| e > self.map.size));
            if bad || (kind == Kind::Write && !self.writable) {
                out.push(Out::Done { tag, ok: false });
                return;
            }
        }
        let id = self.begin(tag, kind, offset, len, now);
        self.queue.push_back(id);
        self.pump(now, bufs, out);
    }

    /// The operations waiting their turn started, in order, while their turn
    /// has come: a write not over one out, a flush once every write before
    /// it is done.
    fn pump(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if self.phase != Phase::Serving && self.phase != Phase::Stopping && self.mending.is_none() {
            return;
        }
        let mut k = 0;
        while k < self.queue.len() {
            let id = self.queue[k];
            let Some(o) = self.ops.get(&id) else {
                self.queue.remove(k);
                continue;
            };
            /* Past its deadline before its turn came: failed, unsent -- sent,
               it was failed a moment on, a write of it attaching anew, its
               replicas apart for nothing (found by the review of 2026-11) */
            if o.tag & INTERNAL == 0 && now >= o.started + DEADLINE_NS {
                self.queue.remove(k);
                self.late_unsent(id, now, bufs, out);
                continue;
            }
            /* Serving, or stopping: what was asked before the stop is done
               before it -- and nothing of the driver's while paused for a
               snapshot (N10c2) */
            let serving = (matches!(self.phase, Phase::Serving | Phase::Stopping) && self.pausing.is_none())
                || o.tag & INTERNAL != 0;
            /* A flush of the driver's too, as a read and a write: flushed
               while an attach anew's reconcile mended, it took the cs's that
               the reconcile had written, and was done with writes done before
               it, on others, not yet durable (found by the review of
               2026-11). One of a stop's, or the session's own, while paused:
               it changes nothing a snapshot holds */
            let flush_ready = serving || self.pausing.is_some() || Some(id) == self.stop_flush;
            let ready = match o.kind {
                Kind::Read => serving,
                Kind::Write => {
                    serving
                        && !self.ops.iter().any(|(&other, x)| other < id && x.kind == Kind::Write
                            && overlaps(x.offset, x.len, o.offset, o.len))
                }
                Kind::Flush | Kind::Close => {
                    flush_ready && !self.ops.iter().any(|(&other, x)| other < id && x.kind == Kind::Write)
                }
            };
            if !ready {
                k += 1;
                continue;
            }
            /* The window (`WINDOW_BYTES`): a read or a write of the driver's
               goes with room for it among those out, or alone -- the rest,
               those behind it too, wait their turn, nothing of them sent.
               Counted anew each time: a launch can end an operation, and
               start others, before it comes back here */
            if matches!(o.kind, Kind::Read | Kind::Write) && o.tag & INTERNAL == 0 {
                let (flying, _) = self.in_flight();
                if flying != 0 && flying + u64::from(o.len) > self.window() {
                    break;
                }
            }
            self.queue.remove(k);
            self.launch(id, now, bufs, out);
        }
        self.maybe_stop(now, bufs, out);
        self.pause_step(now, bufs, out);
    }

    /// Operation `id` out: a read's or a write's pieces sent, a flush's.
    fn launch(&mut self, id: u64, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some(o) = self.ops.get_mut(&id) else { return };
        o.out = true;
        let (kind, offset, len) = (o.kind, o.offset, o.len);
        if kind.flushes() {
            /* A cs taken out of every set it was written in holds nothing the
               volume counts on: not flushed */
            let written = self.map.written_cs();
            let to: BTreeSet<u32> = core::mem::take(&mut self.dirty).into_iter().filter(|cs| written.contains(cs)).collect();
            if let Some(o) = self.ops.get_mut(&id) {
                o.waiting = to.clone();
            }
            for cs in to {
                self.send(cs, What::Flush(id), now, bufs, out);
            }
            self.flush_progress(id, now, bufs, out);
            return;
        }
        /* Inside the volume -- or, the reconcile's own, inside its last
           chunk: a chunk is whole on its replicas whatever the volume's size,
           and the reconcile copies it whole. Bounded by the volume's size, a
           volume not whole chunks stopped its every start at its last
           chunk's mend: the piece past the end failed told to nobody, and
           nothing ever went on (found by the review of 2026-11) */
        let end = if self.ops.get(&id).is_some_and(|o| o.tag & INTERNAL != 0) {
            self.map.places.len() as u64 * SLOT
        } else {
            self.map.size
        };
        if offset.checked_add(u64::from(len)).is_none_or(|e| e > end) {
            self.op_done(id, false, out);
            self.after_op(id, false, now, bufs, out);
            return;
        }
        let mut at = offset;
        let end = offset + u64::from(len);
        let mut made = Vec::new();
        while at < end {
            let place = (at / SLOT) as u32;
            let inside = at % SLOT;
            let n = (end - at).min(SLOT - inside).min(u64::from(DATA_MAX));
            let pid = self.next_piece;
            self.next_piece += 1;
            self.pieces.insert(pid, Piece { op: id, place, inside: inside as u32, len: n as u32,
                                            at: (at - offset) as u32, waiting: BTreeSet::new(),
                                            tried: BTreeSet::new(), left: false });
            made.push((pid, place));
            at += n;
        }
        if let Some(o) = self.ops.get_mut(&id) {
            o.pieces = made.len() as u32;
        }
        let mut reopened = false;
        for (pid, place) in made {
            if kind == Kind::Write {
                self.open.insert(place, (now, false));
                if self.closing.remove(&place).is_some() {
                    reopened = true;
                    /* A close refused, to be sent again once the map is read
                       (`resend_later`), no more either: sent after the write,
                       it closed the chunk over it on the replicas that took
                       both, the replica refusing the write's epoch still to
                       take it -- apart, and open on none (found by tests/fuzz/nbs's
                       cluster target, seed 20346, once a close by a view
                       older than its chunk was refused) */
                    self.after_map.retain(|&(_, w)| w != What::Close(place));
                    self.close_moved.remove(&place);
                    self.subs.retain(|_, s| s.what != What::Close(place));
                    self.direct.insert(place);
                }
            }
            self.send_piece(pid, now, bufs, out);
        }
        if reopened {
            self.closes_progress(now, bufs, out);
        }
    }

    fn piece_done(&mut self, pid: u64, ok: bool, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some(p) = self.pieces.remove(&pid) else { return };
        self.subs.retain(|_, s| s.what != What::Piece(pid));
        self.piece_ids.retain(|&(x, _), _| x != pid);
        self.parked.retain(|&x| x != pid);
        let Some(o) = self.ops.get_mut(&p.op) else { return };
        o.ok &= ok;
        o.pieces = o.pieces.saturating_sub(1);
        if o.pieces == 0 {
            let ok = o.ok;
            self.op_done(p.op, ok, out);
            self.after_op(p.op, ok, now, bufs, out);
        }
    }

    /// Flush `op` done once its cs's have answered and every flush before
    /// it is done -- each takes the cs's dirty when it begins, so what one
    /// flushes was written before the next one too. Those after it that
    /// waited for it only, done then as well.
    fn flush_progress(&mut self, op: u64, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some(o) = self.ops.get(&op) else { return };
        if !o.waiting.is_empty() || o.closing.is_some()
            || self.ops.iter().any(|(&other, x)| other < op && x.kind.flushes())
        {
            return;
        }
        /* What was written before it is durable now */
        let (started, kind, ok) = (o.started, o.kind, o.ok);
        for v in self.open.values_mut() {
            if v.0 <= started {
                v.1 = true;
            }
        }
        if kind == Kind::Close && ok {
            /* Every chunk written closed on its replicas -- those a write
               out now holds open are written after it */
            let busy: BTreeSet<u32> = self.pieces.values().map(|p| p.place).collect();
            let places: BTreeSet<u32> = self.open.keys().copied().filter(|p| !busy.contains(p)).collect();
            self.close_idle(now, bufs, out, true);
            if let Some(o) = self.ops.get_mut(&op) {
                o.closing = Some(places);
            }
            self.close_progress(op, now, bufs, out);
            return;
        }
        self.flushed(op, ok, now, bufs, out);
    }

    /// Flush `op` done, well or not: and the flushes after it that waited
    /// for it alone.
    fn flushed(&mut self, op: u64, ok: bool, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        self.op_done(op, ok, out);
        self.after_op(op, ok, now, bufs, out);
        let next = self.ops.iter().find(|(_, x)| x.kind.flushes() && x.out).map(|(&id, _)| id);
        if let Some(next) = next {
            self.flush_progress(next, now, bufs, out);
        }
    }

    /// Close `op` done once the places it closes are closed -- or written
    /// again, or out of the map.
    fn close_progress(&mut self, op: u64, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let (closing, open) = (&self.closing, &self.open);
        let Some(o) = self.ops.get_mut(&op) else { return };
        let started = o.started;
        let Some(places) = o.closing.as_mut() else { return };
        /* Being closed, or open still and not written since it began -- its
           turn to close not come yet (`CLOSING_MAX`) */
        places.retain(|p| closing.contains_key(p) || open.get(p).is_some_and(|&(when, _)| when <= started));
        if !places.is_empty() {
            return;
        }
        let ok = o.ok;
        self.flushed(op, ok, now, bufs, out);
    }

    /// Flush `op` failed: and the flushes out after it with it, as what it
    /// was to flush was written before them too; the cs's it waited for
    /// dirty again, for the next flush to ask.
    fn flush_failed(&mut self, op: u64, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let later: Vec<u64> = self.ops.iter().filter(|(&id, x)| id >= op && x.kind.flushes() && x.out)
            .map(|(&id, _)| id).collect();
        for id in later {
            if let Some(o) = self.ops.get_mut(&id) {
                o.ok = false;
            }
        }
        let closing = match self.ops.get_mut(&op) {
            Some(o) => {
                /* What it waited for dirty again, for the next flush to ask:
                   a flush done says durable what was written before it --
                   this one's too, on a cs still in its set (its last active
                   replica, which no ask takes out) -- so one launched after
                   this failed must not be done without them (#95) */
                self.dirty.extend(core::mem::take(&mut o.waiting));
                o.closing.take().is_some()
            }
            None => false,
        };
        self.subs.retain(|_, s| s.what != What::Flush(op));
        if closing {
            /* Its closes out: done with them failed */
            self.flushed(op, false, now, bufs, out);
            return;
        }
        self.flush_progress(op, now, bufs, out);
    }

    /// Operation `id` past its deadline before it went: failed, said with
    /// the session's queue state, and nothing of it sent -- a flush failed
    /// as one out is, what it would have asked dirty still.
    fn late_unsent(&mut self, id: u64, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some((kind, offset, len, started)) = self.ops.get(&id).map(|o| (o.kind, o.offset, o.len, o.started))
        else { return };
        let (flying, many) = self.in_flight();
        let oldest = self.ops.values().map(|o| now.saturating_sub(o.started)).max().unwrap_or(0);
        out.push(Out::Say(alloc::format!(
            "nbs: volume {}: #{} {:?} at {}+{} not begun in {} s -- failed: {:?}, {} ops, in flight {} B/{}; age {}, oldest {}",
            self.name, id, kind, offset, len, DEADLINE_NS / 1_000_000_000, self.phase, self.ops.len(), flying, many,
            now.saturating_sub(started), oldest)));
        let waiting: Vec<(u64, bool)> = match kind {
            Kind::Read => Vec::new(),
            Kind::Write => self.ops.iter()
                .filter(|(&other, x)| other < id && x.kind == Kind::Write && overlaps(x.offset, x.len, offset, len))
                .map(|(&other, x)| (other, x.out)).take(2).collect(),
            Kind::Flush | Kind::Close => self.ops.iter().filter(|(&other, x)| other < id && x.kind == Kind::Write)
                .map(|(&other, x)| (other, x.out)).take(2).collect(),
        };
        out.push(Out::Say(alloc::format!(
            "nbs: volume {}: queue {:?}, waiting on {:?}; pieces {:?}, parked {:?}",
            self.name, self.queue.iter().take(2).collect::<Vec<_>>(), waiting,
            self.pieces.keys().take(2).collect::<Vec<_>>(), self.parked.iter().take(2).collect::<Vec<_>>())));
        let requests = self.subs.iter().take(2).map(|(id, s)| {
            (*id, s.cs, &s.what, now.saturating_sub(s.first), now.saturating_sub(s.sent), s.went, s.chained)
        }).collect::<Vec<_>>();
        out.push(Out::Say(alloc::format!("nbs: volume {}: requests {:?}; open {:?}; closing {:?}", self.name, requests,
                                         self.open.iter().take(2).collect::<Vec<_>>(),
                                         self.closing.iter().take(2).collect::<Vec<_>>())));
        out.push(Out::Say(alloc::format!(
            "nbs: volume {}: stop {:?}/{:?}, mds {:?}; reading {}, mending {}, paused {}", self.name, self.stop,
            self.stop_flush, self.mds.as_ref().map(|m| m.want), self.reading.is_some(), self.mending.is_some(),
            self.pausing.is_some())));
        if kind.flushes() {
            if let Some(o) = self.ops.get_mut(&id) {
                o.out = true;
                o.ok = false;
            }
            self.flush_failed(id, now, bufs, out);
            return;
        }
        self.op_done(id, false, out);
        self.after_op(id, false, now, bufs, out);
    }

    /// Pieces `gone` held for copy-ups no longer: a copy-up that holds none
    /// given up -- its ask let go of, the metadata's pending one given up by
    /// the volume's next attach or taken up by its next write there. Kept, it
    /// was asked for every 200 ms for the session's life once the write held
    /// for it had failed (found by the review of 2026-11).
    fn forget_held(&mut self, gone: &[u64]) {
        if gone.is_empty() {
            return;
        }
        for c in self.copies.values_mut() {
            c.held.retain(|pid| !gone.contains(pid));
        }
        self.copies.retain(|_, c| !c.held.is_empty());
        let places: BTreeSet<u32> = self.copies.keys().copied().collect();
        self.subs.retain(|_, s| !matches!(s.what, What::CopyUp(p) if !places.contains(&p)));
    }

    /// Operation `id` done: its driver told, unless it is the session's own.
    fn op_done(&mut self, id: u64, ok: bool, out: &mut Vec<Out>) {
        let Some(o) = self.ops.remove(&id) else { return };
        if o.tag & INTERNAL == 0 && Some(id) != self.stop_flush {
            out.push(Out::Done { tag: o.tag, ok });
        }
    }

    fn after_op(&mut self, id: u64, ok: bool, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if self.mending.as_ref().is_some_and(|m| m.op == Some(id)) {
            self.mended_step(ok, now, bufs, out);
        }
        if self.stop_flush == Some(id) {
            self.stop_flush = None;
            self.close_all(now, bufs, out);
            return;
        }
        self.pump(now, bufs, out);
        /* A close of the driver's waits on a place a write took as it began
           -- at the very moment, so taken as written before it: closed once
           the write is done, and nothing else would close it; every flush
           after it waited to its deadline (found by tests/fuzz/nbs's cluster
           target, seed 17081, once the end held what was asked before a
           stop to be done) */
        if self.ops.values().any(|o| o.closing.is_some()) {
            self.closes_progress(now, bufs, out);
        }
    }

    /* ---- closes ---- */

    /// Close of `place` answered by `cs`.
    fn closed(&mut self, place: u32, cs: u32, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let moved = self.close_moved.contains(&place);
        if let Some(m) = self.mending.as_mut() {
            if m.place == place && m.closing.remove(&cs) && m.closing.is_empty() && !moved {
                /* Closed: no longer open for the session -- its own writes
                   put it there, and it was closed again later, for nothing */
                self.mending = None;
                self.open.remove(&place);
                self.next_mend(now, bufs, out);
                return;
            }
        }
        if let Some(w) = self.closing.get_mut(&place) {
            w.remove(&cs);
            if w.is_empty() && !moved {
                self.closing.remove(&place);
                self.open.remove(&place);
                self.direct.remove(&place);
            }
        }
        self.closes_progress(now, bufs, out);
        self.maybe_stop(now, bufs, out);
        self.pause_step(now, bufs, out);
    }

    /// The places a close of which a cs refused as no replica of their set,
    /// the map read now and the close sent to the view's new replicas
    /// (`closes_to_view`): closed where nothing more waits.
    fn moved_closes_done(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let mut done = false;
        for place in core::mem::take(&mut self.close_moved) {
            if self.mending.as_ref().is_some_and(|m| m.place == place && m.op.is_none() && m.closing.is_empty()) {
                self.mending = None;
                self.open.remove(&place);
                self.next_mend(now, bufs, out);
                done = true;
                continue;
            }
            if self.closing.get(&place).is_some_and(|w| w.is_empty()) {
                self.closing.remove(&place);
                self.open.remove(&place);
                self.direct.remove(&place);
                done = true;
            }
        }
        if done {
            self.closes_progress(now, bufs, out);
            self.maybe_stop(now, bufs, out);
            self.pause_step(now, bufs, out);
        }
    }

    /// Every close of the driver's that waits on its places, looked at --
    /// the next of them closed first, as room is made (`CLOSING_MAX`).
    fn closes_progress(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let waiting: Vec<u64> = self.ops.iter().filter(|(_, o)| o.closing.is_some()).map(|(&id, _)| id).collect();
        if !waiting.is_empty() {
            self.close_idle(now, bufs, out, true);
        }
        for op in waiting {
            self.close_progress(op, now, bufs, out);
        }
    }

    /// Places written, flushed and idle: closed on every replica.
    fn close_idle(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>, all: bool) {
        let busy: BTreeSet<u32> = self.pieces.values().map(|p| p.place).collect();
        let room = CLOSING_MAX.saturating_sub(self.closing.len());
        let idle: Vec<u32> = self.open.iter()
            .filter(|(p, &(when, flushed))| (all || (flushed && now >= when + CLOSE_IDLE_NS))
                && !busy.contains(p) && !self.closing.contains_key(p))
            .map(|(&p, _)| p).take(room).collect();
        for place in idle {
            let to: BTreeSet<u32> = self.map.set_of(place).map(|(_, s)| s.written().collect()).unwrap_or_default();
            if to.is_empty() {
                self.open.remove(&place);
                continue;
            }
            self.closing.insert(place, to.clone());
            for cs in to {
                self.send(cs, What::Close(place), now, bufs, out);
            }
        }
    }

    /* ---- a pause for a snapshot (N10c2) ---- */

    /// This host's mds asks the session to pause for a snapshot of its
    /// volume: a writer serving takes it -- one starting, stopping, or
    /// paused already, not: the mds is answered by none, and gives up.
    fn on_pause(&mut self, pause: u64, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if !self.writable || self.phase != Phase::Serving || self.pausing.is_some() {
            return;
        }
        self.pausing = Some(Pause { pause, stage: PauseStage::Closing, ask: None, since: now });
        self.pause_step(now, bufs, out);
    }

    /// The pause on: every chunk written closed -- one a piece is out to once
    /// it is done, as a place busy stays open; each close durable after its
    /// data -- and once they are, answered.
    fn pause_step(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if self.pausing.as_ref().map(|p| p.stage) != Some(PauseStage::Closing) {
            return;
        }
        self.close_idle(now, bufs, out, true);
        if !self.closing.is_empty() || !self.open.is_empty() {
            return;
        }
        let Some(pause) = self.pausing.as_ref().map(|p| p.pause) else { return };
        let id = self.take_id();
        let bytes = Asking { id, ask: Ask::Paused { name: self.name.clone(), generation: self.generation, pause } }
            .encode();
        out.push(Out::Send { to: To::Mds, id, bytes: bytes.clone() });
        if let Some(p) = self.pausing.as_mut() {
            p.stage = PauseStage::Answered;
            p.ask = Some(CopyAsk { id, bytes, sent: now, again: None, done: false });
            p.since = now;
        }
    }

    /// Told to go on from pause `pause`: answered, the map read anew at the
    /// snapshot's entry `index` or after, before anything is written; not
    /// answered yet -- the mds gave up, and took no snapshot -- on at once.
    fn on_go_on(&mut self, pause: u64, index: u64, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        let Some(stage) = self.pausing.as_ref().filter(|p| p.pause == pause).map(|p| p.stage) else { return };
        match stage {
            PauseStage::Answered => {
                self.index = self.index.max(index);
                if let Some(p) = self.pausing.as_mut() {
                    p.stage = PauseStage::Map;
                    p.ask = None;
                }
                /* A read under way may be of before the snapshot: asked anew,
                   its answer that of an ask no longer out */
                self.reading = Some(Map::default());
                self.ask_map(0, now, out);
            }
            PauseStage::Map => {}
            PauseStage::Closing => self.unpause(now, bufs, out),
        }
    }

    /// The pause over: on -- and a stop asked meanwhile begun.
    fn unpause(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        self.pausing = None;
        self.serve(now, bufs, out);
    }

    /// Paused and answered, with no word in `PAUSE_NS`: its own attach anew,
    /// at a new generation -- a snapshot of the pause applied late is refused
    /// then, where going on would have it share chunks written since. Its
    /// own only: a session taken over meanwhile is refused, and fails.
    fn attach_again(&mut self, now: u64, out: &mut Vec<Out>) {
        out.push(Out::Say(alloc::format!("nbs: volume {}: paused for a snapshot, and no word of it in {} s -- attached \
                                          again", self.name, PAUSE_NS / 1_000_000_000)));
        self.reattach(now, out);
    }

    /// A write failed at its deadline (decided 2026-11-12, N13), a piece of
    /// it not done sent to a replica: let go of with whatever replicas had
    /// taken it, its chunk's replicas may be apart -- and a close of it later
    /// would keep them so for good,
    /// a read answered by whichever it went to. So the session attaches
    /// anew, as after a pause given up: every operation out fails with the
    /// old generation, whose requests the new one's fences refuse, and the
    /// new one's reconcile makes every chunk the session left open the same
    /// on its replicas, as it does a crashed writer's, before it serves
    /// again -- a stop asked meanwhile begun then. Its own only: a session
    /// taken over meanwhile is refused, and fails.
    fn attach_anew(&mut self, apart: BTreeSet<u32>, now: u64, out: &mut Vec<Out>) {
        out.push(Out::Say(alloc::format!("nbs: volume {}: a write not done in {} s, its replicas perhaps apart -- \
                                          attached anew, every operation out failed, the chunks it left open made \
                                          the same", self.name, DEADLINE_NS / 1_000_000_000)));
        let ops: Vec<u64> = self.ops.keys().copied().collect();
        for id in ops {
            self.op_done(id, false, out);
        }
        /* The stop's flush among them, told to nobody: the stop itself
           stands, begun again once the session serves */
        self.stop_flush = None;
        self.queue.clear();
        self.pieces.clear();
        self.parked.clear();
        self.piece_ids.clear();
        self.open.clear();
        self.closing.clear();
        self.close_moved.clear();
        /* Closes of before refused from the fence on */
        self.direct.clear();
        /* What is dirty kept: a write done before, not flushed, is on its
           replicas' caches still, and the next flush asks them (the review of
           2026-11) */
        self.subs.clear();
        self.after_map.clear();
        self.mend_too = apart;
        self.reattach(now, out);
    }

    /// The places of the driver's writes with a piece sent to a replica and
    /// not done: each may be on some of its replicas and not on others, and
    /// the reconcile of an attach anew mends it whether or not a replica
    /// holds its chunk open still -- a join's copy of a write out closes
    /// what it copies, and its source taken out and back left the chunk
    /// open nowhere, its replicas apart for good (found by tests/fuzz/nbs's
    /// cluster target, N13c).
    fn writes_out(&self) -> BTreeSet<u32> {
        self.pieces.values().filter(|p| {
            p.left && self.ops.get(&p.op).is_some_and(|o| o.kind == Kind::Write && o.tag & INTERNAL == 0)
        }).map(|p| p.place).collect()
    }

    /// Its own attach anew, at a new generation: what the old one had out
    /// let go of, the start begun again from the attach.
    fn reattach(&mut self, now: u64, out: &mut Vec<Out>) {
        self.pausing = None;
        self.reading = None;
        /* What is out goes again once the session serves, made by its new
           view and generation: a read, a flush, a close. Its requests let go
           of, it was left waiting to its deadline, the session serving (found
           by the review of 2026-11) */
        let subs = core::mem::take(&mut self.subs);
        for s in subs.values() {
            match s.what {
                What::Piece(pid) => {
                    if self.pieces.contains_key(&pid) && !self.parked.contains(&pid) {
                        self.parked.push(pid);
                    }
                }
                What::Flush(_) | What::Close(_) => {
                    if !self.after_map.contains(&(s.cs, s.what)) {
                        self.after_map.push((s.cs, s.what));
                    }
                }
                What::Fence | What::Held(_) | What::CopyUp(_) => {}
            }
        }
        self.downs.clear();
        self.copies.clear();
        self.fenced.clear();
        self.held.clear();
        self.phase = Phase::Attaching;
        self.attach_from = now;
        self.said_attach = now;
        self.reattaching = true;
        self.token = self.token.wrapping_add(1).max(1);
        let ask = Ask::Reattach { name: self.name.clone(), generation: self.generation, token: self.token };
        self.ask_mds(MdsWant::Attach, ask, now, out);
    }

    /* ---- the stop ---- */

    /// The session stopped once the operations out are done: a flush, every
    /// chunk written closed, the volume let go of -- operation `tag` done
    /// then. `tag` is the driver's, as an operation's is: one of the
    /// session's own is refused -- its flush would be done as an operation
    /// of the session's, told to nobody.
    pub fn stop(&mut self, tag: u64, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if tag & INTERNAL != 0 {
            out.push(Out::Done { tag, ok: false });
            return;
        }
        if matches!(self.phase, Phase::Failed(_) | Phase::Detached) {
            out.push(Out::Done { tag, ok: matches!(self.phase, Phase::Detached) });
            return;
        }
        /* Asked again: the first stands */
        if self.stop.is_some() {
            out.push(Out::Done { tag, ok: false });
            return;
        }
        self.stop = Some(tag);
        /* Still starting, or paused for a snapshot (N10c2): begun once it
           serves -- the start leaves the volume as the stop wants it, fenced
           and reconciled; the pause's end, with nothing let go of while its
           snapshot may still be applied, and what was asked before the stop
           done before it, whether it goes on or attaches anew */
        if self.phase != Phase::Serving || self.pausing.is_some() {
            return;
        }
        if !self.writable {
            self.phase = Phase::Stopping;
            self.detach(now, out);
            return;
        }
        self.phase = Phase::Stopping;
        let id = self.begin(tag, Kind::Flush, 0, 0, now);
        self.stop_flush = Some(id);
        self.queue.push_back(id);
        self.pump(now, bufs, out);
    }

    fn close_all(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        self.maybe_stop(now, bufs, out);
    }

    /// Stopping, the stop's flush done and nothing out: every place written
    /// closed -- those a read kept busy when the flush was done too -- then
    /// the volume let go of.
    fn maybe_stop(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if self.phase != Phase::Stopping || self.stop_flush.is_some() || self.mds.is_some() {
            return;
        }
        if !self.ops.is_empty() {
            return;
        }
        if self.writable {
            self.close_idle(now, bufs, out, true);
        }
        if !self.closing.is_empty() || (self.writable && !self.open.is_empty()) {
            return;
        }
        /* Every request to a cs answered first. A fence sent again behind a
           close a joiner of the set refused as NotFenced was answered after
           that close, and after the detach the close's answer let go: the
           fence's check at the mds found the volume let go, NotAttached, and
           the session failed a moment before it would have detached --
           taken for attached elsewhere (found by tests/fuzz/nbs's cluster
           target, seed 104245). A cs that never answers is asked out, and its
           requests dropped with it; each tick looks again */
        if !self.subs.is_empty() {
            return;
        }
        self.detach(now, out);
    }

    fn detach(&mut self, now: u64, out: &mut Vec<Out>) {
        let generation = if self.writable { self.generation } else { 0 };
        let ask = Ask::Detach { name: self.name.clone(), generation, token: self.token };
        self.ask_mds(MdsWant::Detach, ask, now, out);
    }

    /// The session failed: every operation with it, said.
    fn fail(&mut self, why: &str, out: &mut Vec<Out>) {
        if matches!(self.phase, Phase::Failed(_)) {
            return;
        }
        out.push(Out::Say(alloc::format!("nbs: volume {}: {}", self.name, why)));
        self.phase = Phase::Failed(String::from(why));
        let ops: Vec<u64> = self.ops.keys().copied().collect();
        for id in ops {
            self.op_done(id, false, out);
        }
        self.queue.clear();
        self.pieces.clear();
        self.subs.clear();
        self.downs.clear();
        self.copies.clear();
        self.mend_too.clear();
        self.pausing = None;
        self.mds = None;
        if let Some(tag) = self.stop.take() {
            out.push(Out::Done { tag, ok: false });
        }
    }

    /* ---- time ---- */

    fn wait_reason(&self, id: u64, kind: Kind, offset: u64, len: u32, launched: bool) -> (NbsWaitReason, u64) {
        if !launched {
            let earlier = self.ops.iter().find(|(&other, x)| {
                other < id && match kind {
                    Kind::Write => x.kind == Kind::Write && overlaps(x.offset, x.len, offset, len),
                    Kind::Flush | Kind::Close => x.kind == Kind::Write,
                    Kind::Read => false,
                }
            }).map(|(&other, _)| other);
            if let Some(other) = earlier {
                return (NbsWaitReason::Overlap, other);
            }
            if matches!(kind, Kind::Read | Kind::Write) {
                let (flying, _) = self.in_flight();
                if flying != 0 && flying + u64::from(len) > self.window() {
                    return (NbsWaitReason::Window, 0);
                }
            }
            return (NbsWaitReason::Queued, 0);
        }
        if self.reading.is_some() {
            return (NbsWaitReason::Map, 0);
        }
        if let Some(m) = self.mds.as_ref() {
            return (NbsWaitReason::Mds, m.id);
        }
        if self.pausing.is_some() {
            return (NbsWaitReason::Copy, 0);
        }
        if self.copies.values().any(|c| !c.held.is_empty()) {
            return (NbsWaitReason::Copy, 0);
        }
        let related = self.subs.iter().find(|(_, s)| match s.what {
            What::Piece(pid) => self.pieces.get(&pid).is_some_and(|p| p.op == id),
            What::Flush(op) => op == id,
            What::Close(_) => kind == Kind::Close,
            _ => false,
        }).map(|(&sid, _)| sid);
        if let Some(sid) = related {
            return (NbsWaitReason::Cs, sid);
        }
        (NbsWaitReason::Answer, 0)
    }

    fn trace_wait(&mut self, now: u64) {
        let Some((&id, o)) = self.ops.iter().min_by_key(|(_, o)| o.started) else { return };
        if o.wait_reported || now.saturating_sub(o.started) < WAIT_TRACE_NS {
            return;
        }
        let (kind, offset, len, launched, started) = (o.kind, o.offset, o.len, o.out, o.started);
        let (reason, related) = self.wait_reason(id, kind, offset, len, launched);
        if let Some(o) = self.ops.get_mut(&id) {
            o.wait_reported = true;
        }
        if let Some(t) = self.trace.as_ref().filter(|t| t.client_wait_enabled()) {
            let kind = match kind {
                Kind::Read => NbsClientKind::Read,
                Kind::Write => NbsClientKind::Write,
                Kind::Flush => NbsClientKind::Flush,
                Kind::Close => NbsClientKind::Close,
            };
            t.client_wait(id, related, u32::try_from(offset / SLOT).unwrap_or(u32::MAX), kind, reason, started);
        }
        if reason == NbsWaitReason::Answer {
            self.trace_pieces(id);
        }
    }

    /// Every pending piece of operation `id` for `client_answer`. The flags:
    /// bit 0 parked, bit 1 left, bits 2-7 waiting replicas, bits 8-13 subs,
    /// bits 14-18 pieces left, bit 19 a stale set, bit 20 a map being read,
    /// bit 21 an mds request out.
    fn trace_pieces(&self, id: u64) {
        let Some(t) = self.trace.as_ref().filter(|t| t.client_wait_enabled()) else { return };
        let Some(o) = self.ops.get(&id) else { return };
        for (pid, p) in self.pieces.iter().filter(|(_, p)| p.op == id) {
            let subs = self.subs.values().filter(|s| s.what == What::Piece(*pid)).count() as u32;
            let stale = self.map.set_of(p.place).is_some_and(|(_, s)| s.stale);
            let flags = u32::from(self.parked.contains(pid)) | (u32::from(p.left) << 1)
                | ((p.waiting.len() as u32) << PIECE_WAITING_SHIFT) | (subs << PIECE_SUBS_SHIFT)
                | (o.pieces << PIECE_COUNT_SHIFT) | (u32::from(stale) * PIECE_STALE)
                | (u32::from(self.reading.is_some()) * PIECE_READING) | (u32::from(self.mds.is_some()) * PIECE_MDS);
            let chunk = self.map.chunk(p.place).map_or(u32::MAX, |c| c.chunk);
            t.client_piece(self.map.volume, chunk, u32::try_from(id).unwrap_or(u32::MAX), p.inside, flags);
        }
    }

    /// Time gone by: requests sent again, silent replicas asked out,
    /// operations past their deadline failed, idle chunks closed.
    pub fn tick(&mut self, now: u64, bufs: &mut dyn Buffers, out: &mut Vec<Out>) {
        if matches!(self.phase, Phase::Failed(_) | Phase::Detached) {
            return;
        }
        self.trace_wait(now);
        /* Closes waiting for a map read (`close_moved`): one asked as soon
           as no other ask of the mds is out */
        if !self.close_moved.is_empty() {
            self.refresh(now, out);
        }
        /* The first attach is given up past ATTACH_NS, so that an attach of
           its arriving late never takes the volume from a writer since; one
           anew takes it from nobody -- the metadata refuses it where the
           writer is no longer this one -- and is asked for as long as it
           takes, said every ATTACH_NS: given up, a pause or a write's
           deadline that met a moment of no leader failed the guest's disk
           for good, its data path whole (found by the review of 2026-11) */
        if self.phase == Phase::Attaching && now >= self.attach_from + ATTACH_NS {
            if !self.reattaching {
                self.fail("the volume's attach not answered in time", out);
                return;
            }
            if now >= self.said_attach + ATTACH_NS {
                self.said_attach = now;
                out.push(Out::Say(alloc::format!("nbs: volume {}: its attach anew not answered in {} s -- asked on",
                                                 self.name, (now - self.attach_from) / 1_000_000_000)));
            }
        }
        /* A writer serving tells its host's mds it is there, every HERE_NS */
        if self.writable && self.phase == Phase::Serving && now >= self.here_at + HERE_NS {
            self.here_at = now;
            let id = self.take_id();
            let bytes = Asking { id, ask: Ask::Here { name: self.name.clone(), generation: self.generation } }.encode();
            out.push(Out::Send { to: To::Mds, id, bytes });
        }
        if let Some(m) = self.mds.as_mut() {
            let due = m.again.map_or(now >= m.sent + RESEND_NS, |a| now >= a);
            if due {
                m.sent = now;
                m.again = None;
                out.push(Out::Send { to: To::Mds, id: m.id, bytes: m.bytes.clone() });
            }
        }
        /* An ask out no longer asked where nothing waits for its replica */
        let gone: Vec<(u32, u32)> = self.downs.iter()
            .filter(|(&(set, cs), d)| !d.refused && d.again.is_some_and(|a| now >= a) && !self.waits_for(set, cs, now))
            .map(|(&k, _)| k).collect();
        for k in gone {
            self.downs.remove(&k);
        }
        for d in self.downs.values_mut() {
            let due = d.again.map_or(now >= d.sent + RESEND_NS, |a| now >= a);
            if due {
                d.sent = now;
                d.again = None;
                out.push(Out::Send { to: To::Mds, id: d.id, bytes: d.bytes.clone() });
            }
        }
        for a in self.copies.values_mut().filter_map(|c| c.ask.as_mut()).chain(self.pausing.iter_mut().filter_map(|p| p.ask.as_mut())) {
            let due = a.again.map_or(now >= a.sent + RESEND_NS, |t| now >= t);
            if due {
                a.sent = now;
                a.again = None;
                out.push(Out::Send { to: To::Mds, id: a.id, bytes: a.bytes.clone() });
            }
        }
        if self.pausing.as_ref().is_some_and(|p| p.stage == PauseStage::Answered && now >= p.since + PAUSE_NS) {
            self.attach_again(now, out);
            return;
        }
        let mut silent = Vec::new();
        let mut due = Vec::new();
        for (&id, s) in self.subs.iter() {
            let resend = if s.chained {
                s.after == 0 && now >= s.sent + CHAIN_WAIT_NS
            } else {
                s.again.map_or(now >= s.sent + RESEND_NS, |a| now >= a)
            };
            if resend {
                due.push(id);
            }
            if s.went && now >= s.first + SILENT_NS {
                silent.push((s.cs, s.what));
            }
        }
        for id in due {
            self.transmit(id, now, &*bufs, out);
        }
        for (cs, what) in silent {
            self.silent(cs, what, now, bufs, out);
        }
        /* Waiting its turn past its deadline: failed, unsent */
        let waiting: Vec<u64> = self.ops.iter().filter(|(_, o)| !o.out && o.tag & INTERNAL == 0
                                                                && now >= o.started + DEADLINE_NS)
            .map(|(&id, _)| id).collect();
        for id in waiting {
            self.queue.retain(|&q| q != id);
            self.late_unsent(id, now, bufs, out);
        }
        let late: Vec<u64> = self.ops.iter().filter(|(_, o)| o.out && now >= o.started + DEADLINE_NS)
            .map(|(&id, _)| id).collect();
        for id in late {
            /* Done meanwhile -- a flush after one failed here */
            if !self.ops.contains_key(&id) {
                continue;
            }
            out.push(Out::Say(alloc::format!("nbs: volume {}: an operation not done in {} s -- failed", self.name,
                                             DEADLINE_NS / 1_000_000_000)));
            if self.ops.get(&id).is_some_and(|o| o.kind.flushes()) {
                self.flush_failed(id, now, bufs, out);
                continue;
            }
            /* A write of the driver's with a piece not done that reached a
               replica: its replicas perhaps apart -- the session attaches
               anew, the reconcile to make them the same. One whose pieces
               not done reached none -- held all their life for a copy-up a
               stuck join holds back, its others done on every replica --
               fails as any other: attached anew for it, the reconcile could
               meet the same join and fail the session (found by tests/fuzz/nbs's
               cluster target, N13c) */
            let write = self.ops.get(&id).is_some_and(|o| o.kind == Kind::Write && o.tag & INTERNAL == 0)
                && self.pieces.values().any(|p| p.op == id && p.left);
            if write && self.writable && matches!(self.phase, Phase::Serving | Phase::Stopping) {
                let apart = self.writes_out();
                self.op_done(id, false, out);
                self.attach_anew(apart, now, out);
                return;
            }
            let pieces: Vec<u64> = self.pieces.iter().filter(|(_, p)| p.op == id).map(|(&k, _)| k).collect();
            for &pid in &pieces {
                self.pieces.remove(&pid);
                self.subs.retain(|_, s| s.what != What::Piece(pid));
                self.piece_ids.retain(|&(x, _), _| x != pid);
                self.parked.retain(|&x| x != pid);
            }
            self.forget_held(&pieces);
            self.subs.retain(|_, s| s.what != What::Flush(id));
            self.op_done(id, false, out);
            self.after_op(id, false, now, bufs, out);
        }
        if self.phase == Phase::Serving && self.writable {
            self.close_idle(now, bufs, out, false);
        }
        /* Looked at again each tick, so that no edge it waited for -- a map
           read again, a replica out -- leaves it stopping for good */
        self.maybe_stop(now, bufs, out);
    }
}

fn overlaps(a: u64, alen: u32, b: u64, blen: u32) -> bool {
    a < b + u64::from(blen) && b < a + u64::from(alen)
}
