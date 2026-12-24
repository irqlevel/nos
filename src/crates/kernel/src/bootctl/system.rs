//! Installation never replaces a live file. The last rename publishes the
//! manifest, after all versioned files have been flushed and read back.
use alloc::{format, string::String, vec::Vec};
use bootfat::{release::{self, Entry, Manifest}, state::{Release, State}, Result};
use core::fmt::Write;
use fs::{archive::{Image, Input}, vfs::{Open, Vfs, OPEN_READ, OPEN_WRITE, OPEN_EXCLUSIVE, OPEN_HOLD}, vnode::Kind};
use kcore::cmd::Output;
use sha2::{Digest, Sha256};
use super::{buffer, scan, source, ABI, OOM};

const DIR: &str = "/boot/nos";
const BAD: &str = "invalid or incomplete installed release";
const SYNC: &str = "cannot sync system files";

pub(super) fn root() -> Result<&'static Vfs> {
    let vfs = fs::vfs_instance().ok_or("no root filesystem")?;
    let info = vfs.mount_info_of(b"/").ok_or("missing root mount")?;
    if info.fs_name != "ext4" || info.read_only || info.device == 0 {
        return Err("bootctl requires a writable ext4 root");
    }
    Ok(vfs)
}

fn same(vfs: &Vfs, path: &str) -> Result<()> {
    if vfs.mount_id(path.as_bytes()) != vfs.mount_id(b"/") {
        return Err("system paths must be on the root filesystem");
    }
    Ok(())
}

pub(super) fn directory(vfs: &Vfs, path: &str) -> Result<()> {
    same(vfs, path)?;
    if vfs.stat(path.as_bytes()).is_some_and(|s| s.kind == Kind::Dir) || vfs.create(path.as_bytes(), true) {
        Ok(())
    } else { Err("cannot create system directory") }
}

pub(super) fn create(vfs: &Vfs, path: &str, data: &[u8]) -> Result<()> {
    same(vfs, path)?;
    let file = Open::new(vfs, path.as_bytes(), OPEN_WRITE | OPEN_EXCLUSIVE).ok_or("cannot create new system file")?;
    if !file.write(data) || !file.sync() { return Err(SYNC); }
    Ok(())
}

fn held<'a>(vfs: &'a Vfs, path: &str) -> Result<Open<'a>> {
    same(vfs, path)?;
    Open::new(vfs, path.as_bytes(), OPEN_READ | OPEN_HOLD).ok_or(BAD)
}

fn record(id: Release) -> String { format!("{DIR}/{}.manifest", id.name()) }
pub(super) fn kernel(id: Release) -> String { format!("/boot/kernel64.{}.elf", id.name()) }

fn destination(id: Release, item: &Entry<'_>) -> Result<String> {
    let name = id.name();
    Ok(match item.path {
        release::KERNEL => kernel(id),
        "/VERSION" => format!("/lib/nos/{name}/VERSION"),
        path => if let Some(module) = item.module() {
            format!("/lib/modules/{name}/{module}.ko")
        } else {
            let rest = path.strip_prefix("/lib/").ok_or(BAD)?;
            format!("/lib/nos/{name}/{rest}")
        },
    })
}

fn contents(file: &Open<'_>, limit: usize) -> Result<Vec<u8>> {
    let n = file.size();
    if n == 0 || n > limit { return Err(BAD); }
    let mut bytes = buffer(n)?;
    if !file.seek(0) || file.read(&mut bytes) != Some(n) { return Err(BAD); }
    Ok(bytes)
}

fn hash(file: &Open<'_>) -> Result<[u8; 32]> {
    let mut buf = buffer(64 * 1024)?;
    let mut hash = Sha256::new();
    if !file.seek(0) { return Err("seek failed"); }
    let mut left = file.size();
    while left != 0 {
        let n = left.min(buf.len());
        if file.read(&mut buf[..n]) != Some(n) { return Err("short file read"); }
        hash.update(&buf[..n]);
        left -= n;
    }
    Ok(hash.finalize().into())
}

fn check_file(vfs: &Vfs, path: &str, item: &Entry<'_>, system: &Manifest<'_>) -> Result<()> {
    let file = held(vfs, path)?;
    if file.size() != item.bytes || hash(&file)? != item.sha {
        return Err("system file size or SHA-256 mismatch");
    }
    if item.module().is_some() {
        let mut header = [0; 20];
        let mut info = [0; 128];
        if !file.seek(0) || file.read(&mut header) != Some(header.len()) || !file.seek(item.descriptor)
            || file.read(&mut info) != Some(info.len()) { return Err(BAD); }
        item.check_module(&header, &info, system.abi)?;
    } else if item.path == "/VERSION" {
        let data = contents(&file, 1024)?;
        let text = core::str::from_utf8(&data).map_err(|_| BAD)?;
        for (key, val) in [("arch=", "x86_64"), ("bootctl=", "1"), ("version=", system.version.name()),
            ("revision=", system.revision), ("module_abi=", system.abi)] {
            if !text.lines().filter_map(|s| s.strip_prefix(key)).eq([val]) { return Err(BAD); }
        }
    }
    Ok(())
}

