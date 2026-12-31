//! Incremental retention for immutable receipts. Only delete an observed
//! matching row after seeing at least `keep` newer matches in this pass.
//! The caller owns the prefix, selection predicate and cadence.

use alloc::{collections::BTreeSet, sync::Arc, vec::Vec};

use crate::{Compare, Entry, Mutation, State, Transaction};

#[derive(Default)]
pub struct Sweep {
    after: Vec<u8>,
    newest: BTreeSet<(u64, Arc<[u8]>)>,
}

impl Sweep {
    /// Returns (end of pass, optional guarded deletion). An insertion behind
    /// the cursor or a lost proposal is revisited on the next pass.
    pub fn step(&mut self, state: &State, prefix: &[u8], keep: usize, eligible: impl Fn(&Entry) -> bool)
        -> (bool, Option<Transaction>)
    {
        const ROWS: usize = 16;
        let mut tx = Transaction { db: state.id(), compare: Vec::new(), success: Vec::new(), failure: Vec::new() };
        let mut last = None;
        let mut count = 0;
        for row in state.prefix(prefix, &self.after).take(ROWS) {
            last = Some(row.key.clone());
            count += 1;
            if !eligible(row) { continue; }
            self.newest.insert((row.modified, row.key.clone()));
            if self.newest.len() > keep {
                if let Some((revision, key)) = self.newest.pop_first() {
                    tx.compare.push(Compare::Modified(key.to_vec(), revision));
                    tx.success.push(Mutation::Delete(key.to_vec()));
                }
            }
        }
        let done = count < ROWS;
        if done {
            self.after.clear();
            self.newest.clear();
        } else if let Some(key) = last {
            self.after = key.to_vec();
        }
        (done, (!tx.success.is_empty()).then_some(tx))
    }
}
