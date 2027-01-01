//! NBS's metadata (plans/nbs.md): the state every host's mds keeps through
//! raft's replicated state machine, and the commands that change it.
//!
//! [`State`] is raft's [`StateMachine`]: its log's entries are
//! [`Command`]s, which applying answers with an [`Answer`]. It holds the NBS
//! cluster's identity and its members (step N5), and what is stored and
//! where (N6, `storage.rs`): each host's chunk server and its devices, the
//! volumes, their chunks and the replica sets the chunks are in -- placed
//! by `place.rs`, the same on every member.
//!
//! - **The cluster**: its id, 128 random bits made at `nbs init`, and a
//!   name. Every NBS message carries the id, and an mds takes none of
//!   another cluster's. Its traffic between hosts is encrypted by default
//!   (`encrypt`); `SetEncrypt` turns that off cluster-wide for a private
//!   network -- NBS's members set their local ipcnet's bulk links from it.
//! - **Its members**, in the order they joined: a host's ipc name and the
//!   incarnation its mds made when it was offered the cluster -- 64 random
//!   bits, never 0, the member's raft node. A host whose mds lost its state
//!   comes back with a new incarnation, and is not the old member: Raft must
//!   never count the vote of a member that forgot its log. So a host is a
//!   member as one incarnation at a time, and another is refused until the
//!   old one is removed (`nbs host replace`).
//! - **The members removed**, kept so that an incarnation removed is never
//!   taken again, whatever an old copy of the list says.
//!
//! The policy the module keeps raft's configuration to (`voters`): the
//! first five members to join vote, the rest learn -- they hold everything
//! and do not vote. The cluster, its members and those removed, and the
//! rules of each, are `common/cluster/members`'s -- vnet's state keeps its
//! own by them too -- and the commands that change them nbsmeta's, on its
//! wire as they always were.
//!
//! Applying is the same on every member: it reads the entry's index and
//! nothing else of the world -- no clock, no member's id, no randomness of
//! its own. Every byte string it is handed is read whole and every count
//! bounded: an entry that is no command is answered `Malformed`, a snapshot
//! that is no state's refused.
//!
//! **A determinism bug is a report, not a silent fork**: every
//! [`CHECK_EVERY`] entries a member takes its state's digest -- the SHA-256
//! of its snapshot's bytes, which are the state's in a fixed order -- and the
//! leader proposes its own (`Command::Digest`), which every member holds its
//! own to. A member whose differs says so ([`State::checks`]), and its module
//! stops it.
//!
//! The big tables are kept in pieces shared copy-on-write (`pieces.rs`): the
//! member's view, copied at every turn, and a snapshot being written cost a
//! handle a piece, and the snapshot is written and read back as a stream
//! (`snapshot.rs`) -- never in one buffer, where the kernel's heap gives no
//! block past 512 KiB.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod command;
mod pieces;
mod place;
pub mod repair;
mod snapshot;
mod storage;

pub use command::{Answer, Command, Refusal};
pub use pieces::{Pieces, PIECE};
pub use rsmkit::{Checks, Diverged};
pub use snapshot::FrozenState;
pub use storage::*;

// Reserved for conditional first writer attachment. Never allocated.
pub const EXPECT_IDLE: u64 = u64::MAX;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use codec::{Reader, Stream};
use raft::rsm::{Frozen, RestoreError, SnapshotReader, StateMachine};

/// Members a cluster takes at once, those that vote -- the first to join --
/// those removed it keeps, and a cluster's name at most: `members`'s.
pub use members::{MEMBERS_MAX, NAME_MAX, REMOVED_MAX, VOTERS_MAX};
/// The NBS cluster: its id and name. A member, and a member removed.
pub use members::{Group as Cluster, Member, Removed};
/// How many entries apart a member takes its state's digest, which the
/// leader proposes for every member to hold its own to -- at the least:
/// a state bigger than `CHECK_EVERY` times `CHECK_BYTES` takes it once every
/// `size / CHECK_BYTES` entries, so that the digest's hashing costs an
/// entry `CHECK_BYTES` on the average, and a big state's apply is not held
/// for its whole hash every 64 entries (found by the review of 2026-11: two
/// seconds a digest at a GiB of maps).
pub const CHECK_EVERY: u64 = 64;
pub const CHECK_BYTES: u64 = 256 << 10;

/// Whether `name` is a cluster's or a host's name: a DNS label's letters,
/// as ipc's hosts have them.
pub fn valid_name(name: &str) -> bool {
    ipcwire::valid_host(name)
}

