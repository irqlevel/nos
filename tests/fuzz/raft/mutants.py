#!/usr/bin/env python3
"""Mutants of the raft crate -- and of the cluster's registry, its first user,
NBS's metadata, its second, the members' rules NBS's metadata keeps and the
registry votes by, vnet's state, its third, and the asks a member of any
sends -- the gate must catch: each one rule taken out of
src/crates/common/cluster/raft/src/node.rs (or the file a mutant names), the fuzzer built
over it, and `raft-fuzz gate`
run -- which must fail; and so must the scenario written for that rule, on
its own. The source is put back after each, whatever happens (an exception,
^C, a build that fails), and checked against its hash before the next;
nothing here is piped anywhere, so no SIGPIPE can leave a mutant behind.

Usage: python3 tests/fuzz/raft/mutants.py [name...]
Exit 0 when every mutant was caught, each by its own scenario too; 1 when
one was not.
"""
import hashlib
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
SRC = os.path.join(ROOT, 'src', 'crates', 'common', 'cluster', 'raft', 'src')
# The registry's, the members' and vnetmeta's mutants name their file from SRC.
REGISTRY = os.path.join('..', '..', 'registry', 'src', 'lib.rs')
MEMBERS = os.path.join('..', '..', 'members', 'src', 'lib.rs')
VNETMETA = os.path.join('..', '..', '..', 'net', 'vnetmeta', 'src')
VNET_APPLY = os.path.join(VNETMETA, 'apply.rs')
VNET_LIB = os.path.join(VNETMETA, 'lib.rs')
VNET_DECIDE = os.path.join(VNETMETA, 'decide.rs')
VNET_SNAPSHOT = os.path.join(VNETMETA, 'snapshot.rs')
ASKS = 'asks.rs'
OUT = os.path.join(ROOT, 'out', 'raft-mutants')
BINARY = os.path.join(OUT, 'release', 'raft-fuzz')
# The kernel's vendored crates, for nbsmeta's sha2 (tests/raft-test.py).
VENDOR = os.path.join(ROOT, 'src', 'crates', 'vendor')

