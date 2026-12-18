//! One member of a group: the protocol, with no I/O ([`RawNode`]).
//!
//! The caller drives it:
//!
//! ```text
//! loop {
//!     every tick:            node.tick()
//!     a message arrives:     node.step(m)
//!     a user asks:           node.propose(data), propose_change(cc), read_index(ctx), transfer_leader(to)
//!     if node.has_ready() {
//!         let rd = node.ready();
//!         write rd.snapshot, rd.entries and rd.hard_state to the disk, and sync
//!         send rd.messages                 -- only now: a vote is on the disk before it is answered
//!         apply rd.committed; serve rd.read_states once applied that far
//!         node.advance();
//!     }
//! }
//! ```
//!
//! Nothing between `ready` and `advance` may step the node: what `advance`
//! marks written is what `ready` handed out.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::cmp;
use core::fmt;
use core::mem;

use crate::conf::{self, ChangeError, Changes, Membership};
use crate::progress::{Decr, Progress, State};
use crate::raft_log::{Piece, RaftLog};
use crate::rand::Rng;
use crate::storage::{Storage, StorageError};
use crate::types::{
    Body, ChangeKind, ConfChange, ConfState, Entry, EntryKind, HardState, Message, NodeId, PushError, Snapshot,
    SnapshotBuilder, SnapshotMeta, MAX_SNAPSHOT_BYTES, NONE, PIECE_MAX,
};
use crate::wire;

/* What a configuration is unless its caller says otherwise. */
const ELECTION_TICKS: u32 = 10;
const HEARTBEAT_TICKS: u32 = 1;
const MAX_ENTRIES_PER_MSG: usize = 256;
const MAX_BYTES_PER_MSG: u64 = 256 * 1024;
const MAX_INFLIGHT_MSGS: usize = 64;
const MAX_INFLIGHT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 64 * 1024;
const MAX_UNCOMMITTED_ENTRIES: u64 = 4096;
const MAX_APPLY_BYTES: u64 = 1024 * 1024;
/// Appends on their way to one follower, at most whatever the caller says:
/// its window is a list a block of the kernel's heap holds.
const MAX_INFLIGHT_MSGS_LIMIT: usize = 4096;
/// Reads a leader has taken and not yet handed out -- waiting for its
/// term's first commit, in a round, or confirmed -- at most: past them a
/// read is refused as it is asked. And a follower's confirmations, and
/// failures, one `Ready` hands out.
const MAX_PENDING_READS: usize = 1024;
/// An election timeout's ticks, at most: the timeout drawn, up to twice it,
/// is counted in a u32.
const MAX_ELECTION_TICKS: u32 = 1 << 24;
/// Messages one `Ready` hands out, at most: some 272 KiB of them, a block
/// of the kernel's heap (`Message` is 136 bytes).
const MAX_OUTBOX: usize = 2048;
const _: () = assert!(MAX_OUTBOX * core::mem::size_of::<Message>() <= 512 * 1024);
/// Past every term and every index a group will ever reach -- a term a
/// microsecond for longer than the sun has: a message naming one is
/// refused, so nothing done with them can overflow.
pub(crate) const MAX_TERM_OR_INDEX: u64 = 1 << 62;

/// How a member behaves: its id, its timing in ticks, and the limits it
/// keeps -- every one of them a bound on memory or on a message.
#[derive(Clone, Debug)]
pub struct Config {
    pub id: NodeId,
    /// Ticks without a word from a leader before an election: each member
    /// waits this many, and up to as many again at random.
    pub election_ticks: u32,
    /// Ticks between a leader's heartbeats.
    pub heartbeat_ticks: u32,
    /// Ask first whether an election could be won, and change nothing if
    /// not: a member cut off and back does not depose a working leader.
    pub pre_vote: bool,
    /// A leader that has not heard from a majority for an election's time
    /// steps down; a member that has heard from a leader that recently
    /// does not vote against it.
    pub check_quorum: bool,
    /// An append carries at most this many entries, and at most this many
    /// bytes of them but for its first.
    pub max_entries_per_msg: usize,
    pub max_bytes_per_msg: u64,
    /// Appends on their way to one follower, and their bytes, at most.
    pub max_inflight_msgs: usize,
    pub max_inflight_bytes: u64,
    /// The largest entry a proposal may make.
    pub max_entry_bytes: usize,
    /// Entries a member holds and has not yet done with, at most: on a
    /// leader, appended and not yet committed -- proposals past it are
    /// refused (`Busy`); on a follower, taken and not yet handed out to be
    /// written (its unstable entries) -- what an append brings past it is
    /// left for the leader to send again.
    pub max_uncommitted_entries: u64,
    /// Bytes of committed entries a `Ready` hands to apply, at most (but
    /// always one entry).
    pub max_apply_bytes: u64,
    /// The bytes of a snapshot one message carries.
    pub snapshot_piece_bytes: usize,
    /// The largest snapshot this member holds -- one a leader sends it,
    /// or one of its own state `Rsm` takes -- each held in memory whole
    /// while it is taken in or taken, in pieces of one size class of the
    /// heap: a kernel's caller sets it from what its heap gives that class
    /// (raftmember does), so that one larger is refused and said, not a
    /// panic of the machine.
    pub max_snapshot_bytes: u64,
    /// The election timeouts' randomness.
    pub seed: u64,
}

impl Config {
    pub fn new(id: NodeId) -> Config {
        Config {
            id,
            election_ticks: ELECTION_TICKS,
            heartbeat_ticks: HEARTBEAT_TICKS,
            pre_vote: true,
            check_quorum: true,
            max_entries_per_msg: MAX_ENTRIES_PER_MSG,
            max_bytes_per_msg: MAX_BYTES_PER_MSG,
            max_inflight_msgs: MAX_INFLIGHT_MSGS,
            max_inflight_bytes: MAX_INFLIGHT_BYTES,
            max_entry_bytes: MAX_ENTRY_BYTES,
            max_uncommitted_entries: MAX_UNCOMMITTED_ENTRIES,
            max_apply_bytes: MAX_APPLY_BYTES,
            snapshot_piece_bytes: PIECE_MAX,
            max_snapshot_bytes: MAX_SNAPSHOT_BYTES,
            seed: id,
        }
    }

    /// Whether it can be run by: or which of its values cannot.
    pub fn validate(&self) -> Result<(), Error> {
        let bad = |what| Err(Error::BadConfig(what));
        if self.id == NONE {
            return bad("an id of 0, which is nobody");
        }
        if self.heartbeat_ticks == 0 || self.election_ticks <= self.heartbeat_ticks {
            return bad("an election timeout no longer than a heartbeat");
        }
        /* The timeout drawn is up to twice this, and a u32. */
        if self.election_ticks > MAX_ELECTION_TICKS {
            return bad("an election timeout of more ticks than a timer counts");
        }
        if self.max_entries_per_msg == 0 || self.max_entries_per_msg > wire::MAX_ENTRIES {
            return bad("entries a message carries");
        }
        /* A follower takes an append's entries while they fit what may wait
         * to be written: one append must fit it. */
        if self.max_entries_per_msg as u64 > self.max_uncommitted_entries {
            return bad("an append of more entries than may wait to be written");
        }
        /* An append carries no more than this many bytes of entries but for
         * its first, and no entry is larger than an entry the wire carries:
         * so every append fits a message (`wire::MAX_APPEND_DATA`). */
        if self.max_entry_bytes > wire::MAX_ENTRY_BYTES || self.max_bytes_per_msg > wire::MAX_APPEND_DATA as u64 {
            return bad("bytes a message carries");
        }
        /* A follower's window, a list a block of the heap holds. */
        if self.max_inflight_msgs == 0 || self.max_inflight_msgs > MAX_INFLIGHT_MSGS_LIMIT || self.max_inflight_bytes == 0 {
            return bad("appends in flight");
        }
        /* The entries waiting to be written are a list, one block of the
         * heap: 48 bytes each besides their data. */
        if self.max_uncommitted_entries == 0 || self.max_uncommitted_entries > wire::MAX_ENTRIES as u64 {
            return bad("entries not yet committed");
        }
        if self.snapshot_piece_bytes == 0 || self.snapshot_piece_bytes > PIECE_MAX {
            return bad("bytes of a snapshot a message carries");
        }
        if self.max_snapshot_bytes > MAX_SNAPSHOT_BYTES {
            return bad("bytes of a snapshot taken in");
        }
        Ok(())
    }
}

/// What a member is in its term.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Follower,
    /// Asking whether it could win an election, without standing yet.
    PreCandidate,
    Candidate,
    Leader,
}

/// What a member is and whom it follows, and in which term: nothing of it
/// need be durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoftState {
    pub leader: NodeId,
    pub role: Role,
    /// The term: the same member leading a later term has none of the
    /// reads it was asked in the one before.
    pub term: u64,
}

