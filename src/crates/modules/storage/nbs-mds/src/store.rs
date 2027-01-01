//! What is stored, as this host's shell and the `nbs` provider ask for it
//! (plans/nbs.md, N6): the hosts' chunk servers and their devices, the
//! volumes and where their chunks are. Every change is one of the metadata's
//! commands, asked of the member; every read is this host's member's view,
//! at the entry it has applied.
//!
//! A device is recorded here, and taken in by its host's cs (nbs-cs.ko),
//! which formats it where it is blank. `nbs devices add` finds the device on
//! this host -- by its id, or by its name -- takes its id and its size in
//! slots, and refuses one that something else holds -- a mounted filesystem,
//! the disk log, a guest of hv's -- or that has something on it that is not
//! this NBS cluster's: a filesystem, a partition table, another cluster's
//! cs. `wipe` takes such a device all the same, its first pages zeroed once
//! the metadata has it, and what was on it gone. Of a device the metadata
//! has already, `wipe` zeroes its first pages and drops the metadata's
//! record of its format: a device its cs found blank where it had formatted
//! it -- wiped or rotten, what it held lost -- is left alone until then,
//! and formatted anew after (the review of 2026-11).

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use kcore::block::{Disk, DiskClaim, Found};
use kcore::cmd::Output;
use kcore::consts::PAGE_SIZE;
use kcore::dma::DmaBuffer;
use nbscs::Holds;
use nbsmeta::{Answer, Command, DeviceState, Kind, Refusal, State, Volume, CHUNK_MIB};

use crate::member::View;
use crate::{caught_up, ModState};

/// What a change came to where it was not done: the metadata's refusal, or
/// what kept it from being asked.
pub enum Failure {
    Refused(Refusal),
    Other(String),
}

impl Failure {
    pub fn says(&self) -> String {
        match self {
            Failure::Refused(why) => String::from(why.says()),
            Failure::Other(why) => why.clone(),
        }
    }
}

impl From<String> for Failure {
    fn from(why: String) -> Failure {
        Failure::Other(why)
    }
}

/// `cmd`, as the metadata answers it: a refusal as a failure of its own.
pub fn ask(state: &ModState, cmd: &Command) -> Result<Answer, Failure> {
    ask_turning(state, cmd, &mut |ms| kcore::task::sleep_ms(ms))
}

/// `ask`, `turn` given the time between two looks at the answer: a
/// command's that drives something of its own as it waits.
fn ask_turning(state: &ModState, cmd: &Command, turn: &mut dyn FnMut(u64)) -> Result<Answer, Failure> {
    match raftmember::ask_turning(&state.group.runner.shared, cmd, &state.group.runner.no_member(crate::NO_MEMBER), turn) {
        Ok(Answer::Refused(why)) => Err(Failure::Refused(why)),
        Ok(a) => Ok(a),
        Err(why) => Err(Failure::Other(why)),
    }
}

/// The host this member is.
pub fn this_host(v: &View) -> Result<String, String> {
    v.state.member_of_id(v.node).map(|m| m.host.clone())
        .ok_or_else(|| String::from("this host's member is no member of the NBS cluster any more"))
}

/// The device `word` names on this host: an id (`part:...`, `disk:...`) or
/// a name (`vdb`, `nvme1n1p2`).
fn find(word: &str) -> Result<Disk, String> {
    if nbsmeta::valid_ident(word) {
        return Disk::find_ident(word).map_err(|f| match f {
            Found::Many(n) => alloc::format!("{} devices say they are {}: copies of one disk -- none is taken", n, word),
            _ => alloc::format!("no device of this host's is {} -- `disks` lists what there is", word),
        });
    }
    Disk::open(word).ok_or_else(|| alloc::format!("no device of this host's is called {} -- `disks` lists them", word))
}

/// A cs's page -- its superblock's two are what is read of a device before
/// it is taken, and zeroed by `wipe` -- moved a kernel page at a time.
const PAGE: usize = nbscs::PAGE as usize;
const _: () = assert!(PAGE == PAGE_SIZE, "a cs's page is the kernel's");

