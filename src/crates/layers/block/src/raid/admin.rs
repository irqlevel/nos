//! Explicit data arrays and online maintenance. Only GPT partitions already
//! reserved for Linux RAID can be provisioned. Neither an unverified root
//! nor a drive held by another array is an eligible destination.
use super::{Admission, Array, Drive, State, Port, Result, Job, ARRAYS, NAMES, KIND};
use crate::Disk;
use kcore::cmd::Output;
use kcore::dma::DmaBuffer;
use kcore::sync::TryLock;
use kcore::once::Once;
use mdraid::{Member, Level, Id, BYTES, SECTOR, SUPER};
use core::fmt::Write;

static ADMIN: TryLock<()> = TryLock::new(());
const USAGE: &str = "list | status [mdN] | assemble mdN UUID [degraded] | create mdN raid1|raid0 A B confirm | fail mdN PART | remove mdN PART | add mdN PART confirm | rebuild mdN | check mdN | direct mdN on|off";

pub(super) fn taken(disk: Disk) -> bool {
    ARRAYS.iter().filter_map(Once::get).any(|a| {
        a.state.lock().drives.iter().flatten().any(|d| d.port.disk == disk)
    })
}

fn index(name: &str) -> Result<usize> {
    NAMES.iter().position(|v| *v == name).ok_or("expected md0 through md7")
}

fn array(name: &str) -> Result<&'static Array> {
    ARRAYS[index(name)?].get().ok_or("unknown array")
}

fn data_slot(name: &str) -> Result<usize> {
    let n = index(name)?;
    if n == 0 || ARRAYS[n].get().is_some() || Disk::open(name).is_some() {
        return Err("md0 reserved for boot, choose a free data array");
    }
    Ok(n)
}

fn random_id() -> Result<Id> {
    let mut id = [0; 16];
    if !kcore::random::fill_random(&mut id) || id == [0; 16] { return Err("no random UUID"); }
    Ok(id)
}

fn blank(name: &str) -> Result<(Port, DmaBuffer)> {
    let disk = Disk::open(name).ok_or("no such partition")?;
    if disk.kind() != KIND || disk.sector_size() != SECTOR as u64 || disk.sectors() < 4096 || taken(disk) {
        return Err("need an unused Linux RAID GPT partition");
    }
    for i in 0..crate::count() {
        let other = crate::at(i).ok_or("incomplete partition scan")?;
        if other != disk && other.parent().is_some() && crate::table::overlaps(disk.handle(), other.handle()) {
            return Err("overlapping GPT partitions");
        }
    }
    let mut port = Port::new(disk)?;
    let mut raw = DmaBuffer::new(1).ok_or("no header buffer")?;
    let b = &mut raw.as_mut_slice()[..BYTES];
    for start in [0, SUPER, disk.sectors() - SUPER] {
        if !port.read(start, b) || b.iter().any(|v| *v != 0) {
            return Err("target unreadable or has existing signatures");
        }
    }
    Ok((port, raw))
}

fn create(n: usize, level: &str, a: &str, b: &str, out: &mut dyn Write) -> Result<()> {
    let mirror = match level { "raid1" => true, "raid0" => false, _ => return Err(USAGE) };
    let (left, mut l) = blank(a)?;
    let (right, mut r) = blank(b)?;
    if left.disk.parent() == right.disk.parent() || left.disk.sectors() != right.disk.sectors() {
        return Err("need equal partitions on distinct drives");
    }
    let id = random_id()?;
    let src = Member::create(l.as_mut_slice(), id, random_id()?, mirror, 0, left.disk.sectors())?;
    let dst = Member::create(r.as_mut_slice(), id, random_id()?, mirror, 1, right.disk.sectors())?;
    let mut left = Drive { port: left, raw: l, record: src, active: true };
    let mut right = Drive { port: right, raw: r, record: dst, active: true };
    if mirror {
        left.format_map()?;
        right.format_map()?;
    }
    if !right.save() || !left.save() { return Err("partial creation, inspect both members"); }
    super::publish(n, [Some(left), Some(right)], Admission::Recover, false, out)?;
    Ok(())
}

fn add(array: &Array, name: &str) -> Result<()> {
    let (mut port, mut raw) = blank(name)?;
    port.widen();
    let device = random_id()?;
    let mut state = array.state.lock();
    if state.failed || !state.writable || state.job.is_some() || state.active() != 1 {
        return Err("need an idle degraded mirror");
    }
    let target = state.drives.iter().position(Option::is_none).ok_or("remove excluded drive first")?;
    let src = state.drives[1 - target].as_ref().ok_or("missing source")?;
    if src.port.disk.parent() == port.disk.parent() { return Err("target is on source disk"); }
    let record = src.record.replacement(src.raw.as_slice(), raw.as_mut_slice(), device, port.disk.sectors())?;
    state.drives[target] = Some(Drive { port, raw, record, active: false });
    state.rebuild(target)
}

