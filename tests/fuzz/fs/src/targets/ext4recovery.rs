//! Fixed schedules for ext4's deferred commits and retry paths. Learn the
//! failing request from a successful run on the same image. A change in
//! the number of reads or the size of a group need not change the tests.

use fs::image::Image;
use fs::vfs::{DirError, Open, Vfs, OPEN_READ, OPEN_WRITE};

use crate::image::ext4 as img;
use crate::machine::disk::{self, Disk, Media, Op};
use crate::model::{Data, Node};
use crate::targets::ext4::MKFS_TIME;
use crate::Input;

const BS: usize = 4096;
const BYTES: u64 = 8192 * BS as u64;
const FILE: &[u8] = b"/disk";

/// The same volume from scratch for each call. The mount's clean unmount
/// is deliberately later than every check of the durable image.
fn mount(handle: usize, media: &Media) -> &'static Vfs {
    disk::with(0, |d| {
        d.current = media.clone();
        d.durable = media.clone();
        d.cache.clear();
        d.log.clear();
        d.fail.clear();
    });
    assert_eq!(fs::ext4::mount_at("/", handle, false), 0);
    fs::vfs_instance().unwrap()
}

fn recover() -> (Node, u32) {
    let c = img::check(&disk::with(0, |d| d.durable.clone()), BYTES);
    assert!(c.corrupt.is_empty() && c.unclean.is_empty(), "{:?} {:?}", c.corrupt, c.unclean);
    (c.tree.unwrap(), c.orphans)
}

fn recovered_file() -> Data {
    let (tree, orphans) = recover();
    assert_eq!(orphans, 0);
    let Node::File(data) = tree.get(&[FILE[1..].to_vec()]).unwrap() else { panic!("missing disk") };
    data.clone()
}

fn fail(at: usize) {
    disk::with(0, |d| { d.fail.insert(at as u64); });
}

/// The VFS replaced the file's blocks just before a guest opened it.
/// A device flush alone would leave the old mapping on the medium.
fn image_sync(handle: usize, media: &Media) {
    let vfs = mount(handle, media);
    assert!(vfs.write_file(FILE, &[b'Y'; BS]));
    let mut image = Image::open(vfs, FILE, true).unwrap();
    assert!(image.write_at(0, &[b'Z'; BS]));
    assert!(image.sync());
    invariant!(recovered_file().read(0, BS as u64) == [b'Z'; BS], "image sync lost a staged mapping");

    // A subsequent overwrite still needs just the device flush.
    assert!(vfs.create(b"/unrelated", false));
    assert!(image.write_at(0, &[b'W'; BS]));
    let before = disk::with(0, |d| d.log.len());
    assert!(image.sync());
    disk::with(0, |d| {
        assert_eq!(d.log.len(), before + 1);
        assert_eq!(d.log[before].op, Op::Flush);
    });
    drop(image);
    assert!(vfs.unmount(b"/"));

    // A failed first sync cannot let the next one bypass the aborted journal.
    let vfs = mount(handle, media);
    assert!(vfs.write_file(FILE, &[b'Y'; BS]));
    let mut image = Image::open(vfs, FILE, true).unwrap();
    assert!(image.write_at(0, &[b'Z'; BS]));
    fail(disk::with(0, |d| d.log.len()));
    assert!(!image.sync());
    assert!(!image.sync());
    drop(image);
    assert!(vfs.unmount(b"/"));
}

/// Lose a leaf read after the size was cut. Growing by either interface
/// must wait for the rest of the old mappings to be removed.
fn regrow(handle: usize, media: &Media) {
    let vfs = mount(handle, media);
    assert!(vfs.truncate(FILE, 0));
    let leaf = disk::with(0, |d| d.log.iter().rposition(|io| io.op == Op::Read).unwrap());
    assert!(vfs.unmount(b"/"));

    for write in [false, true] {
        let vfs = mount(handle, media);
        fail(leaf);
        assert!(vfs.truncate(FILE, 0));
        assert_eq!(vfs.stat(FILE).unwrap().size, 0);
        assert!(vfs.sync());
        assert_eq!(recover().1, 1);
        assert!(vfs.write_file(b"/file00", b"other files stay writable"));
        // Grow past the first block. Writing into it would zero its tail
        // and could hide a stale mapping at the start of the file.
        let size = 2 * BS;
        let grow = || {
            if write {
                let f = Open::new(vfs, FILE, OPEN_WRITE).unwrap();
                f.seek(size - 1) && f.write(b"Z")
            } else {
                vfs.truncate(FILE, size)
            }
        };
        // The first retry still cannot read the extent block.
        fail(disk::with(0, |d| d.log.len()));
        invariant!(!grow(), "growth despite an unfinished cut, write={}", write);
        assert_eq!(vfs.stat(FILE).unwrap().size, 0);
        assert!(grow());
        let mut want = vec![0; size];
        if write {
            want[size - 1] = b'Z';
        }
        let mut got = vec![0; size];
        assert_eq!(Open::new(vfs, FILE, OPEN_READ).unwrap().read(&mut got), Some(size));
        invariant!(got == want, "old bytes after growing a cut file, write={}", write);
        assert!(vfs.sync());
        invariant!(recovered_file().read(0, size as u64) == want, "old bytes after replay, write={}", write);
        assert!(vfs.unmount(b"/"));
    }
}