/// A read confirmed: it may be served once everything up to `index` has
/// been applied. `nonce` is the start's own word of an extended request;
/// `None` distinguishes an answer in the original format even where the
/// caller's nonce is 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadState {
    pub index: u64,
    pub ctx: u64,
    pub nonce: Option<u64>,
}

/// A read refused or no longer reportable here, in the same format as its
/// request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadFailure {
    pub ctx: u64,
    pub nonce: Option<u64>,
}

/// What a member has to do, as `ready` hands it out.
#[derive(Clone, Debug, Default)]
pub struct Ready {
    /// Changed since the last `Ready`: whom it follows, what it is.
    pub soft_state: Option<SoftState>,
    /// Changed since the last `Ready`: to be written before any message is
    /// sent.
    pub hard_state: Option<HardState>,
    /// A snapshot a leader sent, to be written -- the log is it from now on
    /// -- and the caller's state restored from.
    pub snapshot: Option<Snapshot>,
    /// Entries to write, after whatever comes before their first's index and
    /// over whatever is from it on.
    pub entries: Vec<Entry>,
    /// To send once the rest is written.
    pub messages: Vec<Message>,
    /// Committed entries to apply, in order.
    pub committed: Vec<Entry>,
    pub read_states: Vec<ReadState>,
    /// The contexts of reads asked of this member that will not be
    /// confirmed: the leader refused them for room, or no room was left
    /// here to hand their confirmation out. Asked again, or failed back.
    pub reads_failed: Vec<ReadFailure>,
}

/// Why something was refused, or could not be done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Only the leader does it; the leader it knows, or `NONE`.
    NotLeader(NodeId),
    /// The leadership is being handed over: nothing is proposed meanwhile.
    TransferInProgress,
    /// An entry past `max_entry_bytes`.
    TooLarge,
    /// `max_uncommitted_entries` entries wait to be committed already.
    Busy,
    ChangeRefused(Refusal),
    /// Not a voter of the group.
    UnknownNode,
    /// A voter not heard from in an election's time: a hand-over to it
    /// would not be taken.
    Unreachable,
    BadConfig(&'static str),
    Storage(StorageError),
    /// A message for another member.
    NotForMe,
    /// A message that cannot be -- dropped and counted. A correct member
    /// never sends one.
    Invalid,
}

/// Why a membership change was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The leader has not committed an entry of its own term yet: a change
    /// made before that could overlap one an earlier leader left in the log
    /// uncommitted (the dissertation's 2015 erratum).
    NotYetCommittedInTerm,
    /// A change is in the log and not yet committed: one at a time.
    ChangePending,
    /// The leader made a learner or taken away: hand the leadership over
    /// first.
    ChangesLeader,
    Change(ChangeError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotLeader(NONE) => f.write_str("not the leader, and no leader is known"),
            Error::NotLeader(id) => write!(f, "not the leader: member {} is", id),
            Error::TransferInProgress => f.write_str("the leadership is being handed over"),
            Error::TooLarge => f.write_str("an entry larger than the group takes"),
            Error::Busy => f.write_str("too many entries wait to be committed"),
            Error::ChangeRefused(r) => write!(f, "membership change refused: {:?}", r),
            Error::UnknownNode => f.write_str("not a voter of the group"),
            Error::Unreachable => f.write_str("a voter not heard from in an election's time"),
            Error::BadConfig(what) => write!(f, "a configuration that cannot run: {}", what),
            Error::Storage(e) => write!(f, "storage: {:?}", e),
            Error::NotForMe => f.write_str("a message for another member"),
            Error::Invalid => f.write_str("a message that cannot be"),
        }
    }
}

/// What a member has counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Messages that cannot be, dropped: none from a correct member.
    pub invalid: u64,
    pub not_for_me: u64,
    /// Messages of a term gone by.
    pub stale: u64,
    /// Vote requests not taken while a leader is heard from.
    pub ignored_in_lease: u64,
    /// Appends not taken in whole for room: their leader sends again what
    /// was left.
    pub dropped: u64,
    /// Messages not sent: more than a `Ready` hands out waited for one.
    pub unsent: u64,
    pub pre_campaigns: u64,
    pub campaigns: u64,
    pub leaderships: u64,
    pub reads_refused: u64,
    /// Snapshots taken in part and given up: no piece for two election
    /// timeouts.
    pub snapshots_abandoned: u64,
    /// Members found holding less than they had said they held: lost
    /// entries they acknowledged -- a disk cut where it went bad, or put
    /// back from an older copy. Each is sent what it lacks again.
    pub regressed: u64,
    /// Snapshots this member, a follower, would not take in: larger than
    /// `max_snapshot_bytes`, or no memory for a piece.
    pub snapshots_refused: u64,
    /// Snapshots this member, a leader, sent and had refused: the
    /// follower is behind for good until it can take one in.
    pub snapshots_rejected: u64,
}

/// What `ready` handed out, for `advance` to mark done.
#[derive(Clone, Copy, Debug)]
struct Handed {
    hard: HardState,
    entry: Option<(u64, u64)>,
    snapshot: Option<u64>,
    applied: Option<u64>,
}

/// A snapshot a follower is taking in, piece by piece.
#[derive(Debug)]
struct Incoming {
    meta: SnapshotMeta,
    total: u64,
    built: SnapshotBuilder,
    /// Ticks since its last piece: dropped at two election timeouts, a
    /// transfer its leader has given up -- which a term changing would
    /// otherwise be all that frees.
    idle: u32,
}

/// A round of reads: the requests made up to `index`, and the voters that
/// have confirmed the leadership since.
#[derive(Debug)]
struct ReadRound {
    round: u64,
    index: u64,
    from: NodeId,
    ctx: u64,
    nonce: Option<u64>,
    acks: BTreeSet<NodeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Won,
    Lost,
    Pending,
}

pub struct RawNode<S: Storage> {
    cfg: Config,
    id: NodeId,
    term: u64,
    vote: NodeId,
    leader: NodeId,
    role: Role,
    log: RaftLog<S>,
    /// The membership in force: the latest in the log, committed or not.
    membership: Membership,
    /// The membership as of the log's first entry -- the snapshot's.
    base: Membership,
    /// The membership each change in the log after `base` made, by index.
    changes: Changes,
    /// A leader's view of every member.
    progress: BTreeMap<NodeId, Progress>,
    /// A candidate's answers.
    votes: BTreeMap<NodeId, bool>,
    election_elapsed: u32,
    heartbeat_elapsed: u32,
    randomized_timeout: u32,
    rng: Rng,
    lead_transferee: NodeId,
    /// The index of the entry a leader appended as its term began.
    term_start: u64,
    reads: VecDeque<ReadRound>,
    /// Reads asked of a leader that has not committed an entry of its term.
    waiting_reads: VecDeque<(NodeId, u64, Option<u64>)>,
    next_round: u64,
    incoming: Option<Incoming>,
    msgs: Vec<Message>,
    read_states: Vec<crate::node::ReadState>,
    reads_failed: Vec<ReadFailure>,
    prev_soft: SoftState,
    prev_hard: HardState,
    handed: Option<Handed>,
    stats: Stats,
}

impl<S: Storage> RawNode<S> {
    /// A member over what `storage` has: a new one with nothing, a group's
    /// first members over [`crate::MemStorage::bootstrap`], or one starting
    /// again from what it had written.
    pub fn new(cfg: Config, storage: S) -> Result<RawNode<S>, Error> {
        cfg.validate()?;
        let state = storage.initial_state().map_err(Error::Storage)?;
        if !conf::valid(&state.conf) {
            return Err(Error::Storage(StorageError::Corrupt));
        }
        let hs = state.hard_state;
        /* A term no group reaches, as a message's is refused: nothing done
         * with it then overflows. */
        if hs.term >= MAX_TERM_OR_INDEX {
            return Err(Error::Storage(StorageError::Corrupt));
        }
        let log = RaftLog::new(storage, hs.commit).map_err(Error::Storage)?;
        /* A term below its own log's last entry's: what a crash leaves
         * between a `Ready`'s entries -- or the leader's snapshot it
         * installed -- and the hard state written after them, the term that
         * came with them lost. Its vote requests would name a last term past
         * their own, which every member refuses as one that cannot be, and
         * with PreVote nothing would ever raise its term: two members of
         * three up, this one with the newest log, and no leader. The term is
         * the last entry's; nothing was said in it -- every message waits
         * for its `Ready` to be on the disk -- so no vote was given in it. */
        let last_term = log.last_term();
        if let Some(e) = log.fault() {
            return Err(Error::Storage(e));
        }
        if last_term >= MAX_TERM_OR_INDEX {
            return Err(Error::Storage(StorageError::Corrupt));
        }
        let (term, vote) = if last_term > hs.term { (last_term, NONE) } else { (hs.term, hs.vote) };
        let base = Membership::from_state(&state.conf);
        let mut node = RawNode {
            id: cfg.id,
            rng: Rng::new(cfg.seed),
            cfg,
            term,
            vote,
            leader: NONE,
            role: Role::Follower,
            log,
            membership: base.clone(),
            base,
            changes: Changes::default(),
            progress: BTreeMap::new(),
            votes: BTreeMap::new(),
            election_elapsed: 0,
            heartbeat_elapsed: 0,
            randomized_timeout: 0,
            lead_transferee: NONE,
            term_start: 0,
            reads: VecDeque::new(),
            waiting_reads: VecDeque::new(),
            next_round: 0,
            incoming: None,
            msgs: Vec::new(),
            read_states: Vec::new(),
            reads_failed: Vec::new(),
            prev_soft: SoftState { leader: NONE, role: Role::Follower, term },
            prev_hard: hs,
            handed: None,
            stats: Stats::default(),
        };
        node.load_changes()?;
        node.become_follower(term, NONE);
        Ok(node)
    }