#[derive(Clone, Debug)]
pub struct State {
    drains: Vec<members::Drain>,
    /// The cluster, its members and those removed.
    members: members::Members,
    /// Whether traffic of this cluster between hosts is encrypted (TLS
    /// record encryption on ipcnet's bulk links). True by default and on
    /// `Init`; `SetEncrypt` turns it off for a private network. Kept on every
    /// member, never per host.
    encrypt: bool,
    /* What is stored (storage.rs) */
    cs: Vec<Cs>,
    sets: Pieces<Set>,
    chunks: Pieces<Chunk>,
    volumes: Pieces<Volume>,
    /// The next device's number and the next volume's: never taken again.
    next_device: u32,
    next_volume: u32,
    /// The next attach generation, of every volume's: a writer is its volume
    /// and its generation, and a generation is never given twice -- a volume
    /// made again under a name its old one had begins past every one given,
    /// so that a command of the old one's writer, late, is never taken for
    /// the new one's (found by the review of 2026-11: a snapshot of the old
    /// writer's pause shared a new writer's chunks, which went on being
    /// written in place).
    next_generation: u64,
    /// The first entry from which the next digest is taken.
    next_check: u64,
    /// The free list's first chunk, `NO_CHUNK` for none.
    free_head: u32,
    /// The copy-ups pending (N10), by volume and place in its map: the new
    /// chunk, and the old one the map names still.
    copying: BTreeMap<(u32, u32), (u32, u32)>,
    /* Of the tables above, made again from them: never in a snapshot */
    /// The copy-ups pending by the chunk they copy, and the volume and place
    /// each is of: what a chunk named by one map no longer gives up, looked
    /// up rather than every copy-up pending walked for each chunk.
    copying_from: BTreeSet<(u32, u32, u32)>,
    /// The clean sets -- every member active, no joiner -- by their three
    /// cs's and number: where new chunks on those three go, the lowest first.
    set_of: BTreeSet<([u32; REPLICAS], u32)>,
    /// The free list's length.
    free_count: u32,
    /* This member's own: never in a snapshot, never compared */
    checks: Checks,
}

impl Default for State {
    fn default() -> State {
        State {
            drains: Vec::new(),
            members: members::Members::new(),
            encrypt: true,
            cs: Vec::new(),
            sets: Pieces::new(),
            chunks: Pieces::new(),
            volumes: Pieces::new(),
            next_device: 1,
            next_volume: 1,
            next_generation: 1,
            next_check: CHECK_EVERY,
            free_head: NO_CHUNK,
            copying: BTreeMap::new(),
            copying_from: BTreeSet::new(),
            set_of: BTreeSet::new(),
            free_count: 0,
            checks: Checks::default(),
        }
    }
}

/// Two states are the same where every table a snapshot holds is: what a
/// member keeps of its own -- its digests -- is not compared.
impl PartialEq for State {
    fn eq(&self, o: &State) -> bool {
        self.drains == o.drains && self.members == o.members && self.encrypt == o.encrypt && self.cs == o.cs
            && self.sets == o.sets && self.chunks == o.chunks && self.volumes == o.volumes
            && self.next_device == o.next_device && self.next_volume == o.next_volume
            && self.next_generation == o.next_generation
            && self.next_check == o.next_check && self.free_head == o.free_head && self.copying == o.copying
    }
}

impl Eq for State {}

impl State {
    pub fn new() -> State {
        State::default()
    }

    /// Every host's chunk server, by number.
    pub fn cs(&self) -> &[Cs] {
        &self.cs
    }

    pub fn sets(&self) -> &Pieces<Set> {
        &self.sets
    }

    pub fn chunks(&self) -> &Pieces<Chunk> {
        &self.chunks
    }

    /// The copy-ups pending (N10): by volume and place, the new chunk and
    /// the old one.
    pub fn copying(&self) -> &BTreeMap<(u32, u32), (u32, u32)> {
        &self.copying
    }

    pub fn volumes(&self) -> &Pieces<Volume> {
        &self.volumes
    }

    /// The next volume number is also a fence against delete and recreate.
    pub fn next_volume(&self) -> u32 {
        self.next_volume
    }

    /// The chunks in use.
    pub fn live_chunks(&self) -> u64 {
        self.chunks.len() as u64 - u64::from(self.free_count)
    }

    /// The free list's first chunk, `NO_CHUNK` for none: the rest chained
    /// through each free chunk's `set`.
    pub fn free_head(&self) -> u32 {
        self.free_head
    }