# name, what it takes out, the text it changes, what it becomes, and the
# scenario written for that rule.
MUTANTS = [
    ('figure8', 'the figure 8 check: replicas of an earlier term counted',
     'if mci > self.log.committed && self.log.term(mci) == Some(self.term) {',
     'if mci > self.log.committed {',
     'figure8'),
    ('vote_not_persisted', 'a vote not written before it is answered',
     'HardState { term: self.term, vote: self.vote, commit: self.log.committed }',
     'HardState { term: self.term, vote: NONE, commit: self.log.committed }',
     'vote_persisted'),
    ('timer_not_reset_on_vote', 'the election timer not started over by a vote given',
     'self.election_elapsed = 0;\n                self.vote = from;',
     'self.vote = from;',
     'timer_reset_on_vote'),
    ('commit_past_match', 'a follower committing past what its append showed to match',
     'self.log.commit_to(cmp::min(commit, last_new));',
     'self.log.commit_to(commit);',
     'commit_past_match'),
    ('prevote_is_a_vote', 'a PreVote won taken as the election won',
     'Outcome::Won if self.role == Role::PreCandidate => self.campaign_real(false),',
     'Outcome::Won if self.role == Role::PreCandidate => {\n'
     '                        self.term += 1;\n'
     '                        self.vote = self.id;\n'
     '                        self.become_leader();\n'
     '                        self.broadcast_append();\n'
     '                    }',
     'prevote_not_a_vote'),
    ('prev_term_ignored', 'an append taken with its previous entry of another term',
     'if self.log.match_term(prev_index, prev_term) {',
     'if prev_index <= self.log.last_index() {',
     'append_prev_term_mismatch'),
    ('change_before_first_commit', 'the 2015 rule: a change before the leader has committed in its term',
     'if self.log.committed < self.term_start {\n'
     '            return Err(Error::ChangeRefused(Refusal::NotYetCommittedInTerm));\n'
     '        }',
     '',
     'change_before_first_commit'),
    ('read_without_round', 'a read confirmed with no round of heartbeats',
     'if self.membership.voters().len() == 1 && self.membership.is_voter(self.id) {',
     'if true {',
     'stale_leader_read'),
    ('read_fault_ignored', "a term the storage failed to read taken as none, the member going on",
     'match self.storage.term(index) {\n'
     '            Ok(t) => Some(t),\n'
     '            Err(e) => {\n'
     '                self.failed(e);\n'
     '                None\n'
     '            }\n'
     '        }',
     'self.storage.term(index).ok()',
     'storage_fault_vote', 'raft_log.rs'),
    ('read_round_once', 'a round of reads asked by its own heartbeats alone',
     'let newest = self.reads.back().map_or(0, |r| r.round);',
     'let newest = 0;',
     'read_round_lost'),
    ('append_all_or_none', 'an append past the room left dropped whole',
     'let take = new.len().min(usize::try_from(room).unwrap_or(usize::MAX));',
     'let take = if new.len() as u64 > room { 0 } else { new.len() };',
     'partial_append'),
    ('snapshot_copies_tail', 'a snapshot taken that keeps no pieces of the log after it',
     'self.chunks.drain(..whole);',
     'self.chunks.drain(..whole);\n        self.chunks = self.chunks.concat().chunks(4096).map(|c| c.to_vec()).collect();',
     'snapshot_long_tail', 'storage.rs'),
    # The review of 2026-11 (tests/fuzz/raft/src/review2.rs): each rule it added.
    ('snapshot_piece_twice', "a snapshot's answer that says nothing new answered with a piece",
     '        if next == sending.acked {',
     '        if false && next == sending.acked {',
     'snapshot_pieces_bounded'),
    ('snapshot_resend_always', "a snapshot's piece sent again at every heartbeat, moving or not",
     '&& pr.sending.as_mut().is_some_and(|s| !mem::replace(&mut s.moved, false));',
     '&& pr.sending.is_some();',
     'snapshot_pieces_bounded'),
    ('term_below_log_kept', "a member started at a term below its own log's last entry's",
     'let (term, vote) = if last_term > hs.term {',
     'let (term, vote) = if false && last_term > hs.term {',
     'term_behind_log'),
    ('probe_kept_on_match', 'a probe answered with what the leader knew left probing',
     'let probe_answered = pr.state == State::Probe && pr.matched == index;',
     'let probe_answered = false;',
     'probe_leaves_on_match'),
    ('stale_vote_answered_as_vote', "a vote request of a term gone by answered with a vote's no",
     '                Body::Append { .. } | Body::Heartbeat { .. } | Body::Snapshot { .. } | Body::Vote { .. } => {',
     '                Body::Vote { pre, .. } => {\n'
     '                    let pre = *pre;\n'
     '                    self.send(from, Body::VoteResp { pre, granted: false });\n'
     '                }\n'
     '                Body::Append { .. } | Body::Heartbeat { .. } | Body::Snapshot { .. } => {',
     'stale_vote_not_counted'),
    ('regress_not_repaired', 'a member that lost what it acknowledged probed with the same append for good',
     '        if rejected <= self.matched {\n            /* The probe it refused',
     '        if false && rejected <= self.matched {\n            /* The probe it refused',
     'regressed_follower_repaired', 'progress.rs'),
    ('added_voter_unheard', "a voter added in one step counted as not heard from by CheckQuorum's next look",
     '                    pr.recent_active = true;\n                    self.progress.insert(*id, pr);',
     '                    self.progress.insert(*id, pr);',
     'added_voter_heard'),
    ('transfer_unreachable_armed', 'a hand-over armed to a voter not heard from in an election\'s time',
     'if self.progress.get(&to).is_none_or(|p| p.idle >= self.cfg.election_ticks) {',
     'if false && self.progress.get(&to).is_none_or(|p| p.idle >= self.cfg.election_ticks) {',
     'transfer_unreachable_refused'),
    ('read_refusal_dropped', "a follower's read the leader refused dropped, not handed out failed",
     '                    self.push_read_failed(ctx, None);',
     '                    let _ = ctx;',
     'follower_read_refused'),
    ('leader_reads_unbounded', "a leader's reads taken past the room a Ready hands out",
     'if self.waiting_reads.len() + self.reads.len() + self.read_states.len() >= MAX_PENDING_READS {',
     'if self.waiting_reads.len() + self.reads.len() >= MAX_PENDING_READS {',
     'leader_reads_bounded'),
    ('rsm_read_never_aged', 'a read whose request or answer was lost waited for for good',
     'let limit = 4 * u64::from(self.node.config().election_ticks);',
     'let limit = u64::MAX;',
     'rsm_read_lost_fails', 'rsm.rs'),
    ('rsm_confirmed_read_never_aged', 'a confirmed read waiting for its index to be applied kept for good',
     'w.at.is_some_and(|at| ticks.saturating_sub(at) >= limit)',
     'w.at.is_some_and(|at| ticks.saturating_sub(at) >= u64::MAX)',
     'rsm_confirmed_read_ages', 'rsm.rs'),
    ('rsm_install_before_restore', "a leader's snapshot made the whole of the log before the state machine read it",
     '                self.restore(&snap)?;\n'
     '                self.node.storage_mut().apply_snapshot(snap).map_err(|e| self.stop(RsmError::Store(e)))?;',
     '                self.node.storage_mut().apply_snapshot(snap.clone()).map_err(|e| self.stop(RsmError::Store(e)))?;\n'
     '                self.restore(&snap)?;',
     'rsm_snapshot_refused_keeps_store', 'rsm.rs'),
    ('rsm_seq_zero_submitted', 'a command numbered 0 submitted',
     '        if seq == 0 {\n            return Err(RsmError::BadSeq);\n        }\n',
     '',
     'rsm_seq_zero', 'rsm.rs'),
    ('rsm_seq_zero_applied', 'a command numbered 0 in the log answered from its session',
     '                _ if seq == 0 => out.events.push(Event::Stale { client, seq }),\n',
     '',
     'rsm_seq_zero', 'rsm.rs'),
    ('rsm_caught_up_early', 'a member taken for caught up before the log it had committed is applied',
     '        self.applied >= self.start_commit\n',
     '        true\n',
     'rsm_caught_up', 'rsm.rs'),
    ('rsm_sync_always', 'every Ready synced, nothing in it to be durable or not',
     '            if must_sync {\n                self.node.storage_mut().sync()',
     '            if true {\n                self.node.storage_mut().sync()',
     'rsm_sync_when_needed', 'rsm.rs'),
    ('rsm_entries_not_synced', "a Ready's entries not synced before what it sends goes",
     'let mut must_sync = !rd.entries.is_empty();',
     'let mut must_sync = false;',
     'rsm_sync_when_needed', 'rsm.rs'),
    ('rsm_vote_not_synced', "a Ready's vote not synced before it is answered",
     'must_sync |= hs.term != self.written.term || hs.vote != self.written.vote;',
     'must_sync |= false;',
     'rsm_vote_durable', 'rsm.rs'),
    ('log_no_crc', "a log record read whatever its CRC says",
     '|| record_crc(format, seq, at, &p) != crc {',
     '{',
     'log_torn_tail', 'log.rs'),
    ('log_no_seal', 'a segment not synced before the next is begun',
     'if let Some(name) = self.current_name() {\n            self.io(|f| f.sync(&name))?;\n        }\n        let seq',
     'let seq',
     'log_sealed_segments', 'log.rs'),
    ('log_open_not_synced', 'what an open reads -- a cut, a name -- not made the medium\'s before it is used',
     '        for s in self.segments.clone().iter() {\n'
     '            self.io(|f| f.sync(&wal_name(s.seq)))?;\n'
     '        }\n'
     '        if let Some(m) = base {\n'
     '            self.io(|f| f.sync(&snap_name(m.index)))?;\n'
     '        }\n'
     '        self.io(|f| f.sync_dir())?;\n',
     '',
     'log_open_syncs', 'log.rs'),
    ('log_open_forgets_old_snapshot_early', 'an older snapshot removed before what the open read was synced',
     '        for s in self.segments.clone().iter() {\n'
     '            self.io(|f| f.sync(&wal_name(s.seq)))?;\n'
     '        }\n'
     '        if let Some(m) = base {\n'
     '            self.io(|f| f.sync(&snap_name(m.index)))?;\n'
     '        }\n'
     '        self.io(|f| f.sync_dir())?;\n'
     '        let mut removed = false;\n'
     '        for &i in snaps.iter() {\n'
     '            if base.map(|m| m.index) != Some(i) {\n'
     '                self.io(|f| f.remove(&snap_name(i)))?;\n'
     '                removed = true;\n'
     '            }\n'
     '        }\n'
     '        if removed {\n'
     '            self.io(|f| f.sync_dir())?;\n'
     '        }',
     '        let mut removed = false;\n'
     '        for &i in snaps.iter() {\n'
     '            if base.map(|m| m.index) != Some(i) {\n'
     '                self.io(|f| f.remove(&snap_name(i)))?;\n'
     '                removed = true;\n'
     '            }\n'
     '        }\n'
     '        for s in self.segments.clone().iter() {\n'
     '            self.io(|f| f.sync(&wal_name(s.seq)))?;\n'
     '        }\n'
     '        if let Some(m) = base {\n'
     '            self.io(|f| f.sync(&snap_name(m.index)))?;\n'
     '        }\n'
     '        if removed {\n'
     '            self.io(|f| f.sync_dir())?;\n'
     '        }',
     'log_open_keeps_old_snapshot_until_synced', 'log.rs'),
    ('log_open_removals_not_synced', 'snapshots removed by an open with their names not synced away',
     '        if removed {\n'
     '            self.io(|f| f.sync_dir())?;\n'
     '        }\n'
     '        self.mem.set_hard_state(hs);',
     '        self.mem.set_hard_state(hs);',
     'log_open_keeps_old_snapshot_until_synced', 'log.rs'),
    ('log_short_head_kept', "a last segment shorter than its head kept, and written after",
     '        if last && len < HEAD {\n            /* Shorter',
     '        if false && last && len < HEAD {\n            /* Shorter',
     'log_short_head', 'log.rs'),
    ('log_snapshot_not_synced', 'a snapshot renamed before its bytes are on the medium',
     'self.io(|f| f.sync(&tmp))?;\n        self.io(|f| f.rename(&tmp, &name))?;',
     'self.io(|f| f.rename(&tmp, &name))?;',
     'log_snapshot_durable', 'log.rs'),
    ('log_compact_too_far', 'a segment removed that holds entries past the snapshot',
     'if s.seq >= self.marker_seq || (s.seq >= self.reset_seq && s.max_index > index) {',
     'if s.seq >= self.marker_seq {',
     'log_compaction', 'log.rs'),
    ('log_install_keeps_log', "a leader's snapshot not dropping the log before it once read back",
     'if let Some(m) = reset {',
     'if let Some(m) = reset.filter(|_| false) {',
     'log_install_drops_log', 'log.rs'),
    ('log_head_torn_anywhere', "the last segment's synced head that does not check read as a crash as it was begun",
     'let unfinished = last && len <= HEAD;',
     'let unfinished = last;',
     'log_head_refused', 'log.rs'),
    ('log_destroys_before_refusing', 'snapshots the newest marker does not name removed before the log is known whole',
     '        self.fresh = self.segments.is_empty();\n        if self.fresh && !snaps.is_empty() {',
     '        self.fresh = self.segments.is_empty();\n'
     '        for &i in snaps.iter() {\n'
     '            if found.marker.map(|m| m.index) != Some(i) {\n'
     '                let _ = self.files.get_mut().remove(&snap_name(i));\n'
     '            }\n'
     '        }\n'
     '        if self.fresh && !snaps.is_empty() {',
     'log_head_refused', 'log.rs'),
    ('log_snapshot_without_log', 'a snapshot with no segment opened as an empty log',
     '        if self.fresh && !snaps.is_empty() {',
     '        if false && self.fresh && !snaps.is_empty() {',
     'log_snapshot_no_log', 'log.rs'),
    ('log_full_unheld', 'entries taken past the segments a log keeps, opened again',
     '        if self.segments.len() >= MAX_SEGMENTS {\n            return Err(LogError::Full);\n        }\n        let from',
     '        let from',
     'log_full_holds', 'log.rs'),
    ('log_crc_unplaced', "a record's CRC over its length and payload alone, not its place",
     '    if format == WAL_PLACED {',
     '    if false && format == WAL_PLACED {',
     'log_stale_record_not_read', 'log.rs'),
    ('log_index_unbounded', 'a marker past any index a group reaches taken',
     '                    if index >= MAX_TERM_OR_INDEX || term >= MAX_TERM_OR_INDEX {\n'
     '                        return Err(LogError::Corrupt("a marker past',
     '                    if false {\n'
     '                        return Err(LogError::Corrupt("a marker past',
     'log_index_bounds', 'log.rs'),
    ('log_sync_always', 'a sync with nothing written a call of the files all the same',
     '        if !self.unsynced {\n            return Ok(());\n        }\n',
     '',
     'log_sync_needs_writes', 'log.rs'),
    ('rsm_no_dedup', 'a command retried under its number applied again',
     'Some(s) if seq == s.last => {',
     'Some(s) if seq == s.last && false => {',
     'rsm_retry_once', 'rsm.rs'),
    ('rsm_read_before_applied', 'a read served before the member has applied as far as its index',
     'if index > self.applied {\n                break;\n            }\n            let Some',
     'let Some',
     'rsm_read_waits', 'rsm.rs'),
    ('rsm_late_index', 'a snapshot named at the index applied when it is done, not when it was frozen',
     '        match self.node.storage_mut().begin_snapshot(index, conf, out.finish()) {',
     '        let index = self.applied;\n'
     '        let conf = self.node.conf_state_at(index).unwrap_or(conf);\n'
     '        match self.node.storage_mut().begin_snapshot(index, conf, out.finish()) {',
     'rsm_snapshot_frozen', 'rsm.rs'),
    ('rsm_gathered_whole', "a snapshot's pieces gathered all in one call",
     '        for _ in 0..PIECES_A_CALL {',
     '        for _ in 0..usize::MAX {',
     'rsm_snapshot_in_steps', 'rsm.rs'),
    ('rsm_written_whole', "a snapshot's pieces written all in one call",
     'continue_snapshot(PIECES_A_CALL)',
     'continue_snapshot(usize::MAX)',
     'rsm_snapshot_in_steps', 'rsm.rs'),
    ('rsm_snapshot_unbounded', "a snapshot of the member's own gathered past what it may hold",
     'SnapshotBuilder::with_limit(self.node.config().max_snapshot_bytes)',
     'SnapshotBuilder::new()',
     'rsm_snapshot_too_large', 'rsm.rs'),
    ('builder_limit_ignored', "a snapshot's bytes taken past the limit it was made with",
     'if self.len.saturating_add(bytes.len() as u64) > self.limit {',
     'if self.len.saturating_add(bytes.len() as u64) > MAX_SNAPSHOT_BYTES {',
     'rsm_snapshot_too_large', 'types.rs'),
    ('log_snapshot_whole_call', "a snapshot's pieces all written in its first step",
     '        while w.next < total && n < pieces {',
     '        while w.next < total {',
     'log_snapshot_stepped', 'log.rs'),
    ('log_piece_no_crc', "a snapshot's piece sent whatever its CRC says",
     '    if !read_full(files, &name, at + RECORD_HEADER as u64, &mut piece, len).map_err(SnapFault::Io)?\n'
     '        || piece_crc(&piece) != le32(&ph[4..8])\n'
     '    {',
     '    if !read_full(files, &name, at + RECORD_HEADER as u64, &mut piece, len).map_err(SnapFault::Io)?\n'
     '    {',
     'log_snapshot_pieces', 'log.rs'),
    ('log_short_piece_taken', "a snapshot's file with a short piece before its last opened",
     'if plen == 0 || plen > PIECE_MAX || plen as u64 > left || (plen < PIECE_MAX && plen as u64 != left) {',
     'if plen == 0 || plen > PIECE_MAX || plen as u64 > left {',
     'log_snapshot_short_piece', 'log.rs'),
    ('log_given_up_kept', "a snapshot being written kept as a leader's is taken in",
     '        if let Some(w) = self.writing.take() {\n'
     '            self.remove_quietly(&tmp_name(w.meta.index))?;\n'
     '        }\n',
     '',
     'log_snapshot_given_up', 'log.rs'),
    ('node_snapshot_limit_unchecked', 'a snapshot larger than the member may hold taken in, piece by piece',
     '            if total > self.cfg.max_snapshot_bytes {',
     '            if false && total > self.cfg.max_snapshot_bytes {',
     'snapshot_refused_counted'),
    ('node_snapshot_refusal_unsaid', "a follower's refusal of a snapshot not counted by its leader",
     '            pr.become_probe();\n            self.stats.snapshots_rejected += 1;',
     '            pr.become_probe();',
     'snapshot_refused_counted'),
    ('successors_unheard', 'the lead handed on to a voter not heard from in an election\'s time',
     '            .filter(|&id| self.idle_ticks(id).is_some_and(|t| t < election))\n',
     '',
     'successors_heard'),
    ('keep_stuck_without_heir', 'a leader to leave the voters waiting for a voter to hand the lead to, none there',
     '    if !voters.contains(&me) && can_hand {',
     '    if !voters.contains(&me) {',
     'membership_goes_on', 'keep.rs'),
    ('truncate_changes_kept', 'a change written over by a new leader\'s log kept in force',
     '    fn truncate_changes(&mut self, index: u64) {\n        if self.changes.last()',
     '    fn truncate_changes(&mut self, index: u64) {\n        if false && self.changes.last()',
     'change_written_over_undone'),
    ('piece_anywhere', "a snapshot's piece taken wherever it says it goes",
     '        if offset != inc.built.len() {',
     '        if false && offset != inc.built.len() {',
     'piece_at_its_place'),
    ('leader_changes_itself', 'a leader proposing its own removal or demotion',
     '        if cc.node == self.id && cc.kind != ChangeKind::AddVoter {',
     '        if false && cc.node == self.id && cc.kind != ChangeKind::AddVoter {',
     'leader_changes_not_itself'),
    ('no_lease', 'a vote request taken from a member while a leader is heard from',
     'if self.in_lease() && !*transfer {',
     'if false && self.in_lease() && !*transfer {',
     'lease_holds'),
    ('no_check_quorum', 'a leader that hears from no majority staying the leader',
     '            if self.cfg.check_quorum && !self.quorum_active() {',
     '            if false && self.cfg.check_quorum && !self.quorum_active() {',
     'quorum_lost_steps_down'),
    ('timeout_now_at_once', "a hand-over's TimeoutNow sent to a member that does not hold the log",
     'let caught_up = self.progress.get(&to).is_some_and(|p| p.matched == self.log.last_index());',
     'let caught_up = true;',
     'timeout_now_when_caught_up'),
    ('hint_ignored', "a refused append's hint not looked at: the leader probes one entry back a round trip",
     'if hint_term > 0 { self.log.find_conflict_by_term(hint_index, hint_term).0 } else { hint_index };',
     'index.saturating_sub(1);',
     'hint_skips_a_term'),
    ('session_evicted_newest', 'the session used last evicted for a new one, not the least recently used',
     'self.sessions.iter().min_by_key(|(c, s)| (s.used, **c))',
     'self.sessions.iter().max_by_key(|(c, s)| (s.used, **c))',
     'rsm_session_evicted', 'rsm.rs'),
    ('keep_leader_removed_first', 'the leader proposing its own removal, the lead not handed on',
     'conf.voters.iter().chain(conf.learners.iter()).find(|n| **n != me && !named(n))',
     'conf.voters.iter().chain(conf.learners.iter()).find(|n| !named(n))',
     'membership_goes_on', 'keep.rs'),
    ('keep_unanswered_promoted', 'a learner that never acknowledged an entry promoted by the catch-up allowance',
     'if replicated > 0 && replicated.saturating_add(caught_up) >= committed {',
     'if replicated.saturating_add(caught_up) >= committed {',
     'keep_unreachable_learner', 'keep.rs'),
    ('keep_first_lagging_stops', 'the first learner not ready stopping a later ready one being promoted',
     'for &n in voters {',
     'for &n in voters.iter().filter(|n| conf.learners.contains(n)).take(1) {',
     'keep_skips_lagging_learner', 'keep.rs'),
    ('keep_demotes_before_replacement', 'a voter demoted while no learner is ready to replace it',
     '    if voters.iter().any(|n| conf.learners.contains(n)) {\n'
     '        /* A demotion waits for a replacement, but an unavailable learner did\n'
     '         * not keep a later, ready one from being promoted above. */\n'
     '        return Next::Nothing;\n'
     '    }\n',
     '',
     'keep_skips_lagging_learner', 'keep.rs'),
    ('rsm_ctx_reused', "the two context words compared by their sum, an answer to a read before a restart taken for one after",
     'if let Some(asked) = self.asked.remove(&(nonce, rs.ctx)) {',
     'let collision = self.asked.keys().find(|(n, c)| n.wrapping_add(*c) == nonce.wrapping_add(rs.ctx)).copied();\n'
     '                    if let Some(asked) = collision.and_then(|key| self.asked.remove(&key)) {',
     'rsm_read_after_restart', 'rsm.rs'),
    ('rsm_sessions_not_snapshotted', 'the sessions left out of the snapshot',
     'head.extend_from_slice(&(self.sessions.len() as u32).to_le_bytes());\n        if !b.push(&head) {\n            return false;\n        }\n        for (&client, s) in self.sessions.iter() {',
     'head.extend_from_slice(&0u32.to_le_bytes());\n        if !b.push(&head) {\n            return false;\n        }\n        for (&client, s) in self.sessions.iter().take(0) {',
     'rsm_sessions_in_snapshot', 'rsm.rs'),
    # The cluster's registry (src/crates/common/cluster/registry), the crate's first user.
    ('registry_no_expiry', "an invitation kept past its time by the entry's clock",
     'self.invitations.retain(|i| i.expires > now);',
     'self.invitations.retain(|_| true);',
     'registry_expiry', REGISTRY),
    ('registry_token_twice', 'an invitation left open by the join that used it',
     'let inv = self.invitations.remove(at);',
     'let inv = self.invitations[at].clone();',
     'registry_join_once', REGISTRY),
    ('registry_removed_key_back', "a removed host's key taken by an invitation",
     'if self.key_removed(key) {\n                    return Err(Refusal::KeyRemoved);\n                }\n                if *expires <= *now {',
     'if *expires <= *now {',
     'registry_removed_key', REGISTRY),
    ('registry_node_reused', "a removed host's node given to the next host to join",
     'let node = self.next_node;\n                self.next_node += 1;',
     'let node = self.hosts.len() as u64 + 1;',
     'registry_removed_key', REGISTRY),
    ('registry_snapshot_keys_unchecked', 'a snapshot with a key twice taken',
     'if twice || self.key_removed(k) {',
     'if false {',
     'registry_snapshot_rules', REGISTRY),
    ('registry_all_vote', 'every host a voter, none a learner -- the registry not voting by the members\' rule',
     'members::voters(self.hosts.iter().map(|h| h.node))',
     'self.hosts.iter().map(|h| h.node).collect()',
     'registry_voters', REGISTRY),
    ('force_alone_uncommitted', 'recover leaving the changes it appended uncommitted',
     'store.set_hard_state(HardState { term, vote, commit: last })',
     'store.set_hard_state(HardState { term, vote, commit: committed_before })',
     'force_alone_after_loss', 'recover.rs'),
    ('force_alone_voters_only', 'recover taking out the voters and leaving the learners',
     'conf.voters.iter().chain(conf.learners.iter()).copied().filter(|&n| n != me).collect()',
     'conf.voters.iter().copied().filter(|&n| n != me).collect()',
     'force_alone_after_loss', 'recover.rs'),
    ('registry_retired_key_back', 'a key a host dropped taken again',
     'self.removed.iter().any(|r| r.keys.contains(key)) || self.retired.iter().any(|r| r.key == *key)',
     'self.removed.iter().any(|r| r.keys.contains(key))',
     'registry_keys', REGISTRY),
    ('registry_last_key', "a host's last key dropped",
     'if self.hosts[at].keys.len() == 1 {\n                    return Err(Refusal::LastKey);',
     'if false && self.hosts[at].keys.len() == 1 {\n                    return Err(Refusal::LastKey);',
     'registry_keys', REGISTRY),
    ('registry_address_taken', "an address another host has given to a host",
     'if *ip != 0 && self.address_in_use(*ip, *port, Some(at)) {',
     'if false && *ip != 0 && self.address_in_use(*ip, *port, Some(at)) {',
     'registry_addresses', REGISTRY),
    ('registry_port_ignored', "a host's address told from another's by its IP alone, its port not looked at",
     'self.ip == ip && self.port == port',
     'self.ip == ip',
     'registry_ports', REGISTRY),
    # The members' rules (src/crates/common/cluster/members): NBS's metadata
    # keeps its members by them, and its scenarios hold them.
    ('members_removed_back', 'an incarnation removed taken again',
     'if self.id_removed(member) {\n            return Err(Refusal::MemberRemoved);',
     'if false && self.id_removed(member) {\n            return Err(Refusal::MemberRemoved);',
     'nbsmeta_replace', MEMBERS),
    ('members_new_incarnation_taken', "a host's new incarnation taken for its old one",
     'return if m.id == member { Ok(m.id) } else { Err(Refusal::HostIsMember) };',
     'return Ok(m.id);',
     'nbsmeta_replace', MEMBERS),
    ('members_remove_again_refused', 'a remove asked again, once done, refused',
     'return self.removed.iter().rev().find(|r| r.host == host).map(|r| r.id).ok_or(Refusal::NoSuchHost);',
     'return Err(Refusal::NoSuchHost);',
     'nbsmeta_replace', MEMBERS),
    ('members_last_member', "the cluster's last member removed",
     'if self.members.len() == 1 {\n            return Err(Refusal::LastMember);',
     'if false && self.members.len() == 1 {\n            return Err(Refusal::LastMember);',
     'nbsmeta_bounds', MEMBERS),
    ('members_all_vote', 'every member a voter, none a learner',
     'order.take(VOTERS_MAX).collect()',
     'order.collect()',
     'nbsmeta_voters', MEMBERS),
    ('members_snapshot_removed_unchecked', 'a snapshot with a removed member taken',
     'if self.id_removed(m.id) {\n                return Err("a member removed");',
     'if false && self.id_removed(m.id) {\n                return Err("a member removed");',
     'nbsmeta_snapshot_rules', MEMBERS),
    # vnet's state (src/crates/common/net/vnetmeta, plans/vnet.md), the third user.
    ('vnetmeta_port_rebound', "a VM's NIC's port made anew when asked again, not the one there is",
     'if let Some(p) = self.port_of(uuid, nic) {',
     'if let Some(p) = self.port_of(uuid, nic).filter(|_| false) {',
     'vnetmeta_port_once', VNET_APPLY),
    ('vnetmeta_move_unchecked', 'a move taken from a node the port is not on',
     'if p.node != expect {',
     'if false && p.node != expect {',
     'vnetmeta_move_cas', VNET_APPLY),
    ('vnetmeta_move_same_generation', "a move that leaves the port's generation as it was",
     'q.generation = generation;',
     'let _ = generation;',
     'vnetmeta_move_cas', VNET_APPLY),
    ('vnetmeta_vni_reused', "a network's number given again after its network is deleted",
     'let vni = self.next_vni;\n        self.next_vni += 1;',
     'let vni = self.networks.len() as u32 + 1;',
     'vnetmeta_numbers', VNET_APPLY),
    ('vnetmeta_overlap_unchecked', "a network overlapping another's taken",
     'if self.networks.values().any(|n| overlap((n.net, n.prefix), (net, prefix)))',
     'if false',
     'vnetmeta_subnets', VNET_APPLY),
    ('vnetmeta_host_net_allowed', "hv's own 10.0.100.0/24 taken for a network",
     '&& !overlap((net, prefix), (HOST_NET, HOST_PREFIX))',
     '&& true',
     'vnetmeta_subnets', VNET_LIB),
    ('vnetmeta_network_in_use_deleted', 'a network deleted with ports on it',
     'if self.ports.values().any(|p| p.vni == vni) {\n            return Err(Refusal::NetworkInUse);',
     'if false {\n            return Err(Refusal::NetworkInUse);',
     'vnetmeta_subnets', VNET_APPLY),
    ('vnetmeta_cursor_kept', 'an address let go of the next one given: the cursor not moved past the last',
     'net.next = crate::decide::after(net, address);',
     'let _ = address;',
     'vnetmeta_addresses', VNET_APPLY),
    ('vnetmeta_edge_octets', 'an address ending in 0 or 255 given to a port',
     '&& !matches!(address & 0xff, 0 | 0xff)',
     '',
     'vnetmeta_addresses', VNET_LIB),
    ('vnetmeta_public_kept_on_delete', 'a public address left on a deleted port',
     'x.port = 0;\n                public = a;',
     'public = a;',
     'vnetmeta_public', VNET_APPLY),
    ('vnetmeta_two_publics', 'a second public address put on a port',
     'if self.public.values().any(|x| x.port == port && x.address != address) {',
     'if false {',
     'vnetmeta_public', VNET_APPLY),
    ('vnetmeta_network_around_public', 'a network made around a public address',
     '|| self.public.keys().any(|&a| crate::holds(net, prefix, a))',
     '',
     'vnetmeta_public', VNET_APPLY),
    ('vnetmeta_default_deletable', '`default` deleted',
     'if name == DEFAULT_FIREWALL {\n            return Err(Refusal::DefaultKept);',
     'if false {\n            return Err(Refusal::DefaultKept);',
     'vnetmeta_firewalls', VNET_APPLY),
    ('vnetmeta_firewall_cas', "a firewall's rules changed from a revision gone by",
     'if f.revision != revision {\n            return Err(Refusal::Stale);',
     'if false {\n            return Err(Refusal::Stale);',
     'vnetmeta_firewalls', VNET_APPLY),
    ('vnetmeta_firewall_in_use', 'a firewall a port has deleted',
     'if self.ports.values().any(|p| p.firewall == id) {',
     'if false {',
     'vnetmeta_firewalls', VNET_APPLY),
    ('vnetmeta_attach_any_node', 'an attach answered as here on a node the port is not on',
     'if port.node != node {',
     'if false {',
     'vnetmeta_attach', VNET_DECIDE),
    ('vnetmeta_snapshot_addresses_unchecked', 'a snapshot with two ports at one address taken',
     'if !keys.insert((p.uuid, p.nic)) || !addresses.insert((p.vni, p.address)) {',
     'if !keys.insert((p.uuid, p.nic)) || (!addresses.insert((p.vni, p.address)) && false) {',
     'vnetmeta_snapshot_rules', VNET_SNAPSHOT),
    ('vnetmeta_ports_unbounded', 'a port past the 4096 the state keeps',
     'if self.ports.len() >= PORTS_MAX {',
     'if false {',
     'vnetmeta_bounds', VNET_APPLY),
    ('vnetmeta_network_encrypt_ignored', "a network's encryption flag not changed by NetworkEncrypt",
     'n.encrypt = encrypt;',
     'let _ = encrypt;',
     'vnetmeta_network_encrypt', VNET_APPLY),
    ('vnetmeta_network_encrypt_unmoved', "a network's encryption changed without the table's revision moving",
     '            self.moved();\n        }\n        Ok(Answer::Done(u64::from(vni)))',
     '        }\n        Ok(Answer::Done(u64::from(vni)))',
     'vnetmeta_network_encrypt', VNET_APPLY),
    ('vnetmeta_network_encrypt_default_off', "a new network's tunnel encryption off by default",
     'out, encrypt: true, next: net + 2',
     'out, encrypt: false, next: net + 2',
     'vnetmeta_network_encrypt', VNET_APPLY),
    ('vnetmeta_vnm1_encrypt_off', "a VNM1 snapshot's networks read with encryption off",
     '        let encrypt = if magic == OLD_MAGIC {\n            true',
     '        let encrypt = if magic == OLD_MAGIC {\n            false',
     'vnetmeta_network_encrypt', VNET_SNAPSHOT),
    ('asks_resend_new_session', 'an ask sent again to a new leader under a new session: a command in a log twice, '
     'applied twice',
     'for a in self.asks.iter_mut() {\n            a.due = 0;\n        }',
     'for a in self.asks.iter_mut() {\n            a.due = 0;\n            a.client = None;\n        }',
     'asks_once', ASKS),
    ('asks_expired_ignored', 'a try under a session gone not asked again under a new one',
     'if let Some(at) = self.asks.iter().position(|a| a.client == Some(client)) {\n                    let request',
     'if let Some(at) = self.asks.iter().position(|a| false && a.client == Some(client)) {\n                    '
     'let request',
     'asks_expired', ASKS),
    ('asks_unknown_said_not_asked', 'an ask whose command was sent, its time up, told it was never asked',
     'let outcome = if a.sent {',
     'let outcome = if false && a.sent {',
     'asks_unknown', ASKS),
    ('asks_leader_tells_no_outcome', 'the leader that applied a command it took for another member not telling it',
     'self.owed.remove(&client).map(|to| (to, Told::Applied { client, index, answer: answer.clone() }))',
     'self.owed.remove(&client).filter(|_| false).map(|to| (to, Told::Applied { client, index, answer: '
     'answer.clone() }))',
     'asks_told', ASKS),
    ('asks_leader_tells_no_session', 'the leader that made a session another member asked for not telling it',
     'self.registering.remove(&(origin, request)).map(|to| (to, Told::Registered { request, client }))',
     'self.registering.remove(&(origin, request)).filter(|_| false).map(|to| (to, Told::Registered { request, '
     'client }))',
     'asks_told', ASKS),
]


