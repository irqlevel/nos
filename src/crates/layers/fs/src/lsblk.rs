//! The registered block devices, their RAID edges and live mounts.
//! No probing or assembly: a listing must also work on disks in use.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;

use block::{raid, Disk};
use kcore::cmd::Output;

use crate::shell::{human, print_table};
use crate::vfs::MountInfo;

pub const HELP: &str = "lsblk [-b|-m] - disks, partitions, RAID and mounts (size and offset in bytes or MiB)";
const HEADER: [&str; 8] = ["NAME", "TYPE", "SIZE", "OFFSET", "STATE", "FSTYPE", "MOUNTPOINT", "ID"];
type Row = [String; HEADER.len()];

#[derive(Clone, Copy)]
enum Units {
    Human,
    Bytes,
    Mib,
}

impl Units {
    fn amount(self, sectors: u64, disk: Disk) -> String {
        let bytes = u128::from(sectors) * u128::from(disk.sector_size());
        match self {
            Self::Human => u64::try_from(bytes).map_or_else(|_| format!("{}B", bytes), human),
            Self::Bytes => bytes.to_string(),
            Self::Mib => {
                const MIB: u128 = 1024 * 1024;
                // Four decimal places distinguish even a 512-byte offset.
                // Divide first so even the largest device cannot overflow.
                let scaled = bytes / MIB * 10000 + (bytes % MIB * 10000 + MIB / 2) / MIB;
                let (whole, frac) = (scaled / 10000, scaled % 10000);
                if frac == 0 { return whole.to_string(); }
                format!("{}.{:04}", whole, frac).trim_end_matches('0').to_string()
            }
        }
    }
}

fn mount_cells(mount: &MountInfo) -> (String, String) {
    let path = core::str::from_utf8(mount.path()).unwrap_or("?");
    let mode = if mount.read_only { "ro" } else { "rw" };
    (mount.fs_name.to_string(), format!("{} ({})", path, mode))
}

struct Listing<'a> {
    units: Units,
    mounts: &'a [Option<MountInfo>],
    rows: Vec<Row>,
}

impl Listing<'_> {
    fn device(&mut self, disk: Disk, prefix: &str, kind: &str, offset: Option<u64>, state: &str) {
        let mut mounts = self.mounts.iter().flatten().filter(|m| m.device == disk.handle());
        let (fs, path) = mounts.next().map(mount_cells).unwrap_or_else(|| ("-".into(), "-".into()));
        let size = self.units.amount(disk.sectors(), disk);
        let start = offset.map_or_else(|| "-".into(), |n| self.units.amount(n, disk));
        let id = disk.ident().unwrap_or("-");
        self.rows.push([format!("{}{}", prefix, disk.name()), kind.into(), size, start, state.into(), fs, path,
                        id.into()]);
        for mount in mounts {
            let (fs, path) = mount_cells(mount);
            self.rows.push([String::new(), String::new(), String::new(), String::new(), String::new(), fs, path,
                            id.into()]);
        }
    }

    fn tree(&mut self, disks: &[Disk], arrays: &[raid::ArrayInfo]) {
        // Partitions are registered on whole disks before RAID assembly.
        // Repeat a volume under each present member, using that leg's
        // own data offset and the array's logical capacity.
        for &disk in disks {
            if disk.parent().is_some() || arrays.iter().any(|a| a.disk == disk) { continue; }
            self.device(disk, "", "disk", None, "-");
            let mut parts = disks.iter().filter(|p| p.parent() == Some(disk)).peekable();
            while let Some(&part) = parts.next() {
                let last = parts.peek().is_none();
                let link = arrays.iter().find_map(|array| {
                    let member = array.members.iter().flatten().find(|m| m.disk == part)?;
                    Some((array, member))
                });
                let state = match link {
                    Some((_, member)) => member.state,
                    None if part.kind() == raid::KIND => "reserved",
                    None => "-",
                };
                self.device(part, if last { "`-" } else { "|-" }, "part", part.start_sector(), state);
                if let Some((array, member)) = link {
                    let kind = if array.level == 1 { "raid1" } else { "raid0" };
                    self.device(array.disk, if last { "  `-" } else { "| `-" }, kind,
                        Some(member.data_offset), array.health);
                }
            }
        }
        // ramfs and procfs have no block device to attach a path to.
        for mount in self.mounts.iter().flatten().filter(|m| m.device == 0) {
            let (fs, path) = mount_cells(mount);
            self.rows.push(["-".into(), "virtual".into(), "-".into(), "-".into(), "-".into(), fs, path, "-".into()]);
        }
    }
}

pub fn command(args: &str, out: &mut Output) {
    let mut header = HEADER;
    let units = match args.trim() {
        "" => Units::Human,
        "-b" | "--bytes" => Units::Bytes,
        "-m" | "--mib" => {
            header[2] = "SIZE(MiB)";
            header[3] = "OFFSET(MiB)";
            Units::Mib
        }
        _ => { out.set_status(2); let _ = writeln!(out, "usage: {}", HELP); return; }
    };
    let Some(vfs) = crate::vfs_instance() else { out.set_status(1); return };
    let mounts = vfs.mount_infos();
    let disks: Vec<_> = (0..block::count()).filter_map(block::at).collect();
    let arrays: Vec<_> = raid::arrays().collect();
    let mut listing = Listing { units, mounts: &mounts, rows: Vec::new() };
    listing.tree(&disks, &arrays);
    print_table(out, header, &listing.rows, 2..4);
}
