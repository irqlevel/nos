//! `hv clone <from> <to> [port=N] [bulk [also=<name> ...]]`, and the host API's clone: a VM's folder
//! copied into a new one -- a VM of the same machine, its disks as they are
//! now, that boots as a machine of its own:
//!
//! - the disks in its folder copied with their holes left out: only what
//!   the source's filesystem keeps on the device is read
//!   (`kcore::fs::Image::extent`), and of that only what is not zeros is
//!   written -- a disk of 20 GiB with 2 GiB on it costs 2 GiB, its copy
//!   too. A read-only disk outside the folder -- an installer's ISO -- is
//!   shared by its path; a written one is refused, since two VMs writing
//!   one disk wreck it. With `bulk` the disks are scanned in order and
//!   written as guest images, which can reserve unwritten blocks too;
//! - its kernel and initrd copied when they are in the folder, and its
//!   cloud-init seed made anew: a new instance-id and its own name in the
//!   meta-data, the user-data the source was given (`hv create` keeps it in
//!   the folder) -- so cloud-init runs for it as for a new machine: its own
//!   name, its own SSH host keys. Its /etc/machine-id is the source's,
//!   which a distribution writes once (`docs/hypervisor.md`);
//! - its vm.toml the source's, the operator's lines kept, with what makes a
//!   machine itself made new: a new UUID, a port of the switch -- a MAC and
//!   an address -- that no other VM's vm.toml names and no other VM being
//!   made or cloned has been given, when the source had one (`port=` says
//!   which), no forwards, no `ip=` on its command line, and not protected.
//!
//! Refused while the source is on the list -- hv stop it first: its disks
//! are held to read while they are copied (`kcore::fs::Image`), which a guest
//! writing them would refuse -- and when the new name has a folder. Both
//! names are held while it runs. The room it takes is asked for before
//! anything is written (`kcore::fs::space`), and what fails, or is stopped,
//! leaves nothing behind -- what could not be taken away is said.

use alloc::string::String;
use alloc::vec::Vec;

use kcore::consts::NS_PER_SEC;
use kcore::fs::{File, Image, ImageQueue, Open, Started};

use crate::cloud::{self, Made, Rate};
use crate::config::Config;
use crate::guest;
use crate::net;
use crate::store::{self, Folder};
use crate::vms::{Reserved, Vms};
use crate::work::{self, Work};

pub const USAGE: &str = "hv clone <from> <to> [port=N] [bulk [also=<name> ...]]";
/// Bound the queued copy buffers to 4 MiB across all destinations.
const MAX_TARGETS: usize = 4;
const DEPTH: usize = 4;
/// What a disk is read in, and what of a piece is written at a time: the
/// blocks that are not zeros. A quarter of a MiB, half what the kernel's
/// heap gives in one block (its pages are at most 128 together).
const CHUNK: usize = 256 * 1024;
const BLOCK: usize = 4096;
/// Room asked for beyond what is copied, for the new files' own blocks --
/// ext2's indirect ones are a thousandth of what they point at -- and a
/// MiB for the rest.
const SLACK_SHARE: u64 = 64;
const SLACK_MIN: u64 = 1024 * 1024;
const MIB: u64 = 1024 * 1024;
/// How far apart the progress lines are.
const REPORT_NS: u64 = 5 * NS_PER_SEC;
/// The most user-data read back from the source's folder.
const MAX_USER_DATA: usize = cloud::MAX_USER_DATA;

/// A file of the source's copied into the clone's folder: where from and
/// where to, held to read while it is copied.
struct Copy {
    from: String,
    name: String,
    image: Image,
    size: u64,
    /// Bytes to scan. For a bulk copy this includes the holes.
    data: u64,
    scan: Scan,
}

/// What a clone came to.
pub struct Cloned {
    /// Its vm.toml.
    pub file: String,
    /// Each file copied: its path in the clone's folder, its size and how
    /// much of it was written. A bulk copy can also reserve unwritten blocks.
    pub copied: Vec<(String, u64, u64)>,
    pub port: Option<u32>,
    /// Its seed was made anew.
    pub seed: bool,
}