    /// The membership changes in the log, read as a start finds them.
    fn load_changes(&mut self) -> Result<(), Error> {
        let mut at = self.log.first_index();
        let end = self.log.last_index() + 1;
        while at < end {
            let batch = self.log.entries(at, end, self.cfg.max_apply_bytes, wire::MAX_ENTRIES).map_err(Error::Storage)?;
            let Some(last) = batch.last() else { return Err(Error::Storage(StorageError::Corrupt)) };
            at = last.index + 1;
            for e in batch.iter().filter(|e| e.kind == EntryKind::Change) {
                if wire::decode_change(&e.data).is_err() {
                    return Err(Error::Storage(StorageError::Corrupt));
                }
                self.apply_change_entry(e.index, &e.data);
            }
        }
        Ok(())
    }

    /* ---- what it is ---- */

    pub fn id(&self) -> NodeId {
        self.id
    }

    pub fn term(&self) -> u64 {
        self.term
    }

    pub fn vote(&self) -> NodeId {
        self.vote
    }

    pub fn leader(&self) -> NodeId {
        self.leader
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn committed(&self) -> u64 {
        self.log.committed
    }

    pub fn applied(&self) -> u64 {
        self.log.applied
    }

    pub fn first_index(&self) -> u64 {
        self.log.first_index()
    }

    pub fn last_index(&self) -> u64 {
        self.log.last_index()
    }

    /// The term of the entry at `index`, the snapshot's own included.
    pub fn term_at(&self, index: u64) -> Option<u64> {
        self.log.term(index)
    }

    /// The membership in force.
    pub fn membership(&self) -> ConfState {
        self.membership.to_state()
    }

    /// On a leader, the last entry member `id` is known to hold -- what a
    /// learner is waited for to reach before it is made a voter, so that a
    /// voter added does not take the group's majority away while it catches
    /// up. None on any other role, or for a member it does not track.
    pub fn matched(&self, id: NodeId) -> Option<u64> {
        if self.role != Role::Leader {
            return None;
        }
        self.progress.get(&id).map(|p| p.matched)
    }

    /// The membership as of entry `index` -- what a snapshot taken there
    /// says -- or None for an index the log no longer has.
    pub fn conf_state_at(&self, index: u64) -> Option<ConfState> {
        if index > self.log.last_index() || index + 1 < self.log.first_index() {
            return None;
        }
        Some(self.changes.at(index).unwrap_or(&self.base).to_state())
    }

    /// Entries `lo..hi` of the log, at most `max_bytes` of them but for
    /// the first, and at most [`wire::MAX_ENTRIES`].
    pub fn entries(&self, lo: u64, hi: u64, max_bytes: u64) -> Result<Vec<Entry>, Error> {
        self.log.entries(lo, hi, max_bytes, wire::MAX_ENTRIES).map_err(Error::Storage)
    }

    pub fn storage(&self) -> &S {
        &self.log.storage
    }

    /// The storage, for the caller to write what a `Ready` hands it and to
    /// take its snapshots in.
    pub fn storage_mut(&mut self) -> &mut S {
        &mut self.log.storage
    }

    /// The storage back -- what a crash would leave.
    pub fn into_storage(self) -> S {
        self.log.storage
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Ticks since the election timer last started over: for tests and for
    /// a diagnostic.
    pub fn election_elapsed(&self) -> u32 {
        self.election_elapsed
    }

    /// The ticks this member waits, this time, before it stands.
    pub fn randomized_election_timeout(&self) -> u32 {
        self.randomized_timeout
    }

    fn promotable(&self) -> bool {
        self.membership.is_voter(self.id)
    }

    fn in_lease(&self) -> bool {
        self.cfg.check_quorum && self.leader != NONE && self.election_elapsed < self.cfg.election_ticks
    }

    fn hard_state(&self) -> HardState {
        HardState { term: self.term, vote: self.vote, commit: self.log.committed }
    }

    fn soft_state(&self) -> SoftState {
        SoftState { leader: self.leader, role: self.role, term: self.term }
    }

    /// On a leader, the voter the leadership is being handed to, `NONE`
    /// for none: a hand-over given up after an election's time is `NONE`
    /// again with the same leader -- and none of it said otherwise.
    pub fn transferring(&self) -> NodeId {
        if self.role == Role::Leader { self.lead_transferee } else { NONE }
    }

    /// On a leader, whom it may hand the lead to as it leaves the voters:
    /// the voters of `staying` but itself that it heard from within an
    /// election's time, the one holding the most of the log first -- it
    /// takes the lead soonest. Empty on any other role. (Its user took the
    /// first voter by number, heard from or not: a dead one's hand-over
    /// was armed again and again, and while one is, no proposal is taken.)
    pub fn successors(&self, staying: &[NodeId]) -> Vec<NodeId> {
        let election = self.cfg.election_ticks;
        let mut by: Vec<(u64, NodeId)> = self.membership().voters.iter().copied()
            .filter(|&id| id != self.id && staying.contains(&id))
            .filter(|&id| self.idle_ticks(id).is_some_and(|t| t < election))
            .map(|id| (self.matched(id).unwrap_or(0), id))
            .collect();
        by.sort_unstable_by(|a, b| b.cmp(a));
        by.into_iter().map(|(_, id)| id).collect()
    }

    /// On a leader, the ticks since member `id` was last heard from. None
    /// on any other role, or for a member it does not track.
    pub fn idle_ticks(&self, id: NodeId) -> Option<u32> {
        if self.role != Role::Leader {
            return None;
        }
        if id == self.id {
            return Some(0);
        }
        self.progress.get(&id).map(|p| p.idle)
    }

    /* ---- what it is asked ---- */

    /// The first read its storage failed. From then on the member does
    /// nothing -- every call refused with it, no `Ready` handed out -- since
    /// what it read cannot be believed, and whatever it decided on it (a
    /// vote given on a last term it could not read) is never written or
    /// sent. It is started again over its storage, with `RawNode::new`.
    pub fn fault(&self) -> Option<StorageError> {
        self.log.fault()
    }

    /// `f`, refused once the storage has failed a read; and the failure,
    /// if a read `f` made failed.
    fn checked<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, Error>) -> Result<T, Error> {
        if let Some(e) = self.fault() {
            return Err(Error::Storage(e));
        }
        let out = f(self);
        match self.fault() {
            Some(e) => Err(Error::Storage(e)),
            None => out,
        }
    }

    /// The time has moved on by a tick.
    pub fn tick(&mut self) {
        let _ = self.checked(|n| {
            n.tick_now();
            Ok(())
        });
    }

    fn tick_now(&mut self) {
        let give_up = self.cfg.election_ticks.saturating_mul(2);
        if let Some(inc) = self.incoming.as_mut() {
            inc.idle = inc.idle.saturating_add(1);
            if inc.idle >= give_up {
                self.incoming = None;
                self.stats.snapshots_abandoned += 1;
            }
        }
        match self.role {
            Role::Leader => self.tick_leader(),
            _ => self.tick_election(),
        }
    }

    /// Stand now, as a timeout would have it: with PreVote, ask first.
    pub fn campaign(&mut self) -> Result<(), Error> {
        self.checked(Self::campaign_now)
    }

    fn campaign_now(&mut self) -> Result<(), Error> {
        if !self.promotable() {
            return Err(Error::UnknownNode);
        }
        if self.role != Role::Leader {
            self.start_election();
        }
        Ok(())
    }

    /// `data` appended to the log, to be committed: its index. The leader's
    /// alone to do.
    pub fn propose(&mut self, data: Vec<u8>) -> Result<u64, Error> {
        self.checked(|n| n.propose_now(data))
    }

    fn propose_now(&mut self, data: Vec<u8>) -> Result<u64, Error> {
        self.check_proposal(data.len())?;
        let index = self.log.last_index() + 1;
        self.log.append(&[Entry { term: self.term, index, kind: EntryKind::Normal, data }]);
        self.broadcast_append();
        Ok(index)
    }

    /// A membership change appended to the log -- in force at once, on the
    /// leader and on each member as it appends it: its index.
    pub fn propose_change(&mut self, cc: ConfChange) -> Result<u64, Error> {
        self.checked(|n| n.propose_change_now(cc))
    }

    fn propose_change_now(&mut self, cc: ConfChange) -> Result<u64, Error> {
        self.check_proposal(0)?;
        if self.log.committed < self.term_start {
            return Err(Error::ChangeRefused(Refusal::NotYetCommittedInTerm));
        }
        if self.last_change_index() > self.log.committed {
            return Err(Error::ChangeRefused(Refusal::ChangePending));
        }
        if cc.node == self.id && cc.kind != ChangeKind::AddVoter {
            return Err(Error::ChangeRefused(Refusal::ChangesLeader));
        }
        self.membership.changed(cc).map_err(|e| Error::ChangeRefused(Refusal::Change(e)))?;
        let index = self.log.last_index() + 1;
        let data = wire::encode_change(&cc);
        self.log.append(&[Entry { term: self.term, index, kind: EntryKind::Change, data: data.clone() }]);
        self.apply_change_entry(index, &data);
        if self.maybe_commit() {
            self.on_committed();
        }
        self.broadcast_append();
        Ok(index)
    }

    fn check_proposal(&self, bytes: usize) -> Result<(), Error> {
        if self.role != Role::Leader {
            return Err(Error::NotLeader(self.leader));
        }
        if self.lead_transferee != NONE {
            return Err(Error::TransferInProgress);
        }
        if bytes > self.cfg.max_entry_bytes {
            return Err(Error::TooLarge);
        }
        if self.log.last_index() + 1 >= MAX_TERM_OR_INDEX {
            return Err(Error::Busy);
        }
        if self.log.last_index() - self.log.committed >= self.cfg.max_uncommitted_entries {
            return Err(Error::Busy);
        }
        Ok(())
    }

    /// A linearizable read: once its `ReadState` comes back with `ctx`, and
    /// the caller has applied up to its index, what it reads is at least as
    /// new as everything committed before it was asked. A follower asks the
    /// leader; nothing comes back if the leadership changes meanwhile.
    ///
    /// This original form carries no restart nonce. A caller whose contexts
    /// may be reused after a restart uses [`RawNode::read_index_with_nonce`].
    pub fn read_index(&mut self, ctx: u64) -> Result<(), Error> {
        self.checked(|n| n.read_index_now(ctx, None))
    }

    /// A read whose request number and this start's nonce travel separately
    /// and come back separately. An old leader does not know this format:
    /// the read is left to its caller's timeout rather than answered by the
    /// original, ambiguous protocol.
    pub fn read_index_with_nonce(&mut self, nonce: u64, ctx: u64) -> Result<(), Error> {
        self.checked(|n| n.read_index_now(ctx, Some(nonce)))
    }

    fn read_index_now(&mut self, ctx: u64, nonce: Option<u64>) -> Result<(), Error> {
        if self.role == Role::Leader {
            /* One the leader has no room for is refused to its asker. */
            return if self.leader_read(self.id, ctx, nonce) { Ok(()) } else { Err(Error::Busy) };
        }
        if self.leader == NONE {
            return Err(Error::NotLeader(NONE));
        }
        let lead = self.leader;
        let body = match nonce {
            Some(nonce) => Body::ReadIndex { ctx, nonce },
            None => Body::ReadIndexV1 { ctx },
        };
        self.send(lead, body);
        Ok(())
    }

    /// The leadership handed to voter `to`: brought up to date, then told
    /// to stand. Proposals are refused meanwhile; given up after an
    /// election's time.
    pub fn transfer_leader(&mut self, to: NodeId) -> Result<(), Error> {
        self.checked(|n| n.transfer_leader_now(to))
    }

    fn transfer_leader_now(&mut self, to: NodeId) -> Result<(), Error> {
        if self.role != Role::Leader {
            return Err(Error::NotLeader(self.leader));
        }
        if to == self.id || self.lead_transferee == to {
            return Ok(());
        }
        if !self.membership.is_voter(to) {
            return Err(Error::UnknownNode);
        }
        /* A voter not heard from in an election's time takes no hand-over:
         * armed, it would refuse every proposal meanwhile for nothing */
        if self.progress.get(&to).is_none_or(|p| p.idle >= self.cfg.election_ticks) {
            return Err(Error::Unreachable);
        }
        self.lead_transferee = to;
        self.election_elapsed = 0;
        let caught_up = self.progress.get(&to).is_some_and(|p| p.matched == self.log.last_index());
        if caught_up {
            self.send(to, Body::TimeoutNow);
        } else {
            self.maybe_send_append(to, true);
        }
        Ok(())
    }

    /* ---- the timers ---- */

    fn tick_election(&mut self) {
        self.election_elapsed = self.election_elapsed.saturating_add(1);
        if self.promotable() && self.election_elapsed >= self.randomized_timeout {
            self.election_elapsed = 0;
            self.start_election();
        }
    }

    fn tick_leader(&mut self) {
        self.heartbeat_elapsed = self.heartbeat_elapsed.saturating_add(1);
        self.election_elapsed = self.election_elapsed.saturating_add(1);
        let me = self.id;
        for (id, pr) in self.progress.iter_mut() {
            if *id != me {
                pr.idle = pr.idle.saturating_add(1);
            }
        }
        if self.election_elapsed >= self.cfg.election_ticks {
            self.election_elapsed = 0;
            if self.cfg.check_quorum && !self.quorum_active() {
                let term = self.term;
                self.become_follower(term, NONE);
                return;
            }
            /* A handover not done in an election's time is given up. */
            self.lead_transferee = NONE;
        }
        if self.heartbeat_elapsed >= self.cfg.heartbeat_ticks {
            self.heartbeat_elapsed = 0;
            /* Every heartbeat asks for the newest round of reads, as etcd's
             * do: a round whose own heartbeats were lost is answered by the
             * next ones, and every round before it with it. */
            let newest = self.reads.back().map_or(0, |r| r.round);
            self.broadcast_heartbeat(newest, true);
        }
    }

    /// Whether a majority of the voters has been heard from since the last
    /// look -- and the look starts over.
    fn quorum_active(&mut self) -> bool {
        let me = self.id;
        let active = self
            .membership
            .voters()
            .iter()
            .filter(|v| **v == me || self.progress.get(v).is_some_and(|p| p.recent_active))
            .count();
        for (id, pr) in self.progress.iter_mut() {
            if *id != me {
                pr.recent_active = false;
            }
        }
        active >= self.membership.quorum()
    }

    /* ---- the roles ---- */

    fn reset(&mut self, term: u64) {
        if self.term != term {
            self.term = term;
            self.vote = NONE;
            self.incoming = None;
        }
        self.leader = NONE;
        self.election_elapsed = 0;
        self.heartbeat_elapsed = 0;
        self.randomized_timeout =
            self.cfg.election_ticks + self.rng.below(u64::from(self.cfg.election_ticks)) as u32;
        self.votes.clear();
        self.lead_transferee = NONE;
        self.progress.clear();
        self.reads.clear();
        self.waiting_reads.clear();
    }

    fn become_follower(&mut self, term: u64, leader: NodeId) {
        self.reset(term);
        self.role = Role::Follower;
        self.leader = leader;
    }

    fn start_election(&mut self) {
        if self.cfg.pre_vote {
            self.campaign_pre();
        } else {
            self.campaign_real(false);
        }
    }

    /// Whether this member could win an election in the next term: nothing
    /// changes, its term and its vote included, unless a majority says yes.
    /// Whether its next term, and a leader's first entry, would still be
    /// short of what a group reaches: a member a peer has driven to the
    /// edge stands no more, so that nothing it writes is past what
    /// `RawNode::new` takes.
    fn may_stand(&self) -> bool {
        self.term + 1 < MAX_TERM_OR_INDEX && self.log.last_index() + 1 < MAX_TERM_OR_INDEX
    }

    fn campaign_pre(&mut self) {
        if !self.may_stand() {
            return;
        }
        let term = self.term;
        self.reset(term);
        self.role = Role::PreCandidate;
        self.stats.pre_campaigns += 1;
        if self.poll(self.id, true) == Outcome::Won {
            self.campaign_real(false);
            return;
        }
        let (last_index, last_term) = (self.log.last_index(), self.log.last_term());
        let voters: Vec<NodeId> = self.membership.voters().iter().copied().filter(|v| *v != self.id).collect();
        for v in voters {
            self.send_term(v, term + 1, Body::Vote { pre: true, transfer: false, last_index, last_term });
        }
    }

    fn campaign_real(&mut self, transfer: bool) {
        if !self.may_stand() {
            return;
        }
        let term = self.term + 1;
        self.reset(term);
        self.vote = self.id;
        self.role = Role::Candidate;
        self.stats.campaigns += 1;
        if self.poll(self.id, true) == Outcome::Won {
            self.become_leader();
            self.broadcast_append();
            return;
        }
        let (last_index, last_term) = (self.log.last_index(), self.log.last_term());
        let voters: Vec<NodeId> = self.membership.voters().iter().copied().filter(|v| *v != self.id).collect();
        for v in voters {
            self.send(v, Body::Vote { pre: false, transfer, last_index, last_term });
        }
    }

    /// A voter's answer counted, its first: whether the election is won,
    /// lost or still open.
    fn poll(&mut self, from: NodeId, granted: bool) -> Outcome {
        if self.membership.is_voter(from) {
            self.votes.entry(from).or_insert(granted);
        }
        let yes = self.votes.values().filter(|g| **g).count();
        let no = self.votes.len() - yes;
        let quorum = self.membership.quorum();
        if yes >= quorum {
            Outcome::Won
        } else if no >= quorum {
            Outcome::Lost
        } else {
            Outcome::Pending
        }
    }

    fn become_leader(&mut self) {
        let term = self.term;
        self.reset(term);
        self.role = Role::Leader;
        self.leader = self.id;
        self.stats.leaderships += 1;
        let last = self.log.last_index();
        let members: Vec<NodeId> = self.membership.members().collect();
        for id in members {
            self.progress.insert(id, Progress::new(last + 1, self.cfg.max_inflight_msgs, self.cfg.max_inflight_bytes));
        }
        let stable = self.log.stable_last_index();
        if let Some(me) = self.progress.get_mut(&self.id) {
            me.matched = stable;
            me.recent_active = true;
        }
        /* An entry of its own term, to commit by: until it is committed,
         * the leader knows of nothing committed in its term. */
        self.term_start = last + 1;
        self.log.append(&[Entry { term, index: last + 1, kind: EntryKind::Noop, data: Vec::new() }]);
    }

    /* ---- messages ---- */

    fn send(&mut self, to: NodeId, body: Body) {
        let term = self.term;
        self.send_term(to, term, body);
    }

    fn send_term(&mut self, to: NodeId, term: u64, body: Body) {
        /* Past what one `Ready` hands out, dropped as a network drops a
         * message, so that a caller that lets them wait does not make the
         * list too large to hold. Raft sends again what is lost of its
         * appends, votes, heartbeats and a snapshot's pieces; a read's
         * ReadIndex and its answer, and a hand-over's TimeoutNow, it does
         * not -- the read is failed back for its age (`Rsm`), the hand-over
         * given up after an election's time. */
        if self.msgs.len() >= MAX_OUTBOX {
            self.stats.unsent += 1;
            return;
        }
        self.msgs.push(Message { from: self.id, to, term, body });
    }

    /// A read confirmed, for the caller. A leader takes no read it would
    /// have no room to hand out (`leader_read`); a follower's, confirmed
    /// past that room, are handed out failed.
    fn push_read_state(&mut self, rs: ReadState) {
        if self.read_states.len() >= MAX_PENDING_READS {
            self.stats.reads_refused += 1;
            self.push_read_failed(rs.ctx, rs.nonce);
            return;
        }
        self.read_states.push(rs);
    }

    /// A read that will not be confirmed, for the caller -- past what one
    /// `Ready` hands out, dropped and counted, for the asker's own time to
    /// tell.
    fn push_read_failed(&mut self, ctx: u64, nonce: Option<u64>) {
        if self.reads_failed.len() >= MAX_PENDING_READS {
            self.stats.reads_refused += 1;
            return;
        }
        self.reads_failed.push(ReadFailure { ctx, nonce });
    }

    /// A message from another member.
    pub fn step(&mut self, m: Message) -> Result<(), Error> {
        self.checked(|n| n.step_now(m))
    }

    fn step_now(&mut self, m: Message) -> Result<(), Error> {
        if m.to != self.id {
            self.stats.not_for_me += 1;
            return Err(Error::NotForMe);
        }
        if m.from == NONE || m.from == self.id || !self.well_formed(&m) {
            self.stats.invalid += 1;
            return Err(Error::Invalid);
        }
        let (from, term) = (m.from, m.term);
        if term > self.term {
            match &m.body {
                Body::Vote { pre, transfer, .. } => {
                    /* A member that hears from a leader votes against no
                     * one: a member cut off and back cannot depose it. */
                    if self.in_lease() && !*transfer {
                        self.stats.ignored_in_lease += 1;
                        return Ok(());
                    }
                    if !*pre {
                        self.become_follower(term, NONE);
                    }
                }
                /* A PreVote granted carries the term asked about, ahead of
                 * ours: it is counted, and changes nothing yet. */
                Body::VoteResp { pre: true, granted: true } => {}
                body => {
                    let lead = if body.is_from_leader() { from } else { NONE };
                    self.become_follower(term, lead);
                }
            }
        } else if term < self.term {
            match &m.body {
                /* A leader of a term gone by, told of ours, as the paper has
                 * every request answered: it may never hear of it otherwise
                 * -- PreVote and CheckQuorum keep our term from coming to it
                 * in a vote request, and a member whose membership leaves it
                 * out asks it for no vote at all -- and would lead on alone.
                 * And a candidate of a term gone by, told of ours the same
                 * way: a voter of an older membership that stands in term
                 * after term behind ours would otherwise never catch up. A
                 * refused append is what tells either: never a vote's answer,
                 * which the candidate, come to our term meanwhile, would
                 * count as this member's answer to the question it asks now
                 * -- the first answer of each voter is the one counted, and
                 * the vote this member gave it would be lost. */
                Body::Append { .. } | Body::Heartbeat { .. } | Body::Snapshot { .. } | Body::Vote { .. } => {
                    self.send(from, Body::AppendResp { reject: true, index: 0, hint_index: 0, hint_term: 0 });
                }
                _ => {}
            }
            self.stats.stale += 1;
            return Ok(());
        }
        match m.body {
            Body::Vote { pre, last_index, last_term, .. } => self.handle_vote(from, term, pre, last_index, last_term),
            body => match self.role {
                Role::Leader => self.step_leader(from, body),
                Role::PreCandidate | Role::Candidate => self.step_candidate(from, body),
                Role::Follower => self.step_follower(from, body),
            },
        }
        Ok(())
    }

    /// Whether a message is one a correct member could have sent: its
    /// entries one after another, their terms in order and none past the
    /// sender's, every membership change readable, a snapshot's piece
    /// inside the snapshot.
    fn well_formed(&self, m: &Message) -> bool {
        /* Terms and indexes no group ever reaches: whatever says one is not
         * a member's, and none of the arithmetic on them can overflow. */
        let sane = |v: u64| v < MAX_TERM_OR_INDEX;
        if !sane(m.term) {
            return false;
        }
        let fields_sane = match &m.body {
            Body::Vote { last_index, last_term, .. } => sane(*last_index) && sane(*last_term),
            Body::Append { prev_index, commit, .. } => sane(*prev_index) && sane(*commit),
            Body::AppendResp { index, hint_index, hint_term, .. } => sane(*index) && sane(*hint_index) && sane(*hint_term),
            Body::Heartbeat { commit, .. } => sane(*commit),
            Body::Snapshot { meta, .. } => sane(meta.index),
            Body::SnapshotResp { index, .. } => sane(*index),
            Body::ReadIndexResp { index, .. } | Body::ReadIndexRespV1 { index, .. } => sane(*index),
            _ => true,
        };
        if !fields_sane {
            return false;
        }
        match &m.body {
            Body::Append { prev_index, prev_term, entries, .. } => {
                if *prev_term > m.term || entries.len() > wire::MAX_ENTRIES {
                    return false;
                }
                let mut expect = *prev_index;
                let mut last_term = *prev_term;
                for e in entries {
                    let Some(next) = expect.checked_add(1) else { return false };
                    expect = next;
                    if e.index != expect || !sane(e.index) || e.term < last_term || e.term > m.term
                        || e.data.len() > wire::MAX_ENTRY_BYTES
                    {
                        return false;
                    }
                    if e.kind == EntryKind::Change && wire::decode_change(&e.data).is_err() {
                        return false;
                    }
                    last_term = e.term;
                }
                true
            }
            Body::Snapshot { meta, offset, total, data } => {
                meta.index > 0
                    && meta.term > 0
                    && meta.term <= m.term
                    && conf::valid(&meta.conf)
                    && data.len() <= PIECE_MAX
                    && offset.checked_add(data.len() as u64).is_some_and(|end| end <= *total)
            }
            Body::Vote { last_term, .. } => *last_term <= m.term,
            _ => true,
        }
    }

    fn handle_vote(&mut self, from: NodeId, term: u64, pre: bool, last_index: u64, last_term: u64) {
        let can_vote = self.vote == from || (self.vote == NONE && self.leader == NONE) || (pre && term > self.term);
        if can_vote && self.log.is_up_to_date(last_index, last_term) {
            /* Answered with the term asked about: a PreVote's is the one its
             * candidate would stand in. */
            self.send_term(from, term, Body::VoteResp { pre, granted: true });
            if !pre {
                /* A vote given starts the timer over: no election of its
                 * own while the candidate it voted for may still win. */
                self.election_elapsed = 0;
                self.vote = from;
            }
        } else {
            self.send(from, Body::VoteResp { pre, granted: false });
        }
    }

    fn step_candidate(&mut self, from: NodeId, body: Body) {
        match body {
            Body::Append { .. } | Body::Heartbeat { .. } | Body::Snapshot { .. } => {
                /* The term has a leader: follow it. */
                let term = self.term;
                self.become_follower(term, from);
                self.step_follower(from, body);
            }
            Body::VoteResp { pre, granted } => {
                /* An answer to what this member asked, and not to the other
                 * kind of question. */
                if pre != (self.role == Role::PreCandidate) {
                    return;
                }
                match self.poll(from, granted) {
                    Outcome::Won if self.role == Role::PreCandidate => self.campaign_real(false),
                    Outcome::Won => {
                        self.become_leader();
                        self.broadcast_append();
                    }
                    Outcome::Lost => {
                        let term = self.term;
                        self.become_follower(term, NONE);
                    }
                    Outcome::Pending => {}
                }
            }
            _ => {}
        }
    }

    fn step_follower(&mut self, from: NodeId, body: Body) {
        match body {
            Body::Append { prev_index, prev_term, commit, entries } => {
                self.election_elapsed = 0;
                self.leader = from;
                self.handle_append(from, prev_index, prev_term, commit, entries);
            }
            Body::Heartbeat { commit, ctx } => {
                self.election_elapsed = 0;
                self.leader = from;
                self.handle_heartbeat(from, commit, ctx);
            }
            Body::Snapshot { meta, offset, total, data } => {
                self.election_elapsed = 0;
                self.leader = from;
                self.handle_snapshot(from, meta, offset, total, data);
            }
            Body::TimeoutNow => {
                if self.promotable() {
                    self.campaign_real(true);
                }
            }
            /* From the leader it asked: no one else answers a read. One the
             * leader refused is handed out refused, for its asker to ask
             * again or fail back -- dropped here, it would wait for good. */
            Body::ReadIndexResp { ctx, nonce, index, ok } if from == self.leader => {
                if ok {
                    self.push_read_state(ReadState { index, ctx, nonce: Some(nonce) });
                } else {
                    self.push_read_failed(ctx, Some(nonce));
                }
            }
            Body::ReadIndexRespV1 { ctx, index, ok } if from == self.leader => {
                if ok {
                    self.push_read_state(ReadState { index, ctx, nonce: None });
                } else {
                    self.push_read_failed(ctx, None);
                }
            }
            _ => {}
        }
    }

    fn step_leader(&mut self, from: NodeId, body: Body) {
        if let Some(pr) = self.progress.get_mut(&from) {
            pr.recent_active = true;
            pr.idle = 0;
        }
        match body {
            Body::AppendResp { reject, index, hint_index, hint_term } => {
                self.handle_append_resp(from, reject, index, hint_index, hint_term)
            }
            Body::HeartbeatResp { ctx } => self.handle_heartbeat_resp(from, ctx),
            Body::SnapshotResp { index, next, reject } => self.handle_snapshot_resp(from, index, next, reject),
            Body::ReadIndex { ctx, nonce } => {
                if self.membership.contains(from) {
                    self.leader_read(from, ctx, Some(nonce));
                }
            }
            Body::ReadIndexV1 { ctx } => {
                if self.membership.contains(from) {
                    self.leader_read(from, ctx, None);
                }
            }
            /* What only a leader sends, from another member of this term:
             * two leaders in one term, which cannot be. */
            Body::Append { .. } | Body::Heartbeat { .. } | Body::Snapshot { .. } | Body::TimeoutNow
            | Body::ReadIndexResp { .. } | Body::ReadIndexRespV1 { .. } => self.stats.invalid += 1,
            _ => {}
        }
    }

    /* ---- a follower ---- */

    fn handle_append(&mut self, from: NodeId, prev_index: u64, prev_term: u64, commit: u64, entries: Vec<Entry>) {
        if prev_index < self.log.committed {
            /* Behind what is committed here: say how far that is. */
            let committed = self.log.committed;
            self.send(from, Body::AppendResp { reject: false, index: committed, hint_index: 0, hint_term: 0 });
            return;
        }
        if self.log.match_term(prev_index, prev_term) {
            let Some(last_new) = self.append_entries(prev_index, &entries) else { return };
            /* No further than this append has shown to match the leader's:
             * what comes after it here may be another leader's. */
            self.log.commit_to(cmp::min(commit, last_new));
            self.send(from, Body::AppendResp { reject: false, index: last_new, hint_index: 0, hint_term: 0 });
        } else {
            let at = cmp::min(prev_index, self.log.last_index());
            let (hint_index, hint_term) = self.log.find_conflict_by_term(at, prev_term);
            self.send(from, Body::AppendResp { reject: true, index: prev_index, hint_index, hint_term });
        }
    }

    /// `entries`, after the one at `prev_index`, put in the log over
    /// whatever they conflict with -- all of them, or as many as there is
    /// room for: the index of the last of them the log now has, or None
    /// where none can be taken now.
    fn append_entries(&mut self, prev_index: u64, entries: &[Entry]) -> Option<u64> {
        let all = prev_index + entries.len() as u64;
        let Some(conflict) = self.log.find_conflict(entries) else { return Some(all) };
        if conflict <= self.log.committed {
            /* A committed entry written over: no correct leader asks it. */
            self.stats.invalid += 1;
            return None;
        }
        let start = usize::try_from(conflict - prev_index - 1).ok()?;
        let new = entries.get(start..)?;
        /* What does not fit is left for the leader to send again after the
         * last taken -- dropping it all would leave a follower that cannot
         * take a whole append behind for good. */
        let room = self.cfg.max_uncommitted_entries.saturating_sub(self.log.unstable_entries().len() as u64);
        let take = new.len().min(usize::try_from(room).unwrap_or(usize::MAX));
        if take < new.len() {
            self.stats.dropped += 1;
        }
        let new = new.get(..take).filter(|n| !n.is_empty())?;
        self.truncate_changes(conflict);
        self.log.append(new);
        for e in new.iter().filter(|e| e.kind == EntryKind::Change) {
            self.apply_change_entry(e.index, &e.data);
        }
        Some(conflict + take as u64 - 1)
    }

    fn handle_heartbeat(&mut self, from: NodeId, commit: u64, ctx: u64) {
        /* The leader sends no further than what it knows this log has. */
        if commit <= self.log.last_index() {
            self.log.commit_to(commit);
        } else {
            self.stats.invalid += 1;
        }
        self.send(from, Body::HeartbeatResp { ctx });
    }

    fn handle_snapshot(&mut self, from: NodeId, meta: SnapshotMeta, offset: u64, total: u64, data: Vec<u8>) {
        let index = meta.index;
        if index <= self.log.committed {
            let committed = self.log.committed;
            self.send(from, Body::AppendResp { reject: false, index: committed, hint_index: 0, hint_term: 0 });
            return;
        }
        let same = self.incoming.as_ref().is_some_and(|i| i.meta == meta && i.total == total);
        if let Some(inc) = self.incoming.as_mut().filter(|_| same) {
            inc.idle = 0;
        }
        if !same {
            if total > self.cfg.max_snapshot_bytes {
                /* More than this member may hold: refused, and counted --
                 * it stays behind until it can take one in */
                self.stats.snapshots_refused += 1;
                self.send(from, Body::SnapshotResp { index, next: 0, reject: true });
                return;
            }
            if offset != 0 {
                self.send(from, Body::SnapshotResp { index, next: 0, reject: false });
                return;
            }
            let built = SnapshotBuilder::with_limit(self.cfg.max_snapshot_bytes);
            self.incoming = Some(Incoming { meta, total, built, idle: 0 });
        }
        let Some(inc) = self.incoming.as_mut() else { return };
        if offset != inc.built.len() {
            let next = inc.built.len();
            self.send(from, Body::SnapshotResp { index, next, reject: false });
            return;
        }
        match inc.built.try_push(&data) {
            Ok(()) => {}
            Err(PushError::TooLarge) => {
                /* Past any snapshot there is: `total`, checked against the
                 * configuration's limit, says it cannot be. */
                self.stats.invalid += 1;
                self.incoming = None;
                return;
            }
            Err(PushError::NoMemory) => {
                /* No room in the heap for its next piece: refused, and
                 * counted, rather than a panic of the machine's */
                self.stats.snapshots_refused += 1;
                self.incoming = None;
                self.send(from, Body::SnapshotResp { index, next: 0, reject: true });
                return;
            }
        }
        if inc.built.len() < total {
            let next = inc.built.len();
            self.send(from, Body::SnapshotResp { index, next, reject: false });
            return;
        }
        let Some(inc) = self.incoming.take() else { return };
        let snapshot = Snapshot { meta: inc.meta, data: inc.built.finish() };
        let answer = if self.restore(snapshot) { self.log.last_index() } else { self.log.committed };
        self.send(from, Body::AppendResp { reject: false, index: answer, hint_index: 0, hint_term: 0 });
    }

    /// The log made the snapshot: true, or false where it needs nothing of
    /// it -- the log has its last entry, and only the commit moves on.
    fn restore(&mut self, snap: Snapshot) -> bool {
        if snap.meta.index <= self.log.committed {
            return false;
        }
        if self.log.match_term(snap.meta.index, snap.meta.term) {
            self.log.commit_to(snap.meta.index);
            return false;
        }
        self.base = Membership::from_state(&snap.meta.conf);
        self.changes.clear();
        self.membership = self.base.clone();
        self.log.restore(snap);
        true
    }

    /* ---- a leader ---- */

    /// The next append for member `to`, if its progress lets one out --
    /// or the snapshot, when the log no longer has what it needs. Whether a
    /// message went.
    fn maybe_send_append(&mut self, to: NodeId, allow_empty: bool) -> bool {
        let last = self.log.last_index();
        let Some(pr) = self.progress.get_mut(&to) else { return false };
        if pr.is_paused() {
            return false;
        }
        if pr.next > last + 1 {
            pr.next = last + 1;
        }
        let next = pr.next;
        let prev_index = next - 1;
        let prev_term = self.log.term(prev_index);
        let ents = self.log.entries(next, last + 1, self.cfg.max_bytes_per_msg, self.cfg.max_entries_per_msg);
        let (prev_term, entries) = match (prev_term, ents) {
            (Some(t), Ok(e)) => (t, e),
            /* A read failed: nothing is sent on it. */
            _ if self.log.fault().is_some() => return false,
            /* Before the log's first entry: the snapshot has it. */
            _ => return self.start_snapshot(to),
        };
        if entries.is_empty() && !allow_empty {
            return false;
        }
        let bytes: u64 = entries.iter().map(Entry::size).sum();
        let sent_last = entries.last().map(|e| e.index);
        let Some(pr) = self.progress.get_mut(&to) else { return false };
        match pr.state {
            State::Replicate => {
                if let Some(sent_last) = sent_last {
                    pr.next = sent_last + 1;
                    pr.inflights.add(sent_last, bytes);
                }
            }
            State::Probe => pr.probe_sent = true,
            State::Snapshot => {}
        }
        let commit = self.log.committed;
        self.send(to, Body::Append { prev_index, prev_term, commit, entries });
        true
    }

    fn start_snapshot(&mut self, to: NodeId) -> bool {
        let Some((meta, total)) = self.log.snapshot_head() else { return false };
        if meta.index == 0 {
            return false;
        }
        let Some(pr) = self.progress.get_mut(&to) else { return false };
        pr.become_snapshot(meta, total);
        self.send_snapshot_piece(to);
        true
    }

    /// The piece of the snapshot on its way to `to` that its member has
    /// asked for, read from the storage as it goes: the leader holds none
    /// of a snapshot's bytes while it sends it. One newer taken meanwhile
    /// is sent from its start, as the next probe finds it.
    fn send_snapshot_piece(&mut self, to: NodeId) {
        let Some(sending) = self.progress.get(&to).and_then(|p| p.sending.as_ref()) else { return };
        let (meta, offset, total) = (sending.meta.clone(), sending.acked, sending.total);
        let mut data = Vec::new();
        match self.log.snapshot_piece(meta.index, offset, self.cfg.snapshot_piece_bytes, &mut data) {
            Piece::Read => self.send(to, Body::Snapshot { meta, offset, total, data }),
            Piece::Stale => {
                if let Some(pr) = self.progress.get_mut(&to) {
                    pr.become_probe();
                }
            }
            Piece::NotNow => {}
        }
    }

    fn peers(&self) -> Vec<NodeId> {
        self.progress.keys().copied().filter(|id| *id != self.id).collect()
    }

    fn broadcast_append(&mut self) {
        for id in self.peers() {
            self.maybe_send_append(id, true);
        }
    }

    /// A heartbeat to every member, asking for round `ctx` of reads; on the
    /// `regular` ones, the piece of a snapshot on its way sent again where
    /// no piece was answered since the last: lost on the way, it seems.
    fn broadcast_heartbeat(&mut self, ctx: u64, regular: bool) {
        let committed = self.log.committed;
        for id in self.peers() {
            let Some(pr) = self.progress.get_mut(&id) else { continue };
            let commit = cmp::min(pr.matched, committed);
            /* Sent again only where nothing moved: a piece sent again
             * while the one before it is still on its way is one more on
             * its way, and its answer one more piece sent */
            let stalled = regular
                && pr.state == State::Snapshot
                && pr.sending.as_mut().is_some_and(|s| !mem::replace(&mut s.moved, false));
            self.send(id, Body::Heartbeat { commit, ctx });
            if stalled {
                self.send_snapshot_piece(id);
            }
        }
    }

    fn handle_append_resp(&mut self, from: NodeId, reject: bool, index: u64, hint_index: u64, hint_term: u64) {
        let last = self.log.last_index();
        if reject {
            let next_probe =
                if hint_term > 0 { self.log.find_conflict_by_term(hint_index, hint_term).0 } else { hint_index };
            let next_probe = cmp::min(next_probe, last);
            let Some(pr) = self.progress.get_mut(&from) else { return };
            match pr.maybe_decr_to(index, next_probe) {
                Decr::Stale => {}
                decr => {
                    if decr == Decr::Regressed {
                        self.stats.regressed += 1;
                    }
                    if pr.state == State::Replicate {
                        pr.become_probe();
                    }
                    self.maybe_send_append(from, true);
                }
            }
            return;
        }
        /* A member holding more of this term's log than the leader wrote:
         * an answer that cannot be. */
        if index > last {
            self.stats.invalid += 1;
            return;
        }
        let Some(pr) = self.progress.get_mut(&from) else { return };
        let was_paused = pr.is_paused();
        /* A probe answered with what the leader knew already still says
         * where the member's log stops: it is replicated to from there --
         * left probing, it would be sent an empty probe and its answer at
         * every heartbeat, and the next entry only after one */
        let probe_answered = pr.state == State::Probe && pr.matched == index;
        if !pr.maybe_update(index) && !probe_answered {
            return;
        }
        match pr.state {
            State::Probe => pr.become_replicate(),
            State::Snapshot => {
                let done = pr.sending.as_ref().is_none_or(|s| pr.matched >= s.meta.index);
                if done {
                    pr.become_probe();
                }
            }
            State::Replicate => pr.inflights.free_le(index),
        }
        if self.maybe_commit() {
            self.on_committed();
            self.broadcast_append();
        } else if was_paused {
            self.maybe_send_append(from, false);
        }
        while self.maybe_send_append(from, false) {}
        let last = self.log.last_index();
        if from == self.lead_transferee && self.progress.get(&from).is_some_and(|p| p.matched == last) {
            self.send(from, Body::TimeoutNow);
        }
    }

    fn handle_heartbeat_resp(&mut self, from: NodeId, ctx: u64) {
        let last = self.log.last_index();
        let Some(pr) = self.progress.get_mut(&from) else { return };
        pr.probe_sent = false;
        /* A follower that answers heartbeats and not the appends that fill
         * its window lost them: room for one more, which the gap behind it
         * has refused and so sent back to probing. */
        if pr.state == State::Replicate && pr.inflights.full() {
            pr.inflights.free_first();
        }
        /* Behind: what comes next sent, or an empty append where all of it
         * is on its way, as etcd's are -- a follower that has not all of it
         * (lost, or not taken for room) refuses that, and is probed from
         * what it has. Nothing else would tell a leader it took part. */
        if pr.matched < last || pr.state == State::Probe {
            self.maybe_send_append(from, true);
        }
        if ctx != 0 {
            self.ack_read(from, ctx);
        }
    }

    fn handle_snapshot_resp(&mut self, from: NodeId, index: u64, next: u64, reject: bool) {
        let Some(pr) = self.progress.get_mut(&from) else { return };
        if pr.state != State::Snapshot {
            return;
        }
        let Some(sending) = pr.sending.as_mut() else { return };
        if sending.meta.index != index || next > sending.total {
            return;
        }
        if reject {
            /* It will not take this one: too large for it, or no memory to
             * take it in -- counted, as nothing else would say so; probed
             * again, and sent it again, at the next heartbeat's answer */
            pr.become_probe();
            self.stats.snapshots_rejected += 1;
            return;
        }
        if next == sending.acked {
            /* Nothing new: an answer to a piece that came twice, or to one
             * sent again -- the piece after it is on its way already, and
             * one more sent now would stay on its way beside it for good */
            return;
        }
        /* Further on -- or back, where the member lost what it had taken in
         * and starts over */
        sending.acked = next;
        sending.moved = true;
        if next < sending.total {
            self.send_snapshot_piece(from);
        }
    }

    /// The commit moved to the highest entry a majority of the voters has,
    /// if that entry is of this term: counting replicas commits nothing of
    /// an earlier term, which a later leader could still write over (the
    /// paper's figure 8) -- that comes committed with an entry of this term.
    fn maybe_commit(&mut self) -> bool {
        let mut matched: Vec<u64> =
            self.membership.voters().iter().map(|v| self.progress.get(v).map_or(0, |p| p.matched)).collect();
        matched.sort_unstable_by(|a, b| b.cmp(a));
        let Some(&mci) = matched.get(self.membership.quorum() - 1) else { return false };
        if mci > self.log.committed && self.log.term(mci) == Some(self.term) {
            self.log.commit_to(mci);
            return true;
        }
        false
    }

    /// The commit moved: reads that waited for this term's first commit
    /// start their rounds.
    fn on_committed(&mut self) {
        if self.role != Role::Leader || self.log.committed < self.term_start {
            return;
        }
        while let Some((from, ctx, nonce)) = self.waiting_reads.pop_front() {
            self.leader_read(from, ctx, nonce);
        }
    }

    /* ---- reads ---- */

    /// A read asked of the leader by `from` -- itself, or a follower --
    /// taken, or refused for room (false).
    fn leader_read(&mut self, from: NodeId, ctx: u64, nonce: Option<u64>) -> bool {
        /* Every read taken and not yet handed out -- waiting for the term's
         * first commit, in a round, or confirmed and waiting for a `Ready`
         * -- held to one bound: a read is refused as it is asked, never
         * dropped for room once its asker was told it was taken. */
        if self.waiting_reads.len() + self.reads.len() + self.read_states.len() >= MAX_PENDING_READS {
            self.refuse_read(from, ctx, nonce);
            return false;
        }
        if self.log.committed < self.term_start {
            /* Not knowing yet how far the log is committed: after this
             * term's first commit. */
            self.waiting_reads.push_back((from, ctx, nonce));
            return true;
        }
        let index = self.log.committed;
        if self.membership.voters().len() == 1 && self.membership.is_voter(self.id) {
            self.release_read(from, ctx, nonce, index);
            return true;
        }
        /* A round of heartbeats a majority answers proves no other leader
         * was elected meanwhile: the read is as new as `index`. */
        self.next_round += 1;
        let round = self.next_round;
        let mut acks = BTreeSet::new();
        acks.insert(self.id);
        self.reads.push_back(ReadRound { round, index, from, ctx, nonce, acks });
        self.broadcast_heartbeat(round, false);
        true
    }

    fn ack_read(&mut self, from: NodeId, round: u64) {
        if !self.membership.is_voter(from) {
            return;
        }
        let Some(r) = self.reads.iter_mut().find(|r| r.round == round) else { return };
        r.acks.insert(from);
        self.release_confirmed();
    }

    /// The newest round of reads a majority of the voters has confirmed,
    /// released, and every round asked before it: the leadership was
    /// confirmed after they were asked. Asked again whenever the voters
    /// change -- a round a majority of the new ones has confirmed is
    /// answered then, with no heartbeat left to answer it.
    fn release_confirmed(&mut self) {
        let quorum = self.membership.quorum();
        let membership = &self.membership;
        let Some(at) = self.reads.iter().rposition(|r| r.acks.iter().filter(|id| membership.is_voter(**id)).count() >= quorum)
        else {
            return;
        };
        let done: Vec<ReadRound> = self.reads.drain(..=at).collect();
        for r in done {
            self.release_read(r.from, r.ctx, r.nonce, r.index);
        }
    }

    fn release_read(&mut self, from: NodeId, ctx: u64, nonce: Option<u64>, index: u64) {
        if from == self.id {
            self.push_read_state(ReadState { index, ctx, nonce });
            return;
        }
        let body = match nonce {
            Some(nonce) => Body::ReadIndexResp { ctx, nonce, index, ok: true },
            None => Body::ReadIndexRespV1 { ctx, index, ok: true },
        };
        self.send(from, body);
    }

    fn refuse_read(&mut self, from: NodeId, ctx: u64, nonce: Option<u64>) {
        self.stats.reads_refused += 1;
        if from == self.id {
            return;
        }
        let body = match nonce {
            Some(nonce) => Body::ReadIndexResp { ctx, nonce, index: 0, ok: false },
            None => Body::ReadIndexRespV1 { ctx, index: 0, ok: false },
        };
        self.send(from, body);
    }

    /* ---- membership ---- */

    fn last_change_index(&self) -> u64 {
        self.changes.last().map_or(0, |(i, _)| *i)
    }

    /// The change in the entry at `index` made: in force from now on.
    fn apply_change_entry(&mut self, index: u64, data: &[u8]) {
        let next = match wire::decode_change(data) {
            Ok(cc) => self.membership.changed(cc).unwrap_or_else(|_| self.membership.clone()),
            Err(_) => self.membership.clone(),
        };
        self.changes.push(index, next.clone());
        self.set_membership(next);
    }

    /// The changes from `index` on are gone from the log: the membership
    /// goes back to the one before them.
    fn truncate_changes(&mut self, index: u64) {
        if self.changes.last().is_some_and(|(i, _)| *i >= index) {
            while self.changes.last().is_some_and(|(i, _)| *i >= index) {
                self.changes.pop_back();
            }
            let m = self.changes.last().map_or_else(|| self.base.clone(), |(_, m)| m.clone());
            self.set_membership(m);
        }
    }

    fn set_membership(&mut self, m: Membership) {
        self.membership = m;
        if self.role == Role::Leader {
            self.release_confirmed();
            let last = self.log.last_index();
            let members: Vec<NodeId> = self.membership.members().collect();
            for id in &members {
                if !self.progress.contains_key(id) {
                    let mut pr = Progress::new(last + 1, self.cfg.max_inflight_msgs, self.cfg.max_inflight_bytes);
                    /* Counted as heard from: a voter added in one step, its
                     * first answer not yet in, would otherwise cost the
                     * leader that added it its term at the next look of
                     * CheckQuorum's */
                    pr.recent_active = true;
                    self.progress.insert(*id, pr);
                }
            }
            self.progress.retain(|id, _| members.contains(id));
        }
    }

    /// The changes the log no longer has before its first entry, folded
    /// into its base.
    fn fold_changes(&mut self) {
        let first = self.log.first_index();
        while self.changes.first().is_some_and(|(i, _)| *i < first) {
            if let Some((_, m)) = self.changes.pop_front() {
                self.base = m;
            }
        }
    }

    /* ---- ready ---- */

    /// Whether there is anything for the caller to do.
    pub fn has_ready(&self) -> bool {
        if self.fault().is_some() {
            return false;
        }
        self.soft_state() != self.prev_soft
            || self.hard_state() != self.prev_hard
            || !self.msgs.is_empty()
            || !self.read_states.is_empty()
            || !self.reads_failed.is_empty()
            || self.log.unstable_snapshot().is_some()
            || !self.log.unstable_entries().is_empty()
            || self.log.has_next_committed()
    }

    /// What there is to do. Call `advance` once it is done, before the next
    /// `ready` and before stepping the node again.
    pub fn ready(&mut self) -> Ready {
        if self.fault().is_some() {
            return Ready::default();
        }
        let soft = self.soft_state();
        let hard = self.hard_state();
        let rd = Ready {
            soft_state: if soft != self.prev_soft { Some(soft) } else { None },
            hard_state: if hard != self.prev_hard { Some(hard) } else { None },
            snapshot: self.log.unstable_snapshot().cloned(),
            entries: self.log.unstable_entries().to_vec(),
            messages: mem::take(&mut self.msgs),
            committed: self.log.next_committed(self.cfg.max_apply_bytes, wire::MAX_ENTRIES),
            read_states: mem::take(&mut self.read_states),
            reads_failed: mem::take(&mut self.reads_failed),
        };
        if self.fault().is_some() {
            /* A read for it failed: none of it is handed out. */
            return Ready::default();
        }
        self.prev_soft = soft;
        self.handed = Some(Handed {
            hard,
            entry: rd.entries.last().map(|e| (e.index, e.term)),
            snapshot: rd.snapshot.as_ref().map(|s| s.meta.index),
            applied: rd.committed.last().map(|e| e.index),
        });
        rd
    }

    /// The last `Ready` done: written, sent, applied.
    pub fn advance(&mut self) {
        let Some(h) = self.handed.take() else { return };
        if self.fault().is_some() {
            return;
        }
        self.prev_hard = h.hard;
        if let Some(index) = h.snapshot {
            self.log.stable_snap_to(index);
            self.log.applied_to(index);
        }
        if let Some((index, term)) = h.entry {
            self.log.stable_to(index, term);
        }
        if let Some(index) = h.applied {
            self.log.applied_to(index);
        }
        self.fold_changes();
        if self.role == Role::Leader {
            /* What is on the leader's own disk counts toward a majority, and
             * nothing before. */
            let stable = self.log.stable_last_index();
            let me = self.id;
            if let Some(pr) = self.progress.get_mut(&me) {
                pr.maybe_update(stable);
            }
            if self.maybe_commit() {
                self.on_committed();
                self.broadcast_append();
            }
        }
    }
}
