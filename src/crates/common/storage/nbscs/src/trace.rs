use alloc::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NbsCsStepStage {
    ZeroStart,
    ZeroDone,
    PutStart,
    PutDone,
    WriteStart,
    WriteDone,
    FlushStart,
    FlushDone,
    CommitStart,
    CommitDone,
    HashStart,
    HashDone,
    ClientQueued,
    ClientOverlap,
    ClientWindow,
    ClientMap,
    ClientMds,
    ClientCs,
    ClientCopy,
    ClientAnswer,
    ClientPiece,
    Cancel,
    CopyWork,
    CopyCheckStart,
    CopyCheckDone,
    CopyCloseStart,
    CopyCloseDone,
    CopySource,
    CopyRefresh,
    CopyFail,
    CopyDone,
    MdsStart,
    MdsDone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NbsClientKind {
    Read,
    Write,
    Flush,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NbsWaitReason {
    Queued,
    Overlap,
    Window,
    Map,
    Mds,
    Cs,
    Copy,
    Answer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NbsCopyStage {
    Work,
    CheckStart,
    CheckDone,
    CloseStart,
    CloseDone,
    Source,
    Refresh,
    Fail,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NbsMdsStage {
    Start,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NbsTurnStage {
    Wait,
    Acquire,
    Release,
}

/// What the caller records of the engine's operations, with no kernel here.
pub trait Trace: Send + Sync {
    fn now(&self) -> u64;
    fn step_enabled(&self) -> bool;
    fn step(&self, volume: u32, chunk: u32, offset: u32, len: u32, stage: NbsCsStepStage, since: u64);
    fn turn_enabled(&self) -> bool;
    fn turn(&self, id: u64, key: u32, alone: bool, stage: NbsTurnStage, since: u64);
    fn client_wait_enabled(&self) -> bool;
    fn client_wait(&self, id: u64, related: u64, chunk: u32, kind: NbsClientKind, reason: NbsWaitReason, since: u64);
    fn client_piece(&self, volume: u32, chunk: u32, op: u32, inside: u32, flags: u32);
    fn copy_enabled(&self) -> bool;
    fn copy(&self, set: u32, chunk: u32, source: u32, count: u32, stage: NbsCopyStage, since: u64);
    fn mds_enabled(&self) -> bool;
    fn mds(&self, id: u64, chunk: u32, stage: NbsMdsStage, since: u64);
}

#[inline]
pub(crate) fn step_since(tracer: Option<&Arc<dyn Trace>>) -> u64 {
    match tracer {
        Some(t) if t.step_enabled() => t.now(),
        _ => 0,
    }
}

#[inline]
pub(crate) fn step(tracer: Option<&Arc<dyn Trace>>, volume: u32, chunk: u32, offset: u32, len: u32,
                   stage: NbsCsStepStage, since: u64) {
    if let Some(t) = tracer.filter(|t| t.step_enabled()) {
        t.step(volume, chunk, offset, len, stage, since);
    }
}

#[inline]
pub(crate) fn turn_since(tracer: Option<&Arc<dyn Trace>>) -> u64 {
    match tracer {
        Some(t) if t.turn_enabled() => t.now(),
        _ => 0,
    }
}

#[inline]
pub(crate) fn turn(tracer: Option<&Arc<dyn Trace>>, id: u64, key: u32, alone: bool, stage: NbsTurnStage, since: u64) {
    if let Some(t) = tracer.filter(|t| t.turn_enabled()) {
        t.turn(id, key, alone, stage, since);
    }
}
