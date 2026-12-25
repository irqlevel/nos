//! The shell's filesystem commands. They belong to this layer rather than to
//! `kernel/cmd.cpp`, which has no view of a file, a mount or a device to
//! reach through any more.
//!
//! Every message here is the one the C++ printed, because the tests match on
//! them -- `tests/ext2-test.py` and `tests/ext4-test.py` drive the
//! filesystem entirely through these commands.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;

use block::Disk;
use kcore::cmd::Output;

use crate::files::{self, buffer};
use crate::paths::{base_name, is_under, Path};
use crate::vfs::{FileStat, Open, OPEN_APPEND, OPEN_CREATE, OPEN_READ, OPEN_TRUNCATE,
                 OPEN_WRITE};
use crate::vnode::Kind;
use crate::{ext2, ext4, ramfs, vfs_instance};

/// One file at a time through pieces of this size, so neither side has to
/// fit in memory: the heap's largest block (PageTable::MAX_CONTIGUOUS_PAGES
/// pages), half what ext4 writes in one transaction. Each write is a commit,
/// and a commit flushes the disk's cache -- 64 KiB pieces made sixteen of
/// them a MiB, which on a disk that spins was the copy's whole time (a
/// 2 GiB copy to an SMR disk went at 1.1 MiB/s). Where no block that big is
/// free, the copy goes through COPY_CHUNK_SMALL.
const COPY_CHUNK: usize = 512 * 1024;
const COPY_CHUNK_SMALL: usize = 64 * 1024;

/// Deep enough for anything a rootfs holds; the paths cap it anyway.
const COPY_MAX_DEPTH: usize = 32;

fn args_of(args: &str) -> core::str::SplitWhitespace<'_> {
    args.split_whitespace()
}

fn stat_of(path: &str) -> Option<FileStat> {
    vfs_instance()?.stat(path.as_bytes())
}

fn find_disk(name: &str, out: &mut Output) -> Option<Disk> {
    match Disk::open(name) {
        Some(disk) => Some(disk),
        None => {
            out.set_status(1);
            let _ = writeln!(out, "disk '{}' not found", name);
            None
        }
    }
}

/* ---- mounting ---- */

const MOUNT_USAGE_RAMFS: &str = "usage: mount ramfs <path>";
const MOUNT_USAGE_EXT2: &str = "usage: mount ext2 <disk> <path> [ro]";
const MOUNT_USAGE_EXT4: &str = "usage: mount ext4 <disk> <path> [ro]";

pub fn mount(args: &str, out: &mut Output) {
    let mut tokens = args_of(args);
    let fs_name = match tokens.next() {
        Some(name) => name,
        None => {
            out.set_status(2);
            let _ = writeln!(out, "{}", MOUNT_USAGE_RAMFS);
            let _ = writeln!(out, "       mount ext2 <disk> <path> [ro]");
            let _ = writeln!(out, "       mount ext4 <disk> <path> [ro]");
            return;
        }
    };

    match fs_name {
        "ramfs" => {
            if !out.check_args(args, 2, "mount ramfs <path>") { return; }
            let path = match tokens.next() {
                Some(path) => path,
                None => { out.set_status(2); let _ = writeln!(out, "{}", MOUNT_USAGE_RAMFS); return; }
            };
            if ramfs::mount_at(path, false) {
                let _ = writeln!(out, "mounted ramfs on {}", path);
            } else {
                out.set_status(1);
                let _ = writeln!(out, "mount failed");
            }
        }
        "ext2" | "ext4" => {
            let usage = if fs_name == "ext2" { MOUNT_USAGE_EXT2 } else { MOUNT_USAGE_EXT4 };
            let (disk, path) = match (tokens.next(), tokens.next()) {
                (Some(disk), Some(path)) => (disk, path),
                _ => { out.set_status(2); let _ = writeln!(out, "{}", usage); return; }
            };
            let read_only = match tokens.next() {
                None => false,
                Some("ro") if tokens.next().is_none() => true,
                Some(_) => { out.set_status(2); let _ = writeln!(out, "{}", usage); return; }
            };
            let dev = match find_disk(disk, out) { Some(dev) => dev, None => return };
            let mounted = if fs_name == "ext2" {
                ext2::mount_at(path, dev.handle(), read_only)
            } else {
                ext4::mount_at(path, dev.handle(), read_only)
            };
            match mounted {
                mounted if mounted < 0 => { out.set_status(1); let _ = writeln!(out, "mount failed"); }
                mounted => {
                    let _ = writeln!(out, "mounted {} on {} ({})", fs_name, path,
                        if mounted == 1 { "ro" } else { "rw" });
                }
            }
        }
        other => { out.set_status(1); let _ = writeln!(out, "unknown filesystem '{}'", other); }
    }
}

