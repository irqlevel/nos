//! The targets: each turns its input into disks and into what the kernel is
//! asked to do with them, and holds what comes of it to what the format,
//! and the layer's own documentation, say.

mod bootfat;
mod disklog;
mod ext2;
mod ext2bad;
mod ext4;
mod ext4recovery;
mod ext4rw;
mod ext4sys;
mod find;
mod format;
mod fsops;
mod limiter;
mod logs;
mod part;
mod raid;
mod rootfs;
mod shell;
mod vfs;
mod waits;

use crate::machine::sched;
use crate::{Input, Target};

/// What every input must leave: no task still running, none that ended
/// holding a lock -- the disk log's writer stopped, the task that commits
/// in the background stopped as the halt stops it (the first mount for
/// writing of an ext4 started it), every task a target started joined.
fn audit() {
    fs::committer::stop();
    for (id, name, kind, st, holds) in sched::tasks() {
        invariant!(st == sched::St::Done, "task {} '{}' ({:?}) is still {:?} at the end", id, name, kind, st);
        invariant!(holds.is_empty(), "task {} '{}' ended holding {:?}", id, name, holds);
    }
}

macro_rules! audited {
    ($f:path) => {{
        fn run(r: &mut Input) {
            $f(r);
            audit();
        }
        run
    }};
}

pub static ALL: &[Target] = &[
    Target { name: "bootfat", run: audited!(bootfat::test), max_len: 96, gate: 500 },
    Target { name: "raid", run: audited!(raid::raid), max_len: 32, gate: 5000 },
    Target { name: "part", run: audited!(part::part), max_len: 2048, gate: 20000 },
    Target { name: "disklog", run: audited!(disklog::disklog), max_len: 1024, gate: 5000 },
    Target { name: "ext2", run: audited!(ext2::ext2), max_len: 8192, gate: 5000 },
    Target { name: "ext2bad", run: audited!(ext2bad::ext2bad), max_len: 2048, gate: 10000 },
    Target { name: "ext4mkfs", run: audited!(ext4::ext4mkfs), max_len: 2048, gate: 300 },
    Target { name: "ext4", run: audited!(ext4::ext4), max_len: 8192, gate: 3000 },
    Target { name: "ext4bad", run: audited!(ext4::ext4bad), max_len: 2048, gate: 6000 },
    Target { name: "ext4rw", run: audited!(ext4rw::ext4rw), max_len: 8192, gate: 3000 },
    Target { name: "ext4recovery", run: audited!(ext4recovery::ext4recovery), max_len: 1, gate: 1 },
    Target { name: "ext4sys", run: audited!(ext4sys::ext4sys), max_len: 256, gate: 300 },
    Target { name: "ext4judge", run: audited!(ext4::ext4judge), max_len: 16, gate: 1 },
    Target { name: "vfs", run: audited!(vfs::vfs), max_len: 8192, gate: 4000 },
    Target { name: "shell", run: audited!(shell::shell), max_len: 2048, gate: 2000 },
    Target { name: "rootfs", run: audited!(rootfs::rootfs), max_len: 256, gate: 3000 },
    Target { name: "format", run: audited!(format::format), max_len: 512, gate: 2000 },
    Target { name: "logs", run: audited!(logs::logs), max_len: 2048, gate: 3000 },
    Target { name: "limiter", run: audited!(limiter::limiter), max_len: 8192, gate: 3000 },
    Target { name: "waits", run: audited!(waits::waits), max_len: 32, gate: 200 },
];
