//! A block driver over two reserved GPT partitions. One sleeping mutex
//! orders batches, maintenance and metadata. Independent commands within
//! a mirror batch may run on both controllers at the same time.

pub(crate) mod port;
mod worker;
mod batch;
mod recovery;
mod bitmap;
use bitmap::Map;
mod admin;
use recovery::Job;

use port::Port;
use worker::Worker;
pub(crate) use worker::{direct, Direct};
use kcore::block::{PinnedIo, SubmitError};
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};
use kcore::cmd::Output;
use kcore::dma::DmaBuffer;
use kcore::consts::NS_PER_SEC;
use kcore::time::boot_time_ns;
use kcore::klog;
use kcore::once::Once;
use batch::Serialized;
use mdraid::{Assembly, Level, Member, BYTES, SECTOR, SUPER};

use crate::{BlockDriver, Disk, PartKind, Piece};

type Result<T> = core::result::Result<T, &'static str>;

// Linux RAID, A19D880F-05FC-4D3B-A006-743F0F84911E in GPT byte order.
pub const KIND: PartKind = PartKind::Gpt([
    0x0f, 0x88, 0x9d, 0xa1, 0xfc, 0x05, 0x3b, 0x4d, 0xa0, 0x06, 0x74, 0x3f, 0x0f, 0x84, 0x91, 0x1e,
]);

const NAMES: [&str; 8] = ["md0", "md1", "md2", "md3", "md4", "md5", "md6", "md7"];
static ARRAYS: [Once<Array>; NAMES.len()] = [const { Once::new() }; NAMES.len()];
static STRICT: AtomicBool = AtomicBool::new(false);
static INCOMPLETE: AtomicBool = AtomicBool::new(false);

pub(crate) fn incomplete() {
    INCOMPLETE.store(true, Ordering::Relaxed);
}

struct Drive {
    port: Port,
    record: Member,
    raw: DmaBuffer,
    active: bool,
}

impl Drive {
    fn persist(&mut self, clean: bool, exclude: bool, map: Option<&Map>) -> bool {
        if self.record.stamp(self.raw.as_mut_slice(), clean, exclude).is_err() { return false; }
        map.is_none_or(|m| m.stamp(self)) && self.save()
    }
}

struct State {
    map: Option<Map>,
    drives: [Option<Drive>; 2],
    job: Option<Job>,
    last: &'static str,
    next_read: usize,
    direct: Option<bool>,
    issued: u64,
    completed: u64,
    writable: bool,
    dirty: bool,
    failed: bool,
}

impl State {
    fn stop(&mut self) -> bool {
        self.failed = true;
        klog!(0, "raid: array failed, I/O stopped");
        false
    }

    fn active(&self) -> usize {
        self.drives.iter().flatten().filter(|d| d.active).count()
    }