fn collision_id(system: &Manifest<'_>, data: &[u8]) -> Result<Release> {
    let h = Sha256::digest(data);
    let name = system.version.name();
    Release::parse(&format!("{}+{:012x}", &name[..name.len().min(27)],
        u64::from_be_bytes([0, 0, h[0], h[1], h[2], h[3], h[4], h[5]])))
}

fn validate_id(system: &Manifest<'_>, id: Release, data: &[u8]) -> Result<()> {
    if id != system.version && id != collision_id(system, data)? { return Err(BAD); }
    Ok(())
}

pub(super) struct Checked {
    pub len: usize,
    pub abi: String,
    pub digest: [u8; 32],
}

fn check(vfs: &Vfs, id: Release, system: &Manifest<'_>) -> Result<Checked> {
    for entry in &system.entries {
        check_file(vfs, &destination(id, entry)?, entry, system)?;
    }
    let file = held(vfs, &kernel(id))?;
    let len = file.size();
    let digest = scan(len, system.abi, |_, data| source(&file, data))?;
    Ok(Checked { len, abi: String::from(system.abi), digest })
}

pub(super) fn verify(id: Release, running: bool) -> Result<Checked> {
    let vfs = fs::vfs_instance().ok_or(BAD)?;
    let data = contents(&held(vfs, &record(id))?, release::MAX_BYTES)?;
    let system = Manifest::parse(&data)?;
    validate_id(&system, id, &data)?;
    if running {
        let mut version = [0; 160];
        let n = kcore::procinfo::version(&mut version);
        let expected = format!("nos {} ({})", system.version.name(), system.revision);
        if &version[..n] != expected.as_bytes() || system.abi != ABI {
            return Err("running kernel does not match the boot manifest");
        }
    }
    check(vfs, id, &system)
}

fn extract(vfs: &Vfs, image: &mut Image<'_>, id: Release, item: &Entry<'_>, system: &Manifest<'_>) -> Result<()> {
    let path = destination(id, item)?;
    same(vfs, &path)?;
    // A restart can reuse a complete, verified file of an unpublished set.
    if vfs.stat(path.as_bytes()).is_some() { return check_file(vfs, &path, item, system); }
    let temp = format!("{path}.part");
    if vfs.stat(temp.as_bytes()).is_some() && !vfs.remove_one(temp.as_bytes(), Kind::File) {
        return Err("cannot discard interrupted transfer");
    }
    let output = Open::new(vfs, temp.as_bytes(), OPEN_WRITE | OPEN_EXCLUSIVE).ok_or("cannot create system file")?;
    let mut count = 0usize;
    let n = image.extract(item.path, |bytes| {
        count = count.checked_add(bytes.len()).filter(|&n| n <= item.bytes).ok_or(BAD)?;
        if !output.write(bytes) { return Err("system write failed"); }
        Ok(())
    })?;
    if n != item.bytes as u64 || !output.sync() { return Err(SYNC); }
    drop(output);
    check_file(vfs, &temp, item, system)?;
    if !vfs.rename(temp.as_bytes(), path.as_bytes()) { return Err("cannot publish system file"); }
    Ok(())
}