/// `hv clone <from> <to> [port=N] [bulk [also=<name> ...]]`.
pub fn command(root: &str, vms: &Vms, args: &str, work: &mut dyn Work) {
    let mut words = args.split_ascii_whitespace();
    let (Some(from), Some(to)) = (words.next(), words.next()) else {
        kcore::task::set_exit_code(2);
        let _ = writeln!(work, "{}", USAGE);
        return;
    };
    let mut port = None;
    let mut bulk = false;
    let mut names = [to; MAX_TARGETS];
    let mut count = 1;
    for word in words {
        if word == "bulk" && !bulk {
            bulk = true;
            continue;
        }
        if let Some(name) = word.strip_prefix("also=").filter(|s| !s.is_empty() && count < MAX_TARGETS) {
            names[count] = name;
            count += 1;
            continue;
        }
        match word.strip_prefix("port=").map(str::parse::<u32>) {
            Some(Ok(p)) if port.is_none() => port = Some(p),
            _ => {
                kcore::task::set_exit_code(2);
                let _ = writeln!(work, "{}", USAGE);
                return;
            }
        }
    }
    if count > 1 && !bulk {
        kcore::task::set_exit_code(2);
        let _ = writeln!(work, "{}", USAGE);
        return;
    }
    match clone_set(root, vms, from, &names[..count], port, bulk, work) {
        Ok(clones) => for (to, c) in names.iter().zip(clones) {
            for (path, size, written) in &c.copied {
                let rest = if bulk { "zeros skipped, space may be reserved" } else { "the rest holes" };
                let _ = writeln!(work, "hv: {}: {} MiB written of {} MiB, {}", path,
                                 written.div_ceil(MIB), size.div_ceil(MIB), rest);
            }
            let _ = write!(work, "hv: {} written -- hv start {} boots it", c.file, to);
            if let Some(p) = c.port {
                let _ = write!(work, ", at {} (port {})", net::dotted(net::port_ip(p as usize)), p);
            }
            let _ = writeln!(work, "{}", if c.seed { ", cloud-init given a seed of its own" } else { "" });
        }
        Err(e) => {
            kcore::task::set_exit_code(1);
            let _ = writeln!(work, "hv: {}", e);
        }
    }
}

/// The name of a file directly in `folder` that `path` -- one of its
/// vm.toml's, resolved -- is, if it is one.
fn in_folder<'a>(folder: &Folder, path: &'a str) -> Option<&'a str> {
    path.strip_prefix(folder.path.as_str())?.strip_prefix('/').filter(|rest| !rest.is_empty())
}

/// Keep the data ranges from the space check while the image holds
/// the file stable. On a fragmented disk or under memory pressure fall
/// back to walking the map twice. The bound is 64 KiB per source.
enum Scan {
    Ranges(Vec<(u64, u64)>),
    Walk,
    Bulk,
}

fn plan(image: &Image, path: &str, size: u64, work: &dyn Work) -> Result<(u64, Scan), String> {
    const MAX_RANGES: usize = 4096;
    let (mut at, mut data) = (0u64, 0u64);
    let mut scan = Scan::Ranges(Vec::new());
    while at < size {
        if work.cancelled() {
            return Err(String::from(work::STOPPED));
        }
        let (start, end) = image.extent(at).map_err(|e| alloc::format!("{}: {}", path, e))?;
        at = end;
        if start == end {
            continue;
        }
        data += end - start;
        if let Scan::Ranges(ranges) = &mut scan {
            if let Some(last) = ranges.last_mut().filter(|last| last.1 == start) {
                last.1 = end;
            } else if ranges.len() < MAX_RANGES && ranges.try_reserve(1).is_ok() {
                ranges.push((start, end));
            } else {
                scan = Scan::Walk;
            }
        }
    }
    Ok((data, scan))
}