    fn health(&self) -> &'static str {
        if self.failed { "failed" } else if self.active() < 2 { "degraded" } else { "healthy" }
    }

    fn transfer_limit(&self) -> usize {
        // Include the rebuild target receiving shadow writes, but do
        // not let a retired member reduce the survivor to page I/O.
        self.drives.iter().flatten().filter(|d| d.active || self.job.is_some())
            .map(|d| d.port.limit()).min().unwrap_or(BYTES)
    }

    /// The caller holds the array mutex until the complete transition is
    /// stable. On a partial metadata write, advance the survivor again to
    /// fence the peer even if its failed command actually reached disk.
    fn persist(&mut self, clean: bool) -> bool {
        let count = self.active();
        let rebuilding = matches!(self.job, Some(Job::Rebuild { .. }));
        if let Some(map) = &mut self.map {
            let Some(events) = self.drives.iter().flatten().find(|d| d.active)
                .and_then(|d| d.record.events.checked_add(1)) else { return self.stop() };
            map.advance(events, count == 1);
        }
        for d in self.drives.iter_mut().flatten().filter(|d| d.active) {
            if !d.persist(clean, count == 1 && !rebuilding, self.map.as_ref()) {
                d.active = false;
                klog!(0, "raid1: {} metadata write failed", d.port.disk.name());
            }
        }
        let left = self.active();
        if left == 0 { return self.stop(); }
        if left < count {
            klog!(0, "raid1: degraded");
            return self.persist(clean);
        }
        self.dirty = !clean;
        if let Some(Job::Rebuild { target, at }) = self.job {
            if let Err(why) = self.checkpoint(target, if clean { at } else { 0 }) {
                self.abandon(why);
                return self.persist(clean);
            }
        }
        true
    }

    /// Submit both writes before waiting on either member. Drain every
    /// accepted command before publishing a membership change.
    fn write_pair(&mut self, sector: u64, buf: &[u8], fua: bool) -> bool {
        if !self.dirty && !self.persist(false) { return false; }
        if !self.intent(sector, buf.len()) { return false; }
        let mut issued = [false; 2];
        for d in self.drives.iter_mut().flatten().filter(|d| d.active) {
            issued[d.record.role] = d.port.begin(d.record.offset + sector, buf, fua);
        }
        self.mirror(false, |d| issued[d.record.role] && d.port.finish(fua))
            && self.shadow(|d| d.port.write(d.record.offset + sector, buf, fua))
    }

    /// For reads try the next role on failure. Writes and flushes must
    /// complete everywhere still in service.
    fn mirror(&mut self, read: bool, mut op: impl FnMut(&mut Drive) -> bool) -> bool {
        let mut lost = false;
        let first = if read { self.next_read } else { 0 };
        for role in [first, 1 - first] {
            let Some(drive) = self.drives[role].as_mut().filter(|d| d.active) else { continue };
            if op(drive) {
                if read {
                    self.next_read = 1 - role;
                    break;
                }
            } else {
                drive.active = false;
                lost = true;
                klog!(0, "raid1: {} I/O error, excluded", drive.port.disk.name());
            }
        }
        if !lost { return true; }
        if self.active() == 0 { return self.stop(); }
        klog!(0, "raid1: degraded, only one member remains");
        // Even a failed read during the read-only generation check must
        // never change metadata. The first write will persist exclusion.
        if !self.writable {
            self.dirty = false;
            return true;
        }
        self.persist(false)
    }

    fn stripes(&mut self, level: Level, mut sector: u64, len: usize,
               mut io: impl FnMut(&mut Port, u64, core::ops::Range<usize>) -> bool) -> bool {
        let mut at = 0;
        while at < len {
            let count = ((len - at) / SECTOR) as u64;
            let Some((role, relative, n)) = level.stripe(sector, count) else { return self.stop() };
            let Some(d) = &mut self.drives[role] else { return self.stop() };
            let end = at + n as usize * SECTOR;
            if n == 0 || !io(&mut d.port, d.record.offset + relative, at..end) {
                klog!(0, "raid0: role {} I/O error at sector {}", role, sector);
                return self.stop();
            }
            sector += n;
            at = end;
        }
        true
    }

    fn flush_data(&mut self) -> bool {
        self.mirror(false, |d| d.port.flush()) && self.shadow(|d| d.port.flush())
    }

    fn flush(&mut self, level: Level) -> bool {
        if self.failed { return false; }
        match level {
            Level::Mirror => self.flush_data() && self.clear_map(),
            Level::Stripe { .. } => self.drives.iter_mut().flatten().all(|d| d.port.flush()) || self.stop(),
        }
    }
}

struct Array {
    id: mdraid::Id,
    index: usize,
    level: Level,
    capacity: u64,
    name: alloc::string::String,
    worker: Worker,
    state: Serialized,
}

/// Filesystems describe batches one page at a time. Keep their order
/// and join only adjacent sectors in adjacent bytes. The device table
/// checked each range against the disk and buffer before dispatch.
fn runs(mut pieces: &[Piece]) -> impl Iterator<Item = (u64, core::ops::Range<usize>)> + '_ {
    core::iter::from_fn(move || {
        let (&first, rest) = pieces.split_first()?;
        pieces = rest;
        let mut len = first.len;
        while let Some((next, rest)) = pieces.split_first() {
            if next.at != first.at + len || next.sector != first.sector + (len / SECTOR) as u64
                || len + next.len > worker::MAX {
                break;
            }
            len += next.len;
            pieces = rest;
        }
        Some((first.sector, first.at..first.at + len))
    })
}

impl BlockDriver for Array {
    fn capacity(&self) -> u64 { self.capacity }
    fn sector_size(&self) -> u64 { SECTOR as u64 }
    fn identity(&self) -> Option<&str> { Some(&self.name) }

