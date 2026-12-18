//! The journal, JBD2's, in its inode. A mount that only reads leaves it as
//! it is: when it holds transactions nobody replayed it is read through
//! (`overlay`), so that a read sees what a replay would leave and nothing is
//! written. A mount that writes replays it first, and then writes through
//! it: every transaction's blocks into the log before anything is written
//! home, the commit block last and forced to the medium, and the blocks
//! written home only by a checkpoint, once each is committed. Its rules,
//! each against a way of losing the filesystem to a crash:
//!
//! - The filesystem says it needs recovery, forced to the medium, before
//!   the log is written at all (the mount sets it); it says so no longer
//!   only once a checkpoint has put everything home and the log is marked
//!   empty (`close`).
//! - The first commit to an empty log writes the journal's superblock with
//!   the log's start first, which the commit's own flush orders.
//! - The features a write uses -- 64bit tags where the filesystem is
//!   64bit, v3 checksums, revokes -- are set, forced, before the first
//!   commit; a copy whose first word is the journal's magic is escaped; a
//!   commit's time never goes back.
//! - Nothing more is written once a write of the journal, of a block's
//!   home or of a superblock fails, or a flush does (`abort`): the journal,
//!   and the filesystem's state, are left for the next mount's replay -- or
//!   e2fsck's -- to settle. A file's data that does not write fails its
//!   call alone (`data.rs`).
//!
//! A call's transactions are not each a commit of their own: each is staged
//! in the running group (`Txn::stage`) -- what every read sees from then
//! on -- and the group goes into the log as one of the journal's
//! transactions (`commit_group`): at a sync, at the unmount, when it is
//! `COMMIT_NS` old, before it would hold more than the journal takes at
//! once, and when an allocation wants the blocks it freed. So the log, its
//! flush and its forced commit block -- what a call cost when it was a
//! commit, a disk's flush of its cache above all -- are paid once for many
//! calls, and a call that returns is on the medium at the group's commit:
//! whoever needs it there sooner syncs. Its rules, each against a way of
//! losing the filesystem to a crash:
//!
//! - A group commits whole or not at all, in the order the groups came,
//!   so a crash leaves the filesystem as some call left it, every call
//!   before it with it.
//! - A block a staged transaction freed is handed out to nobody until the
//!   group commits: the state the journal holds has it still -- a file's
//!   block among them -- and a crash before the commit leaves it that
//!   file's, whatever another had written into it.
//! - The revokes of a group's frees are worked out as it commits, from what
//!   the live log holds then -- not as each transaction freed them, before
//!   a commit may have logged the block.
//! - A checkpoint writes home only what is committed: a staged copy has no
//!   commit block to vouch for it, and the log's start moved past a
//!   transaction whose blocks are not all home would lose it.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use extfmt::features::incompat;
use extfmt::inode::{Inode, S_IFREG};
use extfmt::jbd2::{self, set_be32, set_be64, JournalSuper};
use extfmt::recovery::{self, Plan};
use extfmt::sb::Super;
use extfmt::Map;
use kcore::time::{boot_time_ns, wall_clock_secs};
pub(super) use kcore::trace::CommitWhy;
use kcore::trace::{self, Ext4Commit};
use kcore::klog;

use super::cache::Cache;
use super::io::Io;
use super::source::{self, Source};
use super::txn::{Runs, Txn};

/// Where the newest copy of each home block is, in a journal nobody
/// replayed: its device block, and whether its first word was escaped.
pub type Overlay = BTreeMap<u64, (u64, bool)>;

/// The most blocks one transaction changes: what the journal takes at once
/// is a quarter of it, as Linux has it, and never more than this.
const MAX_TXN: usize = 512;

/// The committed blocks a checkpoint is due at: what memory holds of them.
const PIN_MAX: usize = 1024;

/// The longest a staged transaction waits for its group's commit: Linux's
/// default (`commit=5`).
pub(super) const COMMIT_NS: u64 = 5_000_000_000;

/// The transactions staged since the last commit: what the next commit
/// writes into the log as one of the journal's transactions.
#[derive(Default)]
pub(super) struct Group {
    /// The blocks they freed: free in the bitmaps they staged and in the
    /// counts, and handed out to nobody until the commit.
    pub freed: Runs,
    /// How many blocks `freed` holds.
    pub freed_blocks: u64,
    /// When the first of them was staged: what the group's age is counted
    /// from.
    pub began: Option<u64>,
    /// How many were staged.
    pub txns: u32,
}

/// The fewest blocks a journal written through may have
/// (`JBD2_MIN_JOURNAL_BLOCKS`): what the kernel and e2fsck take.
const MIN_JOURNAL_BLOCKS: u32 = 1024;