/// The VM `from`'s folder under `root` cloned into a new one, `to`, at
/// `port` of the switch when asked: what it came to, or why not. Its lines,
/// its progress and whether to stop are `work`'s; what it came to is the
/// hypervisor's log's too, a shell's or the host API's.
pub fn clone(root: &str, vms: &Vms, from: &str, to: &str, port: Option<u32>, bulk: bool, work: &mut dyn Work)
             -> Result<Cloned, String> {
    clone_set(root, vms, from, &[to], port, bulk, work)?.pop().ok_or_else(|| String::from("no clone"))
}

fn clone_set(root: &str, vms: &Vms, from: &str, names: &[&str], port: Option<u32>, bulk: bool, work: &mut dyn Work)
             -> Result<Vec<Cloned>, String> {
    let cloned = copy(root, vms, from, names, port, bulk, work);
    match &cloned {
        Ok(clones) => for (to, c) in names.iter().zip(clones) {
            let written: u64 = c.copied.iter().map(|&(_, _, written)| written).sum();
            kcore::flog!(crate::HV, "vm {} cloned from {} -- {}, {} file{} copied, {} MiB written", to, from, c.file,
                         c.copied.len(), if c.copied.len() == 1 { "" } else { "s" }, written.div_ceil(1024 * 1024));
        }
        Err(why) => for to in names {
            kcore::flog_limited!(crate::HV, "vm {} not cloned from {} -- {}", to, from, why);
        },
    }
    cloned
}

/// Keep names and ports reserved until every destination is complete
/// or all newly created files have been rolled back.
struct Target<'a> {
    folder: Folder,
    config: String,
    seed: Option<Vec<u8>>,
    made: Made,
    result: Cloned,
    held: Reserved<'a>,
}

