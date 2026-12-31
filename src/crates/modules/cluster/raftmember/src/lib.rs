#![no_std]

//! A member of a raft group over ipc: raft's replicated state machine
//! (`raft::rsm::Rsm`) over a log in a folder of the root, run by a task of
//! its own, which alone touches it -- for a module that keeps a state every
//! host of its group holds alike. cluster.ko's registry is one (plans/
//! cluster.md), nbs-mds.ko's metadata the next (plans/nbs.md). What is the
//! same in every such group is here; what is a group's own is its [`App`]'s.
//!
//! - **Its start**: what the log holds committed is applied -- every batch
//!   of it ([`catch_up`]) -- before the member is shown or takes a message.
//! - **Its clock**: a tick every `TICK_MS`; an election after ten to twenty
//!   of them, a heartbeat at each. Ticks missed while the task was held up
//!   are dropped, and the stall said, not given all at once.
//! - **Its messages** go over ipc to `<App::NAME>@<host>` -- a `Cluster`
//!   name, which ipcnet delivers from pinned hosts alone -- appends and a
//!   snapshot's pieces by the bulk connection whatever their size, so that
//!   they keep their order, the rest by it when large; behind the group's
//!   id where the app has one. One that comes in is taken only from the
//!   host the app has for the node it says it is from: a host of the group
//!   cannot speak for another's node. One refused for that is said.
//! - **What it counts**: raft's counters of what a correct group never
//!   sees, or of why a member stays behind, said when they move.
//! - **What it is asked**: the shell's commands come in a queue
//!   (`Shared::requests`), and each is applied once, whoever leads
//!   (`raft::asks`): under a session of its own, registered for it, its
//!   command sent under that session's one number -- done by the leader,
//!   handed to it from any other member (`TAG_SESSION`) -- and sent again,
//!   the same, to whichever member leads by then, until this member's own
//!   log says what became of it, or the leader that applied it does
//!   (`TAG_TOLD`: at once, to a member behind in the log, or one the
//!   command removes, which never applies it). A command whose first try is
//!   in a log as
//!   its leader steps down is answered from the session, not applied twice;
//!   one not heard of in `ASK_TOTAL_MS` is told it may yet be applied, not
//!   that it failed. The group's own commands (`Pending::App`) are
//!   submitted under the leader's session, handed to it by `TAG_PROPOSE`,
//!   and are to be made so that asking twice is harmless: one lost with a
//!   leader is asked again by whoever waits for it.
//! - **What the leader keeps in step**: raft's membership with the voters
//!   and learners the app's state names, a change at a time -- a node added
//!   as a learner, made a voter once it holds the log, a removed one taken
//!   out, the leader's own removal waiting for the lead handed to a voter
//!   that stays ([`Core::hand_lead_on`]), the other changes going on while
//!   there is none to hand it to.
//! - **Its stop**: the view says why, and whoever waits is told -- the
//!   shell's requests not yet taken, its asks, the commands submitted.
//!
//! What every group's module does with its member -- starts it over its
//! log, with the `begun` mark that keeps a member whose log is gone from
//! starting as the one it was; stops it; probes the others' and recovers
//! the last one standing -- is `host`'s; and a group whose hosts are
//! offered it, NBS's and vnet's, has its offers, its listener and its
//! members' commands in `offered` (plans/vnet.md, V1a).

extern crate alloc;

mod files;
mod host;
pub mod offered;
/// ipcnet's control mailbox: ipcctl's, by the name the groups' modules know it.
pub use ipcctl as ipcnet;

pub use files::{create_dirs, KFiles};
pub use host::{
    clear_log, create_member_file, member_rsm, open_log, probe, read_member_file, recover, remove_member_file, Recovered,
    Recovery, Runner, Starting, BEGUN_FILE, LOG_DIR, MEMBER_FILE,
};

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kcore::ipc::{Addr, Limits, Mailbox, Message, Scope, TAG_BULK};
use kcore::klog;
use kcore::sync::Mutex;
use kcore::time::{boot_time_ns, Duration};
use kcore::trace::{self, MemberRole, RaftCommit, RaftKind, RaftOf, RaftRecv, RaftRole, RaftSend};
use raft::asks::{self, Asks, Done, Outcome as AskOutcome, Send, Tell, Timing, Told};
use raft::keep::Next;
use raft::log::DiskLog;
use raft::rsm::{RsmStats, StateMachine};
use raft::{Body, ChangeKind, ConfChange, ConfState, Event, NodeId, Role, Rsm, Stats};

pub const TICK_MS: u64 = 100;
const NS_PER_MS: u64 = 1_000_000;
/// How long a receive waits at most: how soon the shell's request is
/// taken, or the module's unload seen.
const POLL_MS: u64 = 20;
/// Messages taken in at a time before the member does its work.
const BATCH: usize = 64;
/// `process` rounds at a time: until it has nothing to do.
const ROUNDS: usize = 16;
/// A raft message: its bytes as raft::wire has them.
pub const TAG_RAFT: u32 = 0x100;
/// A command handed to the leader: a request's number, then the command.
pub const TAG_PROPOSE: u32 = 0x101;
/// The leader's answer to one: the request's number, a byte -- 1 applied, 0
/// not -- the entry it was applied at (0 for none), then the answer's bytes,
/// or what went wrong in words.
pub const TAG_ANSWER: u32 = 0x102;
/// A shell's ask, handed to the leader by another member: a kind --
/// `SESSION_REGISTER`, `SESSION_COMMAND`, `SESSION_UNREGISTER` -- then the
/// request's number or the session's, then the command (`raft::asks`).
pub const TAG_SESSION: u32 = 0x103;
/// What the leader tells a member of its ask: a kind, a number, the rest
/// -- `TOLD_REFUSED` (`App::before_submit`): the session, why in words;
/// `TOLD_REGISTERED`: the request, the session; `TOLD_APPLIED`: the
/// session, the entry, the answer; `TOLD_LOST`: the session.
pub const TAG_TOLD: u32 = 0x104;
/// The first tag a group's own messages may have: below it the engine's.
pub const TAG_APP: u32 = 0x105;
/// What a `TAG_SESSION` asks of the leader.
const SESSION_REGISTER: u8 = 1;
const SESSION_COMMAND: u8 = 2;
const SESSION_UNREGISTER: u8 = 3;
/// A `TAG_SESSION`'s head: its kind, and a request's or a session's number.
const SESSION_HEAD: usize = 1 + 8;
/// What a `TAG_TOLD` says, and its head: the kind and a number.
const TOLD_REFUSED: u8 = 1;
const TOLD_REGISTERED: u8 = 2;
const TOLD_APPLIED: u8 = 3;
const TOLD_LOST: u8 = 4;
const TOLD_HEAD: usize = 1 + 8;
/// A raft message past this goes by the bulk connection: a snapshot's piece,
/// appends that carry much.
const BULK_BYTES: usize = 4096;
/// A learner made a voter once it holds the log to within this many
/// entries of the leader's commit.
const CAUGHT_UP: u64 = 8;
/// A membership change not applied after this long is asked again.
const CHANGE_RETRY_MS: u64 = 5000;
/// How long a request handed to the leader waits for its answer.
pub const ANSWER_MS: u64 = 10_000;
/// A shell's ask (`raft::asks`): how long it is asked for, all its tries
/// together; how long a try not heard of waits before the next, a leader's
/// change sending it again at once; how soon one the leader refused is
/// sent again.
const ASK_TOTAL_MS: u64 = 30_000;
const ASK_RESEND_MS: u64 = 5000;
const ASK_RETRY_MS: u64 = 250;
/// How often the shell looks for its answer; and how long past the ask's
/// own time it waits for the member's task to say it -- the app's own
/// answer (`App::take`) the same.
const ANSWER_POLL_MS: u64 = 20;
const ASK_GRACE_MS: u64 = 5000;
/// How long a change the leader answered is waited for in this member's
/// view: applied here too, what the shell reads next holds it.
const VIEW_WAIT_MS: u64 = 5000;
/// Between two reads asked of a member with no leader known (`read`).
const READ_RETRY_MS: u64 = 100;
/// How often a message of another group is said in the log at most.
const OTHER_GROUP_SAY_MS: u64 = 10_000;
/// How often a raft message refused for the host it came from, and a stall
/// of the member's task, are said at most.
const REFUSED_SAY_MS: u64 = 10_000;
const STALL_SAY_MS: u64 = 10_000;
/// How often raft's counters are looked at, and what moved said.
const STATS_MS: u64 = 60_000;
/// A hand-over of the lead that raft gave up is not asked again for this
/// long: raft refuses every proposal while one is armed.
const HAND_RETRY_MS: u64 = 2000;
/// The least `snapshot_limit` gives, whatever the RAM.
const MIN_SNAPSHOT_LIMIT: u64 = 4 << 20;
/// `process` calls in a row that apply nothing before a start's catch-up
/// gives up.
const CATCH_UP_IDLE: u32 = 4;
/// A group's id, before every message of the engine's where the app has one.
pub const GROUP_BYTES: usize = 16;
/// An answer's head: the request's number, applied or not, the entry.
const ANSWER_HEAD: usize = 8 + 1 + 8;