def digest(path):
    with open(path, 'rb') as f:
        return hashlib.sha256(f.read()).hexdigest()


def build():
    return subprocess.run(['cargo', 'build', '--release', '--quiet', '--offline',
                           '--manifest-path', os.path.join(HERE, 'Cargo.toml'),
                           '--target-dir', OUT,
                           '--config', 'source.crates-io.replace-with="vendored-sources"',
                           '--config', 'source.vendored-sources.directory="%s"' % VENDOR], cwd=ROOT,
                          stdout=subprocess.DEVNULL, stderr=subprocess.PIPE).returncode


# A run past this is cut short and counted as failing: a mutant that breaks
# a rule of safety can make a run go on for ever -- a gate in CI would hang,
# which is a failure too -- and what it said by then is kept.
RUN_LIMIT = 600


def run(*args):
    """A run's exit code and its first failing line."""
    p = subprocess.Popen([BINARY] + list(args), cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                         text=True)
    try:
        out, _ = p.communicate(timeout=RUN_LIMIT)
        code = p.returncode
    except subprocess.TimeoutExpired:
        p.kill()
        out, _ = p.communicate()
        code = -1
    lines = out.splitlines()
    first = next((l for l in lines if l.startswith('FAIL')), 'cut short after %d s' % RUN_LIMIT if code == -1 else '')
    return code, first