    /// This member's digests: the newest, and whether the leader's ever
    /// differed.
    pub fn checks(&self) -> &Checks {
        &self.checks
    }

    pub fn cluster(&self) -> Option<&Cluster> {
        self.members.group()
    }

    /// Whether this cluster's traffic between hosts is to be encrypted:
    /// `true` until `SetEncrypt` turns it off.
    pub fn encrypt(&self) -> bool {
        self.encrypt
    }

    /// The cluster, its members and those removed, as a whole: what a group
    /// whose hosts are offered it keeps of them (raftmember's `offered`).
    pub fn roll(&self) -> &members::Members {
        &self.members
    }

    pub fn members(&self) -> &[Member] {
        self.members.members()
    }

    pub fn removed(&self) -> &[Removed] {
        self.members.removed()
    }

    /// Host `host`'s member.
    pub fn member(&self, host: &str) -> Option<&Member> {
        self.members.member(host)
    }

    /// The member incarnation `id` is.
    pub fn member_of_id(&self, id: u64) -> Option<&Member> {
        self.members.member_of_id(id)
    }

    /// Whether incarnation `id` was removed: never taken again.
    pub fn id_removed(&self, id: u64) -> bool {
        self.members.id_removed(id)
    }

    /// The members that vote: the first `VOTERS_MAX` to join.
    pub fn voters(&self) -> Vec<u64> {
        self.members.voters()
    }

    /// The members that learn: every one past the voters.
    pub fn learners(&self) -> Vec<u64> {
        self.members.learners()
    }

    pub fn drains(&self) -> &[members::Drain] {
        &self.drains
    }

    pub fn hold(&self, host: &str) -> Option<&members::Drain> {
        self.drains.iter().find(|d| d.host == host)
    }

    fn drain(&mut self, index: u64, group: &[u8; 16], hold: &members::Drain, retire: bool) -> Result<u64, Refusal> {
        if !hold.matches(self.roll(), group) || self.drains.iter().any(|d| {
            (d.host == hold.host || d.node == hold.node || d.ticket == hold.ticket) && d != hold
        }) {
            return Err(Refusal::Stale);
        }
        if hold.member != 0 && self.roll().members().len() <= 1 {
            return Err(Refusal::LastMember);
        }
        if retire {
            if self.hold(&hold.host) != Some(hold) || !self.evacuated(hold) {
                return Err(Refusal::Stale);
            }
            if hold.member != 0 {
                self.members.remove(index, &hold.host).map_err(Refusal::from)?;
            }
        } else if self.hold(&hold.host).is_none() {
            if self.drains.len() >= members::REMOVED_MAX {
                return Err(Refusal::Full);
            }
            if self.cs.iter().any(|c| c.host == hold.host && c.reserved != 0)
                && self.cs.iter().filter(|c| c.host != hold.host && c.state == CsState::Up && c.free() > 0
                    && self.member(&c.host).is_some()).count() < REPLICAS as usize {
                return Err(Refusal::Full);
            }
            if let Some(cs) = self.cs.iter_mut().find(|c| c.host == hold.host) {
                for device in &mut cs.devices {
                    device.state = DeviceState::Draining;
                }
            }
            self.drains.push(hold.clone());
        }
        Ok(hold.member)
    }

    pub fn evacuated(&self, hold: &members::Drain) -> bool {
        !self.volumes().iter().any(|v| v.writer.as_ref().is_some_and(|a| a.host == hold.host)
            || v.readers.contains(&hold.host))
            && !self.cs.iter().any(|c| c.host == hold.host && c.reserved != 0)
            && self.copying.is_empty()
            && self.sets.iter().all(|s| s.chunks == 0 || (s.joiner.is_none() && s.active() == REPLICAS))
    }

    /// `command`, applied at entry `index`: what its proposer is answered.
    pub fn apply_command(&mut self, index: u64, command: &Command) -> Answer {
        match command {
            Command::Drain { group, hold, retire } => {
                return match self.drain(index, group, hold, *retire) {
                    Ok(id) => Answer::Done { member: id },
                    Err(reason) => Answer::Refused(reason),
                };
            }
            Command::Add { host, .. } | Command::Remove { host }
            | Command::DeviceAdd { host, .. } | Command::VolumeCreate { host, .. }
            | Command::VolumeProvision { host, .. }
            | Command::ImageBegin { host, .. }
            | Command::Clone { host, .. } | Command::CloneFresh { host, .. } | Command::Attach { host, .. }
                if self.hold(host).is_some() => return Answer::Refused(Refusal::Stale),
            _ => {}
        }

        if let Command::SetEncrypt { on } = command {
            if self.cluster().is_none() {
                return Answer::Refused(Refusal::NotInitialized);
            }
            self.encrypt = *on;
            return Answer::Done { member: 0 };
        }
        match command {
            Command::Init { .. } | Command::Add { .. } | Command::Remove { .. } => match self.change(index, command) {
                Ok(member) => Answer::Done { member },
                Err(why) => Answer::Refused(why),
            },
            other => self.apply_storage(index, other),
        }
    }