/// A value under a lock of the kernel's, taken for a call.
pub struct Locked<T>(Mutex<T>);

impl<T> Locked<T> {
    pub fn new(value: T) -> Option<Locked<T>> {
        Some(Locked(Mutex::new(value)?))
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.lock())
    }
}

pub type Log = DiskLog<KFiles>;

/// What a group's module gives the engine: its state, its commands and
/// answers, how its hosts are its nodes, and what it does besides.
pub trait App: Sized {
    /// raft's state machine: what the group keeps.
    type State: StateMachine + Clone;
    type Command: Clone;
    type Answer;
    /// Who waits for a command of the group's own asking -- a host joining.
    type Waiter;

    /// The member's mailbox, the same `Cluster` name on every host.
    const NAME: &'static str;
    /// A runtime mailbox for modules running multiple independent groups.
    fn address(&self) -> &str {
        Self::NAME
    }
    /// What the member's lines in the log begin with.
    const LOG: &'static str;
    /// What may wait in the mailbox.
    const LIMITS: Limits = Limits { messages: 1024, bytes: 8 << 20 };
    /// Which raft its records say it is (`trace on raft`).
    const TRACED_AS: RaftOf;

    fn encode_command(cmd: &Self::Command) -> Vec<u8>;
    fn decode_command(bytes: &[u8]) -> Option<Self::Command>;
    fn encode_answer(answer: &Self::Answer) -> Vec<u8>;
    fn decode_answer(bytes: &[u8]) -> Option<Self::Answer>;

    /// The group's id, carried before every message of the engine's and
    /// held to on each that comes in: a message of another group is
    /// dropped and said. None for a group whose connections say it already.
    fn group(&self, _core: &Core<Self>) -> Option<[u8; GROUP_BYTES]> {
        None
    }

    /// The node host `name` is, and the host node `node` is: by the state,
    /// or by what the app knew of the group before its state had it.
    fn node_of(&self, core: &Core<Self>, name: &str) -> Option<u64>;
    fn host_of(&self, core: &Core<Self>, node: u64) -> Option<String>;

    /// The voters and the learners the state names: what the leader keeps
    /// raft's membership to.
    fn wanted(&self, core: &Core<Self>) -> (Vec<u64>, Vec<u64>);

    /// A message of a tag the engine does not take: the group's own.
    fn on_message(&mut self, _core: &mut Core<Self>, _m: &Message) {}

    /// A command about to be submitted, as the leader: `Err` refuses it,
    /// saying why -- the leader's own removal, say, waiting for the lead
    /// handed on first. A shell's ask refused is sent again in a moment,
    /// until it is taken or its time is up: never final, as an earlier try
    /// of it may be in a log already.
    fn before_submit(&mut self, _core: &mut Core<Self>, _cmd: &Self::Command) -> Result<(), String> {
        Ok(())
    }

    /// The outcome of a command a waiter of the group's own waits for, and
    /// the entry it was applied at -- 0 where it was not: what a waiter that
    /// reads the state after it waits for this member to have applied.
    fn finish(&mut self, _core: &mut Core<Self>, _w: Self::Waiter, _outcome: Outcome<Self>, _index: u64) {}

    /// A command the shell asks for, offered before the engine asks it: the
    /// app's to take -- answering its slot in its own time, as NBS's
    /// snapshot of an attached volume does once its writer has paused -- or,
    /// handed back, asked as any. Every one handed back, by default.
    fn take(&mut self, _core: &mut Core<Self>, r: Request<Self>) -> Option<Request<Self>> {
        Some(r)
    }

    /// What the group does at every turn, after raft's work.
    fn turn(&mut self, _core: &mut Core<Self>) {}

    /// Why the member must stop, where it must: a state that can no longer
    /// be trusted -- NBS's digest not the leader's. Asked after every turn;
    /// once it answers, the member stops, as for a log that failed, and the
    /// view and the log say why in the app's words.
    fn halt(&self, _core: &Core<Self>) -> Option<String> {
        None
    }

    /// A read the app asked (`Core::read`), as request `request`: `served`
    /// once the leader confirmed it and this member has applied as far --
    /// its state as new as everything committed before it was asked -- or
    /// not: the leadership changed, the leader had no room for it, or no
    /// confirmation came in time.
    fn on_read(&mut self, _core: &mut Core<Self>, _request: u64, _served: bool) {}
}

/// What a request is answered: the command's answer, or what went wrong.
pub type Outcome<A> = Result<<A as App>::Answer, String>;
/// Where the shell's request is answered: the outcome, and the entry the
/// command was applied at -- 0 where it was not.
pub type Slot<A> = Arc<Locked<Option<(Outcome<A>, u64)>>>;

/// Where a read the shell asked for is answered (`read`): the entry the
/// member had applied as the leader confirmed it, or why not.
pub type ReadSlot = Arc<Locked<Option<Result<u64, String>>>>;

/// A command the shell asks for.
pub struct Request<A: App> {
    pub cmd: A::Command,
    pub done: Slot<A>,
}

/// What the shell may see of the member: copied at every turn.
pub struct View<A: App> {
    pub state: A::State,
    pub node: u64,
    pub role: Role,
    pub leader: NodeId,
    pub term: u64,
    pub applied: u64,
    pub membership: ConfState,
    pub snapshots_given_up: u64,
    /// Why it stopped, once it has.
    pub stopped: Option<String>,
    /// Messages refused: not from the host their node is, of another group,
    /// or no message.
    pub refused: u64,
}

impl<A: App> Clone for View<A> {
    fn clone(&self) -> View<A> {
        View {
            state: self.state.clone(),
            node: self.node,
            role: self.role,
            leader: self.leader,
            term: self.term,
            applied: self.applied,
            membership: self.membership.clone(),
            snapshots_given_up: self.snapshots_given_up,
            stopped: self.stopped.clone(),
            refused: self.refused,
        }
    }
}

/// Between the shell and the member's task.
pub struct Shared<A: App> {
    pub stop: AtomicBool,
    pub requests: Locked<VecDeque<Request<A>>>,
    /// Reads the shell asked for, not yet taken (`read`).
    pub reads: Locked<VecDeque<ReadSlot>>,
    pub view: Locked<Option<View<A>>>,
}

impl<A: App> Shared<A> {
    pub fn new() -> Option<Shared<A>> {
        Some(Shared { stop: AtomicBool::new(false), requests: Locked::new(VecDeque::new())?,
                      reads: Locked::new(VecDeque::new())?, view: Locked::new(None)? })
    }

    pub fn view(&self) -> Option<View<A>> {
        self.view.with(|v| v.clone())
    }

    /// The entry the member's view has applied, read without a copy of the
    /// state -- None while there is no member, or it stopped.
    pub fn applied(&self) -> Option<u64> {
        self.view.with(|v| v.as_ref().filter(|v| v.stopped.is_none()).map(|v| v.applied))
    }
}