def main():
    wanted = set(sys.argv[1:])
    tried = 0
    missed = []
    for mutant in MUTANTS:
        name, what, old, new, scenario = mutant[:5]
        path = os.path.join(SRC, mutant[5] if len(mutant) > 5 else 'node.rs')
        if wanted and name not in wanted:
            continue
        with open(path) as f:
            good = f.read()
        good_digest = digest(path)
        tried += 1
        if good.count(old) != 1:
            print('BROKEN: %s -- its text is in %s %d times, not once' % (name, os.path.basename(path), good.count(old)))
            missed.append(name)
            continue
        try:
            with open(path, 'w') as f:
                f.write(good.replace(old, new))
            try:
                if build() != 0:
                    print('BROKEN: %s -- the mutant does not build' % name)
                    missed.append(name)
                    continue
                code, first = run('gate')
                own, own_first = run('scenarios', scenario)
                if code == 0:
                    print('SURVIVED: %s (%s)' % (name, what))
                    missed.append(name)
                elif own == 0:
                    print('CAUGHT, NOT BY ITS SCENARIO: %s -- %s passed; the gate: %s' % (name, scenario, first[:160]))
                    missed.append(name)
                else:
                    print('CAUGHT: %s (%s) -- %s' % (name, what, own_first[:200]))
            finally:
                with open(path, 'w') as f:
                    f.write(good)
        finally:
            with open(path, 'w') as f:
                f.write(good)
            if digest(path) != good_digest:
                sys.exit('%s is not what it was: restore it from git' % path)
    print('%d mutants, %d not caught as they must be%s' % (tried, len(missed), (': ' + ', '.join(missed)) if missed else ''))
    return 1 if missed else 0


if __name__ == '__main__':
    sys.exit(main())