/// Where the journal's blocks are on the device: the runs its inode maps
/// them in, joined where one goes on from the last. A journal is a run or a
/// few however long it is, so its map is too -- where one block number a
/// block made a gigabyte's journal two MiB, past what one allocation of the
/// kernel's holds, and its mount refused.
#[derive(Clone, Default)]
pub(super) struct JournalMap {
    /// (first journal block, first device block, blocks), in the journal's
    /// order, each run starting where the one before it ends.
    runs: Vec<(u64, u64, u64)>,
    len: u64,
}

impl JournalMap {
    /// How many blocks the journal has.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// The device block journal block `j` is.
    pub fn get(&self, j: u64) -> Option<u64> {
        if j >= self.len {
            return None;
        }
        let at = self.runs.partition_point(|&(first, _, _)| first <= j);
        let &(first, dev, _) = self.runs.get(at.checked_sub(1)?)?;
        Some(dev + (j - first))
    }

    /// The runs on the device: (first block, blocks).
    pub fn runs(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.runs.iter().map(|&(_, dev, n)| (dev, n))
    }

    pub fn run_count(&self) -> usize {
        self.runs.len()
    }

    /// `n` more of the journal's blocks, from device block `dev` on; false
    /// with no memory for another run.
    fn push(&mut self, dev: u64, n: u64) -> bool {
        match self.runs.last_mut() {
            Some(last) if last.1 + last.2 == dev => last.2 += n,
            _ => {
                if self.runs.try_reserve(1).is_err() {
                    return false;
                }
                self.runs.push((self.len, dev, n));
            }
        }
        self.len += n;
        true
    }
}

/// The journal's blocks on the device: every block of its inode's size,
/// none a hole or unwritten, each inside the filesystem.
pub(super) fn blocks(src: &mut dyn Source, sb: &Super) -> Result<JournalMap, String> {
    let ino = sb.journal_inum();
    let raw = source::inode(src, ino).map_err(|_| format!("the journal's inode {} does not read", ino))?;
    let node = Inode::new(&raw).ok_or("a short journal inode")?;
    if node.file_type() != S_IFREG {
        return Err(format!("the journal's inode {} is not a regular file", ino));
    }
    let bs = src.meta().bs as u64;
    let n = node.size(true).div_ceil(bs);
    if n > u64::from(u32::MAX) || n < 2 {
        return Err(format!("a journal of {} blocks", n));
    }
    let mut out = JournalMap::default();
    let mut l = 0u64;
    while l < n {
        match source::map_any(src, ino, &raw, l) {
            Some(Map::Blocks { block, run }) => {
                let take = run.min(n - l);
                if take == 0 {
                    return Err(String::from("the journal's map does not read"));
                }
                if !out.push(block, take) {
                    return Err(String::from("no memory for the journal's map"));
                }
                l += take;
            }
            Some(Map::Hole { .. }) => return Err(format!("the journal has a hole, or an unwritten run, at {}", l)),
            None => return Err(String::from("the journal's map does not read")),
        }
    }
    Ok(out)
}

/// The journal's superblock, and its block whole, off the device.
fn read_jsb(io: &mut Io, map: &JournalMap) -> Result<(JournalSuper, Vec<u8>), String> {
    let mut buf = vec![0u8; io.bs];
    let at = map.get(0).ok_or_else(|| String::from("a journal of no blocks"))?;
    if !io.read(at, &mut buf) {
        return Err(String::from("the journal's superblock does not read"));
    }
    let jsb = JournalSuper::parse(&buf)?;
    if u64::from(jsb.maxlen()) > map.len() {
        return Err(format!("a journal of {} blocks in an inode of {}", jsb.maxlen(), map.len()));
    }
    Ok((jsb, buf))
}

/// The replay's plan of a journal that has a log, its copies held inside
/// the filesystem and off the journal itself.
fn plan_of(io: &mut Io, map: &JournalMap, jsb: &JournalSuper) -> Result<Plan, String> {
    let bs = io.bs;
    let plan = {
        let mut read = |jb: u32, out: &mut [u8]| match map.get(u64::from(jb)) {
            Some(dev) if io.read(dev, out) => Ok(()),
            _ => Err(format!("journal block {} does not read", jb)),
        };
        recovery::plan(jsb, bs, &mut read)?
    };
    /* The journal's runs by where they are on the device, to look a home
     * up in. */
    let mut runs: Vec<(u64, u64)> = Vec::new();
    runs.try_reserve_exact(map.run_count()).map_err(|_| String::from("no memory for the journal's runs"))?;
    runs.extend(map.runs());
    runs.sort_unstable();
    for w in plan.writes.values() {
        if w.home >= io.blocks {
            return Err(format!("a journal copy for block {}, past the filesystem", w.home));
        }
        let at = runs.partition_point(|&(dev, _)| dev <= w.home);
        if at > 0 && w.home - runs[at - 1].0 < runs[at - 1].1 {
            return Err(format!("a journal copy for block {}, the journal's own", w.home));
        }
        if u64::from(w.log) >= map.len() {
            return Err(format!("a journal copy at journal block {}, past the journal", w.log));
        }
    }
    Ok(plan)
}