/// The engine's half of the member: raft, the mailbox, the requests in
/// flight. The app's hooks are handed it.
pub struct Core<A: App> {
    address: String,
    rsm: Rsm<Log, A::State>,
    mb: Mailbox,
    node: u64,
    session: Option<u64>,
    registering: Option<u64>,
    seq: u64,
    pending: BTreeMap<u64, Pending<A>>,
    /// Requests handed to the leader, by their number: who waits, until
    /// when, and the leader's node, which alone may answer.
    forwarded: BTreeMap<u64, (Pending<A>, u64, u64)>,
    next_request: u64,
    /// The voter this leader, removed, hands the lead to.
    handing_to: Option<u64>,
    /// The voter whose hand-over raft last gave up -- tried after the
    /// others -- and when the next may be armed.
    hand_failed: Option<u64>,
    hand_retry: u64,
    /// The membership change proposed and not yet in force, and when.
    change: Option<(ConfChange, u64)>,
    refused: u64,
    /// When a message of another group was last said in the log; a raft
    /// message refused for its host; a stall of the task.
    other_group_said: u64,
    refused_said: u64,
    stall_said: u64,
    /// Ticks dropped since a stall was last said.
    ticks_dropped: u64,
    /// When raft's counters are next looked at, and what they were then.
    stats_due: u64,
    said_stats: Stats,
    said_rsm: RsmStats,
    said_refused: u64,
    /// The shell's asks in flight, each under a session of its own.
    asks: Asks<Slot<A>>,
    /// The shell's reads asked of raft, by their request's number.
    reading: BTreeMap<u64, ReadSlot>,
    /// As the leader, the members owed word of what it did for their asks.
    tell: Tell<Addr>,
    /// What `raft_role` and `raft_commit` last went by: the role, the term
    /// and the leader; what was committed and applied.
    traced_role: (Role, u64, NodeId),
    traced_commit: (u64, u64),
}

/// Who waits for a command submitted here.
pub enum Pending<A: App> {
    /// Another member, which handed the command to this one.
    Remote { to: Addr, request: u64 },
    /// One of the group's own: a host joining.
    App(A::Waiter),
}

/// What came of handing the lead on (`Core::hand_lead_on`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handing {
    /// On its way to `node` -- `first` the turn it was armed, for the
    /// caller to say so once.
    To { node: u64, first: bool },
    /// Raft gave the last one up: another is armed in a moment.
    Waiting,
    /// No voter that stays is heard from.
    NoOne,
}

/// The member: the app's half and the engine's.
pub struct Member<A: App> {
    pub app: A,
    pub core: Core<A>,
}

impl<A: App> Member<A> {
    /// The member over `rsm`, node `node`, its mailbox named.
    pub fn new(app: A, rsm: Rsm<Log, A::State>, node: u64) -> Result<Member<A>, String> {
        let core = Core::new(rsm, node, app.address())?;
        Ok(Member { app, core })
    }

    pub fn view(&self, stopped: Option<String>) -> View<A> {
        self.core.view(stopped)
    }
}

impl<A: App> Core<A> {
    fn new(rsm: Rsm<Log, A::State>, node: u64, address: &str) -> Result<Core<A>, String> {
        /* Request numbers from a random start, never 0: the log may hold this
           member's own session registrations of an earlier start, applied
           again as it starts, and one of the same number would be taken for
           this start's -- a session long used, whose next command is stale */
        let first = kcore::random::random_u64().ok_or_else(|| String::from("no randomness for the member's start"))?;
        /* The asks' own, from a start of their own: their sessions are this
           member's too, and one of a number the member's own session was
           asked under would be taken for it */
        let asks_first = kcore::random::random_u64().ok_or_else(|| String::from("no randomness for the member's start"))?;
        let mb = Mailbox::new(A::LIMITS).map_err(|e| alloc::format!("no mailbox: {}", e.name()))?;
        mb.register(address, Scope::Cluster).map_err(|e| alloc::format!("{} not named: {}", address, e.name()))?;
        let traced_role = (rsm.role(), rsm.node().term(), rsm.leader());
        let traced_commit = (rsm.node().committed(), rsm.applied());
        Ok(Core {
            address: String::from(address),
            traced_role,
            traced_commit,
            rsm,
            mb,
            node,
            session: None,
            registering: None,
            seq: 0,
            pending: BTreeMap::new(),
            forwarded: BTreeMap::new(),
            next_request: first | 1,
            handing_to: None,
            hand_failed: None,
            hand_retry: 0,
            change: None,
            refused: 0,
            other_group_said: 0,
            refused_said: 0,
            stall_said: 0,
            ticks_dropped: 0,
            stats_due: boot_time_ns() + STATS_MS * NS_PER_MS,
            said_stats: Stats::default(),
            said_rsm: RsmStats::default(),
            said_refused: 0,
            asks: Asks::new(node, asks_first | 1, Timing {
                total: ASK_TOTAL_MS * NS_PER_MS,
                resend: ASK_RESEND_MS * NS_PER_MS,
                retry: ASK_RETRY_MS * NS_PER_MS,
            }),
            tell: Tell::new(),
            reading: BTreeMap::new(),
        })
    }

    /* ---- what the app may look at, and do ---- */

    pub fn rsm(&self) -> &Rsm<Log, A::State> {
        &self.rsm
    }

    pub fn state(&self) -> &A::State {
        self.rsm.state()
    }

    /// This member's node.
    pub fn node(&self) -> u64 {
        self.node
    }

    pub fn role(&self) -> Role {
        self.rsm.role()
    }

    pub fn leader(&self) -> NodeId {
        self.rsm.leader()
    }

    pub fn membership(&self) -> ConfState {
        self.rsm.node().membership()
    }

    pub fn mailbox(&self) -> &Mailbox {
        &self.mb
    }

    /// A linearizable read, as request `request`: the app's `on_read` once
    /// it is served or failed. `Err` where it cannot be asked now -- no
    /// leader, as many reads waiting as are kept.
    pub fn read(&mut self, request: u64) -> Result<(), String> {
        self.rsm.read(request, Vec::new()).map_err(|e| alloc::format!("{:?}", e))
    }

    /// A message the app took for no one's.
    pub fn note_refused(&mut self) {
        self.refused += 1;
    }

    /// The lead handed on to a voter of `staying` -- asked again at every
    /// turn by whoever wants it, raft taking the same hand-over once: the
    /// first of raft's `successors` -- of those heard from within an
    /// election's time, the one that holds the most of the log -- and where
    /// raft refuses one, the next. A hand-over raft
    /// gave up -- its voter did not take the lead in an election's time --
    /// is not armed again for `HAND_RETRY_MS`, as raft refuses every
    /// proposal while one is, and its voter is tried after the others.
    /// (The first voter by number was taken, heard from or not: a dead
    /// one's hand-over armed again at every turn, the group took almost no
    /// command while it was.)
    pub fn hand_lead_on(&mut self, staying: &[u64]) -> Handing {
        let now = boot_time_ns();
        let node = self.rsm.node();
        let on_way = node.transferring();
        if let Some(to) = self.handing_to {
            if on_way == to {
                return Handing::To { node: to, first: false };
            }
            /* Given up by raft: still leading, and nothing on its way */
            self.handing_to = None;
            self.hand_failed = Some(to);
            self.hand_retry = now + HAND_RETRY_MS * NS_PER_MS;
        }
        if now < self.hand_retry {
            return Handing::Waiting;
        }
        /* raft's order -- the most of the log first -- but the one given up
           last tried after the others */
        let mut voters = node.successors(staying);
        if let Some(at) = voters.iter().position(|&v| Some(v) == self.hand_failed) {
            let failed = voters.remove(at);
            voters.push(failed);
        }
        for to in voters {
            if self.rsm.transfer_leader(to).is_ok() {
                self.handing_to = Some(to);
                /* Said once a voter: not again as the same one is retried */
                return Handing::To { node: to, first: self.hand_failed != Some(to) };
            }
        }
        Handing::NoOne
    }

    pub fn view(&self, stopped: Option<String>) -> View<A> {
        let node = self.rsm.node();
        View {
            state: self.rsm.state().clone(),
            node: self.node,
            role: self.rsm.role(),
            leader: self.rsm.leader(),
            term: node.term(),
            applied: self.rsm.applied(),
            membership: node.membership(),
            snapshots_given_up: self.rsm.stats().snapshots_given_up,
            stopped,
            refused: self.refused,
        }
    }

    /// The node a message from another host comes from, if the app has the
    /// host for one.
    pub fn sender_node(&self, app: &A, m: &Message) -> Option<u64> {
        let name = kcore::ipc::peer_name(m.from)?;
        app.node_of(self, &name)
    }

    /// `cmd`, asked: submitted here as the leader, handed to the leader
    /// otherwise -- `w` told its outcome.
    pub fn ask(&mut self, app: &mut A, cmd: A::Command, w: Pending<A>) {
        if self.rsm.role() == Role::Leader {
            self.submit(app, cmd, w);
        } else {
            self.hand_to_leader(app, cmd, w);
        }
    }

    /* ---- what goes out ---- */

    /// `data` behind the group's id, where the app has one.
    fn framed(&self, app: &A, data: &[u8]) -> Vec<u8> {
        match app.group(self) {
            Some(g) => {
                let mut b = Vec::with_capacity(GROUP_BYTES + data.len());
                b.extend_from_slice(&g);
                b.extend_from_slice(data);
                b
            }
            None => Vec::from(data),
        }
    }

