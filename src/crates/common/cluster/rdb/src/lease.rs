//! Optional lease namespace. Only the leader measures elapsed time. The
//! replicated log contains ordinary conditional writes, never timestamps.
//! Creation revision identifies an incarnation across renewals.

use alloc::{collections::BTreeMap, format, vec, vec::Vec};

use crate::{Compare, Entry, Mutation, State, Transaction};

const COUNT: &[u8] = b"system/lease-count";
const MAX: u64 = 128;
pub const MAX_TTL: u64 = 86400;

fn label(s: &str) -> bool {
    (1..=64).contains(&s.len()) &&
        s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

pub fn key(name: &str) -> Option<Vec<u8>> {
    label(name).then(|| format!("leases/{}", name).into_bytes())
}

fn value(e: &Entry) -> Option<(&str, u64)> {
    let mut parts = core::str::from_utf8(&e.value).ok()?.split(':');
    let owner = parts.next()?;
    let ttl = parts.next()?.parse().ok()?;
    parts.next()?.parse::<u64>().ok()?;
    (parts.next().is_none() && label(owner) && (1..=MAX_TTL).contains(&ttl)).then_some((owner, ttl))
}

fn count(delta: i64) -> Mutation {
    Mutation::Add { key: COUNT.to_vec(), delta, min: 0, max: MAX }
}

/// A zero expected revision grants an absent lease. A renewal must name
/// the latest modification and the original owner. None revokes it.
/// The previous revision in the value makes a renewal a real change.
pub fn change(state: &State, name: &str, owner: &str, expected: u64, ttl: Option<u64>)
    -> Result<Transaction, &'static str>
{
    let key = key(name).ok_or("invalid lease name")?;
    if !label(owner) || ttl.is_some_and(|t| !(1..=MAX_TTL).contains(&t)) {
        return Err("invalid lease owner or TTL");
    }
    let mut compare = vec![Compare::Modified(key.clone(), expected)];
    let mut success = Vec::new();
    if expected == 0 {
        if ttl.is_none() || state.get(&key).is_some() { return Err("lease already held or missing revision"); }
        if state.get(COUNT).is_some() {
            success.push(count(1));
        } else {
            compare.push(Compare::Modified(COUNT.to_vec(), 0));
            success.push(Mutation::Put(COUNT.to_vec(), 1u64.to_le_bytes().to_vec()));
        }
    } else {
        let e = state.get(&key).ok_or("lease expired")?;
        if expected != e.modified || value(e).is_none_or(|(who, _)| who != owner) {
            return Err("lease owner or revision changed");
        }
    }
    if let Some(ttl) = ttl {
        success.push(Mutation::Put(key, format!("{}:{}:{}", owner, ttl, expected).into_bytes()));
    } else {
        success.push(Mutation::Delete(key));
        success.push(count(-1));
    }
    Ok(Transaction { db: state.id(), compare, success, failure: Vec::new() })
}

#[derive(Default)]
pub struct Clock {
    term: u64,
    seen: BTreeMap<Vec<u8>, (u64, u64)>,
}

impl Clock {
    /// Start a full TTL on first observation in this term. The expected
    /// modification revision also guards against ABA after revoke/grant.
    pub fn poll(&mut self, state: &State, term: u64, now_ms: u64) -> Option<Transaction> {
        if self.term != term {
            self.term = term;
            self.seen.clear();
        }
        self.seen.retain(|k, (r, _)| state.get(k).is_some_and(|e| e.modified == *r));
        let mut compare = Vec::new();
        let mut success = Vec::new();
        for e in state.prefix(b"leases/", b"").take(MAX as usize) {
            let Some((_, ttl)) = value(e) else { continue };
            let deadline = match self.seen.get(e.key.as_ref()) {
                Some((_, deadline)) => *deadline,
                None => {
                    let end = now_ms.saturating_add(ttl * 1000);
                    self.seen.insert(e.key.to_vec(), (e.modified, end));
                    end
                }
            };
            if now_ms >= deadline && success.len() < 16 {
                compare.push(Compare::Modified(e.key.to_vec(), e.modified));
                success.push(Mutation::Delete(e.key.to_vec()));
            }
        }
        if success.is_empty() { return None; }
        success.push(count(-(success.len() as i64)));
        Some(Transaction { db: state.id(), compare, success, failure: Vec::new() })
    }
}