/// The sectors of `disk` a page is: the device read and written a page at a
/// time, through a page of the kernel's that the driver DMAs into (Disk's
/// own rule).
fn page_sectors(disk: &Disk) -> Result<u64, String> {
    match disk.sector_size() {
        ss if ss != 0 && PAGE as u64 % ss == 0 => Ok(PAGE as u64 / ss),
        ss => Err(alloc::format!("{} has sectors of {} bytes", disk.name(), ss)),
    }
}

/// What device `disk` holds where a cs's superblock goes.
fn contents(disk: &Disk, page: &mut DmaBuffer) -> Result<Holds, String> {
    let per = page_sectors(disk)?;
    let mut first: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
    for (k, copy) in first.iter_mut().enumerate() {
        copy.try_reserve_exact(PAGE).map_err(|_| String::from("no memory to read it"))?;
        disk.read(k as u64 * per, &mut page.as_mut_slice()[..PAGE])
            .map_err(|e| alloc::format!("{}: its page {} not read -- {}", disk.name(), k, e))?;
        copy.extend_from_slice(&page.as_slice()[..PAGE]);
    }
    Ok(nbscs::holds(&first[0], &first[1]))
}

/// The superblock's two pages zeroed, past the device's write cache --
/// under the claim the caller holds, which the writes are made by.
fn wipe_first(claim: &DiskClaim, page: &mut DmaBuffer) -> Result<(), String> {
    let disk = claim.disk();
    let per = page_sectors(&disk)?;
    page.as_mut_slice()[..PAGE].fill(0);
    for k in 0..2u64 {
        claim.write(k * per, &page.as_slice()[..PAGE], true)
            .map_err(|e| alloc::format!("{}: its page {} not zeroed -- {}", disk.name(), k, e))?;
    }
    disk.flush().map_err(|e| alloc::format!("{} not flushed -- {}", disk.name(), e))
}

