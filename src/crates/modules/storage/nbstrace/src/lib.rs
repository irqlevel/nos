//! NBS's records (`trace on nbs`, docs/tracing.md): a volume's request as
//! its client sends it -- `nbs_req`, and back, `nbs_ans`, or bounced,
//! `nbs_bounce` -- and as a chunk server takes it and answers it,
//! `nbs_cs_req` and `nbs_cs_done`, each naming it by its session's id;
//! storage's stages (`nbs_cs_step`) and turns (`nbs_turn`) within it, including
//! an operation's wait past five seconds, a dropped request, a join copy's
//! stages and an mds check's start and answer.
//!
//! The one place nbswire's requests and answers are said as the kernel's
//! events' values: what a request asks (`NbsOp`, nbswire's `Op`) and what an
//! answer says (`NbsStatus`, done or nbswire's `Refusal`) -- each `match`
//! whole, so that a kind nbswire gains is a build that fails here until it
//! has its name, in this list and the kernel's (kernel/tracepoint.cpp), which
//! every boot holds to each other. Each site records only while its event
//! is on: a request's bytes are read again for its record then, and the
//! chunk server's clock read for its time. Off, a site is the flag's load and
//! a branch where it is called: each test `#[inline]`, what a record takes
//! out of line, `#[cold]`.

#![no_std]
#![forbid(unsafe_code)]

use kcore::ipc::Bounce;
use kcore::time::boot_time_ns;
use kcore::trace::{self, BounceWhy, NbsAns, NbsBounce, NbsCsDone, NbsCsReq, NbsCsStep,
                   NbsCsStepStage as KernelStepStage, NbsOp, NbsReq, NbsStatus, NbsTurn,
                   NbsTurnStage as KernelTurnStage};
use nbscs::{NbsClientKind, NbsCopyStage, NbsCsStepStage, NbsMdsStage, NbsTurnStage, NbsWaitReason};
use nbswire::{Answer, Op, Refusal, Reply, Request};