/// The overlay of the journal whose blocks are `map`, of the filesystem
/// `sb` describes, for a mount that only reads: empty for a journal with
/// nothing to replay; why not for one that cannot be read through -- a
/// mount then refused, as a replay around it would show the filesystem
/// neither as it was nor as it was to be.
pub(super) fn overlay(io: &mut Io, map: &JournalMap, sb: &Super) -> Result<Overlay, String> {
    let (jsb, _) = read_jsb(io, map)?;
    let needs = sb.incompat() & incompat::RECOVER != 0;
    if jsb.start() != 0 && !needs {
        /* Linux throws such a log away (`jbd2_journal_wipe`): what is on
         * the disk is the filesystem. */
        klog!(0, "ext4: the journal holds a log the filesystem does not say needs replaying: read as it is");
        return Ok(Overlay::new());
    }
    if jsb.errno() != 0 {
        klog!(0, "ext4: the journal recorded error {}", jsb.errno() as i32);
    }
    if jsb.start() == 0 {
        recovery::check_features(&jsb)?;
        return Ok(Overlay::new());
    }
    let plan = plan_of(io, map, &jsb)?;
    if let Some(t) = plan.failed_commit {
        klog!(0, "ext4: journal transaction {} was corrupt: read up to it", t);
    }
    let mut out = Overlay::new();
    for w in plan.writes.values() {
        let copy = map.get(u64::from(w.log))
            .ok_or_else(|| format!("a journal copy at journal block {}, past the journal", w.log))?;
        out.insert(w.home, (copy, w.escaped));
    }
    klog!(0, "ext4: {} transactions in the journal not replayed: read through them, {} blocks", plan.transactions,
        out.len());
    Ok(out)
}

/// What a mount for writing makes of its journal.
pub(super) enum Opened {
    /// Ready to write through; whether a replay wrote anything home.
    Ready(Journal, bool),
    /// To be mounted read-only, for the reason given.
    ReadOnly(String),
}

pub(super) struct Journal {
    /// Journal block to device block.
    pub map: JournalMap,
    jsb: JournalSuper,
    /// The superblock's block as the device has it: what lies past the
    /// superblock in it is kept.
    jsb_block: Vec<u8>,
    first: u32,
    last: u32,
    /// Where the next transaction's first block goes.
    head: u32,
    /// The blocks of the live log, from the superblock's start to the head.
    used: u32,
    next_seq: u32,
    /// Whether the superblock on the device gives the log a start.
    started: bool,
    /// Per home block, the transaction of the live log that holds its
    /// newest copy: what a block freed is revoked for.
    pub in_log: BTreeMap<u64, u32>,
    /// The transactions staged since the last commit.
    pub group: Group,
    pub aborted: bool,
    seed: u32,
    bit64: bool,
    uuid: [u8; 16],
    last_sec: u64,
    pub max_txn: usize,
}

/// The tags a descriptor block holds: the first followed by the journal's
/// UUID, the rest marked as the same, the block's tail after them.
fn tags_per_block(bs: usize) -> usize {
    let room = bs - jbd2::HEADER - jbd2::BLOCK_TAIL;
    1 + (room - 16 - jbd2::TAG_UUID) / 16
}

fn records_per_block(bs: usize, bit64: bool) -> usize {
    (bs - jbd2::REVOKE_HEADER - jbd2::BLOCK_TAIL) / if bit64 { 8 } else { 4 }
}

