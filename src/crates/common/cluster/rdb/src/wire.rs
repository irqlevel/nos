//! Versioned, length-bounded messages. Integers are little endian.
//! Decoders consume exactly one complete frame, including the unused branch.

use alloc::sync::Arc;
use alloc::vec::Vec;
use codec::{Reader, Writer};

use crate::{Commit, Compare, Entry, Error, Mutation, Page, Query, Transaction,
            COMMAND_MAX, KEY_MAX, OPS_MAX, PAGE_MAX, REPLY_MAX, VALUE_MAX};

const TXN: &[u8; 4] = b"RDT1";
const QUERY: &[u8; 4] = b"RDQ1";
const COMMIT: &[u8; 4] = b"RDC1";
const PAGE: &[u8; 4] = b"RDP1";
pub(super) const PAGE_HEADER: usize = 4 + 1 + 8 + 1 + 2;

fn bytes(w: &mut Writer, b: &[u8]) {
    w.u16(b.len() as u16);
    w.fixed(b);
}

fn take<'a>(r: &mut Reader<'a>, max: usize) -> Option<&'a [u8]> {
    let n = usize::from(r.u16()?);
    if n > max { return None; }
    r.bytes(n)
}

fn key(r: &mut Reader<'_>) -> Option<Vec<u8>> {
    let b = take(r, KEY_MAX)?;
    (!b.is_empty()).then(|| b.to_vec())
}

fn valid_key(k: &[u8]) -> bool {
    !k.is_empty() && k.len() <= KEY_MAX
}

fn flag(r: &mut Reader<'_>) -> Option<bool> {
    match r.u8()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn count(r: &mut Reader<'_>) -> Option<usize> {
    let n = usize::from(r.u8()?);
    (n <= OPS_MAX).then_some(n)
}

fn unique(branch: &[Mutation]) -> bool {
    // At most 64 keys, no second map or order-dependent semantics.
    branch.iter().enumerate().all(|(i, op)| branch[..i].iter().all(|p| p.key() != op.key()))
}

fn mutations(r: &mut Reader<'_>) -> Option<Vec<Mutation>> {
    let mut ops = Vec::new();
    for _ in 0..count(r)? {
        let tag = r.u8()?;
        let key = key(r)?;
        let op = match tag {
            1 => Mutation::Put(key, take(r, VALUE_MAX)?.to_vec()),
            2 => Mutation::Delete(key),
            3 => {
                let (delta, min, max) = (r.u64()? as i64, r.u64()?, r.u64()?);
                if min > max { return None; }
                Mutation::Add { key, delta, min, max }
            }
            _ => return None,
        };
        ops.push(op);
    }
    unique(&ops).then_some(ops)
}

impl Transaction {
    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.db == [0; 16] || self.compare.len() > OPS_MAX { return None; }
        let mut w = Writer::new();
        w.fixed(TXN);
        w.fixed(&self.db);
        w.u8(self.compare.len() as u8);
        for cmp in &self.compare {
            match cmp {
                Compare::Revision(index) => {
                    w.u8(1);
                    w.u64(*index);
                }
                Compare::Modified(k, index) | Compare::Created(k, index) if valid_key(k) => {
                    let created = matches!(cmp, Compare::Created(..));
                    if created && *index == 0 { return None; }
                    w.u8(if created { 3 } else { 2 });
                    bytes(&mut w, k);
                    w.u64(*index);
                }
                Compare::Value(k, v) if valid_key(k) && v.len() <= VALUE_MAX => {
                    w.u8(4);
                    bytes(&mut w, k);
                    bytes(&mut w, v);
                }
                Compare::Empty(p) if p.len() <= KEY_MAX => {
                    w.u8(5);
                    bytes(&mut w, p);
                }
                _ => return None,
            }
            if w.buf.len() > COMMAND_MAX { return None; }
        }
        for branch in [&self.success, &self.failure] {
            if branch.len() > OPS_MAX || branch.iter().any(|op| !valid_key(op.key())) || !unique(branch) {
                return None;
            }
            w.u8(branch.len() as u8);
            for op in branch {
                match op {
                    Mutation::Put(k, v) if v.len() <= VALUE_MAX => {
                        w.u8(1);
                        bytes(&mut w, k);
                        bytes(&mut w, v);
                    }
                    Mutation::Delete(k) => {
                        w.u8(2);
                        bytes(&mut w, k);
                    }
                    Mutation::Add { key, delta, min, max } if min <= max => {
                        w.u8(3);
                        bytes(&mut w, key);
                        w.u64(*delta as u64);
                        w.u64(*min);
                        w.u64(*max);
                    }
                    _ => return None,
                }
                if w.buf.len() > COMMAND_MAX { return None; }
            }
        }
        (w.buf.len() <= COMMAND_MAX).then_some(w.buf)
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() > COMMAND_MAX { return None; }
        let mut r = Reader::new(data);
        if &r.fixed::<4>()? != TXN { return None; }
        let db = r.fixed()?;
        if db == [0; 16] { return None; }
        let mut compare = Vec::new();
        for _ in 0..count(&mut r)? {
            compare.push(match r.u8()? {
                1 => Compare::Revision(r.u64()?),
                2 => Compare::Modified(key(&mut r)?, r.u64()?),
                3 => {
                    let (key, rev) = (key(&mut r)?, r.u64()?);
                    if rev == 0 { return None; }
                    Compare::Created(key, rev)
                }
                4 => Compare::Value(key(&mut r)?, take(&mut r, VALUE_MAX)?.to_vec()),
                5 => Compare::Empty(take(&mut r, KEY_MAX)?.to_vec()),
                _ => return None,
            });
        }
        let success = mutations(&mut r)?;
        let failure = mutations(&mut r)?;
        r.done().then_some(Self { db, compare, success, failure })
    }
}