    /// A message of the engine's that came in, its group's id taken off and
    /// held to -- None, and said, where it is another's.
    fn unframed<'m>(&mut self, app: &A, m: &'m Message) -> Option<&'m [u8]> {
        let Some(g) = app.group(self) else { return Some(&m.data) };
        if m.data.len() >= GROUP_BYTES && m.data[..GROUP_BYTES] == g {
            return Some(&m.data[GROUP_BYTES..]);
        }
        self.refused += 1;
        let now = boot_time_ns();
        if now >= self.other_group_said {
            self.other_group_said = now + OTHER_GROUP_SAY_MS * NS_PER_MS;
            let from = kcore::ipc::peer_name(m.from).unwrap_or_else(|| String::from("this host"));
            klog!(0, "{}: a message from {} of another group, dropped -- not this group's member there", A::LOG,
                  from);
        }
        None
    }

    fn answer_remote(&self, app: &A, to: Addr, request: u64, outcome: Outcome<A>, index: u64) {
        let mut data = Vec::new();
        data.extend_from_slice(&request.to_le_bytes());
        match outcome {
            Ok(a) => {
                data.push(1);
                data.extend_from_slice(&index.to_le_bytes());
                data.extend_from_slice(&A::encode_answer(&a));
            }
            Err(why) => {
                data.push(0);
                data.extend_from_slice(&0u64.to_le_bytes());
                data.extend_from_slice(why.as_bytes());
            }
        }
        let _ = self.mb.send(to, TAG_ANSWER, 0, &self.framed(app, &data));
    }

    /// `w` told `outcome`: the command applied at entry `index`, 0 where it
    /// was not.
    fn finish(&mut self, app: &mut A, w: Pending<A>, outcome: Outcome<A>, index: u64) {
        match w {
            Pending::Remote { to, request } => self.answer_remote(app, to, request, outcome, index),
            Pending::App(w) => app.finish(self, w, outcome, index),
        }
    }

    /// `cmd` handed to the leader's member, `w` told its answer.
    fn hand_to_leader(&mut self, app: &mut A, cmd: A::Command, w: Pending<A>) {
        let leader = self.rsm.leader();
        let Some(host) = app.host_of(self, leader) else {
            self.finish(app, w, Err(String::from("no leader known yet -- ask again in a moment")), 0);
            return;
        };
        let request = self.take_request();
        let mut data = Vec::new();
        data.extend_from_slice(&request.to_le_bytes());
        data.extend_from_slice(&A::encode_command(&cmd));
        let to = alloc::format!("{}@{}", self.address, host);
        let framed = self.framed(app, &data);
        if let Err(e) = self.mb.send_to(&to, TAG_PROPOSE, 0, &framed) {
            self.finish(app, w, Err(alloc::format!("the leader, {}, out of reach: {}", host, e.name())), 0);
            return;
        }
        self.forwarded.insert(request, (w, boot_time_ns() + ANSWER_MS * NS_PER_MS, leader));
    }

    /// `cmd` submitted under the member's session, as the leader.
    fn submit(&mut self, app: &mut A, cmd: A::Command, w: Pending<A>) {
        if self.rsm.role() != Role::Leader {
            self.finish(app, w, Err(String::from("not the leader any more -- ask again")), 0);
            return;
        }
        if let Err(why) = app.before_submit(self, &cmd) {
            self.finish(app, w, Err(why), 0);
            return;
        }
        let Some(client) = self.session else {
            self.finish(app, w, Err(String::from("the leader is not ready yet -- ask again in a moment")), 0);
            return;
        };
        self.seq += 1;
        match self.rsm.submit(client, self.seq, &A::encode_command(&cmd)) {
            Ok(_) => {
                self.pending.insert(self.seq, w);
            }
            Err(e) => self.finish(app, w, Err(alloc::format!("not taken: {:?}", e)), 0),
        }
    }

    fn send_raft(&self, app: &A, m: raft::Message) {
        let Some(host) = app.host_of(self, m.to) else { return };
        /* Appends and a snapshot's pieces by the bulk connection whatever
           their size: ipc keeps a connection's order alone, and a small
           append that overtook a large one on the other was refused, its
           follower probed and the window sent again */
        let ordered = matches!(m.body, Body::Append { .. } | Body::Snapshot { .. });
        let mut bytes = Vec::new();
        if raft::wire::encode(&m, &mut bytes).is_err() {
            return;
        }
        let bytes = self.framed(app, &bytes);
        let tag = if ordered || bytes.len() > BULK_BYTES { TAG_RAFT | TAG_BULK } else { TAG_RAFT };
        let _ = self.mb.send_to(&alloc::format!("{}@{}", self.address, host), tag, 0, &bytes);
        if trace::on::<RaftSend>() {
            let (kind, index, count, ok) = traced(&m.body);
            trace::emit(&RaftSend {
                peer: m.to,
                term: m.term,
                index,
                count,
                pid: trace::pid(),
                of: A::TRACED_AS as u8,
                kind: kind as u8,
                ok,
                _pad: [0; 5],
            });
        }
    }

    /* ---- what comes in ---- */

    fn on_message(&mut self, app: &mut A, m: Message) {
        match m.tag & !TAG_BULK {
            TAG_RAFT => self.on_raft(app, &m),
            TAG_PROPOSE => self.on_propose(app, &m),
            TAG_ANSWER => self.on_answer(app, &m),
            TAG_SESSION => self.on_session(app, &m),
            TAG_TOLD => self.on_told(app, &m),
            _ => app.on_message(self, &m),
        }
    }

    fn on_raft(&mut self, app: &mut A, m: &Message) {
        let Some(data) = self.unframed(app, m) else { return };
        let Ok(rm) = raft::wire::decode(data) else {
            self.refused += 1;
            return;
        };
        /* To this node, from the host whose node it says it is from */
        if rm.to != self.node {
            self.refused += 1;
            return;
        }
        let sender = self.sender_node(app, m);
        if sender != Some(rm.from) {
            self.refused += 1;
            self.say_refused(m, rm.from, sender);
            return;
        }
        if trace::on::<RaftRecv>() {
            let (kind, index, count, ok) = traced(&rm.body);
            trace::emit(&RaftRecv {
                peer: rm.from,
                term: rm.term,
                index,
                count,
                pid: trace::pid(),
                of: A::TRACED_AS as u8,
                kind: kind as u8,
                ok,
                _pad: [0; 5],
            });
        }
        let _ = self.rsm.step(rm);
    }

    /// `raft_role` and `raft_commit` (`trace on raft`), where what each says
    /// has moved on since it last did -- or since the member was made.
    fn trace_state(&mut self) {
        let node = self.rsm.node();
        let role = (node.role(), node.term(), node.leader());
        let commit = (node.committed(), self.rsm.applied());
        if role != self.traced_role {
            self.traced_role = role;
            if trace::on::<RaftRole>() {
                trace::emit(&RaftRole {
                    term: role.1,
                    leader: role.2,
                    pid: trace::pid(),
                    of: A::TRACED_AS as u8,
                    role: role_of(role.0) as u8,
                    _pad: [0; 2],
                });
            }
        }
        if commit != self.traced_commit {
            self.traced_commit = commit;
            if trace::on::<RaftCommit>() {
                trace::emit(&RaftCommit {
                    committed: commit.0,
                    applied: commit.1,
                    pid: trace::pid(),
                    of: A::TRACED_AS as u8,
                    _pad: [0; 3],
                });
            }
        }
    }

    /// A raft message refused for the host it came from, said -- once in
    /// `REFUSED_SAY_MS` at most: a member whose state has the host as
    /// another node, or not at all and the app knew nothing of it before,
    /// refuses all that host sends, and would stay behind with nothing but
    /// a counter to say so.
    fn say_refused(&mut self, m: &Message, node: u64, known: Option<u64>) {
        let now = boot_time_ns();
        if now < self.refused_said {
            return;
        }
        self.refused_said = now + REFUSED_SAY_MS * NS_PER_MS;
        let host = kcore::ipc::peer_name(m.from).unwrap_or_else(|| String::from("this host"));
        match known {
            Some(n) => klog!(0, "{}: raft messages from {} as node {} refused: this member has that host as node {}",
                             A::LOG, host, node, n),
            None => klog!(0, "{}: raft messages from {} as node {} refused: a host this member does not know -- its \
                              state older than that host's joining, it catches up from a leader it knows", A::LOG,
                          host, node),
        }
    }

    /// A command another member hands this one, as the leader.
    fn on_propose(&mut self, app: &mut A, m: &Message) {
        let Some(data) = self.unframed(app, m) else { return };
        if data.len() < 8 || self.sender_node(app, m).is_none() {
            self.refused += 1;
            return;
        }
        let request = u64::from_le_bytes(data[..8].try_into().unwrap_or([0; 8]));
        let Some(cmd) = A::decode_command(&data[8..]) else {
            self.answer_remote(app, m.from, request, Err(String::from("not a command")), 0);
            return;
        };
        self.submit(app, cmd, Pending::Remote { to: m.from, request });
    }

    /// The leader's answer to a request this host handed it.
    fn on_answer(&mut self, app: &mut A, m: &Message) {
        let Some(data) = self.unframed(app, m) else { return };
        let sender = self.sender_node(app, m);
        if data.len() < ANSWER_HEAD || sender.is_none() {
            self.refused += 1;
            return;
        }
        let request = u64::from_le_bytes(data[..8].try_into().unwrap_or([0; 8]));
        /* From the leader it was handed to, and no other host */
        match self.forwarded.get(&request) {
            Some(&(_, _, node)) if sender == Some(node) => {}
            Some(_) => {
                self.refused += 1;
                return;
            }
            None => return,
        }
        let index = u64::from_le_bytes(data[9..ANSWER_HEAD].try_into().unwrap_or([0; 8]));
        let outcome = if data[8] == 1 {
            A::decode_answer(&data[ANSWER_HEAD..]).ok_or_else(|| String::from("an answer that is none"))
        } else {
            Err(String::from_utf8_lossy(&data[ANSWER_HEAD..]).into_owned())
        };
        let Some((w, _, _)) = self.forwarded.remove(&request) else { return };
        self.finish(app, w, outcome, index);
    }

    /// A shell's ask another member hands this one, as the leader: done as
    /// that member's own would be here. Not the leader, nothing is done:
    /// the member sends it again to whichever leads.
    fn on_session(&mut self, app: &mut A, m: &Message) {
        let Some(data) = self.unframed(app, m) else { return };
        let Some(from) = self.sender_node(app, m) else {
            self.refused += 1;
            return;
        };
        if data.len() < SESSION_HEAD {
            self.refused += 1;
            return;
        }
        if self.rsm.role() != Role::Leader {
            return;
        }
        let number = u64::from_le_bytes(data[1..SESSION_HEAD].try_into().unwrap_or([0; 8]));
        match data[0] {
            SESSION_REGISTER => {
                /* Made, the member told at once: it may be far behind */
                if self.rsm.register_for(from, number).is_ok() {
                    self.tell.registering(from, number, m.from);
                }
            }
            SESSION_COMMAND => self.submit_ask(app, number, &data[SESSION_HEAD..], Some(m.from)),
            SESSION_UNREGISTER => {
                let _ = self.rsm.unregister(number);
            }
            _ => self.refused += 1,
        }
    }

    /// What a leader says of an ask: a refusal from the leader alone; what
    /// it did from any member of the group -- the leader that applied it,
    /// which may be one this member no longer follows, or one whose group
    /// no longer has this member (`cluster remove` of this host).
    fn on_told(&mut self, app: &mut A, m: &Message) {
        let Some(data) = self.unframed(app, m) else { return };
        let sender = self.sender_node(app, m);
        if data.len() < TOLD_HEAD || sender.is_none() {
            self.refused += 1;
            return;
        }
        let number = u64::from_le_bytes(data[1..TOLD_HEAD].try_into().unwrap_or([0; 8]));
        let rest = &data[TOLD_HEAD..];
        let second = (rest.len() >= 8).then(|| u64::from_le_bytes(rest[..8].try_into().unwrap_or([0; 8])));
        let mut done = Vec::new();
        match (data[0], second) {
            (TOLD_REFUSED, _) if sender == Some(self.rsm.leader()) => {
                self.asks.refused(number, String::from_utf8_lossy(rest).into_owned(), boot_time_ns());
            }
            (TOLD_REGISTERED, Some(client)) => {
                self.asks.told(Told::Registered { request: number, client }, &mut done);
            }
            (TOLD_APPLIED, Some(index)) => {
                self.asks.told(Told::Applied { client: number, index, answer: Vec::from(&rest[8..]) }, &mut done);
            }
            (TOLD_LOST, _) => self.asks.told(Told::Lost { client: number }, &mut done),
            _ => self.refused += 1,
        }
        Self::tell_asks(done);
    }

    /// The member at `to` told a kind of word of its ask: a number, and
    /// what follows it.
    fn send_told(&self, app: &A, to: Addr, kind: u8, number: u64, second: Option<u64>, rest: &[u8]) {
        let mut data = Vec::with_capacity(TOLD_HEAD + 8 + rest.len());
        data.push(kind);
        data.extend_from_slice(&number.to_le_bytes());
        if let Some(second) = second {
            data.extend_from_slice(&second.to_le_bytes());
        }
        data.extend_from_slice(rest);
        let framed = self.framed(app, &data);
        let tag = if framed.len() > BULK_BYTES { TAG_TOLD | TAG_BULK } else { TAG_TOLD };
        let _ = self.mb.send(to, tag, 0, &framed);
    }

    /// An ask's command of session `client`, as the leader: the app's look
    /// first (`before_submit`), its refusal said to whoever asked -- `to`,
    /// or this member's own asks -- then submitted under the ask's session
    /// and its one number. Not taken by raft, nothing is said: it is sent
    /// again, as one not heard of is.
    fn submit_ask(&mut self, app: &mut A, client: u64, command: &[u8], to: Option<Addr>) {
        let looked = match A::decode_command(command) {
            Some(cmd) => app.before_submit(self, &cmd),
            None => Err(String::from("not a command")),
        };
        match (looked, to) {
            (Ok(()), to) => {
                /* Taken for another member: told it as it is applied here */
                if self.rsm.submit(client, asks::SEQ, command).is_ok() {
                    if let Some(to) = to {
                        self.tell.submitted(client, to);
                    }
                }
            }
            (Err(why), Some(to)) => self.send_told(app, to, TOLD_REFUSED, client, None, why.as_bytes()),
            (Err(why), None) => self.asks.refused(client, why, boot_time_ns()),
        }
    }

    /// The shell's asks: what is due sent -- done here as the leader,
    /// handed to it otherwise -- and those that ended told.
    fn turn_asks(&mut self, app: &mut A) {
        let leading = self.rsm.role() == Role::Leader;
        let to = if leading { None } else { app.host_of(self, self.rsm.leader()) };
        let mut out = Vec::new();
        let mut done = Vec::new();
        self.asks.poll(boot_time_ns(), leading || to.is_some(), &mut out, &mut done);
        for s in out {
            if leading {
                match s {
                    Send::Register { request } => {
                        let _ = self.rsm.register_for(self.node, request);
                    }
                    Send::Command { client, command } => self.submit_ask(app, client, &command, None),
                    Send::Unregister { client } => {
                        let _ = self.rsm.unregister(client);
                    }
                }
            } else if let Some(host) = &to {
                let mut data = Vec::new();
                match s {
                    Send::Register { request } => {
                        data.push(SESSION_REGISTER);
                        data.extend_from_slice(&request.to_le_bytes());
                    }
                    Send::Command { client, command } => {
                        data.push(SESSION_COMMAND);
                        data.extend_from_slice(&client.to_le_bytes());
                        data.extend_from_slice(&command);
                    }
                    Send::Unregister { client } => {
                        data.push(SESSION_UNREGISTER);
                        data.extend_from_slice(&client.to_le_bytes());
                    }
                }
                let framed = self.framed(app, &data);
                let tag = if framed.len() > BULK_BYTES { TAG_SESSION | TAG_BULK } else { TAG_SESSION };
                /* Not sent, it is sent again: as one not heard of is */
                let _ = self.mb.send_to(&alloc::format!("{}@{}", self.address, host), tag, 0, &framed);
            }
        }
        Self::tell_asks(done);
    }

    /// Asks that ended, each told in the shell's words.
    fn tell_asks(done: Vec<Done<Slot<A>>>) {
        for d in done {
            let outcome: (Outcome<A>, u64) = match d.outcome {
                AskOutcome::Applied { index, answer } => {
                    (A::decode_answer(&answer).ok_or_else(|| String::from("an answer that is none")), index)
                }
                AskOutcome::Lost => (Err(String::from("applied, once -- its answer too long to be kept, and not seen \
                                                       here: the state says what it did")), 0),
                AskOutcome::NotAsked => (Err(alloc::format!("not asked: no leader took it in {} s -- nothing was \
                                                             done", ASK_TOTAL_MS / 1000)), 0),
                AskOutcome::Unknown { refused } => {
                    let said = refused.map(|w| alloc::format!(" (the leader refused it: {})", w)).unwrap_or_default();
                    (Err(alloc::format!("no answer in {} s{} -- it may yet be applied, once: look before asking \
                                         again", ASK_TOTAL_MS / 1000, said)), 0)
                }
            };
            d.waiter.with(|s| *s = Some(outcome));
        }
    }

    /* ---- what the member does ---- */

    fn on_event(&mut self, app: &mut A, e: Event) {
        match e {
            Event::Registered { origin, request, client } => {
                if origin == self.node && Some(request) == self.registering {
                    self.registering = None;
                    self.session = Some(client);
                }
            }
            Event::Applied { client, seq, index, answer } if Some(client) == self.session => {
                if let Some(w) = self.pending.remove(&seq) {
                    let outcome = A::decode_answer(&answer).ok_or_else(|| String::from("an answer that is none"));
                    self.finish(app, w, outcome, index);
                }
            }
            Event::Expired { client, .. } if Some(client) == self.session => {
                /* The session gone: every command submitted under it is
                   expired, not only this one -- each told now, and one new
                   session asked. (Only the one the event named was: the
                   others waited for a change of leader) */
                let waiting = core::mem::take(&mut self.pending);
                for (_, w) in waiting {
                    self.finish(app, w, Err(String::from("the member's session went -- ask again")), 0);
                }
                /* A leader is never left without one */
                if self.rsm.role() == Role::Leader {
                    self.register_session();
                } else {
                    self.session = None;
                }
            }
            Event::Lost { client, seq } if Some(client) == self.session => {
                /* Applied, once, the session going on: its answer too long
                   to keep, its application not seen here */
                if let Some(w) = self.pending.remove(&seq) {
                    self.finish(app, w, Err(String::from("applied, once -- its answer lost: the state says what it \
                                                          did")), 0);
                }
            }
            Event::Stale { client, seq } if Some(client) == self.session => {
                /* Not applied: the session past its number, which nothing
                   of this member's submits */
                if let Some(w) = self.pending.remove(&seq) {
                    self.finish(app, w, Err(String::from("not applied: its number was gone by -- ask again")), 0);
                }
            }
            Event::Read { request, .. } => match self.reading.remove(&request) {
                Some(slot) => {
                    let applied = self.rsm.applied();
                    slot.with(|s| *s = Some(Ok(applied)));
                }
                None => app.on_read(self, request, true),
            },
            Event::ReadFailed { request } => match self.reading.remove(&request) {
                Some(slot) => slot.with(|s| *s = Some(Err(String::from("not confirmed: the lead changed, or no \
                                                                         answer came")))),
                None => app.on_read(self, request, false),
            },
            _ => {}
        }
    }

    /// The shell's read asked of raft: answered in `slot` once the leader
    /// confirms it and this member has applied as far, or at once where it
    /// cannot be asked -- no leader known, as many reads waiting as raft
    /// keeps.
    fn ask_read(&mut self, slot: ReadSlot) {
        let request = self.take_request();
        match self.rsm.read(request, Vec::new()) {
            Ok(()) => {
                self.reading.insert(request, slot);
            }
            Err(e) => slot.with(|s| *s = Some(Err(alloc::format!("not asked: {:?}", e)))),
        }
    }

    /// A request's number, this start's own.
    fn take_request(&mut self) -> u64 {
        let request = self.next_request;
        self.next_request = self.next_request.wrapping_add(1).max(1);
        request
    }

    /// A session of its own to submit under, asked at once -- as it comes to
    /// lead, and as one it had goes.
    fn register_session(&mut self) {
        self.session = None;
        let request = self.take_request();
        self.registering = self.rsm.register(request).is_ok().then_some(request);
    }

    /// As the leader, a session to submit under: asked again at every turn
    /// while the last ask was not taken. (It was asked once, as the member
    /// came to lead: refused then, the leader answered every command of the
    /// group's own "not ready" until it stepped down.)
    fn keep_session(&mut self) {
        if self.rsm.role() == Role::Leader && self.session.is_none() && self.registering.is_none() {
            self.register_session();
        }
    }

    fn on_role(&mut self, app: &mut A, role: Role) {
        if role == Role::Leader {
            self.register_session();
        } else {
            /* What waited here is asked again by whoever waits */
            self.tell.clear();
            let waiting = core::mem::take(&mut self.pending);
            for (_, w) in waiting {
                self.finish(app, w, Err(String::from("the leader changed -- ask again")), 0);
            }
            self.session = None;
            self.registering = None;
            self.change = None;
            self.handing_to = None;
            self.hand_failed = None;
            self.hand_retry = 0;
        }
    }

    /// A leader known that is not the one a request was handed to: the
    /// request asked again by whoever waits, of the new one, rather than
    /// waited out.
    fn on_leader(&mut self, app: &mut A, leader: NodeId) {
        if leader == raft::NONE {
            return;
        }
        self.asks.leader_changed();
        let gone: Vec<u64> = self.forwarded.iter().filter(|(_, &(_, _, to))| to != leader).map(|(&r, _)| r).collect();
        for r in gone {
            if let Some((w, _, _)) = self.forwarded.remove(&r) {
                self.finish(app, w, Err(String::from("the leader changed -- ask again")), 0);
            }
        }
    }

    /// Everything raft has to do, done.
    fn process(&mut self, app: &mut A) -> Result<(), String> {
        for _ in 0..ROUNDS {
            let out = self.rsm.process().map_err(|e| alloc::format!("{:?}", e))?;
            let idle = out.messages.is_empty() && out.events.is_empty() && out.soft_state.is_none();
            for m in out.messages {
                self.send_raft(app, m);
            }
            if let Some(ss) = out.soft_state {
                self.on_role(app, ss.role);
                self.on_leader(app, ss.leader);
            }
            for e in out.events {
                let mut done = Vec::new();
                self.asks.on_event(&e, &mut done);
                Self::tell_asks(done);
                if let Some((to, told)) = self.tell.on_event(&e) {
                    match told {
                        Told::Registered { request, client } => {
                            self.send_told(app, to, TOLD_REGISTERED, request, Some(client), &[]);
                        }
                        Told::Applied { client, index, answer } => {
                            self.send_told(app, to, TOLD_APPLIED, client, Some(index), &answer);
                        }
                        Told::Lost { client } => self.send_told(app, to, TOLD_LOST, client, None, &[]),
                    }
                }
                self.on_event(app, e);
            }
            if idle && !self.rsm.node().has_ready() {
                break;
            }
        }
        self.trace_state();
        Ok(())
    }

    /// As the leader, raft's membership a step nearer the voters and
    /// learners the app's state names.
    fn keep_membership(&mut self, app: &mut A) {
        if self.rsm.role() != Role::Leader {
            return;
        }
        let now = boot_time_ns();
        let conf = self.rsm.node().membership();
        if let Some((cc, at)) = self.change {
            let done = match cc.kind {
                ChangeKind::AddVoter => conf.voters.contains(&cc.node),
                ChangeKind::AddLearner => conf.learners.contains(&cc.node),
                ChangeKind::Remove => !conf.voters.contains(&cc.node) && !conf.learners.contains(&cc.node),
            };
            if !done && now < at + CHANGE_RETRY_MS * NS_PER_MS {
                return;
            }
            self.change = None;
        }
        let (voters, learners) = app.wanted(self);
        let node = self.rsm.node();
        /* A voter that stays to hand the lead to, or a hand-over already
           on its way or about to be armed again */
        let can_hand = self.handing_to.is_some() || now < self.hand_retry || !node.successors(&voters).is_empty();
        let next = raft::keep::next_change(&conf, self.node, &voters, &learners, can_hand,
                                           &|n| node.matched(n).unwrap_or(0), node.committed(), CAUGHT_UP);
        match next {
            Next::Change(cc) => {
                if self.rsm.propose_change(cc).is_ok() {
                    klog!(0, "{}: membership: {:?} node {}", A::LOG, cc.kind, cc.node);
                    self.change = Some((cc, now));
                }
            }
            Next::HandLead => {
                if let Handing::To { node, first: true } = self.hand_lead_on(&voters) {
                    klog!(0, "{}: this host is to leave the voters: the lead handed to node {}", A::LOG, node);
                }
            }
            Next::Nothing => {}
        }
    }

    /// The task was held up `missed` ticks, dropped: said once in
    /// `STALL_SAY_MS` at most, with all that were dropped since.
    fn stalled(&mut self, missed: u64) {
        self.ticks_dropped += missed;
        let now = boot_time_ns();
        if now < self.stall_said {
            return;
        }
        self.stall_said = now + STALL_SAY_MS * NS_PER_MS;
        klog!(0, "{}: the member's task was held up: {} ticks of {} ms dropped", A::LOG, self.ticks_dropped, TICK_MS);
        self.ticks_dropped = 0;
    }

    /// Raft's counters of what a correct group never sees, or of why a
    /// member stays behind, said where they moved -- once in `STATS_MS` at
    /// most. (Nothing read them: messages dropped for room, a snapshot
    /// refused, a follower that lost what it had acknowledged, all passed
    /// in silence.)
    fn say_stats(&mut self) {
        let now = boot_time_ns();
        if now < self.stats_due {
            return;
        }
        self.stats_due = now + STATS_MS * NS_PER_MS;
        let (n, r) = (self.rsm.node().stats(), self.rsm.stats());
        let (was, was_rsm) = (self.said_stats, self.said_rsm);
        let mut line = String::new();
        for (what, count, before) in [
            ("messages that cannot be", n.invalid, was.invalid),
            ("messages not sent for room", n.unsent, was.unsent),
            ("appends taken in part for room", n.dropped, was.dropped),
            ("followers found to have lost entries they held", n.regressed, was.regressed),
            ("snapshots given up half taken in", n.snapshots_abandoned, was.snapshots_abandoned),
            ("snapshots refused, too large to hold", n.snapshots_refused, was.snapshots_refused),
            ("snapshots a follower refused", n.snapshots_rejected, was.snapshots_rejected),
            ("reads refused for room", n.reads_refused, was.reads_refused),
            ("snapshots of its own given up, too large to hold", r.snapshots_given_up, was_rsm.snapshots_given_up),
            ("reads failed back for their age", r.reads_aged, was_rsm.reads_aged),
            ("messages refused for their host or group", self.refused, self.said_refused),
        ] {
            if count > before {
                line.push_str(&alloc::format!("; {} {}", count - before, what));
            }
        }
        self.said_stats = n;
        self.said_rsm = r;
        self.said_refused = self.refused;
        if !line.is_empty() {
            klog!(0, "{}: in the last {} s{}", A::LOG, STATS_MS / 1000, line);
        }
    }

    /// The member stopped, for `why`: the view says so, and whoever waits
    /// is told -- the shell's requests not yet taken (never asked), its
    /// asks and the commands submitted or handed to the leader (asked, and
    /// perhaps applied) -- rather than left to wait out their time, or a
    /// request left in the queue taken by the member that runs next on the
    /// same `Shared` (`cluster recover`).
    fn stop(&mut self, app: &mut A, shared: &Shared<A>, why: &str) {
        shared.view.with(|v| *v = Some(self.view(Some(String::from(why)))));
        let requests: Vec<Request<A>> = shared.requests.with(|q| q.drain(..).collect());
        for r in requests {
            r.done.with(|s| *s = Some((Err(alloc::format!("not asked: the member stopped -- {}", why)), 0)));
        }
        let reads: Vec<ReadSlot> = shared.reads.with(|q| q.drain(..).collect());
        for slot in reads.into_iter().chain(core::mem::take(&mut self.reading).into_values()) {
            slot.with(|s| *s = Some(Err(alloc::format!("the member stopped -- {}", why))));
        }
        let may = alloc::format!("the member stopped -- {}: it may yet be applied, look before asking again", why);
        for slot in self.asks.drain() {
            slot.with(|s| *s = Some((Err(may.clone()), 0)));
        }
        for (_, w) in core::mem::take(&mut self.pending) {
            self.finish(app, w, Err(may.clone()), 0);
        }
        for (_, (w, _, _)) in core::mem::take(&mut self.forwarded) {
            self.finish(app, w, Err(may.clone()), 0);
        }
    }

    /// Requests handed to the leader that have waited past their time.
    fn expire_forwarded(&mut self, app: &mut A) {
        let now = boot_time_ns();
        let late: Vec<u64> = self.forwarded.iter().filter(|(_, (_, until, _))| *until <= now).map(|(&r, _)| r).collect();
        for r in late {
            if let Some((w, _, _)) = self.forwarded.remove(&r) {
                self.finish(app, w, Err(String::from("no answer from the leader -- ask again")), 0);
            }
        }
    }
}

