//! Membership envelope for the independent databases served by rdb.ko.
//! The application snapshot is a bounded membership record followed by
//! the RDB1 stream. A bare KV state machine also works without this layer.

use alloc::string::String;
use alloc::vec::Vec;
use codec::{Reader, Writer};
use members::{Group, Member, Members, Removed, MEMBERS_MAX, NAME_MAX, REMOVED_MAX};
use raft::{Frozen, RestoreError, SnapshotReader, StateMachine};

use crate::{decode_commit, Id, State, Transaction};

// Include the largest legal database, membership envelope and every
// bounded RSM session. This is a host admission requirement, never a
// machine-dependent predicate on a replicated transaction.
pub const SNAPSHOT_REQUIRED: u64 = (4 + 4 + 16 + 1 + NAME_MAX + 2 + 2
    + (1 + NAME_MAX + 8 + 8) * (MEMBERS_MAX + REMOVED_MAX)
    + crate::SNAP_HEADER + crate::DATA_MAX + 8
    + raft::rsm::MAX_SESSIONS * (28 + raft::rsm::MAX_ANSWER)) as u64;

/// Only an import into a fresh user database writes this marker. Normal
/// proposals, including ones queued before the import, cannot pass it.
pub const RESTORING: &[u8] = b"system/restoring";

#[derive(Clone, Debug)]
pub enum Command {
    Init { db: Id, name: String, host: String, member: u64 },
    Add { host: String, member: u64 },
    Remove { host: String, member: u64 },
    // Separate tags keep pre-upgrade log replay deterministic.
    Retire { host: String, member: u64 },
    Reserve { members: Vec<(String, u64)>, txn: Vec<u8> },
    Restore(Vec<u8>),
    Txn(Vec<u8>),
}

impl Command {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.fixed(b"RDM1");
        match self {
            Self::Init { db, name, host, member } => {
                w.u8(1);
                w.fixed(db);
                w.str(name);
                w.str(host);
                w.u64(*member);
            }
            Self::Add { host, member } | Self::Remove { host, member } => {
                w.u8(if matches!(self, Self::Add { .. }) { 2 } else { 3 });
                w.str(host);
                w.u64(*member);
            }
            Self::Retire { host, member } => {
                w.u8(5);
                w.str(host);
                w.u64(*member);
            }
            Self::Reserve { members, txn } => {
                w.u8(6);
                w.u8(members.len() as u8);
                for (host, id) in members { w.str(host); w.u64(*id); }
                w.fixed(txn);
            }
            Self::Restore(bytes) => {
                w.u8(7);
                w.fixed(bytes);
            }
            Self::Txn(bytes) => {
                w.u8(4);
                w.fixed(bytes);
            }
        }
        w.buf
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        if &r.fixed::<4>()? != b"RDM1" { return None; }
        let cmd = match r.u8()? {
            1 => Self::Init { db: r.fixed()?, name: String::from(r.str(NAME_MAX)?),
                              host: String::from(r.str(NAME_MAX)?), member: r.u64()? },
            2 => Self::Add { host: String::from(r.str(NAME_MAX)?), member: r.u64()? },
            3 => Self::Remove { host: String::from(r.str(NAME_MAX)?), member: r.u64()? },
            5 => Self::Retire { host: String::from(r.str(NAME_MAX)?), member: r.u64()? },
            6 => {
                let count = r.u8()?;
                if !(1..=2).contains(&count) { return None; }
                let mut members = Vec::new();
                for _ in 0..count {
                    members.push((String::from(r.str(NAME_MAX)?), r.u64()?));
                }
                let b = r.bytes(r.remaining())?;
                Transaction::decode(b)?;
                Self::Reserve { members, txn: b.to_vec() }
            }
            7 => {
                let b = r.bytes(r.remaining())?;
                Transaction::decode(b)?;
                Self::Restore(b.to_vec())
            }
            4 => {
                let b = r.bytes(r.remaining())?;
                Transaction::decode(b)?;
                Self::Txn(b.to_vec())
            }
            _ => return None,
        };
        r.done().then_some(cmd)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Member(u64),
    Txn(Vec<u8>),
    Refused,
}

impl Answer {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Self::Member(id) => { w.u8(1); w.u64(*id); }
            Self::Txn(bytes) => { w.u8(2); w.fixed(bytes); }
            Self::Refused => w.u8(3),
        }
        w.buf
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        let a = match r.u8()? {
            1 => Self::Member(r.u64()?),
            2 => {
                let b = r.bytes(r.remaining())?;
                let _ = decode_commit(b)?;
                Self::Txn(b.to_vec())
            }
            3 => Self::Refused,
            _ => return None,
        };
        r.done().then_some(a)
    }
}

#[derive(Clone, Default)]
pub struct Replica {
    roll: Members,
    state: Option<State>,
}

impl Replica {
    pub fn members(&self) -> &Members {
        &self.roll
    }

    pub fn database(&self) -> Option<&State> {
        self.state.as_ref()
    }

    pub fn assigned(&self, host: &str) -> bool {
        self.database().is_some_and(|db| {
            db.get(&crate::placement::budget(host)).is_some()
                || db.prefix(alloc::format!("unbinding/{}/", host).as_bytes(), b"").next().is_some()
        })
    }