/// A count in a record's 32 bits: what is past them said as their most.
fn u32_of(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn elapsed(since: u64) -> u32 {
    let ns = if since == 0 { 0 } else { boot_time_ns().saturating_sub(since) };
    u32::try_from(ns).unwrap_or(u32::MAX)
}

/// What a request asks, of which chunk, where in it and how many bytes --
/// a write's, a read's, a pull's or a sum's; a list's first chunk number.
fn op_of(op: &Op<'_>) -> (NbsOp, u32, u32, u32) {
    match op {
        Op::Fence { .. } => (NbsOp::Fence, 0, 0, 0),
        Op::Write { chunk, offset, data, .. } => (NbsOp::Write, chunk.chunk, *offset, u32_of(data.len())),
        Op::Read { chunk, offset, len, .. } => (NbsOp::Read, chunk.chunk, *offset, *len),
        Op::Flush => (NbsOp::Flush, 0, 0, 0),
        Op::Close { chunk, .. } => (NbsOp::Close, chunk.chunk, 0, 0),
        Op::Held { from } => (NbsOp::Held, *from, 0, 0),
        Op::Ping => (NbsOp::Ping, 0, 0, 0),
        Op::Holdings { from, .. } => (NbsOp::Holdings, *from, 0, 0),
        Op::Pull { chunk, offset, len, .. } => (NbsOp::Pull, chunk.chunk, *offset, *len),
        Op::Sums { chunk, offset, len, .. } => (NbsOp::Sums, chunk.chunk, *offset, *len),
        Op::Hashes { chunk, offset, len, .. } => (NbsOp::Sums, chunk.chunk, *offset, *len),
        Op::Scrub { chunk } => (NbsOp::Scrub, chunk.chunk, 0, 0),
        /* The chunk a copy-up makes */
        Op::CopyUp { to, .. } => (NbsOp::CopyUp, to.chunk, 0, 0),
    }
}

/// What an answer says: done, whatever it carries, or why refused.
fn status_of(reply: &Reply<'_>) -> NbsStatus {
    match reply {
        Reply::Refused(why) => refusal(*why),
        _ => NbsStatus::Ok,
    }
}

/// A refusal, by its kind.
fn refusal(why: Refusal) -> NbsStatus {
    match why {
        Refusal::Fenced { .. } => NbsStatus::Fenced,
        Refusal::NotFenced { .. } => NbsStatus::NotFenced,
        Refusal::StaleChunk { .. } => NbsStatus::StaleChunk,
        Refusal::Epoch { .. } => NbsStatus::Epoch,
        Refusal::NoRoom => NbsStatus::NoRoom,
        Refusal::Bad => NbsStatus::Bad,
        Refusal::Failed => NbsStatus::Failed,
        Refusal::Io => NbsStatus::Io,
        Refusal::TooManyFences => NbsStatus::TooManyFences,
        Refusal::NotTheMap => NbsStatus::NotTheMap,
        Refusal::NotHere => NbsStatus::NotHere,
        Refusal::NotAttached => NbsStatus::NotAttached,
        Refusal::Behind { .. } => NbsStatus::Behind,
        Refusal::NoMds => NbsStatus::NoMds,
        Refusal::NotReady => NbsStatus::NotReady,
        Refusal::NotHeld => NbsStatus::NotHeld,
        Refusal::NotTheJoiner => NbsStatus::NotTheJoiner,
    }
}

/// Why ipc gave a message back, as `nbs_bounce` says it.
#[inline]
pub fn bounce_why(why: Bounce) -> BounceWhy {
    match why {
        Bounce::Full => BounceWhy::Full,
        Bounce::Gone => BounceWhy::Gone,
        Bounce::Unsent => BounceWhy::Unsent,
    }
}

/// `nbs_req`: a request sent to chunk server `cs`, its bytes as they go.
#[inline]
pub fn sent(cs: u32, bytes: &[u8]) {
    if trace::on::<NbsReq>() {
        record_sent(cs, bytes);
    }
}

#[cold]
#[inline(never)]
fn record_sent(cs: u32, bytes: &[u8]) {
    let Some((req, _)) = Request::decode_relayed(bytes) else { return };
    let (op, chunk, offset, len) = op_of(&req.op);
    trace::emit(&NbsReq {
        id: req.id,
        volume: req.volume,
        chunk,
        offset,
        len,
        pid: trace::pid(),
        cs: u16::try_from(cs).unwrap_or(u16::MAX),
        op: op as u8,
        _pad: 0,
    });
}

/// `nbs_ans`: an answer back from host `from` -- 0, this one -- its bytes
/// as they came.
#[inline]
pub fn answered(from: u16, bytes: &[u8]) {
    if trace::on::<NbsAns>() {
        record_answered(from, bytes);
    }
}

#[cold]
#[inline(never)]
fn record_answered(from: u16, bytes: &[u8]) {
    let Some(a) = Answer::decode(bytes) else { return };
    trace::emit(&NbsAns {
        id: a.id,
        bytes: u32_of(bytes.len()),
        pid: trace::pid(),
        from,
        status: status_of(&a.reply) as u8,
        _pad: [0; 5],
    });
}

/// `nbs_bounce`: request `id` that never reached its chunk server.
#[inline]
pub fn bounced(id: u64, why: BounceWhy) {
    if trace::on::<NbsBounce>() {
        record_bounced(id, why);
    }
}

#[cold]
#[inline(never)]
fn record_bounced(id: u64, why: BounceWhy) {
    trace::emit(&NbsBounce { id, pid: trace::pid(), why: why as u8, _pad: [0; 3] });
}

/// When a chunk server took a request, for its `nbs_cs_done`'s time: the
/// clock read only while that event is on.
#[inline]
pub fn taking() -> u64 {
    if trace::on::<NbsCsDone>() {
        boot_time_ns()
    } else {
        0
    }
}

/// `nbs_cs_req`: request `req` a chunk server took from host `from`.
#[inline]
pub fn taken(from: u16, req: &Request<'_>) {
    if trace::on::<NbsCsReq>() {
        record_taken(from, req);
    }
}

#[cold]
#[inline(never)]
fn record_taken(from: u16, req: &Request<'_>) {
    let (op, chunk, offset, len) = op_of(&req.op);
    trace::emit(&NbsCsReq {
        id: req.id,
        volume: req.volume,
        chunk,
        offset,
        len,
        pid: trace::pid(),
        from,
        op: op as u8,
        _pad: 0,
    });
}

/// `nbs_cs_done`: the chunk server's answer `reply` to request `req` of
/// host `from`, taken at `since` (`taking`).
#[inline]
pub fn done(from: u16, req: &Request<'_>, reply: &Reply<'_>, since: u64) {
    if trace::on::<NbsCsDone>() {
        record_done(from, req, reply, since);
    }
}

#[cold]
#[inline(never)]
fn record_done(from: u16, req: &Request<'_>, reply: &Reply<'_>, since: u64) {
    let (op, ..) = op_of(&req.op);
    /* Taken before the event was on: no time to say */
    trace::emit(&NbsCsDone {
        id: req.id,
        ns: elapsed(since),
        pid: trace::pid(),
        from,
        op: op as u8,
        status: status_of(reply) as u8,
        _pad: [0; 4],
    });
}

/// `nbs_cs_step`, stage `cancel`: request `req` dropped before its answer.
#[inline]
pub fn cancel(from: u16, req: &Request<'_>) {
    if trace::on::<NbsCsStep>() {
        record_cancel(from, req);
    }
}

#[cold]
#[inline(never)]
fn record_cancel(_from: u16, req: &Request<'_>) {
    let (op, chunk, _, _) = op_of(&req.op);
    trace::emit(&NbsCsStep {
        volume: req.volume,
        chunk,
        offset: u32::try_from(req.id).unwrap_or(u32::MAX),
        len: op as u32,
        ns: 0,
        pid: trace::pid(),
        stage: KernelStepStage::Cancel as u8,
        _pad: [0; 3],
    });
}

/// The chunk server engine's operations, as the kernel's events.
pub struct Tracer;

impl nbscs::Trace for Tracer {
    fn now(&self) -> u64 {
        boot_time_ns()
    }

    fn step_enabled(&self) -> bool {
        trace::on::<NbsCsStep>()
    }

    #[cold]
    fn step(&self, volume: u32, chunk: u32, offset: u32, len: u32, stage: NbsCsStepStage, since: u64) {
        let stage = match stage {
            NbsCsStepStage::ZeroStart => KernelStepStage::ZeroStart,
            NbsCsStepStage::ZeroDone => KernelStepStage::ZeroDone,
            NbsCsStepStage::PutStart => KernelStepStage::PutStart,
            NbsCsStepStage::PutDone => KernelStepStage::PutDone,
            NbsCsStepStage::WriteStart => KernelStepStage::WriteStart,
            NbsCsStepStage::WriteDone => KernelStepStage::WriteDone,
            NbsCsStepStage::FlushStart => KernelStepStage::FlushStart,
            NbsCsStepStage::FlushDone => KernelStepStage::FlushDone,
            NbsCsStepStage::CommitStart => KernelStepStage::CommitStart,
            NbsCsStepStage::CommitDone => KernelStepStage::CommitDone,
            NbsCsStepStage::HashStart => KernelStepStage::HashStart,
            NbsCsStepStage::HashDone => KernelStepStage::HashDone,
            NbsCsStepStage::ClientQueued => KernelStepStage::ClientQueued,
            NbsCsStepStage::ClientOverlap => KernelStepStage::ClientOverlap,
            NbsCsStepStage::ClientWindow => KernelStepStage::ClientWindow,
            NbsCsStepStage::ClientMap => KernelStepStage::ClientMap,
            NbsCsStepStage::ClientMds => KernelStepStage::ClientMds,
            NbsCsStepStage::ClientCs => KernelStepStage::ClientCs,
            NbsCsStepStage::ClientCopy => KernelStepStage::ClientCopy,
            NbsCsStepStage::ClientAnswer => KernelStepStage::ClientAnswer,
            NbsCsStepStage::ClientPiece => KernelStepStage::ClientPiece,
            NbsCsStepStage::Cancel => KernelStepStage::Cancel,
            NbsCsStepStage::CopyWork => KernelStepStage::CopyWork,
            NbsCsStepStage::CopyCheckStart => KernelStepStage::CopyCheckStart,
            NbsCsStepStage::CopyCheckDone => KernelStepStage::CopyCheckDone,
            NbsCsStepStage::CopyCloseStart => KernelStepStage::CopyCloseStart,
            NbsCsStepStage::CopyCloseDone => KernelStepStage::CopyCloseDone,
            NbsCsStepStage::CopySource => KernelStepStage::CopySource,
            NbsCsStepStage::CopyRefresh => KernelStepStage::CopyRefresh,
            NbsCsStepStage::CopyFail => KernelStepStage::CopyFail,
            NbsCsStepStage::CopyDone => KernelStepStage::CopyDone,
            NbsCsStepStage::MdsStart => KernelStepStage::MdsStart,
            NbsCsStepStage::MdsDone => KernelStepStage::MdsDone,
        };
        trace::emit(&NbsCsStep { volume, chunk, offset, len, ns: elapsed(since), pid: trace::pid(), stage: stage as u8,
                                 _pad: [0; 3] });
    }

    fn turn_enabled(&self) -> bool {
        trace::on::<NbsTurn>()
    }

    #[cold]
    fn turn(&self, id: u64, key: u32, alone: bool, stage: NbsTurnStage, since: u64) {
        let stage = match stage {
            NbsTurnStage::Wait => KernelTurnStage::Wait,
            NbsTurnStage::Acquire => KernelTurnStage::Acquire,
            NbsTurnStage::Release => KernelTurnStage::Release,
        };
        trace::emit(&NbsTurn { id, key, alone: u8::from(alone), stage: stage as u8, ns: elapsed(since),
                               pid: trace::pid(), _pad: [0; 2] });
    }

    fn client_wait_enabled(&self) -> bool {
        trace::on::<NbsCsStep>()
    }

    #[cold]
    fn client_wait(&self, id: u64, related: u64, chunk: u32, kind: NbsClientKind, reason: NbsWaitReason, since: u64) {
        let kind = match kind {
            NbsClientKind::Read => NbsOp::Read,
            NbsClientKind::Write => NbsOp::Write,
            NbsClientKind::Flush => NbsOp::Flush,
            NbsClientKind::Close => NbsOp::Close,
        };
        let stage = match reason {
            NbsWaitReason::Queued => KernelStepStage::ClientQueued,
            NbsWaitReason::Overlap => KernelStepStage::ClientOverlap,
            NbsWaitReason::Window => KernelStepStage::ClientWindow,
            NbsWaitReason::Map => KernelStepStage::ClientMap,
            NbsWaitReason::Mds => KernelStepStage::ClientMds,
            NbsWaitReason::Cs => KernelStepStage::ClientCs,
            NbsWaitReason::Copy => KernelStepStage::ClientCopy,
            NbsWaitReason::Answer => KernelStepStage::ClientAnswer,
        };
        trace::emit(&NbsCsStep {
            volume: u32::try_from(related).unwrap_or(u32::MAX),
            chunk,
            offset: u32::try_from(id).unwrap_or(u32::MAX),
            len: kind as u32,
            ns: elapsed(since),
            pid: trace::pid(),
            stage: stage as u8,
            _pad: [0; 3],
        });
    }

    #[cold]
    fn client_piece(&self, volume: u32, chunk: u32, op: u32, inside: u32, flags: u32) {
        trace::emit(&NbsCsStep {
            volume,
            chunk,
            offset: op,
            len: inside,
            ns: flags,
            pid: trace::pid(),
            stage: KernelStepStage::ClientPiece as u8,
            _pad: [0; 3],
        });
    }

    fn copy_enabled(&self) -> bool {
        trace::on::<NbsCsStep>()
    }

    #[cold]
    fn copy(&self, set: u32, chunk: u32, source: u32, count: u32, stage: NbsCopyStage, since: u64) {
        let stage = match stage {
            NbsCopyStage::Work => KernelStepStage::CopyWork,
            NbsCopyStage::CheckStart => KernelStepStage::CopyCheckStart,
            NbsCopyStage::CheckDone => KernelStepStage::CopyCheckDone,
            NbsCopyStage::CloseStart => KernelStepStage::CopyCloseStart,
            NbsCopyStage::CloseDone => KernelStepStage::CopyCloseDone,
            NbsCopyStage::Source => KernelStepStage::CopySource,
            NbsCopyStage::Refresh => KernelStepStage::CopyRefresh,
            NbsCopyStage::Fail => KernelStepStage::CopyFail,
            NbsCopyStage::Done => KernelStepStage::CopyDone,
        };
        trace::emit(&NbsCsStep { volume: set, chunk, offset: source, len: count, ns: elapsed(since), pid: trace::pid(),
                                   stage: stage as u8, _pad: [0; 3] });
    }

    fn mds_enabled(&self) -> bool {
        trace::on::<NbsCsStep>()
    }

    #[cold]
    fn mds(&self, id: u64, chunk: u32, stage: NbsMdsStage, since: u64) {
        let stage = match stage {
            NbsMdsStage::Start => KernelStepStage::MdsStart,
            NbsMdsStage::Done => KernelStepStage::MdsDone,
        };
        trace::emit(&NbsCsStep {
            volume: chunk,
            chunk: u32::try_from(id).unwrap_or(u32::MAX),
            offset: 0,
            len: 0,
            ns: elapsed(since),
            pid: trace::pid(),
            stage: stage as u8,
            _pad: [0; 3],
        });
    }
}