/// What the log holds committed, applied -- every batch of it, as many
/// `process` calls as it takes -- before the member is shown or takes a
/// message: the shell and the group's members are answered from the state
/// the log left, never from its snapshot's and a part of the log after it.
/// What `process` hands out meanwhile is nobody's: the old entries' events,
/// and no message, from a member not yet ticking or campaigning. Called by
/// the module that makes the member, over `Rsm::new`'s. (Only the first 16
/// batches were applied: a log of a hundred thousand entries past its
/// snapshot was answered from as it had been seconds before -- what
/// nbs-test had found of the snapshot alone: a cs asking its devices of an
/// mds just started was told the snapshot's, a device added since missing.)
pub fn catch_up<S: StateMachine>(rsm: &mut Rsm<Log, S>) -> Result<(), String> {
    let mut idle = 0;
    while !rsm.caught_up() {
        let before = rsm.applied();
        rsm.process().map_err(|e| alloc::format!("{:?}", e))?;
        idle = if rsm.applied() == before { idle + 1 } else { 0 };
        if idle >= CATCH_UP_IDLE {
            return Err(alloc::format!("the log's committed entries past {} are not applied", before));
        }
    }
    Ok(())
}

/// The largest snapshot a member over this kernel's heap holds
/// (`raft::Config::max_snapshot_bytes`): one is held whole, in pieces of
/// 64 KiB, while the member takes one of its own or takes one in, and the
/// heap gives that size class a window of 70% of RAM over 8 -- half of it
/// for a snapshot, the rest for all else of its size; at least
/// `MIN_SNAPSHOT_LIMIT`, at most raft's own limit. One larger is refused
/// and counted, not a panic of the machine at a piece the window has no
/// room for.
pub fn snapshot_limit() -> u64 {
    let m = kcore::system::memory();
    let ram = m.total_pages.saturating_mul(m.page_bytes);
    (ram / 10 * 7 / 8 / 2).clamp(MIN_SNAPSHOT_LIMIT, raft::MAX_SNAPSHOT_BYTES)
}