impl Journal {
    /// The journal of a filesystem mounted for writing, `sb` its superblock
    /// as read: checked, replayed if it holds a log -- its homes written
    /// and the log marked empty -- and its features set for writing,
    /// forced to the medium, before anything is written through it. An
    /// error refuses the mount.
    pub fn open(io: &mut Io, map: JournalMap, sb: &Super) -> Result<Opened, String> {
        let (mut jsb, jsb_block) = read_jsb(io, &map)?;
        let needs = sb.incompat() & incompat::RECOVER != 0;
        if jsb.version() != jbd2::SUPERBLOCK_V2 {
            return Ok(Opened::ReadOnly(String::from("a journal of the first version, which has no features")));
        }
        /* A log written in blocks its superblock does not say would be one
         * no replay -- this one's, e2fsck's, the kernel's -- reads. */
        if jsb.blocksize() as usize != io.bs {
            return Ok(Opened::ReadOnly(format!("a journal of {}-byte blocks in a filesystem of {}", jsb.blocksize(),
                                               io.bs)));
        }
        if jsb.maxlen() < MIN_JOURNAL_BLOCKS {
            return Ok(Opened::ReadOnly(format!("a journal of {} blocks, fewer than the {} one is written through in",
                                               jsb.maxlen(), MIN_JOURNAL_BLOCKS)));
        }
        recovery::check_features(&jsb)?;
        if jsb.errno() != 0 {
            return Ok(Opened::ReadOnly(format!("the journal recorded error {}", jsb.errno() as i32)));
        }
        if jsb.start() != 0 && !needs {
            return Ok(Opened::ReadOnly(String::from(
                "the journal holds a log the filesystem does not say needs replaying (Linux would wipe it)")));
        }
        if jsb.incompat() & jbd2::INCOMPAT_FAST_COMMIT != 0 && jsb.start() != 0 {
            return Err(String::from("a journal of fast commits, not empty"));
        }
        let mut next_seq = jsb.sequence();
        let mut replayed = false;
        if jsb.start() != 0 {
            let plan = plan_of(io, &map, &jsb)?;
            if let Some(t) = plan.failed_commit {
                return Ok(Opened::ReadOnly(format!("journal transaction {} is corrupt (e2fsck should look)", t)));
            }
            replay(io, &map, &plan)?;
            klog!(0, "ext4: the journal replayed: {} transactions, {} blocks", plan.transactions,
                plan.writes.len());
            next_seq = plan.next_sequence;
            replayed = true;
        }
        let mut features = jsb.incompat() | jbd2::INCOMPAT_REVOKE | jbd2::INCOMPAT_CSUM_V3;
        if sb.is_64bit() {
            features |= jbd2::INCOMPAT_64BIT;
        }
        let changed = features != jsb.incompat() || jsb.checksum_type() != jbd2::CHECKSUM_CRC32C;
        jsb.set_incompat(features);
        jsb.set_checksum_type(jbd2::CHECKSUM_CRC32C);
        jsb.set_start(0);
        jsb.set_sequence(next_seq);
        jsb.set_checksum();
        let (first, last) = (jsb.first(), jsb.last());
        let ring = (last - first) as usize;
        let mut j = Journal {
            map,
            seed: jsb.csum_seed(),
            /* What a reader parses a revoke record by: the journal's
             * feature, which may be set where the filesystem is not 64bit. */
            bit64: features & jbd2::INCOMPAT_64BIT != 0,
            uuid: jsb.uuid(),
            jsb,
            jsb_block,
            first,
            last,
            head: first,
            used: 0,
            next_seq,
            started: false,
            in_log: BTreeMap::new(),
            group: Group::default(),
            aborted: false,
            last_sec: 0,
            max_txn: (ring / 4).clamp(1, MAX_TXN),
        };
        if (changed || replayed) && !j.write_jsb(io) {
            return Err(String::from("the journal's superblock does not write"));
        }
        Ok(Opened::Ready(j, replayed))
    }

    fn ring(&self) -> u32 {
        self.last - self.first
    }

    fn next(&self, p: u32) -> u32 {
        if p + 1 >= self.last { self.first } else { p + 1 }
    }

    /// The superblock as it is now, onto the device and past its cache.
    fn write_jsb(&mut self, io: &mut Io) -> bool {
        self.jsb.set_checksum();
        let mut blk = self.jsb_block.clone();
        blk[..jbd2::SB_SIZE].copy_from_slice(self.jsb.raw());
        let Some(at) = self.map.get(0) else { return false };
        if !io.write(at, &blk, true) {
            return false;
        }
        self.jsb_block = blk;
        true
    }

    /// Nothing more is to be written: said once, and held to by the device
    /// itself (`Io::writable`), which refuses every write and flush from
    /// here on -- whatever a caller goes on to try after a failure it did
    /// not see.
    pub fn abort(&mut self, io: &mut Io, why: &str) {
        if !self.aborted {
            klog!(0, "ext4: the journal is aborted: {}; nothing more is written, and the filesystem is left for a \
                       replay", why);
        }
        self.aborted = true;
        io.writable = false;
    }

    /// The blocks a transaction of `copies` blocks and `revokes` revoked
    /// takes in the log, its commit block among them.
    fn blocks_for(&self, bs: usize, copies: usize, revokes: usize) -> usize {
        copies.div_ceil(tags_per_block(bs)) + copies + revokes.div_ceil(records_per_block(bs, self.bit64)) + 1
    }

    /// The log empty -- its start 0, the next transaction's sequence kept --
    /// once the group has committed and a checkpoint has put everything
    /// home: what a clean unmount leaves.
    pub fn close(&mut self, io: &mut Io, cache: &mut Cache) -> bool {
        /* The superblock written once, empty: a crash before it replays
         * only what is home already. */
        if self.aborted || !commit_group(io, cache, self, CommitWhy::Unmount) || !write_home(io, cache, self, false) {
            return false;
        }
        self.jsb.set_start(0);
        self.jsb.set_sequence(self.next_seq);
        if !self.write_jsb(io) {
            self.abort(io, "the journal's superblock does not write");
            return false;
        }
        self.started = false;
        true
    }