/// Device `word` of this host's added to its cs -- with `wipe`, whatever is
/// on it: its id, its slots and its number in the metadata, and whether it
/// was wiped.
pub fn device_add(state: &ModState, word: &str, wipe: bool, expected: Option<&str>) -> Result<(String, u32, u32, bool), Failure> {
    let v = caught_up(state)?;
    register(state, &v, word, expected, DeviceOp::Add { wipe })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceOp {
    Add { wipe: bool },
    Check,
    Register,
}

/// The native client selects a stable device ID on one pinned member.
/// It may neither reactivate a drained disk nor erase an existing format.
pub fn device_guarded(state: &ModState, word: &str, group: &str, member: u64, check: bool)
    -> Result<(String, u32, u32, bool), Failure> {
    let v = state.group.confirmed(crate::NO_MEMBER)?;
    if v.node != member || !nbsmeta::valid_ident(word) {
        return Err(Failure::Refused(Refusal::Stale));
    }
    let op = if check { DeviceOp::Check } else { DeviceOp::Register };
    register(state, &v, word, Some(group), op)
}

fn register(state: &ModState, v: &View, word: &str, expected: Option<&str>, op: DeviceOp)
    -> Result<(String, u32, u32, bool), Failure> {
    let host = this_host(v)?;
    let cluster = v.state.cluster().map(|c| c.id).ok_or_else(|| String::from("no NBS cluster yet"))?;
    if expected.is_some_and(|id| id != codec::hex(&cluster)) {
        return Err(Failure::Other(String::from("NBS cluster ID changed before device registration")));
    }
    let disk = find(word)?;
    let Some(ident) = disk.ident() else {
        return Err(Failure::Other(alloc::format!(
            "{} has no id that finds it again at the next boot -- no partition GUID, MBR signature or serial \
             number -- and a name is not kept", disk.name())));
    };
    let ident = String::from(ident.as_str());
    let wipe = op == DeviceOp::Add { wipe: true };
    let guarded = !matches!(op, DeviceOp::Add { .. });
    if guarded && (ident != word || disk.kind().boots_the_machine().is_some() || v.state.hold(&host).is_some()) {
        return Err(Failure::Other(String::from("device identity changed, boot partition or host draining")));
    }
    let bytes = disk.sectors().saturating_mul(disk.sector_size());
    let slots = nbscs::device_slots(bytes);
    if slots == 0 {
        return Err(Failure::Other(alloc::format!("{} is too small for a chunk server: {} MiB", ident, bytes >> 20)));
    }
    if guarded {
        if let Some((cs, d)) = v.state.device(&ident) {
            if cs.host != host || d.slots != slots || d.state != DeviceState::Active {
                return Err(Failure::Other(String::from("registered device changed, draining or failed")));
            }
            return Ok((ident, slots, d.id, false));
        }
    }
    /* This host's already, as it is: the same device -- its cs's, which
       holds it -- answered as it is, nothing read or written. One drained is
       added again: it takes new chunks again (the metadata's). With `wipe`,
       wiped: its record of a format dropped */
    if let Some((_, d)) = v.state.device(&ident).filter(|(c, d)| c.host == host && d.slots == slots) {
        if wipe {
            return wipe_known(state, &disk, ident, slots, d.id);
        }
        if d.state != DeviceState::Draining {
            return Ok((ident, slots, d.id, false));
        }
        return match ask(state, &Command::DeviceAdd { host, ident: ident.clone(), slots })? {
            Answer::Device { id } => Ok((ident, slots, id, false)),
            other => Err(Failure::Other(alloc::format!("answered {:?}", other))),
        };
    }
    /* Nothing else holds it while it is looked at, recorded and wiped; then
       the cs takes it, and keeps it */
    if op == DeviceOp::Check {
        if let Some(holder) = disk.in_the_way() {
            return Err(Failure::Other(alloc::format!("{} is held by {}", ident, holder.as_str())));
        }
        let mut page = DmaBuffer::new(1).ok_or_else(|| String::from("no memory for a page to read it through"))?;
        if !matches!(contents(&disk, &mut page)?, Holds::Nothing) {
            return Err(Failure::Other(String::from("device already has data or an NBS format")));
        }
        // Zero is reserved for the preview of an unregistered device.
        return Ok((ident, slots, 0, false));
    }
    let claim = disk.claim_as("nbs").map_err(|holder| alloc::format!("{} is held by {}", ident, holder))?;
    let mut page = DmaBuffer::new(1).ok_or_else(|| String::from("no memory for a page to read it through"))?;
    let other = match contents(&disk, &mut page)? {
        Holds::Nothing => None,
        Holds::Nbs(_) if guarded => return Err(Failure::Other(String::from("device already has an NBS format"))),
        Holds::Nbs(s) if s.identity.cluster == cluster => None,
        Holds::Nbs(s) => Some(alloc::format!("is NBS's, of another NBS cluster ({}...)", codec::hex(&s.identity.cluster[..4]))),
        Holds::Other => Some(String::from("has something on it that is not NBS's -- a filesystem, a partition table?")),
    };
    if let (Some(what), false) = (&other, wipe) {
        return Err(Failure::Other(alloc::format!("{} {} -- `nbs devices add {} wipe` takes it all the same, and what \
                                                  is on it is lost", ident, what, word)));
    }
    let id = match ask(state, &Command::DeviceAdd { host, ident: ident.clone(), slots })? {
        Answer::Device { id } => id,
        other => return Err(Failure::Other(alloc::format!("answered {:?}", other))),
    };
    /* Wiped once the metadata has it, and not before: a refusal leaves what
       is on it as it was */
    let wiped = other.is_some();
    if wiped {
        if let Err(why) = wipe_first(&claim, &mut page) {
            return Err(Failure::Other(alloc::format!("{} is device {} in the metadata, and was not wiped: {} -- its \
                                                      cs leaves it alone", ident, id, why)));
        }
    }
    drop(claim);
    Ok((ident, slots, id, wiped))
}

/// Device `ident`, number `id` in the metadata, wiped as a person asks: its
/// first pages zeroed -- what was on it lost -- and the metadata's record of
/// its format dropped, for its cs to format it anew. Refused while its cs
/// holds it: one it serves is no device whose contents are lost.
fn wipe_known(state: &ModState, disk: &Disk, ident: String, slots: u32, id: u32)
              -> Result<(String, u32, u32, bool), Failure> {
    let claim = disk.claim_as("nbs")
        .map_err(|holder| alloc::format!("{} is held by {} -- a device its cs serves is not wiped", ident, holder))?;
    let mut page = DmaBuffer::new(1).ok_or_else(|| String::from("no memory for a page to write it through"))?;
    wipe_first(&claim, &mut page).map_err(|why| alloc::format!("{} was not wiped: {}", ident, why))?;
    match ask(state, &Command::DeviceFormatted { device: id, format: 0 })? {
        Answer::Device { .. } => {}
        other => {
            return Err(Failure::Other(alloc::format!("{} wiped, its format's record not dropped: answered {:?} -- \
                                                      asked again, it is", ident, other)));
        }
    }
    drop(claim);
    Ok((ident, slots, id, true))
}

/// Host `host`'s cs taken down in set `set` as a person finds its copy bad
/// -- the scrub's finding (N9e) -- at the set's version now: the set's version
/// after.
pub fn replica_bad(state: &ModState, set: u32, host: &str) -> Result<u32, Failure> {
    let v = caught_up(state)?;
    let cs = v.state.cs_of(host).map(|c| c.id)
        .ok_or_else(|| Failure::Other(alloc::format!("{} has no chunk server", host)))?;
    let version = v.state.sets().get(set as usize).map(|s| s.version)
        .ok_or_else(|| Failure::Other(alloc::format!("there is no set {}", set)))?;
    match ask(state, &Command::ReplicaBad { set, cs, version })? {
        Answer::Set { version } => Ok(version),
        other => Err(Failure::Other(alloc::format!("answered {:?}", other))),
    }
}

/// Device `ident` of `host`'s -- this host's where none is given -- given no
/// new chunks: a change of the metadata's alone, which any member asks.
pub fn device_drain(state: &ModState, host: Option<&str>, ident: &str) -> Result<u32, Failure> {
    let v = caught_up(state)?;
    let host = match host {
        Some(h) => String::from(h),
        None => this_host(&v)?,
    };
    match ask(state, &Command::DeviceDrain { host, ident: String::from(ident) })? {
        Answer::Device { id } => Ok(id),
        other => Err(Failure::Other(alloc::format!("answered {:?}", other))),
    }
}

/// `name` taken by no volume, snapshot or image yet: what a snapshot or a
/// clone is asked by. The metadata answers one asked again of the same
/// origin as done -- a proposal applied twice is one ask, and its answer is
/// the first's -- but a person asking again, or a tool, would take that for
/// a snapshot of what the volume holds now, which it is not: the name
/// refused here, and said (the review of 2026-11, its question 3).
fn name_free(v: &View, name: &str) -> Result<(), Failure> {
    let Some(e) = v.state.volume(name) else { return Ok(()) };
    let kind = match e.kind {
        Kind::Volume => "a volume",
        Kind::Image => "an image",
        Kind::Snapshot => "a snapshot",
    };
    Err(Failure::Other(alloc::format!("{} is {} already, made before: a name is not taken again -- delete it first, \
                                       or give another", name, kind)))
}

fn volume_id(a: Answer) -> Result<u32, Failure> {
    match a {
        Answer::Volume { id } => Ok(id),
        other => Err(Failure::Other(alloc::format!("answered {:?}", other))),
    }
}

/// Volume `name` made, `size_mib` MiB, its own host `host` -- this one where
/// none is given: its number.
pub fn volume_create(state: &ModState, name: &str, size_mib: u64, host: Option<&str>) -> Result<u32, Failure> {
    let v = caught_up(state)?;
    let host = match host {
        Some(h) => String::from(h),
        None => this_host(&v)?,
    };
    volume_id(ask(state, &Command::VolumeCreate { name: String::from(name), size_mib, host })?)
}

/// Volume `name` deleted: its number, 0 where it was gone already.
pub fn volume_delete(state: &ModState, name: &str) -> Result<u32, Failure> {
    caught_up(state)?;
    volume_id(ask(state, &Command::VolumeDelete { name: String::from(name) })?)
}

pub fn volume_resize(state: &ModState, name: &str, size_mib: u64) -> Result<u32, Failure> {
    caught_up(state)?;
    volume_id(ask(state, &Command::VolumeResize { name: String::from(name), size_mib })?)
}

/// A snapshot of volume `volume` as `name` (N10c2): attached, on this host,
/// its writer paused for it -- the member's to do -- else refused; detached,
/// taken as it is. `turn` given the time the answer is waited for.
pub fn volume_snapshot(state: &ModState, volume: &str, name: &str, turn: &mut dyn FnMut(u64))
    -> Result<u32, Failure>
{
    name_free(&caught_up(state)?, name)?;
    let cmd = Command::Snapshot { volume: String::from(volume), name: String::from(name),
                                  generation: crate::member::PAUSE_FIRST };
    volume_id(ask_turning(state, &cmd, turn)?)
}

/// Volume `name` made an image (N10d): read-only for good, cloned from --
/// refused while attached. Its number.
pub fn volume_freeze(state: &ModState, name: &str) -> Result<u32, Failure> {
    caught_up(state)?;
    volume_id(ask(state, &Command::Freeze { name: String::from(name) })?)
}

/// Volume `name`, a clone of image or snapshot `from`, its own host `host`
/// -- this one where none is given (N10d): thin, every chunk shared with
/// `from` until it is written. Its number.
pub fn volume_clone(state: &ModState, from: &str, name: &str, host: Option<&str>) -> Result<u32, Failure> {
    let v = caught_up(state)?;
    name_free(&v, name)?;
    let host = match host {
        Some(h) => String::from(h),
        None => this_host(&v)?,
    };
    volume_id(ask(state, &Command::Clone { from: String::from(from), name: String::from(name), host })?)
}

/// A size as it is typed: MiB, or with M, G or T after it.
pub fn parse_size(text: &str) -> Option<u64> {
    let (digits, shift) = match text.as_bytes().last()? {
        b'M' | b'm' => (&text[..text.len() - 1], 0),
        b'G' | b'g' => (&text[..text.len() - 1], 10),
        b'T' | b't' => (&text[..text.len() - 1], 20),
        _ => (text, 0),
    };
    let n: u64 = digits.parse().ok()?;
    n.checked_mul(1u64 << shift)
}

/// MiB, as a person reads them.
pub struct Mib(pub u64);

impl core::fmt::Display for Mib {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let m = self.0;
        if m >= 1 << 20 && m % (1 << 10) == 0 {
            write!(f, "{}.{} TiB", m >> 20, (m % (1 << 20)) * 10 >> 20)
        } else if m >= 1 << 10 {
            write!(f, "{}.{} GiB", m >> 10, (m % (1 << 10)) * 10 >> 10)
        } else {
            write!(f, "{} MiB", m)
        }
    }
}