pub fn umount(args: &str, out: &mut Output) {
    if !out.check_args(args, 1, "umount <path>") { return; }
    let path = match args_of(args).next() {
        Some(path) => path,
        None => { out.set_status(2); let _ = writeln!(out, "usage: umount <path>"); return; }
    };

    match vfs_instance() {
        Some(vfs) if vfs.unmount(path.as_bytes()) => {
            let _ = writeln!(out, "unmounted {}", path);
        }
        _ => { out.set_status(1); let _ = writeln!(out, "not mounted"); }
    }
}

pub fn mounts(args: &str, out: &mut Output) {
    if !out.check_args(args, 0, "mounts") { return; }
    files::dump_mounts(out);
}

/// How big each mounted filesystem is, what of it is used and what is free
/// -- or, given paths, the filesystem each is on, whether the path is there
/// yet or not. From what the filesystem counts in memory
/// (`FileSystem::space`): ext2 and ext4 count, a ramfs and procfs do not,
/// and their numbers are `-`. Sizes to a tenth of their unit, rounded down,
/// the share used rounded up as df(1) rounds it; the bytes themselves are
/// `mgmt call fs mounts`'.
pub fn df(args: &str, out: &mut Output) {
    let Some(vfs) = vfs_instance() else { out.set_status(1); return };
    let mut rows: Vec<[String; DF_COLUMNS]> = Vec::new();
    let mut paths = args_of(args).peekable();
    if paths.peek().is_none() {
        for m in vfs.mount_infos().iter().flatten() {
            rows.push(df_row(m));
        }
    }
    for p in paths {
        match vfs.mount_info_of(p.as_bytes()) {
            Some(m) => rows.push(df_row(&m)),
            None => {
                out.set_status(1);
                let _ = writeln!(out, "df: {}: no filesystem holds it", p);
            }
        }
    }
    if rows.is_empty() {
        return;
    }

    print_table(out, DF_HEADER, &rows, 3..DF_COLUMNS);
}

/// Size columns from the snapshot before writing. Right-align numeric cells.
pub(crate) fn print_table<const N: usize>(out: &mut Output, header: [&str; N], rows: &[[String; N]],
                                          numeric: core::ops::Range<usize>) {
    let mut width = header.map(str::len);
    for row in rows {
        for (w, cell) in width.iter_mut().zip(row.iter()) {
            *w = (*w).max(cell.len());
        }
    }
    let header = header.map(String::from);
    for row in core::iter::once(&header).chain(rows.iter()) {
        let mut line = String::new();
        for (i, (cell, w)) in row.iter().zip(width).enumerate() {
            if i > 0 {
                line.push_str("  ");
            }
            let _ = if numeric.contains(&i) {
                write!(line, "{:>w$}", cell, w = w)
            } else {
                write!(line, "{:<w$}", cell, w = w)
            };
        }
        let _ = writeln!(out, "{}", line.trim_end());
    }
}

const DF_COLUMNS: usize = 7;
const DF_HEADER: [&str; DF_COLUMNS] = ["mount", "type", "device", "size", "used", "free", "use%"];