    fn execute(&mut self, index: u64, cmd: Command) -> Answer {
        if matches!(cmd, Command::Txn(_) | Command::Reserve { .. })
            && self.database().is_some_and(|s| s.get(RESTORING).is_some()) {
            return Answer::Refused;
        }
        let result = match cmd {
            Command::Init { db, name, host, member } => {
                let Some(state) = State::new(db) else { return Answer::Refused };
                let result = self.roll.init(index, db, &name, &host, member);
                if result.is_ok() { self.state = Some(state); }
                result
            }
            Command::Add { host, member } => self.roll.add(index, &host, member),
            Command::Retire { host, member } => {
                if self.assigned(&host) || self.roll.member(&host).is_none_or(|m| m.id != member) {
                    return Answer::Refused;
                }
                self.roll.remove(index, &host)
            }
            Command::Reserve { members, txn } => {
                if members.iter().any(|(host, id)| self.roll.member(host).is_none_or(|m| m.id != *id)) {
                    return Answer::Refused;
                }
                let Some(state) = &mut self.state else { return Answer::Refused };
                return Answer::Txn(state.apply(index, &txn));
            }
            Command::Remove { host, member } => {
                if self.roll.member(&host).is_none_or(|m| m.id != member) { return Answer::Refused; }
                self.roll.remove(index, &host)
            }
            Command::Txn(bytes) | Command::Restore(bytes) => {
                let Some(state) = &mut self.state else { return Answer::Refused };
                return Answer::Txn(state.apply(index, &bytes));
            }
        };
        result.map_or(Answer::Refused, Answer::Member)
    }

    fn header(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.fixed(b"RDG1");
        if let Some(g) = self.roll.group() {
            w.fixed(&g.id);
            w.str(&g.name);
            w.u16(self.roll.members().len() as u16);
            for m in self.roll.members() {
                w.str(&m.host);
                w.u64(m.id);
                w.u64(m.since);
            }
            w.u16(self.roll.removed().len() as u16);
            for m in self.roll.removed() {
                w.str(&m.host);
                w.u64(m.id);
                w.u64(m.at);
            }
        }
        let mut header = Writer::new();
        header.u32(w.buf.len() as u32);
        header.fixed(&w.buf);
        header.buf
    }

    fn membership(bytes: &[u8]) -> Option<Members> {
        let mut r = Reader::new(bytes);
        if &r.fixed::<4>()? != b"RDG1" { return None; }
        if r.done() { return Some(Members::new()); }
        let g = Group { id: r.fixed()?, name: String::from(r.str(NAME_MAX)?) };
        let count = usize::from(r.u16()?);
        if count == 0 || count > MEMBERS_MAX { return None; }
        let mut members = Vec::new();
        for _ in 0..count {
            members.push(Member { host: String::from(r.str(NAME_MAX)?), id: r.u64()?, since: r.u64()? });
        }
        let n = usize::from(r.u16()?);
        if n > REMOVED_MAX { return None; }
        let mut removed = Vec::new();
        for _ in 0..n {
            removed.push(Removed { host: String::from(r.str(NAME_MAX)?), id: r.u64()?, at: r.u64()? });
        }
        if !r.done() { return None; }
        let roll = Members::from_parts(Some(g), members, removed);
        roll.check().ok()?;
        Some(roll)
    }
}

pub struct Image {
    header: Vec<u8>,
    sent: usize,
    db: Option<crate::FrozenState>,
}

impl Frozen for Image {
    fn write(&mut self, max: usize, out: &mut Vec<u8>) {
        let n = max.min(self.header.len() - self.sent);
        out.extend_from_slice(&self.header[self.sent..self.sent + n]);
        self.sent += n;
        if let Some(db) = &mut self.db { db.write(max - n, out); }
    }
}

impl StateMachine for Replica {
    type Frozen = Image;

    fn apply(&mut self, index: u64, bytes: &[u8]) -> Vec<u8> {
        Command::decode(bytes).map_or(Answer::Refused, |cmd| self.execute(index, cmd)).encode()
    }

    fn query(&self, bytes: &[u8]) -> Vec<u8> {
        self.state.as_ref().map_or_else(Vec::new, |s| s.query(bytes))
    }

    fn size(&self) -> u64 {
        128 + self.roll.size() + self.state.as_ref().map_or(0, State::size)
    }

    fn freeze(&self) -> Image {
        Image { header: self.header(), sent: 0, db: self.state.as_ref().map(State::freeze) }
    }

    fn restore(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), RestoreError> {
        let bad = RestoreError("invalid RDB membership snapshot");
        let n = r.u32().ok_or(bad)? as usize;
        if n > 128 + 96 * (MEMBERS_MAX + REMOVED_MAX) || n as u64 > r.remaining() { return Err(bad); }
        let mut header = alloc::vec![0; n];
        if !r.read_exact(&mut header) { return Err(bad); }
        let roll = Self::membership(&header).ok_or(bad)?;
        if self.roll.group().is_some() && self.roll.group() != roll.group() { return Err(bad); }
        let state = match roll.group() {
            Some(g) => {
                let mut db = State::new(g.id).ok_or(bad)?;
                db.restore(r)?;
                Some(db)
            }
            None if r.remaining() == 0 => None,
            None => return Err(bad),
        };
        *self = Self { roll, state };
        Ok(())
    }
}
