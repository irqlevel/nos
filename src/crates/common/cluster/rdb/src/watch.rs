//! Bounded invalidations for a confirmed State. Keep keys, never old values.
//! A restored snapshot starts a new window at its own revision.

use alloc::{collections::VecDeque, sync::Arc, vec::Vec};

use crate::{Entry, State, OPS_MAX};

const REVISIONS: usize = 256;
const EVENTS: usize = 2048;

#[derive(Clone, Debug)]
pub struct Change {
    pub key: Arc<[u8]>,
    pub deleted: bool,
}

#[derive(Clone, Debug)]
pub struct Batch {
    pub revision: u64,
    pub changes: Vec<Change>,
}

#[derive(Debug)]
pub struct Updates {
    /// Resume strictly after this revision, even on an empty page.
    pub revision: u64,
    pub batches: Vec<Batch>,
    pub more: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CursorError {
    Compacted,
    Future,
}

#[derive(Clone, Default)]
pub(super) struct History {
    pub floor: u64,
    count: usize,
    batches: Arc<VecDeque<Arc<Batch>>>,
}

impl History {
    pub fn record(&mut self, revision: u64, puts: &[Entry], deletes: &[Arc<[u8]>]) {
        let changes = puts.iter().map(|e| Change { key: e.key.clone(), deleted: false })
            .chain(deletes.iter().map(|k| Change { key: k.clone(), deleted: true })).collect::<Vec<_>>();
        let batches = Arc::make_mut(&mut self.batches);
        self.count += changes.len();
        while batches.len() >= REVISIONS || self.count > EVENTS {
            let Some(old) = batches.pop_front() else { break };
            self.count -= old.changes.len();
            self.floor = old.revision;
        }
        batches.push_back(Arc::new(Batch { revision, changes }));
    }
}

impl State {
    pub fn watch_floor(&self) -> u64 { self.history.floor }

    /// The caller checks the UUID and obtains a quorum-confirmed view.
    /// A page holds at most OPS_MAX keys and always ends between commits.
    pub fn watch(&self, prefix: &[u8], after: u64) -> Result<Updates, CursorError> {
        if after < self.watch_floor() { return Err(CursorError::Compacted); }
        if after > self.revision { return Err(CursorError::Future); }
        let mut page = Updates { revision: after, batches: Vec::new(), more: false };
        let mut left = OPS_MAX;
        for b in self.history.batches.iter().filter(|b| b.revision > after) {
            let changes = b.changes.iter().filter(|e| e.key.starts_with(prefix)).cloned().collect::<Vec<_>>();
            if changes.len() > left {
                page.more = true;
                break;
            }
            if !changes.is_empty() {
                left -= changes.len();
                page.batches.push(Batch { revision: b.revision, changes });
            }
            page.revision = b.revision;
        }
        Ok(page)
    }
}