pub(super) fn install(path: &str, expected: &str, out: &mut Output) -> Result<()> {
    let vfs = root()?;
    let expected = release::digest(expected)?;
    let mut input = Input(Open::new(vfs, path.as_bytes(), OPEN_READ | OPEN_HOLD).ok_or("cannot hold image for reading")?);
    if hash(&input.0)? != expected { return Err("bad system image SHA-256"); }
    let mut magic = [0; 4];
    if !input.0.seek(0) || input.0.read(&mut magic) != Some(4) || &magic != b"hsqs" { return Err("expected SquashFS"); }
    let mut image = Image::open(&mut input)?;
    let mut data = Vec::new();
    data.try_reserve_exact(release::MAX_BYTES).map_err(|_| OOM)?;
    image.extract("/boot/nos.manifest", |chunk| {
        if chunk.len() > release::MAX_BYTES - data.len() { return Err(BAD); }
        data.extend_from_slice(chunk);
        Ok(())
    })?;
    let system = Manifest::parse(&data)?;
    let mut id = system.version;
    if vfs.stat(record(id).as_bytes()).is_some() {
        if contents(&held(vfs, &record(id))?, release::MAX_BYTES)? == data { return Err("version already installed"); }
        id = collision_id(&system, &data)?;
        if vfs.stat(record(id).as_bytes()).is_some() { return Err("version already installed or ID conflict"); }
    }
    let name = id.name();
    if vfs.stat(format!("{}.removing", record(id)).as_bytes()).is_some() {
        return Err("finish bootctl remove for this version first");
    }
    if vfs.space_of(b"/").is_none_or(|s| s.free_bytes < system.total as u64 + 1024 * 1024) {
        return Err("not enough space for system image");
    }
    for p in ["/boot", DIR, "/lib", "/lib/modules", "/lib/nos"] { directory(vfs, p)?; }
    for p in [format!("/lib/modules/{name}"), format!("/lib/nos/{name}"),
        format!("/lib/nos/{name}/licenses"), format!("/lib/nos/{name}/panel")] {
        directory(vfs, &p)?;
    }
    for entry in &system.entries {
        if let Err(why) = extract(vfs, &mut image, id, entry, &system) {
            let _ = writeln!(out, "bootctl: {}", entry.path);
            return Err(why);
        }
    }
    if !vfs.sync() { return Err(SYNC); }
    check(vfs, id, &system)?;
    let final_path = record(id);
    let temp = format!("{final_path}.part");
    if vfs.stat(temp.as_bytes()).is_some() && !vfs.remove_one(temp.as_bytes(), Kind::File) { return Err(BAD); }
    create(vfs, &temp, &data)?;
    if contents(&held(vfs, &temp)?, release::MAX_BYTES)? != data || !vfs.rename(temp.as_bytes(), final_path.as_bytes())
        || !vfs.sync() { return Err("manifest publication failed"); }
    let _ = writeln!(out, "bootctl: installed {name}, {} files verified, default unchanged", system.entries.len());
    Ok(())
}

pub(super) fn list(state: State, running: Release, out: &mut Output) -> Result<()> {
    let vfs = root()?;
    let _ = writeln!(out, "factory (original installation)");
    if vfs.stat(DIR.as_bytes()).is_none() { return Ok(()); }
    let mut i = 0;
    while let Some(entry) = vfs.dir_entry(DIR.as_bytes(), i).map_err(|_| "cannot read system directory")? {
        i += 1;
        let Some(name) = core::str::from_utf8(entry.name()).ok().and_then(|s| s.strip_suffix(".manifest")) else { continue };
        let id = Release::parse(name)?;
        let data = contents(&held(vfs, &record(id))?, release::MAX_BYTES)?;
        let system = Manifest::parse(&data)?;
        validate_id(&system, id, &data)?;
        let _ = write!(out, "{name} ({})", system.revision);
        for (flag, yes) in [("running", running == id), ("default", state.version(state.active) == id),
            ("staged", state.version(state.staged) == id), ("previous", state.version(state.previous) == id || state.saved == id)] {
            if yes { let _ = write!(out, " {flag}"); }
        }
        let _ = writeln!(out);
    }
    Ok(())
}

pub(super) fn remove(id: Release, current: State, running: Release) -> Result<()> {
    if id == running || current.references(id) { return Err("release still in use"); }
    let vfs = root()?;
    let mark = record(id);
    let retired = format!("{mark}.removing");
    let resume = vfs.stat(mark.as_bytes()).is_none();
    let data = contents(&held(vfs, if resume { &retired } else { &mark })?, release::MAX_BYTES)?;
    let system = Manifest::parse(&data)?;
    validate_id(&system, id, &data)?;
    let name = id.name();
    // Withdraw the manifest first. Only names from a validated manifest
    // are eligible, never recursively delete an operator's extra files.
    if !resume && (!vfs.rename(mark.as_bytes(), retired.as_bytes()) || !vfs.sync()) {
        return Err("cannot withdraw release");
    }
    for entry in &system.entries {
        let path = destination(id, entry)?;
        same(vfs, &path)?;
        if vfs.stat(path.as_bytes()).is_some() && !vfs.remove_one(path.as_bytes(), Kind::File) {
            return Err("incomplete release cleanup, retry remove");
        }
    }
    for path in [format!("/lib/modules/{name}"), format!("/lib/nos/{name}/licenses"),
        format!("/lib/nos/{name}/panel"), format!("/lib/nos/{name}")] {
        same(vfs, &path)?;
        if vfs.stat(path.as_bytes()).is_some() && !vfs.remove_one(path.as_bytes(), Kind::Dir) {
            return Err("release directory not empty");
        }
    }
    if !vfs.remove_one(retired.as_bytes(), Kind::File) || !vfs.sync() { return Err(SYNC); }
    Ok(())
}