/// The member's task: until the module goes, or its log fails -- and then
/// whoever waits told (`Core::stop`).
pub fn run<A: App>((shared, m): (Arc<Shared<A>>, Member<A>)) {
    let Member { mut app, mut core } = m;
    let why = match turns(&shared, &mut app, &mut core) {
        Ok(()) => String::from("it was told to stop"),
        Err(why) => why,
    };
    core.stop(&mut app, &shared, &why);
}

/// The member's turns: until it is told to stop (`Ok`), or it fails -- its
/// log, or the app's halt -- said in the log (`Err`, why).
fn turns<A: App>(shared: &Shared<A>, app: &mut A, core: &mut Core<A>) -> Result<(), String> {
    let tick = TICK_MS * NS_PER_MS;
    let mut next_tick = boot_time_ns() + tick;
    /* The log's committed entries were applied as the member was made
       (`catch_up`); what is left -- a campaign's messages -- goes before
       the first message is taken */
    if let Err(why) = core.process(app) {
        klog!(0, "{}: the member stopped: {} -- `rmmod` and `insmod` start it again", A::LOG, why);
        return Err(why);
    }
    shared.view.with(|v| *v = Some(core.view(None)));
    while !shared.stop.load(Ordering::Acquire) {
        let wait = (next_tick.saturating_sub(boot_time_ns()) / NS_PER_MS).clamp(1, POLL_MS);
        if let Some(msg) = core.mb.recv(Duration::from_millis(wait)) {
            core.on_message(app, msg);
            for _ in 0..BATCH {
                match core.mb.try_recv() {
                    Some(more) => core.on_message(app, more),
                    None => break,
                }
            }
        }
        let now = boot_time_ns();
        if now >= next_tick {
            core.rsm.tick();
            core.expire_forwarded(app);
            next_tick += tick;
            if next_tick <= now {
                /* One tick a turn, those missed dropped and said: given
                   one a turn after a stall -- a slow sync, a long apply --
                   a follower's election ran out between two heartbeats */
                let missed = (now - next_tick) / tick + 1;
                next_tick = now + tick;
                core.stalled(missed);
            }
        }
        let reads: Vec<ReadSlot> = shared.reads.with(|q| q.drain(..).collect());
        for slot in reads {
            core.ask_read(slot);
        }
        let requests: Vec<Request<A>> = shared.requests.with(|q| q.drain(..).collect());
        for r in requests {
            if let Some(r) = app.take(core, r) {
                if let Err(slot) = core.asks.ask(A::encode_command(&r.cmd), r.done, boot_time_ns()) {
                    slot.with(|s| *s = Some((Err(alloc::format!("{} commands asked at once on this host already -- \
                                                                  ask again", asks::MAX_ASKS)), 0)));
                }
            }
        }
        if let Err(why) = core.process(app) {
            klog!(0, "{}: the member stopped: {} -- `rmmod` and `insmod` start it again", A::LOG, why);
            return Err(why);
        }
        core.keep_session();
        core.turn_asks(app);
        app.turn(core);
        if let Some(why) = app.halt(core) {
            klog!(0, "{}: the member stopped: {}", A::LOG, why);
            return Err(why);
        }
        core.keep_membership(app);
        core.say_stats();
        shared.view.with(|v| *v = Some(core.view(None)));
    }
    Ok(())
}