    pub fn info(&self) -> (u32, u32, u32) {
        (self.used, self.ring(), self.next_seq)
    }
}

/// The plan's copies written home -- the newest of each, which is all the
/// plan keeps -- and flushed.
fn replay(io: &mut Io, map: &JournalMap, plan: &Plan) -> Result<(), String> {
    let mut buf = vec![0u8; io.bs];
    for w in plan.writes.values() {
        let Some(at) = map.get(u64::from(w.log)) else {
            return Err(format!("journal block {} is past the journal", w.log));
        };
        if !io.read(at, &mut buf) {
            return Err(format!("journal block {} does not read", w.log));
        }
        if w.escaped {
            buf[..4].copy_from_slice(&jbd2::MAGIC.to_be_bytes());
        }
        if !io.write(w.home, &buf, false) {
            return Err(format!("block {} does not write in the replay", w.home));
        }
    }
    if !io.flush() {
        return Err(String::from("the device does not flush after the replay"));
    }
    Ok(())
}

/// Everything committed written home, and the log's start moved past it:
/// the live log empty. False, and the journal aborted, when a write fails
/// -- what is pinned stays pinned, the only copy the reads have.
pub(super) fn checkpoint(io: &mut Io, cache: &mut Cache, jnl: &mut Journal) -> bool {
    write_home(io, cache, jnl, true)
}

/// `checkpoint`, the log's start moved in the journal's superblock only
/// with `restart`: without, its caller writes the superblock (`close`).
fn write_home(io: &mut Io, cache: &mut Cache, jnl: &mut Journal, restart: bool) -> bool {
    if jnl.aborted {
        return false;
    }
    if jnl.used == 0 && cache.pinned_len() == 0 {
        return true;
    }
    for (&b, data) in cache.pinned() {
        if !io.write(b, data, false) {
            jnl.abort(io, "a checkpoint's write home failed");
            return false;
        }
    }
    if !io.flush() {
        jnl.abort(io, "the device does not flush a checkpoint");
        return false;
    }
    if restart && jnl.started {
        jnl.jsb.set_start(jnl.head);
        jnl.jsb.set_sequence(jnl.next_seq);
        if !jnl.write_jsb(io) {
            jnl.abort(io, "the journal's superblock does not write");
            return false;
        }
    }
    cache.settle();
    jnl.used = 0;
    jnl.in_log.clear();
    true
}

/// What a commit did, for its `ext4_commit` record: whether it wrote the log
/// at all, the journal's blocks it took, and the time its checkpoints took
/// -- measured only while the event is on.
#[derive(Default)]
struct CommitStat {
    timed: bool,
    wrote: bool,
    blocks: u32,
    checkpoint_ns: u64,
}

/// `checkpoint`, its time added to `stat`'s when it is timed.
fn checkpoint_timed(io: &mut Io, cache: &mut Cache, jnl: &mut Journal, stat: &mut CommitStat) -> bool {
    if !stat.timed {
        return checkpoint(io, cache, jnl);
    }
    let began = boot_time_ns();
    let ok = checkpoint(io, cache, jnl);
    stat.checkpoint_ns = stat.checkpoint_ns.saturating_add(boot_time_ns().saturating_sub(began));
    ok
}

/// Nanoseconds as a trace record's field holds them: `u32::MAX` for that or
/// more.
fn ns_field(ns: u64) -> u32 {
    u32::try_from(ns).unwrap_or(u32::MAX)
}

/// A copy of a block for the log: its first word escaped where it is the
/// journal's magic, and whether it was.
fn log_copy(b: u64, data: &[u8]) -> (u64, Vec<u8>, bool) {
    let mut c = data.to_vec();
    let escaped = jbd2::be32(&c, 0) == jbd2::MAGIC;
    if escaped {
        c[..4].fill(0);
    }
    (b, c, escaped)
}

/// The blocks of `freed` the live log holds a copy of: what a commit that
/// frees them revokes, so that no replay writes that copy over whatever
/// the block becomes. Worked out as the commit is written, from what the
/// log holds then: a block freed by a transaction staged before a commit
/// that logged it is revoked by the next.
fn revokes_of(jnl: &Journal, freed: &[&Runs]) -> Vec<u64> {
    let mut out = BTreeSet::new();
    for runs in freed {
        for (start, end) in runs.iter() {
            out.extend(jnl.in_log.range(start..end).map(|(&b, _)| b));
        }
    }
    out.into_iter().collect()
}