fn copy(root: &str, vms: &Vms, from: &str, names: &[&str], port: Option<u32>, bulk: bool, work: &mut dyn Work)
        -> Result<Vec<Cloned>, String> {
    let oom = || String::from("out of memory");
    let source = store::folder_of(root, from)?;
    let _from = vms.reserve(from, crate::vms::CLONED)?;
    let mut targets = Vec::new();
    targets.try_reserve_exact(names.len()).map_err(|_| oom())?;
    for &to in names {
        if let Some(why) = store::name_refused(to) {
            return Err(why);
        }
        if from == to {
            return Err(String::from("a vm is cloned to a name of its own"));
        }
        let folder = Folder { name: String::from(to), path: store::join(root, to).ok_or_else(oom)? };
        if kcore::fs::list(&folder.path).is_ok() || kcore::fs::size(&folder.path).is_ok() {
            return Err(alloc::format!("{} is there already -- not written over", folder.path));
        }
        let held = vms.reserve(to, crate::vms::MADE)?;
        let file = store::join(&folder.path, store::CONFIG).ok_or_else(oom)?;
        let result = Cloned { file, copied: Vec::new(), port: None, seed: false };
        targets.push(Target { folder, config: String::new(), seed: None, made: Made::new(), result, held });
    }
    let (text, was) = store::load_text(&source)?;
    let o = store::options(&source, &was)?;
    /* A device is the VM's own: a clone would have two VMs on it -- or,
     * read-only, never both running, the block layer's claim on it being
     * the one VM's. So is a volume of NBS's, whose writer is one. */
    if let Some((device, _)) = o.disks.iter().find(|(p, _)| !crate::devices::is_file(p)) {
        return Err(alloc::format!("its disk {} is a device of nos's or a volume of NBS's, which a clone cannot \
                                   share -- give the clone a disk of its own", device));
    }

    /* What is copied, what is shared, what is made anew: the new
     * configuration's paths are the clone's folder's, by name. */
    let mut c: Config = was.clone();
    let mut copies: Vec<Copy> = Vec::new();
    let mut seed = false;
    let mut copy = |path: &str, what: &str, bulk: bool| -> Result<String, String> {
        let name = in_folder(&source, path)
            .ok_or_else(|| alloc::format!("its {} {} is outside its folder", what, path))?;
        if name.contains('/') {
            return Err(alloc::format!("its {} {} is in a folder of its folder's -- a clone copies the files of the \
                                       folder alone", what, path));
        }
        let image = Image::open(path, false)
            .map_err(|_| alloc::format!("{} could not be held to read -- a guest writes it?", path))?;
        let size = image.size().map_err(|e| alloc::format!("{}: {}", path, e))?;
        let (data, scan) = if bulk { (size, Scan::Bulk) } else { plan(&image, path, size, work)? };
        copies.try_reserve(1).map_err(|_| oom())?;
        copies.push(Copy { from: String::from(path), name: String::from(name), image, size, data, scan });
        Ok(String::from(name))
    };
    if in_folder(&source, &o.kernel).is_some() {
        c.options.kernel = copy(&o.kernel, "kernel", false)?;
    }
    if let Some(initrd) = o.initrd.as_deref().filter(|i| in_folder(&source, i).is_some()) {
        c.options.initrd = Some(copy(initrd, "initrd", false)?);
    }
    for (i, (path, ro)) in o.disks.iter().enumerate() {
        match in_folder(&source, path) {
            Some(name) if name == cloud::SEED && *ro => {
                c.options.disks[i].0 = String::from(cloud::SEED);
                seed = true;
            }
            Some(_) => c.options.disks[i].0 = copy(path, "disk", bulk)?,
            None if *ro => {}
            None => {
                return Err(alloc::format!("its disk {} is outside its folder, and written: two vms writing one disk \
                                           wreck it -- copy it into the folder, or make it :ro", path));
            }
        }
    }
    drop(copy);
    c.options.forwards.clear();
    c.options.cmdline = c.options.cmdline.as_deref().map(crate::config::without_ip);
    c.protected = false;
    /* The user-data it is given: the source's, as its folder keeps it --
     * or, for a VM made before folders kept it, the keys nos's sshd lets in,
     * which the source's disk already has. */
    let user_path = store::join(&source.path, cloud::USER_DATA).ok_or_else(oom)?;
    let user = match kcore::fs::read(&user_path, MAX_USER_DATA) {
        Ok(bytes) => Some(String::from_utf8(bytes).map_err(|_| alloc::format!("{} is not UTF-8 text", user_path))?),
        Err(kcore::error::Error::NotFound) if seed => {
            let _ = writeln!(work, "hv: {} has no user-data kept -- {}'s seed gives the keys nos's sshd lets in, and \
                                    no password", from, names[0]);
            Some(cloud::user_data(&cloud::keys(), None))
        }
        Err(kcore::error::Error::NotFound) => None,
        /* There, and not read: what its source was given is not known, and
         * the clone is not given the default keys in its place. */
        Err(kcore::error::Error::InvalidValue) => {
            return Err(alloc::format!("{} is more than the {} bytes a vm's user-data may be", user_path,
                                      MAX_USER_DATA));
        }
        Err(e) => return Err(alloc::format!("{} could not be read -- {}", user_path, e)),
    };
    let data = copies.iter().try_fold(0u64, |sum, c| sum.checked_add(c.data))
        .ok_or_else(|| String::from("the disks are too large to copy together"))?;
    let mut need = 0u64;
    for (i, dst) in targets.iter_mut().enumerate() {
        c.options.uuid = Some(guest::random_uuid());
        c.options.port = if was.options.port.is_some() || port.is_some() {
            Some(store::take_port(root, vms, &dst.held, if i == 0 { port } else { None })?)
        } else {
            None
        };
        store::options_checked(&dst.folder, &c)?;
        dst.config = crate::config::rewrite(&text, &c)?;
        dst.result.port = c.options.port;
        dst.result.copied.try_reserve_exact(copies.len()).map_err(|_| oom())?;
        dst.made.files.try_reserve_exact(copies.len() + 3).map_err(|_| oom())?;
        if let (Some(u), true) = (&user, seed) {
            dst.seed = Some(cloud::seed(&dst.folder.name, u)?);
            dst.result.seed = true;
        }
        let small = dst.seed.as_ref().map_or(0, Vec::len) + user.as_ref().map_or(0, String::len) + dst.config.len();
        need = need.saturating_add(data).saturating_add(small as u64);
    }
    let want = need.saturating_add(need / SLACK_SHARE + SLACK_MIN * targets.len() as u64);
    match kcore::fs::space(&targets[0].folder.path) {
        Ok(space) if space.free_bytes < want => {
            return Err(alloc::format!("{} MiB to copy, and {} MiB free where it goes", want.div_ceil(MIB),
                                      space.free_bytes / MIB));
        }
        Ok(_) => {}
        Err(_) => {
            let _ = writeln!(work, "hv: {}'s filesystem does not say how much room it has -- copied without asking",
                             targets[0].folder.path);
        }
    }

    let mut result = Vec::new();
    result.try_reserve_exact(targets.len()).map_err(|_| oom())?;
    if let Err(mut why) = fill(&mut targets, &copies, data, user.as_deref(), work) {
        for dst in &mut targets {
            why = dst.made.undone(why);
        }
        return Err(why);
    }
    for mut dst in targets {
        dst.made.keep();
        result.push(dst.result);
    }
    Ok(result)
}

