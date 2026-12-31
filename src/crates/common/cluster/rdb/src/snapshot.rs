//! Canonical RDB1 snapshots. The header and rows have no dependency on
//! page boundaries. A frozen snapshot keeps one immutable root and at most
//! one encoded row, even when the caller takes just one byte at a time.

use alloc::sync::Arc;
use alloc::vec::Vec;
use codec::{Reader, Writer};
use raft::rsm::{Frozen, RestoreError, SnapshotReader};

use crate::{index::Index, wire, Id, State, DATA_MAX, KEYS_MAX, KEY_MAX, ROW_HEADER, SNAP_HEADER, VALUE_MAX};

const MAGIC: &[u8; 4] = b"RDB1";

pub struct FrozenState {
    root: Index,
    page: usize,
    row: usize,
    pending: Writer,
    sent: usize,
}

impl FrozenState {
    pub(super) fn new(state: &State) -> Self {
        let mut pending = Writer::new();
        pending.fixed(MAGIC);
        pending.fixed(&state.db);
        pending.u64(state.revision);
        pending.u32(state.count as u32);
        Self { root: state.index.clone(), page: 0, row: 0, pending, sent: 0 }
    }
}

impl Frozen for FrozenState {
    fn write(&mut self, mut max: usize, out: &mut Vec<u8>) {
        while max != 0 {
            if self.sent == self.pending.buf.len() {
                let Some(entry) = self.root.next(&mut self.page, &mut self.row) else { break };
                self.pending.buf.clear();
                self.sent = 0;
                wire::write_row(&mut self.pending, entry);
            }
            let n = max.min(self.pending.buf.len() - self.sent);
            out.extend_from_slice(&self.pending.buf[self.sent..self.sent + n]);
            self.sent += n;
            max -= n;
        }
    }
}

pub(super) fn restore(db: Id, r: &mut SnapshotReader<'_>) -> Result<State, RestoreError> {
    let bad = RestoreError("invalid RDB snapshot");
    if r.remaining() > (SNAP_HEADER + DATA_MAX) as u64 { return Err(bad); }
    let mut tag = [0; 4];
    let mut id = [0; 16];
    if !r.read_exact(&mut tag) || &tag != MAGIC || !r.read_exact(&mut id) || id != db {
        return Err(RestoreError("RDB snapshot format or identity mismatch"));
    }
    let mut state = State::new(db).ok_or(bad)?;
    state.revision = r.u64().ok_or(bad)?;
    state.history.floor = state.revision;
    state.count = r.u32().ok_or(bad)? as usize;
    state.bytes = r.remaining() as usize;
    if state.count > KEYS_MAX || state.bytes < state.count * (ROW_HEADER + 1) { return Err(bad); }

    let mut previous: Option<Arc<[u8]>> = None;
    let mut buffer = alloc::vec![0; ROW_HEADER + KEY_MAX + VALUE_MAX];
    for _ in 0..state.count {
        if !r.read_exact(&mut buffer[..ROW_HEADER]) { return Err(bad); }
        let mut header = Reader::new(&buffer[..ROW_HEADER]);
        let k = usize::from(header.u16().ok_or(bad)?);
        let v = usize::from(header.u16().ok_or(bad)?);
        let end = ROW_HEADER + k + v;
        if k == 0 || k > KEY_MAX || v > VALUE_MAX || !r.read_exact(&mut buffer[ROW_HEADER..end]) {
            return Err(bad);
        }
        let entry = wire::row(&mut Reader::new(&buffer[..end]), state.revision).ok_or(bad)?;
        if previous.as_ref().is_some_and(|p| *p >= entry.key) { return Err(bad); }
        previous = Some(entry.key.clone());
        state.index.put(entry);
    }
    if r.remaining() != 0 { return Err(bad); }
    Ok(state)
}
