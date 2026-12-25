//! The partition table: what a disk's first sectors say about how it is cut
//! up, and a block device registered for each piece found.
//!
//! Both layouts a disk here can carry are read: an MBR, and a GPT when the
//! MBR is the protective one a GPT disk puts there. Nothing is written --
//! the kernel never edits a partition table -- so this is a reader of
//! untrusted bytes and nothing else, which is why it is the first of the
//! block layer to be in Rust.
//!
//! Called from the boot path (`kernel/main.cpp`, `arch/arm64/main_arm64.cpp`)
//! once the virtio disks are up, and again once the Rust drivers' disks are.

#![no_std]

extern crate alloc;

mod disk;
mod disklog;
mod part;
mod devq;
mod provider;
pub mod queue;
pub mod raid;
mod selftest;
mod shell;
mod table;

pub use disk::{at, claim_as, count, find_ident, register_driver, release, Disk};
pub use table::{guid_text, interrupts_started, BlockDriver, Found, Holder, PartId, PartKind, Piece, IDENT_MAX};

use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use kcore::cmd::{Command, Output};
use kcore::consts::PAGE_SIZE;
use kcore::dma::DmaBuffer;
use kcore::klog;

/// Disks looked at, at most. Their partitions are bounded by the device
/// table alone (table::MAX_DEVICES), which says so when it is full.
const MAX_DISKS: usize = 8;

/* The MBR: a boot program, four entries, and a signature at the end of the
 * first sector. */
const MBR_SIZE: usize = 512;
const MBR_SIGNATURE_OFFSET: usize = 510;
const MBR_SIGNATURE: u16 = 0xAA55;
const MBR_PART_OFFSET: usize = 446;
const MBR_PART_SIZE: usize = 16;
const MBR_PARTS: usize = 4;
/* The disk's signature, which an MBR's partitions are known by (Linux's
 * PARTUUID): four bytes before the entries. */
const MBR_DISK_SIGNATURE_OFFSET: usize = 440;
/* A GPT disk carries a protective MBR: one entry of this type covering the
 * whole disk, so a tool that only understands MBR sees an occupied disk
 * rather than an empty one. Finding it is what says to look at LBA 1. */
const MBR_TYPE_GPT_PROTECTIVE: u8 = 0xEE;

/* The GPT header, at LBA 1. The backup at the end of the disk is not
 * consulted: a disk whose primary header is damaged is not one to start
 * writing a log into on a guess. */
/// "EFI PART", read back as a little-endian u64
const GPT_SIGNATURE: u64 = 0x5452_4150_2049_4645;
const GPT_HEADER_MIN: usize = 92;
const GPT_ENTRY_MIN: usize = 128;
const GPT_GUID_LEN: usize = 16;
/// The most GPT slots the probe and `partitions` walk: the whole of a normal
/// table (128 slots is what tools write), but not what a corrupt header asks
/// for -- the count comes off the disk, and u32::MAX of it would be a boot,
/// or a shell command, that never ends. A header that declares more is said.
/// The probe used to stop at eight, saying nothing: a disk cut into eighteen
/// had ten of them unseen.
const GPT_MAX_SLOTS: u32 = 128;

static PROBED: [AtomicUsize; MAX_DISKS] = {
    const ZERO: AtomicUsize = AtomicUsize::new(0);
    [ZERO; MAX_DISKS]
};
static PROBED_COUNT: AtomicU32 = AtomicU32::new(0);
static PART_COUNT: AtomicU32 = AtomicU32::new(0);

/// Look at every disk the kernel has that has not been looked at yet, and
/// register a block device for each partition found on it.
///
/// Safe to call more than once, and meant to be: the disks the Rust drivers
/// bring up are registered long after the virtio ones, and a block read
/// before the soft IRQ layer exists returns without having read anything --
/// so the boot calls this again once both are true.
#[no_mangle]
pub extern "C" fn rust_partitions_probe() {
    /* The count is read once: probing registers partitions, and probing
     * those would be probing our own output. */
    let devices = disk::count();

    for index in 0..devices {
        let disk = match disk::at(index) {
            Some(disk) => disk,
            None => continue,
        };

        /* A partition of a disk, ours or anyone's: not a disk to look at. */
        if disk.parent().is_some() {
            continue;
        }

        match remember(disk) {
            Seen::Already => continue,
            Seen::NoRoom => { raid::incomplete(); break; }
            Seen::New => probe_disk(disk),
        }
    }

    klog!(0, "part: {} partitions on {} disks", PART_COUNT.load(Ordering::Relaxed),
        PROBED_COUNT.load(Ordering::Relaxed));
}