/// A mount's line of `df`.
fn df_row(m: &crate::vfs::MountInfo) -> [String; DF_COLUMNS] {
    let device = Disk::from_handle(m.device).map_or("-", |disk| disk.name());
    let (size, used, free, share) = match m.space {
        Some(s) => {
            let used = s.total_bytes.saturating_sub(s.free_bytes);
            (human(s.total_bytes), human(used), human(s.free_bytes), share_used(used, s.total_bytes))
        }
        None => ("-".to_string(), "-".to_string(), "-".to_string(), "-".to_string()),
    };
    [core::str::from_utf8(m.path()).unwrap_or("?").to_string(), m.fs_name.to_string(), device.to_string(), size, used,
     free, share]
}

/// `bytes` as df -h says them: bytes below a KiB, and above that a tenth of
/// the largest unit -- K, M, G, T, P, of 1024 each -- there is one of,
/// rounded down: 1536 is 1.5K.
pub(crate) fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["K", "M", "G", "T", "P"];
    const KIB: u64 = 1024;
    if bytes < KIB {
        return format!("{}B", bytes);
    }
    let (mut unit, mut scale) = (0, KIB);
    while unit + 1 < UNITS.len() && bytes / scale >= KIB {
        unit += 1;
        scale *= KIB;
    }
    let tenths = u128::from(bytes) * 10 / u128::from(scale);
    format!("{}.{}{}", tenths / 10, tenths % 10, UNITS[unit])
}

/// The share of `total` that `used` is, in per cent rounded up -- a
/// filesystem with a byte used is not said to be 0% used -- or `-` for a
/// filesystem of no size.
fn share_used(used: u64, total: u64) -> String {
    if total == 0 {
        return "-".to_string();
    }
    let percent = (u128::from(used) * 100).div_ceil(u128::from(total));
    format!("{}%", percent)
}

/* ---- files and directories ---- */

pub fn ls(args: &str, out: &mut Output) {
    if !out.check_args(args, 1, "ls [path]") { return; }
    let path = args_of(args).next().unwrap_or("/");
    if !files::list_dir(path, out) { out.set_status(1); }
}

pub fn cat(args: &str, out: &mut Output) {
    if !out.check_args(args, 1, "cat <path>") { return; }
    match args_of(args).next() {
        Some(path) => { if !files::read_file(path, out) { out.set_status(1); } }
        None => { out.set_status(2); let _ = writeln!(out, "usage: cat <path>"); }
    }
}

/// Lines `tail` shows unless asked for another number, and the most it
/// shows.
const TAIL_LINES: usize = 10;
const TAIL_MAX: usize = 10_000;

pub fn tail(args: &str, out: &mut Output) {
    let mut words = args_of(args);
    let path = words.next();
    let lines = match words.next() {
        None => Some(TAIL_LINES),
        Some(n) => n.parse::<usize>().ok().filter(|n| (1..=TAIL_MAX).contains(n)),
    };
    match (path, lines, words.next()) {
        (Some(path), Some(lines), None) => { if !files::tail_file(path, lines, out) { out.set_status(1); } }
        _ => { out.set_status(2); let _ = writeln!(out, "usage: tail <path> [lines, 1-{}]", TAIL_MAX); }
    }
}

/// The rest of the line after the first token, leading spaces dropped: what
/// `write` and `append` put in the file.
fn rest_after_first(args: &str) -> &str {
    let args = args.trim_start();
    match args.find(char::is_whitespace) {
        Some(at) => args[at..].trim_start_matches(' '),
        None => "",
    }
}