/// Blocks `freed`, their freeing committed: no committed copy of them kept
/// for a checkpoint to write over whatever they become, and none of them
/// said to be in the live log -- nothing to revoke from here on.
fn release(cache: &mut Cache, jnl: &mut Journal, freed: &Runs) {
    for (start, end) in freed.iter() {
        cache.unpin_range(start, end);
        let logged: Vec<u64> = jnl.in_log.range(start..end).map(|(&b, _)| b).collect();
        for b in logged {
            jnl.in_log.remove(&b);
        }
    }
}

/// `copies` and the revokes of `revokes` written into the log as the next
/// transaction: revoke blocks, descriptors and copies, flushed, then the
/// commit block forced to the medium -- a checkpoint first where the log
/// has no room for them, and the log's start into the journal's superblock
/// first where it was empty. Its sequence; None, and the journal aborted,
/// when a write fails -- and for one of more blocks than the ring holds,
/// which nothing makes (a transaction, and a group, keep to `max_txn`): its
/// transactions are lost, and that is not to pass in silence.
fn write_log(io: &mut Io, cache: &mut Cache, jnl: &mut Journal, copies: &[(u64, Vec<u8>, bool)], revokes: &[u64],
             stat: &mut CommitStat) -> Option<u32> {
    let bs = io.bs;
    let n = jnl.blocks_for(bs, copies.len(), revokes.len());
    if n >= jnl.ring() as usize {
        let why = format!("a commit of {} blocks, more than the journal's {} hold", n, jnl.ring());
        jnl.abort(io, &why);
        return None;
    }
    stat.blocks = u32::try_from(n).unwrap_or(u32::MAX);
    if n >= (jnl.ring() - jnl.used) as usize && !checkpoint_timed(io, cache, jnl, stat) {
        return None;
    }
    stat.wrote = true;
    let seq = jnl.next_seq;
    if !jnl.started {
        /* The log begins here: the superblock says so before the commit
         * block can be on the medium. */
        jnl.jsb.set_start(jnl.head);
        jnl.jsb.set_sequence(seq);
        if !jnl.write_jsb(io) {
            jnl.abort(io, "the journal's superblock does not write");
            return None;
        }
        jnl.started = true;
    }
    let mut pos = jnl.head;
    let mut blk = vec![0u8; bs];
    let header = |blk: &mut [u8], kind: u32| {
        blk.fill(0);
        set_be32(blk, 0, jbd2::MAGIC);
        set_be32(blk, 4, kind);
        set_be32(blk, 8, seq);
    };
    let width = if jnl.bit64 { 8 } else { 4 };
    for chunk in revokes.chunks(records_per_block(bs, jnl.bit64)) {
        header(&mut blk, jbd2::REVOKE_BLOCK);
        set_be32(&mut blk, jbd2::R_COUNT, (jbd2::REVOKE_HEADER + chunk.len() * width) as u32);
        for (k, &b) in chunk.iter().enumerate() {
            let at = jbd2::REVOKE_HEADER + k * width;
            if jnl.bit64 { set_be64(&mut blk, at, b) } else { set_be32(&mut blk, at, b as u32) }
        }
        let c = jbd2::block_tail_csum(jnl.seed, &blk).unwrap_or(0);
        set_be32(&mut blk, bs - jbd2::BLOCK_TAIL, c);
        if !jnl.map.get(u64::from(pos)).is_some_and(|at| io.write(at, &blk, false)) {
            jnl.abort(io, "a revoke block does not write");
            return None;
        }
        pos = jnl.next(pos);
    }
    for chunk in copies.chunks(tags_per_block(bs)) {
        header(&mut blk, jbd2::DESCRIPTOR_BLOCK);
        let mut at = jbd2::HEADER;
        for (k, (home, copy, escaped)) in chunk.iter().enumerate() {
            let mut flags = if *escaped { jbd2::FLAG_ESCAPE } else { 0 };
            if k > 0 {
                flags |= jbd2::FLAG_SAME_UUID;
            }
            if k + 1 == chunk.len() {
                flags |= jbd2::FLAG_LAST_TAG;
            }
            set_be32(&mut blk, at, *home as u32);
            set_be32(&mut blk, at + 4, flags);
            set_be32(&mut blk, at + 8, (*home >> 32) as u32);
            set_be32(&mut blk, at + 12, jbd2::copy_csum(jnl.seed, seq, copy));
            at += 16;
            if k == 0 {
                blk[at..at + jbd2::TAG_UUID].copy_from_slice(&jnl.uuid);
                at += jbd2::TAG_UUID;
            }
        }
        let c = jbd2::block_tail_csum(jnl.seed, &blk).unwrap_or(0);
        set_be32(&mut blk, bs - jbd2::BLOCK_TAIL, c);
        if !jnl.map.get(u64::from(pos)).is_some_and(|at| io.write(at, &blk, false)) {
            jnl.abort(io, "a descriptor block does not write");
            return None;
        }
        pos = jnl.next(pos);
        for (_, copy, _) in chunk {
            if !jnl.map.get(u64::from(pos)).is_some_and(|at| io.write(at, copy, false)) {
                jnl.abort(io, "a block's copy does not write to the journal");
                return None;
            }
            pos = jnl.next(pos);
        }
    }
    /* What the calls wrote in place before this -- a file's data -- on the
     * medium with the log, before the commit block that says the log is
     * whole (data=ordered). */
    if !io.flush() {
        jnl.abort(io, "the device does not flush a transaction");
        return None;
    }
    header(&mut blk, jbd2::COMMIT_BLOCK);
    let sec = wall_clock_secs().max(jnl.last_sec);
    set_be64(&mut blk, jbd2::H_COMMIT_SEC, sec);
    let c = jbd2::commit_csum(jnl.seed, &blk).unwrap_or(0);
    set_be32(&mut blk, jbd2::H_CHKSUM, c);
    if !jnl.map.get(u64::from(pos)).is_some_and(|at| io.write(at, &blk, true)) {
        jnl.abort(io, "a commit block does not write");
        return None;
    }
    pos = jnl.next(pos);
    jnl.last_sec = sec;
    jnl.head = pos;
    jnl.used += n as u32;
    jnl.next_seq = seq.wrapping_add(1);
    Some(seq)
}

