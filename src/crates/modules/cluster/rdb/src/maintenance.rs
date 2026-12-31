//! Work is limited per Raft turn. Rejected proposals are safe to retry
//! from another pass over applied state, including after leader transfer.

use mgmtwire::{Limits, Value};
use rdb::{lease::Clock, retention::Sweep, State, Transaction};

pub const KEEP: usize = 512;

#[derive(Default)]
pub struct Maintenance {
    term: u64,
    clock: Clock,
    receipts: Sweep,
    lease_due: u64,
    sweep_due: u64,
}

impl Maintenance {
    pub fn poll(&mut self, state: &State, control: bool, term: u64, now: u64) -> Option<Transaction> {
        if term != self.term {
            *self = Self { term, ..Self::default() };
        }
        if now >= self.lease_due {
            self.lease_due = now.saturating_add(250);
            if let Some(tx) = self.clock.poll(state, term, now) { return Some(tx); }
        }
        if !control || now < self.sweep_due { return None; }
        let (done, tx) = self.receipts.step(state, b"operations/", KEEP, |e| {
            mgmtwire::json::parse(&e.value, &Limits::PARAMS).ok().is_some_and(|doc|
                doc.get("complete").and_then(Value::as_bool) == Some(true))
        });
        self.sweep_due = now.saturating_add(if done { 30_000 } else { 100 });
        tx
    }
}