/// Set the layer up and put its commands in front of whoever runs one.
/// Called from `rust_init`, before anything can claim a device.
pub fn init() {
    if !table::claims_setup() {
        klog!(0, "block: no memory for the claim table -- writes will be refused");
    }

    register("raid", "raid list | status | assemble | create | check | fail | remove | add | rebuild | direct", raid::status);
    register("disks", "disks - list block devices", table::dump);
    register("partitions", "partitions <disk> - show the partition table (MBR or GPT)", dump);
    register("diskread", "diskread <disk> <sector> - read sector", shell::diskread);
    register("diskwrite", "diskwrite <disk> <sector> <hex> - write sector", shell::diskwrite);
    register("disklog", "disklog - kernel log to disk area state", disklog::dump);
    provider::init();
}

fn register(name: &'static str, help: &'static str, handler: fn(&str, &mut Output)) {
    match Command::register(name, help, move |args, out| handler(args, out)) {
        /* The command is the kernel's own and stays for good. */
        Ok(cmd) => core::mem::forget(cmd),
        Err(_) => klog!(0, "block: cannot register the {} command", name),
    }
}

enum Seen {
    /// A disk to look at, now noted as looked at
    New,
    /// Looked at by an earlier pass
    Already,
    /// No room left to remember another disk by
    NoRoom,
}

/// Take note of a disk about to be probed.
fn remember(disk: Disk) -> Seen {
    let probed = PROBED_COUNT.load(Ordering::Relaxed) as usize;
    for slot in PROBED.iter().take(probed) {
        if slot.load(Ordering::Relaxed) == disk.handle() {
            return Seen::Already;
        }
    }

    if probed >= MAX_DISKS {
        klog!(0, "part: {} disks looked at already, the rest are not", MAX_DISKS);
        return Seen::NoRoom;
    }

    PROBED[probed].store(disk.handle(), Ordering::Relaxed);
    PROBED_COUNT.store(probed as u32 + 1, Ordering::Relaxed);
    Seen::New
}

/// A sector into buf, which has to be exactly one sector long.
fn read_sector(disk: &Disk, lba: u64, buf: &mut [u8]) -> bool {
    disk.read(lba, buf).is_ok()
}

fn probe_read(port: &mut Option<raid::port::Port>, disk: Disk, sector: u64, buf: &mut [u8]) -> bool {
    match port {
        Some(p) => p.read(sector, buf),
        None => read_sector(&disk, sector, buf),
    }
}

/// Root selection also probes non-MD disks. Never send a synchronous
/// read to an asynchronous disk we retired during partition discovery.
pub fn probe_header(disk: Disk, sector: u64, buf: &mut [u8]) -> bool {
    if interrupts_started() && disk.can_submit() {
        raid::port::Port::new(disk).is_ok_and(|mut port| port.read(sector, buf))
    } else {
        disk.read(sector, buf).is_ok()
    }
}

fn probe_disk(disk: Disk) {
    let sector_size = disk.sector_size() as usize;
    if sector_size < MBR_SIZE || sector_size > PAGE_SIZE {
        raid::incomplete();
        return;
    }

    let mut timed = if interrupts_started() && disk.can_submit() {
        match raid::port::Port::new(disk) {
            Ok(port) => Some(port),
            Err(_) => { raid::incomplete(); return; }
        }
    } else { None };

    /* The driver DMAs into this, so it is a DmaBuffer and not a Vec. */
    let mut buf = match DmaBuffer::new(1) {
        Some(buf) => buf,
        None => { raid::incomplete(); return; }
    };

    if !probe_read(&mut timed, disk, 0, &mut buf.as_mut_slice()[..sector_size]) {
        raid::incomplete();
        return;
    }

    let sector = &buf.as_slice()[..sector_size];
    if le16(sector, MBR_SIGNATURE_OFFSET) != MBR_SIGNATURE {
        return;
    }

    /* A GPT disk puts a protective MBR here, claiming the whole disk under
     * one entry of a reserved type. Taking that at face value would register
     * a "partition" spanning the disk and hide every real one. */
    for i in 0..MBR_PARTS {
        if mbr_entry(sector, i).part_type == MBR_TYPE_GPT_PROTECTIVE {
            probe_gpt(disk, sector_size, &mut timed);
            return;
        }
    }

    /* What the partitions are known by from boot to boot: the disk's
     * signature and their numbers, as Linux's PARTUUID has them. */
    let signature = le32(sector, MBR_DISK_SIGNATURE_OFFSET);
    for i in 0..MBR_PARTS {
        let entry = mbr_entry(sector, i);
        if entry.part_type == 0 || entry.size == 0 {
            continue;
        }

        let id = PartId::Mbr { signature, number: i as u32 + 1, kind: entry.part_type };
        if !add_partition(disk, entry.start as u64, entry.size as u64, i as u32, &id) {
            raid::incomplete();
            break;
        }
    }
}