/// Why an ask cannot be asked of this host's member: `no_member` where
/// there is none, why it stopped where it did -- the stop's words, not
/// "no member" for one that ran and failed. None while it runs.
fn stopped<A: App>(shared: &Shared<A>, no_member: &str) -> Option<String> {
    shared.view.with(|v| match v {
        None => Some(String::from(no_member)),
        Some(v) => v.stopped.as_ref().map(|why| alloc::format!("the member stopped: {}", why)),
    })
}

/// A read of this member's state the leader confirms (raft's ReadIndex),
/// asked again until it is or `wait_ms` has gone -- with no leader known, a
/// read cannot be asked at all: the entry this member's view had applied
/// by then, everything committed before the read was asked among it, or why
/// not. Nothing is written to the log. `no_member` where there is none.
pub fn read<A: App>(shared: &Shared<A>, no_member: &str, wait_ms: u64) -> Result<u64, String> {
    let end = boot_time_ns() + wait_ms * NS_PER_MS;
    loop {
        if let Some(why) = stopped(shared, no_member) {
            return Err(why);
        }
        let slot: ReadSlot = Arc::new(Locked::new(None).ok_or_else(|| String::from("out of memory"))?);
        shared.reads.with(|q| q.push_back(slot.clone()));
        /* Raft fails a read it cannot confirm within two of its longest
           elections; past that and a grace, the member's task is not
           turning */
        let late = boot_time_ns() + (wait_ms + ASK_GRACE_MS) * NS_PER_MS;
        let got = loop {
            if let Some(got) = slot.with(|s| s.take()) {
                break got;
            }
            if let Some(why) = stopped(shared, no_member) {
                return Err(why);
            }
            if boot_time_ns() >= late {
                return Err(String::from("no answer from this host's member"));
            }
            kcore::task::sleep_ms(ANSWER_POLL_MS);
        };
        match got {
            Ok(index) => {
                seen(shared, index);
                return Ok(index);
            }
            Err(why) if boot_time_ns() >= end => return Err(why),
            Err(_) => kcore::task::sleep_ms(READ_RETRY_MS),
        }
    }
}

