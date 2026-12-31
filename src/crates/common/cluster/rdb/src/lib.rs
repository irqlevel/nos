//! RDB1, an ordered key/value state machine for one Raft group.
//!
//! The caller pins a database UUID at bootstrap and again at restart.
//! Submit encoded [Transaction]s to `raft::rsm::Rsm::submit` and use
//! `Rsm::read` for quorum-confirmed [Query]s. [State::get] inspects only
//! the local applied view. See plans/rdb.md for the consistency contract.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod index;
pub mod lease;
pub mod placement;
pub mod replica;
pub mod retention;
mod snapshot;
mod watch;
mod wire;

use alloc::sync::Arc;
use alloc::vec::Vec;
use raft::rsm::{RestoreError, SnapshotReader, StateMachine};

pub use snapshot::FrozenState;
pub use watch::{Batch, Change, CursorError, Updates};
pub use wire::{decode_commit, decode_page};

pub type Id = [u8; 16];
pub const KEY_MAX: usize = 256;
pub const VALUE_MAX: usize = 8192;
pub const COMMAND_MAX: usize = 32 * 1024;
pub const OPS_MAX: usize = 64;
pub const PAGE_MAX: usize = 128;
pub const REPLY_MAX: usize = 32 * 1024;
pub const KEYS_MAX: usize = 65_536;
pub const DATA_MAX: usize = 16 * 1024 * 1024;

/// Row size on disk includes both u16 lengths and three u64 counters.
const ROW_HEADER: usize = 28;
const SNAP_HEADER: usize = 4 + 16 + 8 + 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: Arc<[u8]>,
    pub value: Arc<[u8]>,
    pub created: u64,
    pub modified: u64,
    pub version: u64,
}

impl Entry {
    fn size(&self) -> usize {
        ROW_HEADER + self.key.len() + self.value.len()
    }
}