fn probe_gpt(disk: Disk, sector_size: usize, timed: &mut Option<raid::port::Port>) {
    let mut buf = match DmaBuffer::new(1) {
        Some(buf) => buf,
        None => { raid::incomplete(); return; }
    };

    if !probe_read(timed, disk, 1, &mut buf.as_mut_slice()[..sector_size]) {
        raid::incomplete();
        return;
    }

    let header = match gpt_header(&buf.as_slice()[..sector_size], sector_size) {
        Some(header) => header,
        None => { raid::incomplete(); return; }
    };

    if !header.crc_ok {
        klog!(0, "part: GPT header checksum mismatch, disk left alone");
        raid::incomplete();
        return;
    }

    let per_sector = sector_size / header.entry_size;
    if per_sector == 0 {
        raid::incomplete();
        return;
    }

    let entries = core::cmp::min(header.entries, GPT_MAX_SLOTS);
    if header.entries > GPT_MAX_SLOTS {
        raid::incomplete();
        klog!(0, "part: {}: its GPT has {} slots, of which the first {} are looked at", disk.name(),
            header.entries, GPT_MAX_SLOTS);
    }

    let mut ebuf = match DmaBuffer::new(1) {
        Some(buf) => buf,
        None => { raid::incomplete(); return; }
    };

    for i in 0..entries as usize {
        /* One sector at a time rather than the whole array: the array is
         * 16 KiB at the usual 128 slots, and only the first few are ever
         * used on a disk anyone here would prepare. */
        if i % per_sector == 0 {
            /* The array's place comes off the disk: one that runs off the
             * end of the numbers ends the table, as one past the disk's
             * end does. */
            let lba = match header.entry_lba.checked_add((i / per_sector) as u64) {
                Some(lba) => lba,
                None => { raid::incomplete(); break; }
            };
            if !probe_read(timed, disk, lba, &mut ebuf.as_mut_slice()[..sector_size]) {
                raid::incomplete();
                break;
            }
        }

        let at = (i % per_sector) * header.entry_size;
        let entry = &ebuf.as_slice()[at..at + GPT_ENTRY_MIN];

        /* An all-zero type GUID marks an unused slot. */
        if entry[..GPT_GUID_LEN].iter().all(|b| *b == 0) {
            continue;
        }

        let (first, count) = match gpt_extent(entry) {
            Some(extent) => extent,
            None => { raid::incomplete(); continue; }
        };

        let mut kind = [0u8; GPT_GUID_LEN];
        let mut unique = [0u8; GPT_GUID_LEN];
        kind.copy_from_slice(&entry[..GPT_GUID_LEN]);
        unique.copy_from_slice(&entry[GPT_GUID_LEN..2 * GPT_GUID_LEN]);
        if !add_partition(disk, first, count, i as u32, &PartId::Gpt { unique, kind }) {
            raid::incomplete();
            break;
        }
    }
}

/// Register one partition, as its table entry `id` says it is. False says to
/// stop looking at this disk: there is no room for another anywhere.
fn add_partition(disk: Disk, start: u64, count: u64, index: u32, id: &PartId) -> bool {
    if start == 0 {
        raid::incomplete();
        /* Would alias the partition table itself. */
        klog!(0, "part: partition {} starts at LBA 0, skipped", index + 1);
        return true;
    }

    /* Checked, because these numbers come off the disk: a table claiming a
     * partition at the top of the address space must not wrap into looking
     * like it fits. */
    match start.checked_add(count) {
        Some(end) if end <= disk.sectors() => {}
        _ => {
            raid::incomplete();
            klog!(0, "part: partition {} is not inside the disk, skipped", index + 1);
            return true;
        }
    }

    let disk_name = disk.name();

    let mut name = [0u8; part::NAME_MAX];
    let len = match partition_name(disk_name.as_bytes(), index + 1, &mut name) {
        Some(len) => len,
        None => {
            raid::incomplete();
            klog!(0, "part: partition {} of {} has no name that fits, skipped", index + 1, disk_name);
            return true;
        }
    };

    /* The device table full -- which it says -- is the one way a partition
     * inside its disk, with a name, is refused: none after it fits either */
    if !part::register(disk, start, count, &name[..len], id) {
        klog!(0, "part: {} not registered, nor anything after it on {}",
            core::str::from_utf8(&name[..len]).unwrap_or("?"), disk_name);
        return false;
    }

    PART_COUNT.fetch_add(1, Ordering::Relaxed);
    klog!(0, "part: {} start {} size {}",
        core::str::from_utf8(&name[..len]).unwrap_or("?"), start, count);
    true
}