/// Until this member's view has applied entry `index`, or VIEW_WAIT_MS has
/// gone: a change the leader answered, applied there already.
fn seen<A: App>(shared: &Shared<A>, index: u64) {
    let end = boot_time_ns() + VIEW_WAIT_MS * NS_PER_MS;
    while shared.applied().is_some_and(|a| a < index) && boot_time_ns() < end {
        kcore::task::sleep_ms(ANSWER_POLL_MS);
    }
}

/// `cmd`, as the member's state answers it -- asked of the member's task,
/// which asks it of the group until it knows what became of it, applied
/// once whoever leads (`raft::asks`). `no_member` is what is said where
/// there is no member to ask. Answered once this member's view holds the
/// change too, so that what the shell reads next on this host has it --
/// or after VIEW_WAIT_MS of a view that lags further, the change made all
/// the same.
pub fn ask<A: App>(shared: &Shared<A>, cmd: &A::Command, no_member: &str) -> Result<A::Answer, String> {
    ask_turning(shared, cmd, no_member, &mut |ms| kcore::task::sleep_ms(ms))
}

/// `ask`, the time between two looks at the answer `turn`'s, in ms, where
/// `ask` sleeps: for a command that drives something of its own as it
/// waits -- nbs-mds's snapshot, the session of `nbs io`'s it pauses.
pub fn ask_turning<A: App>(shared: &Shared<A>, cmd: &A::Command, no_member: &str, turn: &mut dyn FnMut(u64))
    -> Result<A::Answer, String>
{
    if let Some(why) = stopped(shared, no_member) {
        return Err(why);
    }
    let slot: Slot<A> = Arc::new(Locked::new(None).ok_or_else(|| String::from("out of memory"))?);
    shared.requests.with(|q| q.push_back(Request { cmd: cmd.clone(), done: slot.clone() }));
    /* The member's task tells it, its time up at the latest: past that and
       a grace, the task is not turning */
    let end = boot_time_ns() + (ASK_TOTAL_MS + ASK_GRACE_MS) * NS_PER_MS;
    loop {
        if let Some((outcome, index)) = slot.with(|s| s.take()) {
            if outcome.is_ok() {
                seen(shared, index);
            }
            return outcome;
        }
        if let Some(why) = stopped(shared, no_member) {
            return Err(why);
        }
        if boot_time_ns() >= end {
            return Err(String::from("no answer from this host's member -- it may yet be applied: look before asking \
                                     again"));
        }
        turn(ANSWER_POLL_MS);
    }
}

/* ---- its records (`trace on raft`, docs/tracing.md) ---- */

/// A raft message as `raft_send` and `raft_recv` say it: its kind, the index
/// it is about -- an append's previous one, a vote's last, a response's, a
/// heartbeat's commit, a snapshot's -- the entries it carries (a snapshot
/// piece's bytes), and for a response whether it granted or took it (1 for
/// any other message). Whole, so that a kind raft gains is a build that
/// fails here until it has its name.
fn traced(body: &Body) -> (RaftKind, u64, u32, u8) {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    match body {
        Body::Vote { pre, last_index, .. } => {
            (if *pre { RaftKind::PreVote } else { RaftKind::Vote }, *last_index, 0, 1)
        }
        Body::VoteResp { pre, granted } => {
            (if *pre { RaftKind::PreVoteResp } else { RaftKind::VoteResp }, 0, 0, u8::from(*granted))
        }
        Body::Append { prev_index, entries, .. } => (RaftKind::Append, *prev_index, count(entries.len()), 1),
        Body::AppendResp { reject, index, .. } => (RaftKind::AppendResp, *index, 0, u8::from(!*reject)),
        Body::Heartbeat { commit, .. } => (RaftKind::Heartbeat, *commit, 0, 1),
        Body::HeartbeatResp { .. } => (RaftKind::HeartbeatResp, 0, 0, 1),
        Body::Snapshot { meta, data, .. } => (RaftKind::Snapshot, meta.index, count(data.len()), 1),
        Body::SnapshotResp { index, reject, .. } => (RaftKind::SnapshotResp, *index, 0, u8::from(!*reject)),
        Body::TimeoutNow => (RaftKind::TimeoutNow, 0, 0, 1),
        Body::ReadIndex { .. } | Body::ReadIndexV1 { .. } => (RaftKind::ReadIndex, 0, 0, 1),
        Body::ReadIndexResp { index, ok, .. } | Body::ReadIndexRespV1 { index, ok, .. } => (RaftKind::ReadIndexResp, *index, 0, u8::from(*ok)),
    }
}

/// raft's role, as `raft_role` says it.
fn role_of(role: Role) -> MemberRole {
    match role {
        Role::Follower => MemberRole::Follower,
        Role::PreCandidate => MemberRole::PreCandidate,
        Role::Candidate => MemberRole::Candidate,
        Role::Leader => MemberRole::Leader,
    }
}