    /// The members' commands, applied by `members`' rules.
    fn change(&mut self, index: u64, command: &Command) -> Result<u64, Refusal> {
        let changed = match command {
            Command::Init { cluster, name, host, member } => self.members.init(index, *cluster, name, host, *member),
            Command::Add { host, member } => self.members.add(index, host, *member),
            Command::Remove { host } => self.members.remove(index, host),
            /* What is stored: storage.rs's */
            _ => return Err(Refusal::Malformed),
        };
        changed.map_err(Refusal::from)
    }

    /// The state as a snapshot holds it, in one buffer: for a host's tests --
    /// the member writes it a piece at a time (`freeze`).
    pub fn encode(&self) -> Vec<u8> {
        let mut f = self.freeze();
        let mut out = Vec::new();
        loop {
            let before = out.len();
            f.write(64 * 1024, &mut out);
            if out.len() == before {
                return out;
            }
        }
    }

    /// The state `bytes` are, read whole and held to every rule: an error
    /// where they are no state's.
    pub fn decode(bytes: &[u8]) -> Result<State, RestoreError> {
        let mut r = Stream::new(Reader::new(bytes));
        let s = State::read(&mut r)?;
        if !r.into_inner().done() {
            return Err(RestoreError("not NBS's metadata"));
        }
        Ok(s)
    }

    /// A state read off `r` and held to every rule, the tables made again
    /// from it made.
    fn read<S: codec::Source>(r: &mut Stream<S>) -> Result<State, RestoreError> {
        let mut s = snapshot::read(r)?;
        s.free_count = s.chunks.iter().filter(|c| c.is_free()).count() as u32;
        s.copying_from = s.copying.iter().map(|(&(v, place), &(_, from))| (from, v, place)).collect();
        for id in 0..s.sets.len() as u32 {
            s.index(id);
        }
        s.check()?;
        Ok(s)
    }

    /// The rules a state read back is held to: what applying never makes,
    /// refused.
    fn check(&self) -> Result<(), RestoreError> {
        self.members.check().map_err(RestoreError)?;
        self.check_storage()
    }
}

impl StateMachine for State {
    type Frozen = FrozenState;

    /// A command applied -- and at every `CHECK_EVERY` entries, the state's
    /// digest taken, for the leader's to be held to.
    fn apply(&mut self, index: u64, command: &[u8]) -> Vec<u8> {
        let answer = match Command::decode(command) {
            Some(c) => self.apply_command(index, &c),
            None => Answer::Refused(Refusal::Malformed),
        };
        if index >= self.next_check {
            self.next_check = index.saturating_add(CHECK_EVERY.max(self.size() / CHECK_BYTES));
            let digest = self.digest();
            self.checks.push(index, digest);
        }
        answer.encode()
    }

    /// No reads go through raft: a member's shell and provider read its own
    /// view, at the index it has applied.
    fn query(&self, _query: &[u8]) -> Vec<u8> {
        Vec::new()
    }

    /// About its snapshot's bytes: the tables at the size a record of each
    /// takes there.
    fn size(&self) -> u64 {
        let maps: u64 = self.volumes.iter().map(|v| v.map.len() as u64 * 4 + 160).sum();
        let cs: u64 = self.cs.iter().map(|c| 80 + c.devices.len() as u64 * 80).sum();
        128 + self.members.size() + cs + self.sets.len() as u64 * 45
            + self.chunks.len() as u64 * 11 + maps
    }

    fn freeze(&self) -> FrozenState {
        FrozenState::new(self.clone())
    }

    fn restore(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), RestoreError> {
        let mut stream = Stream::new(rsmkit::FromSnapshot(r));
        let s = State::read(&mut stream)?;
        if stream.into_inner().0.remaining() != 0 {
            return Err(RestoreError("a snapshot longer than its state"));
        }
        *self = s;
        Ok(())
    }
}