/// The disk's name with the partition's number after it -- `nvme0` and 1
/// make `nvme01` -- into out, whose length it returns. Up to three digits:
/// GPT's 128 slots.
fn partition_name(disk: &[u8], number: u32, out: &mut [u8; part::NAME_MAX]) -> Option<usize> {
    let digits = if number >= 100 { 3 } else if number >= 10 { 2 } else { 1 };
    let len = disk.len() + digits;
    /* The name the kernel keeps is NUL-terminated, so the last byte is not
     * ours to use. */
    if number >= 1000 || len >= part::NAME_MAX {
        return None;
    }

    out[..disk.len()].copy_from_slice(disk);
    let mut rest = number;
    for at in (disk.len()..len).rev() {
        out[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
    }
    Some(len)
}

struct MbrEntry {
    part_type: u8,
    start: u32,
    size: u32,
}

fn mbr_entry(sector: &[u8], index: usize) -> MbrEntry {
    let at = MBR_PART_OFFSET + index * MBR_PART_SIZE;
    MbrEntry {
        part_type: sector[at + 4],
        start: le32(sector, at + 8),
        size: le32(sector, at + 12),
    }
}

struct GptHeader {
    entry_lba: u64,
    entries: u32,
    entry_size: usize,
    crc_ok: bool,
}

/// What LBA 1 says, if it says anything this kernel can act on.
fn gpt_header(sector: &[u8], sector_size: usize) -> Option<GptHeader> {
    if le64(sector, 0) != GPT_SIGNATURE {
        return None;
    }

    let header_size = le32(sector, 12) as usize;
    if header_size < GPT_HEADER_MIN || header_size > sector_size {
        return None;
    }

    let entry_size = le32(sector, 84) as usize;
    if entry_size < GPT_ENTRY_MIN || entry_size > sector_size {
        return None;
    }

    /* The checksum is taken over the header with its own field zeroed, so it
     * is computed in three pieces rather than by editing the sector. */
    let stored = le32(sector, 16);
    let mut crc = crc::crc32::update(0, &sector[..16]);
    crc = crc::crc32::update(crc, &[0u8; 4]);
    crc = crc::crc32::update(crc, &sector[20..header_size]);

    Some(GptHeader {
        entry_lba: le64(sector, 72),
        entries: le32(sector, 80),
        entry_size,
        crc_ok: crc == stored,
    })
}

fn le16(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn le32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn le64(buf: &[u8], at: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&buf[at..at + 8]);
    u64::from_le_bytes(bytes)
}

/* ---- the `partitions` command ---- */

fn dump(args: &str, out: &mut Output) {
    if !out.check_args(args, 1, "partitions <disk>") { return; }
    let name = args.split_whitespace().next().unwrap_or("");
    if name.is_empty() {
        out.set_status(2);
        let _ = writeln!(out, "usage: partitions <disk>");
        return;
    }

    let disk = match Disk::open(name) {
        Some(disk) => disk,
        None => {
            out.set_status(1);
            let _ = writeln!(out, "disk '{}' not found", name);
            return;
        }
    };

    /* A read transfers whole hardware sectors, which may be more than 512
     * (a 4K-LBA NVMe), so the buffer is sized from the device. */
    let sector_size = disk.sector_size() as usize;
    if sector_size < MBR_SIZE || sector_size > PAGE_SIZE {
        out.set_status(1);
        let _ = writeln!(out, "sector size {} is not one this can read", sector_size);
        return;
    }

    let mut buf = match DmaBuffer::new(1) {
        Some(buf) => buf,
        None => {
            out.set_status(1);
            let _ = writeln!(out, "no memory for a sector");
            return;
        }
    };

    if !read_sector(&disk, 0, &mut buf.as_mut_slice()[..sector_size]) {
        out.set_status(1);
        let _ = writeln!(out, "cannot read sector 0");
        return;
    }

    let sector = &buf.as_slice()[..sector_size];
    if le16(sector, MBR_SIGNATURE_OFFSET) != MBR_SIGNATURE {
        out.set_status(1);
        let _ = writeln!(out, "no partition table (MBR signature 0x{:04X})",
            le16(sector, MBR_SIGNATURE_OFFSET));
        return;
    }

    for i in 0..MBR_PARTS {
        if mbr_entry(sector, i).part_type == MBR_TYPE_GPT_PROTECTIVE {
            dump_gpt(&disk, sector_size, out);
            return;
        }
    }

    let _ = writeln!(out, "mbr");
    let _ = writeln!(out, "  #  type  lba start    sectors      size");
    for i in 0..MBR_PARTS {
        let entry = mbr_entry(sector, i);
        if entry.part_type == 0 && entry.size == 0 {
            continue;
        }

        let _ = writeln!(out, "  {}  0x{:02X}  {:<12} {:<12} {} MB",
            i + 1, entry.part_type, entry.start, entry.size,
            (entry.size as u64 * sector_size as u64) / (1024 * 1024));
    }
}

fn dump_gpt(disk: &Disk, sector_size: usize, out: &mut Output) {
    let mut buf = match DmaBuffer::new(1) {
        Some(buf) => buf,
        None => { out.set_status(1); return; }
    };

    if !read_sector(disk, 1, &mut buf.as_mut_slice()[..sector_size]) {
        out.set_status(1);
        let _ = writeln!(out, "cannot read the GPT header at LBA 1");
        return;
    }

    let header = match gpt_header(&buf.as_slice()[..sector_size], sector_size) {
        Some(header) => header,
        None => {
            out.set_status(1);
            let _ = writeln!(out, "protective MBR, but no GPT header this can read");
            return;
        }
    };

    let shown = core::cmp::min(header.entries, GPT_MAX_SLOTS);
    let _ = writeln!(out, "gpt, {} entries{}{}", header.entries,
        if header.crc_ok { "" } else { " (HEADER CHECKSUM MISMATCH)" },
        if shown < header.entries { " (showing the first 128)" } else { "" });
    let _ = writeln!(out, "  #  lba start    sectors      size      type guid");

    let per_sector = sector_size / header.entry_size;
    if !header.crc_ok { out.set_status(1); }
    if per_sector == 0 {
        out.set_status(1);
        return;
    }

    let mut ebuf = match DmaBuffer::new(1) {
        Some(buf) => buf,
        None => { out.set_status(1); return; }
    };

    for i in 0..shown as usize {
        if i % per_sector == 0 {
            let lba = match header.entry_lba.checked_add((i / per_sector) as u64) {
                Some(lba) => lba,
                None => { out.set_status(1); break; }
            };
            if !read_sector(disk, lba, &mut ebuf.as_mut_slice()[..sector_size]) {
                out.set_status(1);
                break;
            }
        }

        let at = (i % per_sector) * header.entry_size;
        let entry = &ebuf.as_slice()[at..at + GPT_ENTRY_MIN];
        if entry[..GPT_GUID_LEN].iter().all(|b| *b == 0) {
            continue;
        }

        let (first, sectors) = match gpt_extent(entry) {
            Some(extent) => extent,
            None => continue,
        };
        let _ = writeln!(out, "  {}  {:<12} {:<12} {:>5} MB  {}",
            i + 1, first, sectors,
            sectors.saturating_mul(sector_size as u64) / (1024 * 1024),
            Guid(&entry[..GPT_GUID_LEN]));
    }
}

/// Where a GPT entry's partition is: its first sector and how many there
/// are -- None for one that ends before it starts, or that says it is all
/// 2^64 of them, which no count holds.
fn gpt_extent(entry: &[u8]) -> Option<(u64, u64)> {
    let first = le64(entry, 32);
    let last = le64(entry, 40); /* inclusive */
    let count = last.checked_sub(first)?.checked_add(1)?;
    Some((first, count))
}

/// A GPT GUID as tools print it: the first three fields little-endian, the
/// rest in the order they are stored.
struct Guid<'a>(&'a [u8]);

impl core::fmt::Display for Guid<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let b = self.0;
        write!(f, "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-",
            b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9])?;
        for byte in &b[10..16] {
            write!(f, "{:02X}", byte)?;
        }
        Ok(())
    }
}