pub fn write(args: &str, out: &mut Output) {
    let path = match args_of(args).next() {
        Some(path) => path,
        None => { out.set_status(2); let _ = writeln!(out, "usage: write <path> <text>"); return; }
    };
    let content = rest_after_first(args);

    let vfs = match vfs_instance() { Some(vfs) => vfs, None => { out.set_status(1); return; } };
    if vfs.write_file(path.as_bytes(), content.as_bytes()) {
        let _ = writeln!(out, "wrote {} bytes", content.len());
    } else {
        out.set_status(1);
        let _ = writeln!(out, "write failed");
    }
}

pub fn append(args: &str, out: &mut Output) {
    let path = match args_of(args).next() {
        Some(path) => path,
        None => { out.set_status(2); let _ = writeln!(out, "usage: append <path> <text>"); return; }
    };
    let content = rest_after_first(args);

    let vfs = match vfs_instance() { Some(vfs) => vfs, None => { out.set_status(1); return; } };
    let file = match Open::new(vfs, path.as_bytes(), OPEN_APPEND | OPEN_CREATE) {
        Some(file) => file,
        None => {
            out.set_status(1);
            let _ = writeln!(out, "open failed");
            return;
        }
    };

    if file.write(content.as_bytes()) {
        let _ = writeln!(out, "appended {} bytes", content.len());
    } else {
        out.set_status(1);
        let _ = writeln!(out, "write failed");
    }
}

pub fn mkdir(args: &str, out: &mut Output) {
    if !out.check_args(args, 1, "mkdir <path>") { return; }
    let path = match args_of(args).next() {
        Some(path) => path,
        None => { out.set_status(2); let _ = writeln!(out, "usage: mkdir <path>"); return; }
    };
    match vfs_instance() {
        Some(vfs) if vfs.create(path.as_bytes(), true) => {
            let _ = writeln!(out, "created {}", path);
        }
        _ => { out.set_status(1); let _ = writeln!(out, "mkdir failed"); }
    }
}

pub fn touch(args: &str, out: &mut Output) {
    if !out.check_args(args, 1, "touch <path>") { return; }
    let path = match args_of(args).next() {
        Some(path) => path,
        None => { out.set_status(2); let _ = writeln!(out, "usage: touch <path>"); return; }
    };
    match vfs_instance() {
        Some(vfs) if vfs.create(path.as_bytes(), false) => {
            let _ = writeln!(out, "created {}", path);
        }
        _ => { out.set_status(1); let _ = writeln!(out, "touch failed"); }
    }
}

pub fn del(args: &str, out: &mut Output) {
    if !out.check_args(args, 1, "rm <path>") { return; }
    let path = match args_of(args).next() {
        Some(path) => path,
        None => { out.set_status(2); let _ = writeln!(out, "usage: del <path>"); return; }
    };
    match vfs_instance() {
        Some(vfs) if vfs.remove(path.as_bytes()) => {
            let _ = writeln!(out, "removed {}", path);
        }
        _ => { out.set_status(1); let _ = writeln!(out, "del failed"); }
    }
}

pub fn mv(args: &str, out: &mut Output) {
    if !out.check_args(args, 2, "mv <old> <new>") { return; }
    let mut tokens = args_of(args);
    let (from, to) = match (tokens.next(), tokens.next()) {
        (Some(from), Some(to)) => (from, to),
        _ => { out.set_status(2); let _ = writeln!(out, "usage: mv <old> <new>"); return; }
    };

    match vfs_instance() {
        Some(vfs) if vfs.rename(from.as_bytes(), to.as_bytes()) => {
            let _ = writeln!(out, "moved {} to {}", from, to);
        }
        _ => { out.set_status(1); let _ = writeln!(out, "mv failed"); }
    }
}

pub fn stat(args: &str, out: &mut Output) {
    if !out.check_args(args, 1, "stat <path>") { return; }
    let path = match args_of(args).next() {
        Some(path) => path,
        None => { out.set_status(2); let _ = writeln!(out, "usage: stat <path>"); return; }
    };

    match stat_of(path) {
        None => { out.set_status(1); let _ = writeln!(out, "not found"); }
        Some(st) if st.kind == Kind::Dir => {
            let _ = writeln!(out, "{}: directory, inode {}", path, st.ino);
        }
        Some(st) => {
            let _ = writeln!(out, "{}: file, {} bytes, inode {}", path, st.size, st.ino);
        }
    }
}