/// After a commit: a checkpoint, where more is held in memory than
/// `PIN_MAX` or the log is half full. Committed whatever comes of it: a
/// checkpoint that fails aborts the journal for the calls after this one.
fn after_commit(io: &mut Io, cache: &mut Cache, jnl: &mut Journal, stat: &mut CommitStat) {
    if cache.pinned_len() > PIN_MAX || jnl.used > jnl.ring() / 2 {
        checkpoint_timed(io, cache, jnl, stat);
    }
}

/// A commit's `ext4_commit` record -- why it was made, and of how many
/// transactions: one that wrote the log, or failed; one of nothing is none.
fn commit_record(seq: u32, began: u64, stat: &CommitStat, ok: bool, why: CommitWhy, txns: u32) {
    if stat.timed && (stat.wrote || !ok) {
        trace::emit(&Ext4Commit {
            seq,
            blocks: stat.blocks,
            ns: ns_field(boot_time_ns().saturating_sub(began)),
            checkpoint_ns: ns_field(stat.checkpoint_ns),
            pid: trace::pid(),
            ok: u8::from(ok),
            why: why as u8,
            txns: u16::try_from(txns).unwrap_or(u16::MAX),
        });
    }
}

/// The group committed: its staged copies and the revokes of what it freed
/// written into the log as one transaction, flushed, the commit block
/// forced -- and only then are the staged copies the committed ones, and
/// what it freed free to hand out. True with nothing staged; false, and
/// the journal aborted, when a write fails: what was staged is then lost,
/// left for the replay of what was committed before it. `why` says why now,
/// for its `ext4_commit` record.
pub(super) fn commit_group(io: &mut Io, cache: &mut Cache, jnl: &mut Journal, why: CommitWhy) -> bool {
    if jnl.aborted {
        return false;
    }
    if cache.staged_len() == 0 && jnl.group.freed.is_empty() {
        jnl.group = Group::default();
        return true;
    }
    let mut stat = CommitStat { timed: trace::on::<Ext4Commit>(), ..CommitStat::default() };
    let began = if stat.timed { boot_time_ns() } else { 0 };
    let (seq, txns) = (jnl.next_seq, jnl.group.txns);
    let copies: Vec<(u64, Vec<u8>, bool)> = cache.staged().map(|(&b, data)| log_copy(b, data)).collect();
    let revokes = revokes_of(jnl, &[&jnl.group.freed]);
    let ok = match write_log(io, cache, jnl, &copies, &revokes, &mut stat) {
        Some(seq) => {
            for b in cache.commit_staged() {
                jnl.in_log.insert(b, seq);
            }
            let group = core::mem::take(&mut jnl.group);
            release(cache, jnl, &group.freed);
            after_commit(io, cache, jnl, &mut stat);
            true
        }
        None => false,
    };
    commit_record(seq, began, &stat, ok, why, txns);
    ok
}