/// All comparisons refer to the same committed pre-state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Compare {
    Revision(u64),
    /// Zero means absent.
    Modified(Vec<u8>, u64),
    Created(Vec<u8>, u64),
    Value(Vec<u8>, Vec<u8>),
    Empty(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mutation {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    /// Existing unsigned little-endian counter, inclusive bounds on the result.
    Add { key: Vec<u8>, delta: i64, min: u64, max: u64 },
}

impl Mutation {
    fn key(&self) -> &[u8] {
        match self {
            Self::Put(key, _) | Self::Delete(key) | Self::Add { key, .. } => key,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    pub db: Id,
    pub compare: Vec<Compare>,
    pub success: Vec<Mutation>,
    pub failure: Vec<Mutation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Commit {
    pub matched: bool,
    pub revision: u64,
    pub changed: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Foreign,
    Stale,
    Counter,
    Full,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    Get { db: Id, key: Vec<u8> },
    /// Start with empty `after` and revision zero. Resume with the last
    /// returned key and the page's revision. Stale requires a fresh scan.
    List { db: Id, prefix: Vec<u8>, after: Vec<u8>, revision: u64, limit: u16 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub revision: u64,
    pub entries: Vec<Entry>,
    pub more: bool,
}

#[derive(Clone)]
pub struct State {
    db: Id,
    revision: u64,
    count: usize,
    bytes: usize,
    index: index::Index,
    history: watch::History,
}

impl State {
    pub fn new(db: Id) -> Option<Self> {
        (db != [0; 16]).then(|| Self { db, revision: 0, count: 0, bytes: 0, index: index::Index::default(),
                                             history: watch::History::default() })
    }

    pub fn id(&self) -> Id {
        self.db
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn keys(&self) -> usize {
        self.count
    }

    pub fn get(&self, key: &[u8]) -> Option<&Entry> {
        self.index.get(key)
    }

    /// A borrowed ordered cursor over an immutable view, exclusive of after.
    pub fn prefix<'a>(&'a self, prefix: &'a [u8], after: &'a [u8]) -> impl Iterator<Item = &'a Entry> {
        self.index.from(prefix.max(after)).take_while(move |e| e.key.starts_with(prefix))
            .filter(move |e| e.key.as_ref() != after)
    }

    fn matches(&self, cmp: &Compare) -> bool {
        match cmp {
            Compare::Revision(r) => self.revision == *r,
            Compare::Modified(k, r) => self.get(k).map_or(0, |e| e.modified) == *r,
            Compare::Created(k, r) => self.get(k).is_some_and(|e| e.created == *r),
            Compare::Value(k, v) => self.get(k).is_some_and(|e| e.value.as_ref() == v.as_slice()),
            Compare::Empty(p) => self.index.from(p).next().is_none_or(|e| !e.key.starts_with(p)),
        }
    }

    // Only the validated wire decoder reaches this function. Unique keys
    // let us compute every delta directly against the same immutable view.
    fn commit(&mut self, index: u64, txn: Transaction) -> Result<Commit, Error> {
        if txn.db != self.db {
            return Err(Error::Foreign);
        }
        if index <= self.revision {
            return Err(Error::Stale);
        }
        let matched = txn.compare.iter().all(|c| self.matches(c));
        let branch = if matched { txn.success } else { txn.failure };
        let mut puts = Vec::new();
        let mut deletes = Vec::new();
        let (mut count, mut bytes) = (self.count, self.bytes);
        for op in branch {
            let old = self.get(op.key());
            let (key, value) = match op {
                Mutation::Put(k, v) => (k, v),
                Mutation::Delete(_) => {
                    if let Some(e) = old {
                        count -= 1;
                        bytes -= e.size();
                        deletes.push(e.key.clone());
                    }
                    continue;
                }
                Mutation::Add { key, delta, min, max } => {
                    let b = old.ok_or(Error::Counter)?.value.as_ref().try_into().map_err(|_| Error::Counter)?;
                    let n = u64::from_le_bytes(b).checked_add_signed(delta)
                        .filter(|n| (min..=max).contains(n)).ok_or(Error::Counter)?;
                    (key, n.to_le_bytes().to_vec())
                }
            };
            let (key, created, version) = match old {
                Some(e) if e.value.as_ref() == value.as_slice() => continue,
                Some(e) => {
                    bytes -= e.size();
                    // version <= modified < index, including after restore.
                    (e.key.clone(), e.created, e.version + 1)
                }
                None => (Arc::from(key), index, 1),
            };
            let entry = Entry { key, value: Arc::from(value), created, modified: index, version };
            puts.push(entry);
        }
        // Account for removed and replaced rows before additions. The
        // quota applies to the final state, independent of mutation order.
        for e in &puts {
            bytes += e.size();
            if e.created == index {
                count += 1;
            }
        }
        if count > KEYS_MAX || bytes > DATA_MAX {
            return Err(Error::Full);
        }
        let changed = (puts.len() + deletes.len()) as u8;
        if changed != 0 {
            self.history.record(index, &puts, &deletes);
            for k in deletes {
                self.index.delete(&k);
            }
            for entry in puts {
                self.index.put(entry);
            }
            self.revision = index;
            self.count = count;
            self.bytes = bytes;
        }
        Ok(Commit { matched, revision: self.revision, changed })
    }

    fn read(&self, q: Query) -> Result<Page, Error> {
        let mut page = Page { revision: self.revision, entries: Vec::new(), more: false };
        match q {
            Query::Get { db, key } => {
                if db != self.db {
                    return Err(Error::Foreign);
                }
                if let Some(row) = self.get(&key) {
                    page.entries.push(row.clone());
                }
            }
            Query::List { db, prefix, after, revision, limit } => {
                if db != self.db {
                    return Err(Error::Foreign);
                }
                if revision != 0 && revision != self.revision {
                    return Err(Error::Stale);
                }
                let mut size = wire::PAGE_HEADER;
                for row in self.prefix(&prefix, &after) {
                    if page.entries.len() == usize::from(limit) || size + row.size() > REPLY_MAX {
                        page.more = true;
                        break;
                    }
                    size += row.size();
                    page.entries.push(row.clone());
                }
            }
        }
        Ok(page)
    }
}

impl StateMachine for State {
    type Frozen = FrozenState;

    fn apply(&mut self, index: u64, command: &[u8]) -> Vec<u8> {
        wire::commit(Transaction::decode(command).ok_or(Error::Invalid).and_then(|txn| self.commit(index, txn)))
    }

    fn query(&self, query: &[u8]) -> Vec<u8> {
        wire::page(Query::decode(query).ok_or(Error::Invalid).and_then(|q| self.read(q)))
    }

    fn size(&self) -> u64 {
        (SNAP_HEADER + self.bytes) as u64
    }

    fn freeze(&self) -> FrozenState {
        FrozenState::new(self)
    }

    fn restore(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), RestoreError> {
        *self = snapshot::restore(self.db, r)?;
        Ok(())
    }
}