/// Cut a file to a size, or grow it there with a hole -- a guest's disk
/// image made blank, of any size the filesystem holds. A file that is not
/// there is made first, as truncate(1) makes one.
pub fn truncate(args: &str, out: &mut Output) {
    if !out.check_args(args, 2, "truncate <path> <size>") { return; }
    let mut tokens = args_of(args);
    let (path, size) = match (tokens.next(), tokens.next().and_then(parse_bytes)) {
        (Some(path), Some(size)) => (path, size),
        _ => { out.set_status(2); let _ = writeln!(out, "usage: truncate <path> <size[K|M|G|T]>"); return; }
    };

    let vfs = match vfs_instance() { Some(vfs) => vfs, None => { out.set_status(1); return; } };
    if stat_of(path).is_none() && !vfs.create(path.as_bytes(), false) {
        out.set_status(1);
        let _ = writeln!(out, "truncate failed");
        return;
    }
    if vfs.truncate(path.as_bytes(), size) {
        let _ = writeln!(out, "{}: {} bytes", path, size);
    } else {
        out.set_status(1);
        let _ = writeln!(out, "truncate failed");
    }
}

pub fn sync(args: &str, out: &mut Output) {
    if !out.check_args(args, 0, "sync") { return; }
    match vfs_instance() {
        Some(vfs) if vfs.sync() => { let _ = writeln!(out, "synced"); }
        _ => { out.set_status(1); let _ = writeln!(out, "sync failed"); }
    }
}

/* ---- cp ---- */

/// `dst`, or `dst/<basename of src>` when `dst` is an existing directory.
fn copy_target(src: &str, dst: &str) -> Option<Path> {
    match stat_of(dst) {
        Some(st) if st.kind == Kind::Dir => Path::join(dst, base_name(src)),
        _ => Path::from(dst),
    }
}

/// One file, through the file API in pieces: neither side has to fit in
/// memory. Fails with the target left as it was written so far.
fn copy_file(src: &str, dst: &str, out: &mut Output) -> Option<usize> {
    let vfs = vfs_instance()?;

    let input = match Open::new(vfs, src.as_bytes(), OPEN_READ) {
        Some(input) => input,
        None => {
            out.set_status(1);
            let _ = writeln!(out, "cp: cannot open {}", src);
            return None;
        }
    };

    let flags = OPEN_WRITE | OPEN_CREATE | OPEN_TRUNCATE;
    let output = match Open::new(vfs, dst.as_bytes(), flags) {
        Some(output) => output,
        None => {
            out.set_status(1);
            let _ = writeln!(out, "cp: cannot create {}", dst);
            return None;
        }
    };

    let mut buf = match buffer(COPY_CHUNK).or_else(|| buffer(COPY_CHUNK_SMALL)) {
        Some(buf) => buf,
        None => {
            out.set_status(1);
            let _ = writeln!(out, "cp: alloc failed");
            return None;
        }
    };

    let mut copied = 0;
    loop {
        let got = match input.read(&mut buf) {
            Some(0) => return Some(copied),
            Some(got) => got,
            None => {
                out.set_status(1);
                let _ = writeln!(out, "cp: read from {} failed", src);
                return None;
            }
        };
        if !output.write(&buf[..got]) {
            out.set_status(1);
            let _ = writeln!(out, "cp: write to {} failed", dst);
            return None;
        }
        copied += got;
    }
}