fn slots_mib(slots: u64) -> Mib {
    Mib(slots * u64::from(CHUNK_MIB))
}

fn device_state(s: DeviceState) -> &'static str {
    match s {
        DeviceState::Active => "active",
        DeviceState::Draining => "draining",
        DeviceState::Failed => "failed",
    }
}

/// The hosts volume `v`'s replicas are on: each host and how many of its
/// chunks it has, the most first -- what a scheduler starts its VM by.
pub fn replica_hosts(s: &State, v: &Volume) -> Vec<(String, u64)> {
    let mut by: alloc::collections::BTreeMap<u32, u64> = alloc::collections::BTreeMap::new();
    for &c in v.map.iter() {
        let Some(set) = s.chunks().get(c as usize).and_then(|ch| s.sets().get(ch.set as usize)) else { continue };
        for cs in set.cs {
            *by.entry(cs).or_default() += 1;
        }
    }
    let mut out: Vec<(String, u64)> = by.into_iter()
        .filter_map(|(cs, n)| s.cs().get(cs as usize).map(|c| (c.host.clone(), n))).collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/* ---- what the shell says ---- */

pub fn show_cs(v: &View, out: &mut Output) {
    if v.state.cs().is_empty() {
        let _ = writeln!(out, "nbs: no chunk server has a device yet -- `nbs devices add <id>` on a member");
        return;
    }
    for c in v.state.cs() {
        let member = if v.state.member(&c.host).is_some() { "" } else { " (no member: takes no new chunks)" };
        let _ = writeln!(out, "  {:<16} {} of {} reserved, {} free, {} devices{}", c.host, slots_mib(c.reserved),
                         slots_mib(c.slots()), slots_mib(c.free()), c.devices.len(), member);
        for d in &c.devices {
            let _ = writeln!(out, "    device {:<4} {:<40} {:>12} {}", d.id, d.ident, alloc::format!("{}",
                             slots_mib(u64::from(d.slots))), device_state(d.state));
        }
    }
}

/// What a volume is, where it is not a plain one (N10d): an image, a
/// snapshot of a volume, or a clone of an image or a snapshot -- its origin
/// by name while it is there.
pub fn kind_text(s: &State, v: &Volume) -> Option<String> {
    let origin = || s.volumes().iter().find(|o| o.id == v.origin)
        .map_or_else(|| alloc::format!("volume {}, gone", v.origin), |o| o.name.clone());
    match v.kind {
        Kind::Volume if v.origin == 0 => None,
        Kind::Volume => Some(alloc::format!("a clone of {}", origin())),
        Kind::Image => Some(String::from("an image")),
        Kind::Snapshot => Some(alloc::format!("a snapshot of {}", origin())),
    }
}

fn attach_text(v: &Volume) -> String {
    match &v.writer {
        Some(w) => alloc::format!("attached on {} (generation {})", w.host, w.generation),
        None if !v.readers.is_empty() => alloc::format!("read-only on {}", v.readers.join(", ")),
        None => String::from("detached"),
    }
}

pub fn show_volumes(v: &View, out: &mut Output) {
    if v.state.volumes().is_empty() {
        let _ = writeln!(out, "nbs: no volume yet -- `nbs volume create <name> <size>`");
        return;
    }
    let mut vols: Vec<&Volume> = v.state.volumes().iter().collect();
    vols.sort_by(|a, b| a.name.cmp(&b.name));
    for vol in vols {
        let kind = kind_text(&v.state, vol).map_or_else(String::new, |k| alloc::format!(", {}", k));
        let _ = writeln!(out, "  {:<24} volume {:<5} {:>10}  {} chunks, of {}, {}{}", vol.name, vol.id,
                         alloc::format!("{}", Mib(vol.size_mib)), vol.map.len(), vol.host, attach_text(vol), kind);
    }
}

pub fn show_volume(v: &View, name: &str, out: &mut Output) -> Result<(), String> {
    let vol = v.state.volume(name).ok_or_else(|| alloc::format!("no volume {}", name))?;
    let kind = kind_text(&v.state, vol).map_or_else(String::new, |k| alloc::format!(", {}", k));
    let _ = writeln!(out, "nbs: volume {} ({}), {}, {} chunks of {} MiB, its own host {}, {}{}", vol.name, vol.id,
                     Mib(vol.size_mib), vol.map.len(), CHUNK_MIB, vol.host, attach_text(vol), kind);
    let hosts = replica_hosts(&v.state, vol);
    let line: Vec<String> = hosts.iter().map(|(h, n)| alloc::format!("{} {}", h, n)).collect();
    let _ = writeln!(out, "  replicas, chunks a host: {}", line.join(", "));
    Ok(())
}