fn change(state: &mut State, action: &str, name: &str) -> Result<()> {
    if !state.writable || state.failed || state.job.is_some() { return Err("array busy, failed or read-only"); }
    let slot = state.drives.iter().position(|d| d.as_ref().is_some_and(|d| d.port.disk.name() == name))
        .ok_or("not a member")?;
    let count = state.active();
    let drive = state.drives[slot].as_mut().ok_or("missing member")?;
    if action == "fail" {
        if !drive.active || count != 2 { return Err("cannot exclude the last good member"); }
        drive.active = false;
        if !state.persist(false) { return Err("cannot record exclusion"); }
    } else {
        if drive.active { return Err("fail the member first"); }
        drive.record.retire(drive.raw.as_mut_slice())?;
        let saved = drive.save();
        state.drives[slot] = None;
        if !saved {
            return Err("detached but could not mark faulty, physically disconnect it before reboot");
        }
    }
    Ok(())
}

fn maintain(array: &Array, action: &str, args: &[&str]) -> Result<()> {
    if array.level != Level::Mirror { return Err("only RAID1 has a second copy"); }
    if !array.worker.enabled() { return Err("worker unavailable"); }
    match (action, args) {
        ("direct", ["on" | "off"]) => {
            let mut state = array.state.lock();
            let switch = state.direct.as_mut().ok_or("direct I/O unavailable")?;
            *switch = args[0] == "on";
            return Ok(());
        }
        ("fail" | "remove", [name]) => change(&mut array.state.lock(), action, name)?,
        ("add", [name, "confirm"]) => add(array, name)?,
        ("check", []) => {
            let mut state = array.state.lock();
            if state.job.is_some() || state.failed || !state.writable || state.active() != 2 {
                return Err("need an idle healthy pair");
            }
            // A mismatch stops the array. Force comparison on the next boot too.
            if !state.dirty && (!state.persist(false) || state.active() != 2) {
                return Err("cannot mark both copies for comparison");
            }
            state.job = Some(Job::Check { at: 0 });
        }
        ("rebuild", []) => {
            let mut state = array.state.lock();
            let target = state.drives.iter().position(|d| d.as_ref().is_some_and(|d| !d.active))
                .ok_or("attach a replacement or return the stale member first")?;
            state.rebuild(target)?;
        }
        _ => return Err(USAGE),
    }
    array.worker.notify();
    Ok(())
}

pub(super) fn command(args: &str, out: &mut Output) -> Result<()> {
    let mut words = [""; 6];
    let mut len = 0;
    for word in args.split_ascii_whitespace() {
        if len == words.len() { return Err(USAGE); }
        words[len] = word;
        len += 1;
    }
    let args = &words[..len];
    if matches!(args, [] | ["status"] | ["list"]) {
        let mut count = 0;
        for array in ARRAYS.iter().filter_map(Once::get) {
            super::describe(array, out);
            count += 1;
        }
        if count == 0 { let _ = writeln!(out, "no array assembled"); }
        return Ok(());
    }
    let [action, name, rest @ ..] = args else { return Err(USAGE) };
    {
        let _admin = ADMIN.try_lock().ok_or("RAID administration busy")?;
        match (*action, rest) {
            ("status", []) => (),
            ("assemble", [uuid] | [uuid, "degraded"]) => {
                let id = mdraid::parse_id(uuid.as_bytes()).ok_or("expected 32 hex digits")?;
                let policy = if rest.len() == 1 { Admission::Strict } else { Admission::Degraded };
                super::discover(data_slot(name)?, id, None, policy, out)?;
            }
            ("create", [level, a, b, "confirm"]) => create(data_slot(name)?, level, a, b, out)?,
            _ => maintain(array(name)?, action, rest)?,
        }
    }
    super::describe(array(name)?, out);
    Ok(())
}

pub(super) fn assemble(line: &str, out: &mut dyn Write) -> Result<()> {
    let _admin = ADMIN.try_lock().ok_or("RAID administration busy")?;
    let mut words = line.split_ascii_whitespace();
    let name = words.next().ok_or("missing array name")?;
    let id = words.next().and_then(|v| mdraid::parse_id(v.as_bytes())).ok_or("bad array UUID")?;
    let policy = match (words.next(), words.next()) {
        (None, None) => Admission::Strict,
        (Some("recover"), None) => Admission::Recover,
        (Some("degraded"), None) => Admission::Degraded,
        _ => return Err("expected mdN UUID [recover|degraded]"),
    };
    super::discover(data_slot(name)?, id, None, policy, out)?;
    Ok(())
}