fn copy_tree(src: &str, dst: &str, depth: usize, out: &mut Output,
             files_done: &mut usize, bytes: &mut usize) -> bool {
    let vfs = match vfs_instance() { Some(vfs) => vfs, None => return false };

    if depth >= COPY_MAX_DEPTH {
        out.set_status(1);
        let _ = writeln!(out, "cp: {}: too deep", src);
        return false;
    }

    match stat_of(dst) {
        None => {
            if !vfs.create(dst.as_bytes(), true) {
                out.set_status(1);
                let _ = writeln!(out, "cp: cannot create directory {}", dst);
                return false;
            }
        }
        Some(st) if st.kind != Kind::Dir => {
            out.set_status(1);
            let _ = writeln!(out, "cp: {} exists and is not a directory", dst);
            return false;
        }
        Some(_) => {}
    }

    let mut index = 0;
    while let Some(entry) = vfs.read_dir(src.as_bytes(), index) {
        index += 1;

        let name = core::str::from_utf8(entry.name()).unwrap_or("?");
        let (from, to) = match (Path::join(src, name), Path::join(dst, name)) {
            (Some(from), Some(to)) => (from, to),
            _ => {
                out.set_status(1);
                let _ = writeln!(out, "cp: path too long under {}", src);
                return false;
            }
        };

        if entry.kind == Kind::Dir {
            if !copy_tree(from.as_str(), to.as_str(), depth + 1, out, files_done, bytes) {
                return false;
            }
        } else {
            match copy_file(from.as_str(), to.as_str(), out) {
                Some(copied) => { *files_done += 1; *bytes += copied; }
                None => return false,
            }
        }
    }

    true
}

pub fn cp(args: &str, out: &mut Output) {
    let mut tokens = args_of(args);
    let mut first = tokens.next();
    let recursive = first == Some("-r");
    if recursive {
        first = tokens.next();
    }

    let (src, dst_arg) = match (first, tokens.next()) {
        (Some(src), Some(dst)) if tokens.next().is_none() => (src, dst),
        _ => { out.set_status(2); let _ = writeln!(out, "usage: cp [-r] <src> <dst>"); return; }
    };

    let st = match stat_of(src) {
        Some(st) => st,
        None => { out.set_status(1); let _ = writeln!(out, "cp: {} not found", src); return; }
    };

    let dst = match copy_target(src, dst_arg) {
        Some(dst) => dst,
        None => { out.set_status(1); let _ = writeln!(out, "cp: path too long"); return; }
    };

    if src == dst.as_str() {
        out.set_status(1);
        let _ = writeln!(out, "cp: {} and {} are the same file", src, dst.as_str());
        return;
    }

    if st.kind == Kind::Dir {
        if !recursive {
            out.set_status(1);
            let _ = writeln!(out, "cp: {} is a directory (use -r)", src);
            return;
        }
        if is_under(src, dst.as_str()) {
            out.set_status(1);
            let _ = writeln!(out, "cp: cannot copy {} into itself", src);
            return;
        }
        let (mut done, mut bytes) = (0, 0);
        if copy_tree(src, dst.as_str(), 0, out, &mut done, &mut bytes) {
            let _ = writeln!(out, "copied {} files, {} bytes to {}", done, bytes, dst.as_str());
        }
        return;
    }

    if let Some(copied) = copy_file(src, dst.as_str(), out) {
        let _ = writeln!(out, "copied {} bytes to {}", copied, dst.as_str());
    }
}

/* ---- fstest ---- */

const DEFAULT_BIG_SIZE: usize = 300 * 1024;
const MAX_BIG_SIZE: usize = 1024 * 1024 * 1024;

/// A count of bytes with an optional K, M, G or T suffix, each 1024 times
/// the one before.
pub(crate) fn parse_bytes(text: &str) -> Option<usize> {
    let (digits, shift) = match text.as_bytes().last() {
        Some(b'K') | Some(b'k') => (&text[..text.len() - 1], 10),
        Some(b'M') | Some(b'm') => (&text[..text.len() - 1], 20),
        Some(b'G') | Some(b'g') => (&text[..text.len() - 1], 30),
        Some(b'T') | Some(b't') => (&text[..text.len() - 1], 40),
        _ => (text, 0),
    };
    let count: usize = digits.parse().ok()?;
    count.checked_mul(1 << shift)
}