fn fill(targets: &mut [Target], copies: &[Copy], data: u64, user: Option<&str>, work: &mut dyn Work)
        -> Result<(), String> {
    let oom = || String::from("out of memory");
    let mut buf = Vec::new();
    buf.try_reserve_exact(CHUNK).map_err(|_| oom())?;
    buf.resize(CHUNK, 0);
    for dst in targets.iter_mut() {
        let path = &dst.folder.path;
        store::make_dirs(path).map_err(|_| alloc::format!("{} could not be made", path))?;
        dst.made.folder = Some(path.clone());
    }
    let started = kcore::time::boot_time_ns();
    let mut progress = Progress { done: 0, total: data, started, reported: started };
    for each in copies {
        let mut writers = Vec::new();
        writers.try_reserve_exact(targets.len()).map_err(|_| oom())?;
        for dst in targets.iter_mut() {
            let path = store::join(&dst.folder.path, &each.name).ok_or_else(oom)?;
            if matches!(each.scan, Scan::Bulk) {
                let _ = writeln!(work, "hv: {} -- bulk copy of {} MiB into {}", each.from, each.size.div_ceil(MIB), path);
            } else {
                let _ = writeln!(work, "hv: {} -- {} MiB, {} MiB of it data -- into {}", each.from,
                                 each.size.div_ceil(MIB), each.data.div_ceil(MIB), path);
            }
            writers.push(Writer::open(each, &path, &mut dst.made)?);
            dst.result.copied.push((path, each.size, 0));
        }
        let written = copy_file(each, &mut buf, &mut progress, &mut writers, work)?;
        for dst in targets.iter_mut() {
            if let Some(last) = dst.result.copied.last_mut() {
                last.2 = written;
            }
        }
    }
    // A VM becomes visible only after every disk has synced. All
    // names remain reserved until the last configuration is written.
    for dst in targets {
        for (name, bytes) in [(cloud::USER_DATA, user.map(str::as_bytes)), (cloud::SEED, dst.seed.as_deref()),
                              (store::CONFIG, Some(dst.config.as_bytes()))] {
            if work.cancelled() {
                return Err(String::from(work::STOPPED));
            }
            let Some(contents) = bytes else { continue };
            let path = store::join(&dst.folder.path, name).ok_or_else(oom)?;
            kcore::fs::create(&path, contents).map_err(|e| alloc::format!("{} could not be written -- {}", path, e))?;
            dst.made.files.push(path);
        }
    }
    if work.cancelled() { Err(String::from(work::STOPPED)) } else { Ok(()) }
}