    fn is_async(&self) -> bool { self.worker.enabled() }
    fn submit_max(&self) -> usize { worker::MAX }
    fn submit_pinned(&'static self, request: PinnedIo, kick: bool) -> core::result::Result<(), SubmitError> {
        self.worker.submit(request, kick, None)
    }
    fn kick(&'static self) { self.worker.kick(); }

    fn read_pieces(&'static self, base: u64, buf: &mut DmaBuffer, pieces: &[Piece]) -> bool {
        runs(pieces).all(|(sector, range)| self.read(base + sector, &mut buf.as_mut_slice()[range]))
    }

    fn write_pieces(&'static self, base: u64, buf: &DmaBuffer, pieces: &[Piece]) -> bool {
        runs(pieces).all(|(sector, range)| self.write(base + sector, &buf.as_slice()[range], false))
    }

    fn read(&'static self, mut sector: u64, buf: &mut [u8]) -> bool {
        let mut state = self.state.lock();
        if state.failed { return false; }
        for page in buf.chunks_mut(state.transfer_limit()) {
            let ok = match self.level {
                Level::Mirror => state.mirror(true, |d| d.port.read(d.record.offset + sector, page)),
                level => state.stripes(level, sector, page.len(), |port, start, range| {
                    port.read(start, &mut page[range])
                }),
            };
            if !ok { return false; }
            sector += (page.len() / SECTOR) as u64;
        }
        true
    }

    fn write(&'static self, mut sector: u64, buf: &[u8], fua: bool) -> bool {
        let mut state = self.state.lock();
        if !state.writable || state.failed { return false; }
        for page in buf.chunks(state.transfer_limit()) {
            let ok = match self.level {
                Level::Mirror => state.write_pair(sector, page, fua),
                level => state.stripes(level, sector, page.len(), |port, start, range| {
                    port.write(start, &page[range], fua)
                }),
            };
            if !ok { return false; }
            sector += (page.len() / SECTOR) as u64;
        }
        true
    }

    fn flush(&'static self) -> bool {
        self.state.lock().flush(self.level)
    }
}

// Speed is logical throughput, counting each matched sector once. Use
// the same work estimate for percentage and ETA, even on a sparse bitmap.
fn progress(out: &mut dyn Write, name: &str, done: u64, total: u64, elapsed: u64) {
    let (unit, label) = if total % 2048 == 0 { (2048, "MiB") }
        else if total % 2 == 0 { (2, "KiB") } else { (1, "sectors") };
    let percent = u128::from(done) * 100 / u128::from(total);
    let _ = write!(out, "{} RAID1 check: {}% ({}/{} {})", name, percent, done / unit, total / unit, label);
    if done != 0 && elapsed != 0 {
        let ns = u128::from(elapsed);
        let speed = u128::from(done) * 10 * u128::from(NS_PER_SEC) / (2048 * ns);
        let eta = (u128::from(total - done) * ns).div_ceil(u128::from(done) * u128::from(NS_PER_SEC));
        let _ = write!(out, " {}.{} MiB/s ETA {:02}:{:02}:{:02}",
            speed / 10, speed % 10, eta / 3600, eta / 60 % 60, eta % 60);
    }
    let _ = writeln!(out);
}

/// A dirty pair can contain different uncommitted writes. Compare the
/// intent set (all sectors without a bitmap) before ext4 journal recovery.
fn compare(drives: &mut [Option<Drive>; 2], capacity: u64, map: Option<&Map>,
           name: &str, out: &mut dyn Write) -> Result<()> {
    let mut a = DmaBuffer::new(1).ok_or("no compare buffer")?;
    let mut b = DmaBuffer::new(1).ok_or("no compare buffer")?;
    let [Some(left), Some(right)] = drives else { return Err("missing member") };
    let total = map.map_or(capacity, |m| m.marked_sectors(capacity));
    let scope = if map.is_some() { "marked regions" } else { "full mirror" };
    let _ = writeln!(out, "{} RAID1: checking {} after unclean shutdown", name, scope);
    if total == 0 {
        let _ = writeln!(out, "{} RAID1: no marked regions to check", name);
    } else {
        progress(out, name, 0, total, 0);
    }
    let start = boot_time_ns();
    let mut last = start;
    let mut sector = 0;
    let mut compared = 0;
    while sector < capacity {
        if let Some(map) = map {
            if !map.needs_compare(sector) {
                sector += map.layout.chunk;
                continue;
            }
        }
        let count = (capacity - sector).min((BYTES / SECTOR) as u64);
        let len = count as usize * SECTOR;
        let x = &mut a.as_mut_slice()[..len];
        let y = &mut b.as_mut_slice()[..len];
        if !left.port.read(left.record.offset + sector, x)
            || !right.port.read(right.record.offset + sector, y) || x != y {
            let _ = writeln!(out, "{} RAID1 check failed at sector {} (read error or mismatch)", name, sector);
            return Err("dirty copies differ or cannot be read, use rescue");
        }
        sector += count;
        compared += count;
        let now = boot_time_ns();
        if compared == total || now.saturating_sub(last) >= 2 * NS_PER_SEC {
            progress(out, name, compared, total, now.saturating_sub(start));
            last = now;
        }
    }
    klog!(0, "raid1: compared {} of {} sectors after unclean shutdown", compared, capacity);
    Ok(())
}

pub struct Boot {
    pub disk: Disk,
    pub generation: [u8; 16],
}

/// Called once from root selection, after the final partition probe.
pub fn boot(out: &mut dyn Write) -> Result<Option<Boot>> {
    let mut args = [0; 256];
    let len = kcore::procinfo::cmdline(&mut args);
    let mut spec = None;
    let mut generation = None;
    let mut strict = false;
    for arg in args[..len].split(|b| *b == b' ') {
        if let Some(value) = arg.strip_prefix(b"raidstrict=") {
            if value != b"on" || strict { return Err("expected one raidstrict=on"); }
            strict = true;
        }
        if let Some(value) = arg.strip_prefix(b"raid=") {
            if spec.replace(value).is_some() { return Err("duplicate raid parameter"); }
        }
        if let Some(value) = arg.strip_prefix(b"raidgen=") {
            if generation.replace(value).is_some() { return Err("duplicate raidgen parameter"); }
        }
    }
    if spec.is_none() && generation.is_none() { return Ok(None); }
    let Some([level @ (b'0' | b'1'), b',', hex @ ..]) = spec else { return Err("expected raid=LEVEL,UUID") };
    let id = mdraid::parse_id(hex).ok_or("invalid MD UUID")?;
    let generation: [u8; 16] = generation.and_then(|v| v.try_into().ok()).ok_or("missing boot generation")?;
    if !generation.iter().all(u8::is_ascii_hexdigit) { return Err("bad boot generation"); }
    STRICT.store(strict, Ordering::Release);
    let policy = if strict { Admission::Strict } else { Admission::Degraded };
    let disk = discover(0, id, Some(level - b'0'), policy, out)?;
    Ok(Some(Boot { disk, generation }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Strict,
    Recover, // Both disks present, the second may still be rebuilding.
    Degraded,
}

fn discover(index: usize, id: mdraid::Id, level: Option<u8>, policy: Admission,
            out: &mut dyn Write) -> Result<Disk> {
    if ARRAYS[index].get().is_some() || ARRAYS.iter().filter_map(Once::get).any(|a| a.id == id) {
        return Err("array name or UUID in use");
    }
    let mut drives: [Option<Drive>; 2] = [None, None];
    let mut uncertain = INCOMPLETE.load(Ordering::Relaxed);
    let mut blank_parent = None;
    for n in 0..crate::count() {
        let disk = crate::at(n).ok_or("incomplete device table")?;
        if disk.kind() != KIND || admin::taken(disk) { continue; }
        let mut raw = DmaBuffer::new(1).ok_or("no MD buffer")?;
        let Ok(mut port) = Port::new(disk) else { uncertain = true; continue };
        if disk.sector_size() != SECTOR as u64 || !port.read(SUPER, &mut raw.as_mut_slice()[..BYTES]) {
            klog!(0, "raid: cannot identify {}, skipping", disk.name());
            uncertain = true;
            continue;
        }
        let bytes = raw.as_slice();
        // A replacement boot disk may have a deliberately blank md1
        // partition beside md0. A missing peer must be on another disk.
        // Never waive a read error or a damaged nonempty header.
        if bytes[..BYTES].iter().all(|b| *b == 0) {
            if let Some(parent) = disk.parent() {
                if blank_parent.replace(parent).is_some_and(|p| p != parent) { uncertain = true; }
                continue;
            }
        }
        let found = match Member::identity(bytes) {
            Ok(found) => found,
            Err(why) => {
                klog!(0, "raid: {}: {}, skipped", disk.name(), why);
                // Unknown identity may hide a peer. It must not veto an
                // otherwise complete, verified pair of a different array.
                uncertain = true;
                continue;
            }
        };
        if found != id { continue; }
        if Member::retired(bytes) {
            klog!(0, "raid: {} marked faulty, skipped", disk.name());
            continue;
        }
        let record = Member::read(bytes, disk.sectors())?;
        if level.is_some_and(|l| l != record.level.number()) { return Err("unexpected RAID level"); }
        if drives.iter().flatten().any(|d| d.port.disk.parent() == disk.parent()) {
            return Err("both roles on one physical disk");
        }
        if drives[record.role].is_some() { return Err("duplicate RAID role"); }
        drives[record.role] = Some(Drive { port, raw, record, active: true });
    }
    if blank_parent.is_some() && !drives.iter().flatten().any(|d| d.port.disk.parent() == blank_parent) {
        uncertain = true;
    }
    publish(index, drives, policy, uncertain, out)
}

fn publish(index: usize, mut drives: [Option<Drive>; 2], policy: Admission, uncertain: bool,
           out: &mut dyn Write) -> Result<Disk> {
    let slot = &ARRAYS[index];
    if slot.get().is_some() || Disk::open(NAMES[index]).is_some() { return Err("array name in use"); }
    let records = drives.each_ref().map(|d| d.as_ref().map(|d| d.record));
    let record = records.iter().flatten().next().ok_or("array not found")?;
    let assembly = mdraid::assemble(records)?;
    let id = record.id;
    let mut job = None;
    if policy == Admission::Strict && matches!(assembly, Assembly::Single(_) | Assembly::Recover { .. }) {
        return Err("strict mode requires both members in sync");
    }
    match assembly {
        Assembly::Recover { source, progress } => {
            if uncertain { return Err("incomplete scan during recovery"); }
            let target = 1 - source;
            if let Some(d) = &mut drives[target] { d.active = false; }
            job = Some(Job::Rebuild { target, at: progress });
        }
        Assembly::Single(role) => {
            if policy == Admission::Recover { return Err("both data members required"); }
            if uncertain { return Err("incomplete scan, refusing degraded boot"); }
            if let Some(stale) = &mut drives[1 - role] { stale.active = false; }
            klog!(0, "raid1: degraded, only role {} in service", role);
        }
        Assembly::Compare | Assembly::Healthy => (),
    }
    let map = if record.map_end.is_some() {
        Some(Map::load(&mut drives)?)
    } else { None };
    if assembly == Assembly::Compare { compare(&mut drives, record.capacity, map.as_ref(), NAMES[index], out)?; }
    for drive in drives.iter_mut().flatten() { drive.port.widen(); }
    let mut name = alloc::string::String::new();
    name.try_reserve_exact(3 + 2 * id.len()).map_err(|_| "cannot allocate RAID identity")?;
    name.push_str("md-");
    for byte in id { let _ = write!(name, "{:02x}", byte); }
    let state = Serialized::new(State {
        map, drives, job, last: "idle", next_read: 0, writable: false,
        dirty: assembly == Assembly::Compare, failed: false,
        direct: None, issued: 0, completed: 0,
    }, record.level == Level::Mirror).ok_or("cannot allocate array mutex")?;
    let worker = Worker::new().ok_or("cannot allocate RAID worker")?;
    slot.set(Array { id, index, worker, level: record.level, capacity: record.capacity, name, state })
        .map_err(|_| "already assembled")?;
    let array = slot.get().ok_or("missing array")?;
    let disk = crate::register_driver(NAMES[index], array).ok_or("no device slot for array")?;
    klog!(0, "raid{}: {} {} {:?}", array.level.number(), NAMES[index], array.name, assembly);
    if index != 0 && !array.start() { return Err("cannot commit mirror bitmap"); }
    Ok(disk)
}

impl Array {
    fn start(&'static self) -> bool {
        {
            let mut state = self.state.lock();
            state.writable = true;
            if !state.clear_map() { return state.stop(); }
        }
        if !self.worker.start(self) {
            let mut state = self.state.lock();
            if state.job.is_some() {
                klog!(0, "raid1: cannot start recovery worker");
                return state.stop();
            }
            klog!(0, "raid: no worker, synchronous I/O only");
        }
        true
    }
}

pub fn enable_writes() -> bool {
    let Some(array) = ARRAYS[0].get() else { return false };
    if STRICT.load(Ordering::Acquire) && array.state.lock().active() != 2 { return false; }
    array.start() && (!STRICT.load(Ordering::Acquire) || array.state.lock().active() == 2)
}

/// Only booted, writable md0 can authorize boot maintenance. Never
/// infer membership from device names, inactive members or a data array.
pub fn boot_parents(id: &[u8], level: u8) -> Result<[Disk; 2]> {
    let array = ARRAYS[0].get().ok_or("no boot array")?;
    if Some(array.id) != mdraid::parse_id(id) || array.level.number() != level {
        return Err("wrong boot array");
    }
    let state = array.state.lock();
    if !state.writable || state.failed || state.active() != 2 || state.job.is_some() {
        return Err("boot maintenance needs a healthy idle writable pair");
    }
    let parent = |drive: &Option<Drive>| drive.as_ref().and_then(|d| d.port.disk.parent())
        .ok_or("missing boot disk");
    let disks = [parent(&state.drives[0])?, parent(&state.drives[1])?];
    if disks[0] == disks[1] { return Err("duplicate boot disk"); }
    Ok(disks)
}

pub fn shutdown() {
    for array in ARRAYS.iter().filter_map(Once::get) {
        array.worker.stop();
        let mut state = array.state.lock();
        if state.writable && state.flush(array.level) && state.dirty {
            if !state.persist(true) {
                klog!(0, "raid: failed to mark mirror clean");
            }
        }
        state.writable = false;
    }
}

/// The array's data begins this many sectors into this particular member.
pub struct MemberInfo {
    pub disk: Disk,
    pub data_offset: u64,
    pub state: &'static str,
}

pub struct ArrayInfo {
    pub disk: Disk,
    pub level: u8,
    pub health: &'static str,
    pub members: [Option<MemberInfo>; 2],
}

/// Snapshot each assembled array under its own mutex. Neither VFS calls
/// nor shell output (which may itself go to the array) hold that lock.
pub fn arrays() -> impl Iterator<Item = ArrayInfo> {
    ARRAYS.iter().filter_map(Once::get).filter_map(|array| {
        let disk = Disk::open(NAMES[array.index])?;
        let state = array.state.lock();
        let members = state.drives.each_ref().map(|slot| slot.as_ref().map(|d| {
            let rebuilding = matches!(state.job, Some(Job::Rebuild { target, .. }) if target == d.record.role);
            MemberInfo {
                disk: d.port.disk,
                data_offset: d.record.offset,
                state: if d.active { "active" } else if rebuilding { "rebuilding" } else { "excluded" },
            }
        }));
        Some(ArrayInfo { disk, level: array.level.number(), health: state.health(), members })
    })
}

pub(crate) fn status(args: &str, out: &mut Output) {
    if let Err(why) = admin::command(args, out) {
        out.set_status(1);
        let _ = writeln!(out, "raid: {}", why);
    }
}

fn describe(array: &Array, out: &mut Output) {
    // A shell may itself write to this array. Snapshot before printing.
    let (health, roles, job, last, bitmap, direct, issued, completed) = {
        let state = array.state.lock();
        let health = state.health();
        let roles = state.drives.each_ref().map(|slot| {
            slot.as_ref().map(|d| (d.port.disk, d.active, d.record.events))
        });
        let bitmap = state.map.as_ref().map(|map| (map.layout.chunk, map.marked_sectors(array.capacity)));
        (health, roles, state.job, state.last, bitmap, state.direct, state.issued, state.completed)
    };
    let _ = writeln!(out, "{} {} RAID{} {} {} sectors", NAMES[array.index], array.name,
        array.level.number(), health, array.capacity);
    match job {
        Some(job) => {
            let at = match job { Job::Rebuild { at, .. } | Job::Check { at } => at };
            let percent = u128::from(at) * 100 / u128::from(array.capacity);
            let _ = writeln!(out, "  {:?} of {} sectors ({}%)", job, array.capacity, percent);
        }
        None => { let _ = writeln!(out, "  background: {}", last); }
    }
    if array.level == Level::Mirror {
        if let Some((chunk, marked)) = bitmap {
            let _ = writeln!(out, "  MD bitmap v4: enabled, {} KiB chunks, {}/{} marked",
                chunk / 2, marked.div_ceil(chunk), array.capacity.div_ceil(chunk));
        } else {
            let _ = writeln!(out, "  MD bitmap: disabled");
        }
        let _ = writeln!(out, "  direct: {}, issued {}, completed inline {}",
            match direct { Some(true) => "on", Some(false) => "off", None => "unavailable" }, issued, completed);
    }
    for (role, slot) in roles.into_iter().enumerate() {
        if let Some((disk, active, events)) = slot {
            let _ = writeln!(out, "role {} {} {} events {}", role, disk.name(),
                if active { "active" } else { "excluded" }, events);
        } else {
            let _ = writeln!(out, "role {} missing", role);
        }
    }
}

pub fn assemble_data(line: &str, out: &mut dyn Write) -> Result<()> {
    admin::assemble(line, out)
}