impl Query {
    fn valid(&self) -> bool {
        match self {
            Self::Get { db, key } => *db != [0; 16] && valid_key(key),
            Self::List { db, prefix, after, revision, limit } => {
                *db != [0; 16] && prefix.len() <= KEY_MAX && after.len() <= KEY_MAX
                    && (after.is_empty() || (*revision != 0 && after.starts_with(prefix)))
                    && (1..=PAGE_MAX).contains(&usize::from(*limit))
            }
        }
    }

    pub fn encode(&self) -> Option<Vec<u8>> {
        if !self.valid() { return None; }
        let mut w = Writer::new();
        w.fixed(QUERY);
        match self {
            Self::Get { db, key } => {
                w.fixed(db);
                w.u8(1);
                bytes(&mut w, key);
            }
            Self::List { db, prefix, after, revision, limit } => {
                w.fixed(db);
                w.u8(2);
                bytes(&mut w, prefix);
                bytes(&mut w, after);
                w.u64(*revision);
                w.u16(*limit);
            }
        }
        Some(w.buf)
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        let mut r = Reader::new(data);
        if &r.fixed::<4>()? != QUERY { return None; }
        let db = r.fixed()?;
        let q = match r.u8()? {
            1 => Self::Get { db, key: key(&mut r)? },
            2 => Self::List { db, prefix: take(&mut r, KEY_MAX)?.to_vec(), after: take(&mut r, KEY_MAX)?.to_vec(),
                              revision: r.u64()?, limit: r.u16()? },
            _ => return None,
        };
        (r.done() && q.valid()).then_some(q)
    }
}

fn code(error: Error) -> u8 {
    match error {
        Error::Invalid => 1,
        Error::Foreign => 2,
        Error::Stale => 3,
        Error::Counter => 4,
        Error::Full => 5,
    }
}

fn error(code: u8) -> Option<Error> {
    match code {
        1 => Some(Error::Invalid),
        2 => Some(Error::Foreign),
        3 => Some(Error::Stale),
        4 => Some(Error::Counter),
        5 => Some(Error::Full),
        _ => None,
    }
}

pub(super) fn commit(result: Result<Commit, Error>) -> Vec<u8> {
    let mut w = Writer::new();
    w.fixed(COMMIT);
    match result {
        Ok(c) => {
            w.u8(0);
            w.u8(u8::from(c.matched));
            w.u64(c.revision);
            w.u8(c.changed);
        }
        Err(e) => w.u8(code(e)),
    }
    w.buf
}

pub fn decode_commit(data: &[u8]) -> Option<Result<Commit, Error>> {
    let mut r = Reader::new(data);
    if &r.fixed::<4>()? != COMMIT { return None; }
    let reply = match r.u8()? {
        0 => {
            let c = Commit { matched: flag(&mut r)?, revision: r.u64()?, changed: r.u8()? };
            if usize::from(c.changed) > OPS_MAX || (c.changed != 0 && c.revision == 0) { return None; }
            Ok(c)
        }
        n => Err(error(n)?),
    };
    r.done().then_some(reply)
}

pub(super) fn write_row(w: &mut Writer, row: &Entry) {
    w.u16(row.key.len() as u16);
    w.u16(row.value.len() as u16);
    w.u64(row.created);
    w.u64(row.modified);
    w.u64(row.version);
    w.fixed(&row.key);
    w.fixed(&row.value);
}

pub(super) fn row(r: &mut Reader<'_>, revision: u64) -> Option<Entry> {
    let (k, v) = (usize::from(r.u16()?), usize::from(r.u16()?));
    if k == 0 || k > KEY_MAX || v > VALUE_MAX { return None; }
    let (created, modified, version) = (r.u64()?, r.u64()?, r.u64()?);
    if created == 0 || created > modified || modified > revision || version == 0
        || version - 1 > modified - created || (version == 1) != (created == modified) {
        return None;
    }
    Some(Entry { key: Arc::from(r.bytes(k)?), value: Arc::from(r.bytes(v)?), created, modified, version })
}

pub(super) fn page(result: Result<Page, Error>) -> Vec<u8> {
    let mut w = Writer::new();
    w.fixed(PAGE);
    match result {
        Err(e) => w.u8(code(e)),
        Ok(p) => {
            w.u8(0);
            w.u64(p.revision);
            w.u8(u8::from(p.more));
            w.u16(p.entries.len() as u16);
            for entry in &p.entries {
                write_row(&mut w, entry);
            }
        }
    }
    w.buf
}

pub fn decode_page(data: &[u8]) -> Option<Result<Page, Error>> {
    if data.len() > REPLY_MAX { return None; }
    let mut r = Reader::new(data);
    if &r.fixed::<4>()? != PAGE { return None; }
    let code = r.u8()?;
    if code != 0 { return r.done().then_some(Err(error(code)?)); }
    let (revision, more, n) = (r.u64()?, flag(&mut r)?, usize::from(r.u16()?));
    if n > PAGE_MAX || (more && n == 0) { return None; }
    let mut entries = Vec::new();
    for _ in 0..n {
        let e = row(&mut r, revision)?;
        if entries.last().is_some_and(|last: &Entry| last.key >= e.key) { return None; }
        entries.push(e);
    }
    r.done().then_some(Ok(Page { revision, more, entries }))
}