/// A local raw image copied to a VM's new disk with the same sparse copy as
/// a clone's. The source is held to read and left untouched; the new file is
/// in `made` from its create on, so a failed or cancelled copy is removed.
pub fn copy_raw(from: &str, to: &str, made: &mut Made, work: &mut dyn Work) -> Result<u64, String> {
    let image = Image::open(from, false)
        .map_err(|_| alloc::format!("{} could not be held to read -- a guest writes it?", from))?;
    let size = image.size().map_err(|e| alloc::format!("{}: {}", from, e))?;
    let (data, scan) = plan(&image, from, size, work)?;
    let each = Copy { from: String::from(from), name: String::from(to), image, size, data, scan };
    let mut buf = Vec::new();
    buf.try_reserve_exact(CHUNK).map_err(|_| String::from("out of memory"))?;
    buf.resize(CHUNK, 0);
    let started = kcore::time::boot_time_ns();
    let mut progress = Progress { done: 0, total: data, started, reported: started };
    let _ = writeln!(work, "hv: {} -- {} MiB, {} MiB of it data -- into {}", from, size.div_ceil(MIB),
                     data.div_ceil(MIB), to);
    let writer = Writer::open(&each, to, made)?;
    copy_file(&each, &mut buf, &mut progress, &mut [writer], work)?;
    Ok(size)
}

/// How far the copy has got, over every file: what of the data has been
/// read, and when it was last said.
struct Progress {
    done: u64,
    total: u64,
    started: u64,
    reported: u64,
}

/// A short per-destination queue lets the next read overlap independent
/// writes. A failed completion, including the last one, fails the whole
/// copy. Image close drains any outstanding buffers before rollback.
enum Writer {
    Sparse(File),
    Bulk { queue: ImageQueue, busy: [bool; DEPTH] },
}

impl Writer {
    fn open(each: &Copy, path: &str, made: &mut Made) -> Result<Self, String> {
        let how = Open { write: true, create: true, exclusive: true, truncate: false };
        let dst = File::open_with(path, how).map_err(|e| alloc::format!("{} could not be made -- {}", path, e))?;
        made.files.push(String::from(path));
        dst.set_len(each.size)
            .map_err(|e| alloc::format!("{}: {} bytes do not fit there -- {}", path, each.size, e))?;
        if !matches!(each.scan, Scan::Bulk) {
            return Ok(Self::Sparse(dst));
        }
        // Pin the name while switching from the sizing handle to the image.
        let pin = File::open_with(path, Open::default()).map_err(|e| alloc::format!("{}: {}", path, e))?;
        let id = dst.identity().ok_or_else(|| alloc::format!("{}: no file identity", path))?;
        if pin.identity() != Some(id) {
            return Err(alloc::format!("{} changed while sizing it", path));
        }
        drop(dst);
        let image = Image::open(path, true).map_err(|e| alloc::format!("{}: {}", path, e))?;
        if image.identity() != Some(id) || image.size().ok() != Some(each.size) {
            return Err(alloc::format!("{} changed while opening it for a bulk copy", path));
        }
        let queue = image.into_queue(DEPTH, CHUNK).map_err(|e| alloc::format!("{}: {}", path, e))?;
        Ok(Self::Bulk { queue, busy: [false; DEPTH] })
    }

    fn wait(queue: &ImageQueue, busy: &mut [bool; DEPTH], all: bool, work: &dyn Work) -> Result<(), String> {
        while if all { busy.contains(&true) } else { !busy.contains(&false) } {
            if work.cancelled() {
                return Err(String::from(work::STOPPED));
            }
            let mut failed = false;
            let n = queue.reap(|k, ok| {
                busy[k] = false;
                failed |= !ok;
            });
            if failed {
                return Err(String::from("a queued disk write failed"));
            }
            if n == 0 {
                queue.wait(kcore::time::Duration::from_millis(100));
            }
        }
        Ok(())
    }