/// The root holds entries in more than one inode table block. A failed
/// read must leave the directory available for a complete retry.
fn directory(handle: usize, media: &Media, sector: u64) {
    let vfs = mount(handle, media);
    assert!(vfs.dir_entry(b"/", 0).unwrap().is_some());
    let read = disk::with(0, |d| d.log.iter().position(|io| io.op == Op::Read && io.sector == sector).unwrap());
    assert!(vfs.unmount(b"/"));

    let vfs = mount(handle, media);
    fail(read);
    invariant!(matches!(vfs.dir_entry(b"/", 0), Err(DirError::Unreadable)), "partial directory returned as complete");
    for i in 0..32 {
        assert!(vfs.stat(format!("/file{i:02}").as_bytes()).is_some());
    }
    assert!(vfs.unmount(b"/"));
}

/// A mkdir overflows the group. Its predecessor commits, then the
/// checkpoint's first home write fails before this mkdir can be staged.
fn checkpoint(handle: usize, media: &Media) {
    let vfs = mount(handle, media);
    let (last, home) = (0..480).find_map(|i| {
        let before = disk::with(0, |d| d.log.len());
        assert!(vfs.create(format!("/dir{i}").as_bytes(), true));
        disk::with(0, |d| {
            d.log[before..].windows(3).position(|w| {
                w[0].op == Op::Flush && w[1].op == Op::WriteFua && w[2].op == Op::Write
            }).map(|k| (i, before + k + 2))
        })
    }).expect("a full group followed by a checkpoint");
    assert!(vfs.unmount(b"/"));

    let vfs = mount(handle, media);
    fail(home);
    for i in 0..last {
        assert!(vfs.create(format!("/dir{i}").as_bytes(), true));
    }
    let path = format!("/dir{last}");
    invariant!(!vfs.create(path.as_bytes(), true), "a transaction staged after a failed checkpoint");
    assert!(vfs.stat(path.as_bytes()).is_none());
    assert!(!vfs.sync());
    let (tree, _) = recover();
    assert!(tree.get(&[format!("dir{}", last - 1).into_bytes()]).is_some());
    assert!(tree.get(&[path.as_bytes()[1..].to_vec()]).is_none());
    assert!(vfs.unmount(b"/"));
}

pub fn ext4recovery(_: &mut Input) {
    let g = img::Geometry {
        log_block_size: 2, blocks: BYTES / BS as u64, blocks_per_group: 8192, inodes_per_group: 1024,
        inode_size: 256, bit64: true, log_groups_per_flex: 0, csum_seed: false, journal_blocks: 1024,
        label: [0; 16], uuid: [1; 16],
    };
    let mut tree = Node::dir();
    let children = tree.children_mut().unwrap();
    for i in 0..32 {
        children.insert(format!("file{i:02}").into_bytes(), Node::File(Data::new()));
    }
    // Alternating data and holes give more than two leaves of extents.
    let mut data = Data::new();
    for i in 0..800 {
        data.write(i * 2 * BS as u64, &[b'X'; 64]);
    }
    children.insert(FILE[1..].to_vec(), Node::File(data));
    let media = img::mkfs(&g, &tree, &img::Style::default(), MKFS_TIME, 1).unwrap().media;
    let mut d = Disk::new("vda", 512, BYTES / 512, Media::new());
    d.volatile = true;
    disk::insert(0, d);
    let handle = disk::register(0).unwrap().handle();
    image_sync(handle, &media);
    regrow(handle, &media);
    directory(handle, &media, (g.layout(0).inode_table + 1) * (BS as u64 / 512));
    checkpoint(handle, &media);
}