impl Txn<'_> {
    /// Into the running group, for its commit to put on the medium: sealed,
    /// and then what the reads see -- its copies staged, what it freed out
    /// of everyone's reach until the group commits. A group it would make
    /// bigger than the journal takes at once is committed first, without
    /// it. Where nothing would commit the group later -- no task commits it
    /// (`committer::running`) -- or it is `COMMIT_NS` old, the group is
    /// committed with it at once, and this transaction is what the reads see
    /// only once its commit block is on the medium. False with nothing of it
    /// changed in memory: refused (sealed wrong), or a commit's write failed
    /// and the journal is aborted.
    pub fn stage(mut self) -> bool {
        if self.jnl.aborted {
            klog!(0, "ext4: the journal is aborted: nothing is committed");
            return false;
        }
        if self.dirty.is_empty() && self.freed.is_empty() {
            return true;
        }
        if !self.seal() {
            return false;
        }
        let fresh = self.dirty.keys().filter(|&&b| !self.cache.is_staged(b)).count();
        if self.cache.staged_len() + fresh > self.jnl.max_txn {
            /* The old group can be durable even though its checkpoint
             * aborted the journal. This transaction was outside it. */
            if !commit_group(self.io, self.cache, self.jnl, CommitWhy::Full) || self.jnl.aborted {
                return false;
            }
        }
        let now = boot_time_ns();
        if !crate::committer::running() {
            return self.commit_with_group(CommitWhy::Alone);
        }
        if self.jnl.group.began.is_some_and(|t| now.saturating_sub(t) >= COMMIT_NS) {
            return self.commit_with_group(CommitWhy::Age);
        }
        self.apply(None);
        let group = &mut self.jnl.group;
        group.began.get_or_insert(now);
        group.txns = group.txns.saturating_add(1);
        true
    }

    /// The group and this transaction committed as one: the group's staged
    /// copies but those this one freed, this one's over them, and the
    /// revokes of what both freed -- this one what the reads see only once
    /// the commit block is on the medium.
    fn commit_with_group(&mut self, why: CommitWhy) -> bool {
        let mut stat = CommitStat { timed: trace::on::<Ext4Commit>(), ..CommitStat::default() };
        let began = if stat.timed { boot_time_ns() } else { 0 };
        let (seq, txns) = (self.jnl.next_seq, self.jnl.group.txns.saturating_add(1));
        let mut copies: Vec<(u64, Vec<u8>, bool)> = self.cache.staged()
            .filter(|(b, _)| !self.dirty.contains_key(*b) && !self.freed.contains(**b))
            .map(|(&b, data)| log_copy(b, data))
            .collect();
        copies.extend(self.dirty.iter().map(|(&b, d)| log_copy(b, &d.data)));
        copies.sort_unstable_by_key(|c| c.0);
        let revokes = revokes_of(self.jnl, &[&self.jnl.group.freed, &self.freed]);
        let Some(seq) = write_log(self.io, self.cache, self.jnl, &copies, &revokes, &mut stat) else {
            commit_record(seq, began, &stat, false, why, txns);
            return false;
        };
        /* The group's copies the committed ones -- not those of the blocks
         * this one freed, which the log never got -- and what it freed
         * free; then this one's. */
        for (start, end) in self.freed.iter() {
            self.cache.unstage_range(start, end);
        }
        for b in self.cache.commit_staged() {
            self.jnl.in_log.insert(b, seq);
        }
        let group = core::mem::take(&mut self.jnl.group);
        release(self.cache, self.jnl, &group.freed);
        self.apply(Some(seq));
        after_commit(self.io, self.cache, self.jnl, &mut stat);
        commit_record(seq, began, &stat, true, why, txns);
        true
    }

    /// What this transaction changed, into what the reads see: staged in
    /// the group, or -- `logged` -- committed in that transaction of the
    /// journal's, and what it freed released.
    fn apply(&mut self, logged: Option<u32>) {
        let (sb_block, sb_at) = (self.m.sb_block(), self.m.sb_at());
        let (gdt_first, gdt_len) = (self.m.gdt_first(), self.m.gdt_len());
        let dirty = core::mem::take(&mut self.dirty);
        for (b, d) in dirty {
            if b == sb_block {
                if let Ok(s) = Super::parse(&d.data[sb_at..sb_at + extfmt::sb::SIZE]) {
                    self.m.sb = s;
                }
            }
            if b >= gdt_first && b < gdt_first + gdt_len {
                if let Some(blk) = self.m.gdt.get_mut((b - gdt_first) as usize) {
                    blk.copy_from_slice(&d.data);
                }
            }
            match logged {
                Some(seq) => {
                    self.jnl.in_log.insert(b, seq);
                    self.cache.pin(b, d.data);
                }
                None => self.cache.stage(b, d.data),
            }
        }
        let freed = core::mem::take(&mut self.freed);
        match logged {
            Some(_) => release(self.cache, self.jnl, &freed),
            None => {
                for (start, end) in freed.iter() {
                    self.cache.unstage_range(start, end);
                    self.jnl.group.freed.insert(start, end);
                    self.jnl.group.freed_blocks += end - start;
                }
            }
        }
        /* Free in the groups' counts from here on, as `df` says it, though
         * a block freed in the group goes to nobody until it commits. */
        self.m.free_blocks = self.m.free_blocks.saturating_sub(self.allocated) + freed.blocks();
    }
}
