//! A boot array is one normal block driver over two reserved GPT partitions.
//! Serialized synchronous I/O gives both devices the same write order. Never
//! use a read from a member past the first failed operation on that member.

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};
use kcore::cmd::Output;
use kcore::dma::DmaBuffer;
use kcore::klog;
use kcore::once::Once;
use kcore::sync::Mutex;
use mdraid::{Assembly, Level, Member, BYTES, SECTOR, SUPER};

use crate::{BlockDriver, Disk, PartKind};

type Result<T> = core::result::Result<T, &'static str>;

// Linux RAID, A19D880F-05FC-4D3B-A006-743F0F84911E in GPT byte order.
pub const KIND: PartKind = PartKind::Gpt([
    0x0f, 0x88, 0x9d, 0xa1, 0xfc, 0x05, 0x3b, 0x4d, 0xa0, 0x06, 0x74, 0x3f, 0x0f, 0x84, 0x91, 0x1e,
]);

static ARRAY: Once<Array> = Once::new();
static INCOMPLETE: AtomicBool = AtomicBool::new(false);

pub(crate) fn incomplete() {
    INCOMPLETE.store(true, Ordering::Relaxed);
}

struct Drive {
    disk: Disk,
    record: Member,
    raw: DmaBuffer,
    active: bool,
}

impl Drive {
    fn persist(&mut self, clean: bool, degraded: bool) -> bool {
        let raw = self.raw.as_mut_slice();
        let Ok(len) = self.record.stamp(raw, clean, degraded) else { return false };
        self.disk.flush().is_ok() && self.disk.write(SUPER, &raw[..len], true).is_ok()
    }
}

struct State {
    drives: [Option<Drive>; 2],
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

    /// The caller holds the array mutex until the complete transition is
    /// stable. On a partial metadata write, advance the survivor again to
    /// fence the peer even if its failed command actually reached disk.
    fn persist(&mut self, clean: bool) -> bool {
        let count = self.active();
        for d in self.drives.iter_mut().flatten().filter(|d| d.active) {
            if !d.persist(clean, count == 1) {
                d.active = false;
                klog!(0, "raid1: {} metadata write failed", d.disk.name());
            }
        }
        let left = self.active();
        if left == 0 { return self.stop(); }
        if left < count {
            klog!(0, "raid1: degraded");
            return self.persist(clean);
        }
        self.dirty = !clean;
        true
    }