/// The big file's size: a count with a suffix, inside what the test takes.
fn parse_size(text: &str) -> Option<usize> {
    let size = parse_bytes(text)?;
    if !(crate::selftest::MIN_BIG_SIZE..=MAX_BIG_SIZE).contains(&size) { None } else { Some(size) }
}

pub fn fstest(args: &str, out: &mut Output) {
    if !out.check_args(args, 2, "fstest [dir] [size]") { return; }
    let mut tokens = args_of(args);
    let dir = tokens.next().unwrap_or("/");
    let big_size = match tokens.next() {
        None => DEFAULT_BIG_SIZE,
        Some(text) => match parse_size(text) {
            Some(size) => size,
            None => { out.set_status(2); let _ = writeln!(out, "usage: fstest [dir] [size[K|M]]"); return; }
        },
    };

    if crate::selftest::run(dir, big_size, Some(out)) {
        let _ = writeln!(out, "fstest: passed ({}, {} byte file)", dir, big_size);
    } else {
        out.set_status(1);
        let _ = writeln!(out, "fstest: FAILED");
    }
}

/* ---- registration ---- */

pub fn register_all() {
    let commands: &[(&str, &str, fn(&str, &mut Output))] = &[
        ("format", "format <ext2|ext4> <disk> [label=<name>] [bs=N] [force] - make a filesystem on a disk", crate::format::format),
        ("mount", "mount <ramfs|ext2|ext4> ... - mount filesystem", mount),
        ("umount", "umount <path> - unmount filesystem", umount),
        ("mounts", "mounts - list mount points", mounts),
        ("lsblk", crate::lsblk::HELP, crate::lsblk::command),
        ("image", crate::archive::USAGE, crate::archive::command),
        ("imgstat", "imgstat - held disk images, block maps and asynchronous requests", crate::image::stats),
        ("df", "df [path...] - each filesystem's size, used and free, or the one a path is on", df),
        ("ls", "ls [path] - list directory (default /)", ls),
        ("find", "find [path...] [expression] - files and directories under a path, by name, type, size", crate::find::find),
        ("cat", "cat <path> - show file content", cat),
        ("tail", "tail <path> [lines] - the last lines of a file (10 unless told)", tail),
        ("logs", "logs [sync] - the file logs under /logs; sync: what is queued written now", crate::logs::command),
        ("write", "write <path> <text> - write to file", write),
        ("mkdir", "mkdir <path> - create directory", mkdir),
        ("touch", "touch <path> - create empty file", touch),
        ("cp", "cp [-r] <src> <dst> - copy a file, or a directory tree with -r", cp),
        ("rm", "rm <path> - remove file or directory (recursively)", del),
        /* `del` was a hidden alias of `rm`; a registered command cannot be
         * hidden from `help`, so it says what it is instead. */
        ("del", "del <path> - the same as rm", del),
        ("append", "append <path> <text> - append text to file", append),
        ("mv", "mv <old> <new> - rename or move a file or directory", mv),
        ("stat", "stat <path> - show type, size and inode", stat),
        ("truncate", "truncate <path> <size> - cut a file to size, or grow it there sparsely", truncate),
        ("sync", "sync - flush filesystems to disk", sync),
        ("fstest", "fstest [dir] [size] - filesystem self-test", fstest),
    ];

    for (name, help, handler) in commands {
        let handler = *handler;
        match kcore::cmd::Command::register(name, help, move |args, out| handler(args, out)) {
            /* The command is the kernel's own and stays for good. */
            Ok(cmd) => core::mem::forget(cmd),
            Err(_) => kcore::klog!(0, "fs: cannot register the {} command", name),
        }
    }
}
