//! The membership a group's leader keeps raft's to: the voters and learners
//! the group's state names, reached a change at a time -- what raftmember
//! does at every turn as the leader, here so that the rule is held by the
//! gate rather than by a kernel's boot.

use crate::types::{ChangeKind, ConfChange, ConfState, NodeId};

/// What the leader does next toward the membership its state names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// This change, proposed.
    Change(ConfChange),
    /// The leader itself is to leave the voters: the lead handed on first
    /// (`RawNode::successors`), whose taker then makes the change.
    HandLead,
    /// Nothing to change now.
    Nothing,
}

/// The next step from `conf` toward `voters` and `learners`, on the leader
/// `me`, in this order:
/// - a member neither names, taken out -- never the leader itself;
/// - the leader itself to leave the voters -- removed, or named a learner:
///   `HandLead` where `can_hand` (a voter that stays is heard from, or a
///   hand-over is on its way); where not, the changes below go on, so that
///   a voter that stays is made rather than the membership kept as it is
///   for good (a group of [a], b added as a learner and a removed at once,
///   stayed on a, which could neither hand the lead on nor make b a voter);
/// - a node named and not a member, added as a learner, whatever it is to
///   be;
/// - the first learner named a voter that has acknowledged an entry and
///   holds the log to within `caught_up` entries of `committed`, made one
///   (`matched` says what a member holds); one not ready holds back the
///   demotions below, but not a later learner that is ready;
/// - a voter named a learner made one -- not the leader, whose own goes by
///   the hand-over above.
pub fn next_change(conf: &ConfState, me: NodeId, voters: &[NodeId], learners: &[NodeId], can_hand: bool,
                   matched: &dyn Fn(NodeId) -> u64, committed: u64, caught_up: u64) -> Next
{
    let named = |n: &NodeId| voters.contains(n) || learners.contains(n);
    let member = |n: &NodeId| conf.voters.contains(n) || conf.learners.contains(n);
    if let Some(&n) = conf.voters.iter().chain(conf.learners.iter()).find(|n| **n != me && !named(n)) {
        return Next::Change(ConfChange { kind: ChangeKind::Remove, node: n });
    }
    if !voters.contains(&me) && can_hand {
        return Next::HandLead;
    }
    if let Some(&n) = voters.iter().chain(learners.iter()).find(|n| !member(n)) {
        return Next::Change(ConfChange { kind: ChangeKind::AddLearner, node: n });
    }
    for &n in voters {
        if !conf.learners.contains(&n) {
            continue;
        }
        let replicated = matched(n);
        /* Zero is also what an unanswered member reports: the allowance for
         * a few entries behind must not turn it into a voter and take away
         * the quorum that works now. */
        if replicated > 0 && replicated.saturating_add(caught_up) >= committed {
            return Next::Change(ConfChange { kind: ChangeKind::AddVoter, node: n });
        }
    }
    if voters.iter().any(|n| conf.learners.contains(n)) {
        /* A demotion waits for a replacement, but an unavailable learner did
         * not keep a later, ready one from being promoted above. */
        return Next::Nothing;
    }
    match learners.iter().find(|n| **n != me && conf.voters.contains(n)) {
        Some(&n) => Next::Change(ConfChange { kind: ChangeKind::AddLearner, node: n }),
        None => Next::Nothing,
    }
}