    fn write(&mut self, pos: u64, buf: &[u8], work: &dyn Work) -> Result<(), String> {
        let error = |e| alloc::format!("writing at {} failed -- {}", pos, e);
        let (queue, busy) = match self {
            Self::Sparse(dst) => return dst.write_at(pos, buf).map_err(error),
            Self::Bulk { queue, busy } => (queue, busy),
        };
        Self::wait(queue, busy, false, work)?;
        let k = busy.iter().position(|&b| !b).ok_or_else(|| String::from("no free copy slot"))?;
        {
            let mut data = queue.lend(k).ok_or_else(|| String::from("copy buffer unavailable"))?;
            data[..buf.len()].copy_from_slice(buf);
        }
        if let Started::InFlight = queue.start(k, true, pos, buf.len()).map_err(error)? {
            busy[k] = true;
            queue.kick();
        }
        Ok(())
    }

    fn sync(&mut self, work: &dyn Work) -> Result<(), String> {
        match self {
            Self::Sparse(dst) => dst.sync(),
            Self::Bulk { queue, busy } => {
                Self::wait(queue, busy, true, work)?;
                queue.image().sync()
            }
        }.map_err(|e| alloc::format!("syncing the copy failed -- {}", e))
    }
}

fn copy_file(each: &Copy, buf: &mut [u8], progress: &mut Progress, writers: &mut [Writer],
             work: &mut dyn Work) -> Result<u64, String> {
    let mut written = 0u64;
    /* A sparse clone saves each 4 KiB hole. A bulk clone keeps a whole
     * piece if any of it is data. Small gaps then cost no extra extents
     * in the destination or runs in a guest's in-memory block map. */
    let block = if matches!(each.scan, Scan::Bulk) { CHUNK } else { BLOCK };
    let mut at = 0u64;
    let mut index = 0;
    while at < each.size {
        if work.cancelled() {
            return Err(String::from(work::STOPPED));
        }
        let (start, end) = match &each.scan {
            Scan::Bulk => (at, each.size),
            Scan::Ranges(ranges) => {
                let Some(&range) = ranges.get(index) else { break };
                index += 1;
                range
            }
            Scan::Walk => each.image.extent(at).map_err(|e| alloc::format!("{}: {}", each.from, e))?,
        };
        let mut pos = start;
        while pos < end {
            if work.cancelled() {
                return Err(String::from(work::STOPPED));
            }
            let n = usize::try_from(end - pos).map_or(buf.len(), |n| n.min(buf.len()));
            let piece = &mut buf[..n];
            each.image.read_at(pos, piece).map_err(|e| alloc::format!("{}: reading it failed -- {}", each.from, e))?;
            /* The blocks that are not zeros, in runs, each run one write. */
            let mut k = 0;
            while k < n {
                let end_of = |k: usize| (k + block).min(n);
                if diskimage::zeros(&piece[k..end_of(k)]) {
                    k = end_of(k);
                    continue;
                }
                let mut run = end_of(k);
                while run < n && !diskimage::zeros(&piece[run..end_of(run)]) {
                    run = end_of(run);
                }
                for writer in &mut *writers {
                    writer.write(pos + k as u64, &piece[k..run], work)?;
                }
                written += (run - k) as u64;
                k = run;
            }
            pos += n as u64;
            progress.done += n as u64;
            work.progress(progress.done, progress.total);
            let now = kcore::time::boot_time_ns();
            if now.saturating_sub(progress.reported) >= REPORT_NS {
                progress.reported = now;
                let ns = now.saturating_sub(progress.started);
                let action = if matches!(each.scan, Scan::Bulk) { "scanned" } else { "copied" };
                let _ = writeln!(work, "hv: {} of {} MiB {}, {} s, {}", progress.done / MIB,
                                 progress.total.div_ceil(MIB), action, ns / NS_PER_SEC, Rate::of(progress.done, ns));
            }
        }
        at = end.max(start);
    }
    for writer in writers {
        writer.sync(work)?;
    }
    Ok(written)
}