    /// For reads try the next role on failure. Writes and flushes must
    /// complete everywhere still in service.
    fn mirror(&mut self, read: bool, mut op: impl FnMut(&Drive) -> bool) -> bool {
        let mut lost = false;
        for drive in self.drives.iter_mut().flatten().filter(|d| d.active) {
            if op(drive) {
                if read { break; }
            } else {
                drive.active = false;
                lost = true;
                klog!(0, "raid1: {} I/O error, excluded", drive.disk.name());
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
               mut io: impl FnMut(Disk, u64, core::ops::Range<usize>) -> bool) -> bool {
        let mut at = 0;
        while at < len {
            let count = ((len - at) / SECTOR) as u64;
            let Some((role, relative, n)) = level.stripe(sector, count) else { return self.stop() };
            let Some(d) = &self.drives[role] else { return self.stop() };
            let end = at + n as usize * SECTOR;
            if n == 0 || !io(d.disk, d.record.offset + relative, at..end) {
                klog!(0, "raid0: role {} I/O error at sector {}", role, sector);
                return self.stop();
            }
            sector += n;
            at = end;
        }
        true
    }

    fn flush(&mut self, level: Level) -> bool {
        if self.failed { return false; }
        match level {
            Level::Mirror => self.mirror(false, |d| d.disk.flush().is_ok()),
            Level::Stripe { .. } => self.drives.iter().flatten().all(|d| d.disk.flush().is_ok()) || self.stop(),
        }
    }
}

struct Array {
    level: Level,
    capacity: u64,
    name: alloc::string::String,
    state: Mutex<State>,
}

impl BlockDriver for Array {
    fn capacity(&self) -> u64 { self.capacity }
    fn sector_size(&self) -> u64 { SECTOR as u64 }
    fn identity(&self) -> Option<&str> { Some(&self.name) }

    fn read(&'static self, sector: u64, buf: &mut [u8]) -> bool {
        let mut state = self.state.lock();
        if state.failed { return false; }
        match self.level {
            Level::Mirror => state.mirror(true, |d| d.disk.read(d.record.offset + sector, buf).is_ok()),
            level => state.stripes(level, sector, buf.len(), |disk, start, range| {
                disk.read(start, &mut buf[range]).is_ok()
            }),
        }
    }

    fn write(&'static self, sector: u64, buf: &[u8], fua: bool) -> bool {
        let mut state = self.state.lock();
        if !state.writable || state.failed { return false; }
        match self.level {
            Level::Mirror => {
                if !state.dirty && !state.persist(false) { return false; }
                state.mirror(false, |d| d.disk.write(d.record.offset + sector, buf, fua).is_ok())
            }
            level => state.stripes(level, sector, buf.len(), |disk, start, range| {
                disk.write(start, &buf[range], fua).is_ok()
            }),
        }
    }

    fn flush(&'static self) -> bool {
        self.state.lock().flush(self.level)
    }
}

/// A dirty pair can contain different uncommitted writes. Compare the
/// complete range before exposing either copy to ext4 journal recovery.
fn compare(drives: &mut [Option<Drive>; 2], capacity: u64) -> Result<()> {
    let mut a = DmaBuffer::new(1).ok_or("no compare buffer")?;
    let mut b = DmaBuffer::new(1).ok_or("no compare buffer")?;
    let [Some(left), Some(right)] = drives else { return Err("missing member") };
    klog!(0, "raid1: comparing {} sectors after unclean shutdown", capacity);
    let mut sector = 0;
    while sector < capacity {
        let count = (capacity - sector).min((BYTES / SECTOR) as u64);
        let len = count as usize * SECTOR;
        let x = &mut a.as_mut_slice()[..len];
        let y = &mut b.as_mut_slice()[..len];
        if left.disk.read(left.record.offset + sector, x).is_err()
            || right.disk.read(right.record.offset + sector, y).is_err() || x != y {
            return Err("dirty copies differ or cannot be read, use rescue");
        }
        sector += count;
    }
    Ok(())
}

pub struct Boot {
    pub disk: Disk,
    pub generation: [u8; 16],
}

/// Called once from root selection, after the final partition probe.
pub fn boot() -> Result<Option<Boot>> {
    let mut args = [0; 256];
    let len = kcore::procinfo::cmdline(&mut args);
    let mut spec = None;
    let mut generation = None;
    for arg in args[..len].split(|b| *b == b' ') {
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
    let mut drives: [Option<Drive>; 2] = [None, None];
    for index in 0..crate::count() {
        let disk = crate::at(index).ok_or("incomplete device table")?;
        if disk.kind() != KIND { continue; }
        let mut raw = DmaBuffer::new(1).ok_or("no MD buffer")?;
        if disk.sector_size() != SECTOR as u64 || disk.read(SUPER, &mut raw.as_mut_slice()[..BYTES]).is_err() {
            return Err("cannot read RAID partition");
        }
        let bytes = raw.as_slice();
        if Member::identity(bytes)? != id { continue; }
        let record = Member::read(bytes, disk.sectors())?;
        if record.level.number() != level - b'0' { return Err("unexpected RAID level"); }
        if drives.iter().flatten().any(|d| d.disk.parent() == disk.parent()) {
            return Err("both roles on one physical disk");
        }
        if drives[record.role].is_some() { return Err("duplicate RAID role"); }
        drives[record.role] = Some(Drive { disk, raw, record, active: true });
    }
    let records = drives.each_ref().map(|d| d.as_ref().map(|d| d.record));
    let record = records.iter().flatten().next().ok_or("array not found")?;
    let assembly = mdraid::assemble(records)?;
    match assembly {
        Assembly::Single(role) => {
            if INCOMPLETE.load(Ordering::Relaxed) { return Err("incomplete scan, refusing degraded boot"); }
            if let Some(stale) = &mut drives[1 - role] { stale.active = false; }
            klog!(0, "raid1: degraded, only role {} in service", role);
        }
        Assembly::Compare => compare(&mut drives, record.capacity)?,
        Assembly::Healthy => (),
    }
    let mut name = alloc::string::String::new();
    name.try_reserve_exact(3 + 2 * id.len()).map_err(|_| "cannot allocate RAID identity")?;
    name.push_str("md-");
    for byte in id { let _ = write!(name, "{:02x}", byte); }
    let state = Mutex::new(State { drives, writable: false, dirty: assembly == Assembly::Compare, failed: false })
        .ok_or("cannot allocate array mutex")?;
    ARRAY.set(Array { level: record.level, capacity: record.capacity, name, state })
        .map_err(|_| "already assembled")?;
    let array = ARRAY.get().ok_or("missing array")?;
    let disk = crate::register_driver("md0", array).ok_or("no device slot for array")?;
    klog!(0, "raid{}: md0 {} {:?}", array.level.number(), array.name, assembly);
    Ok(Some(Boot { disk, generation }))
}

pub fn enable_writes() {
    if let Some(array) = ARRAY.get() { array.state.lock().writable = true; }
}

pub fn shutdown() {
    let Some(array) = ARRAY.get() else { return };
    let mut state = array.state.lock();
    if state.writable && state.flush(array.level) && state.dirty && !state.persist(true) {
        klog!(0, "raid: failed to mark mirror clean");
    }
    state.writable = false;
}

pub(crate) fn status(args: &str, out: &mut Output) {
    if !matches!(args.trim(), "" | "status") {
        let _ = writeln!(out, "usage: raid status");
        return;
    }
    let Some(array) = ARRAY.get() else {
        let _ = writeln!(out, "no array assembled");
        return;
    };
    // A shell may itself write to this array. Snapshot before printing.
    let (health, roles) = {
        let state = array.state.lock();
        let health = if state.failed { "failed" } else if state.active() < 2 { "degraded" } else { "healthy" };
        let roles = state.drives.each_ref().map(|slot| {
            slot.as_ref().map(|d| (d.disk, d.active, d.record.events))
        });
        (health, roles)
    };
    let _ = writeln!(out, "md0 {} RAID{} {} {} sectors", array.name, array.level.number(), health, array.capacity);
    for (role, slot) in roles.into_iter().enumerate() {
        if let Some((disk, active, events)) = slot {
            let _ = writeln!(out, "role {} {} {} events {}", role, disk.name(),
                if active { "active" } else { "excluded" }, events);
        } else {
            let _ = writeln!(out, "role {} missing", role);
        }
    }
}
