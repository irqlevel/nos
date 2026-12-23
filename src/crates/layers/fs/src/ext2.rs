//! ext2, read and write: the filesystem the kernel boots its root from.
//!
//! Rev 1 images with the filetype dirent feature, block sizes up to a page,
//! direct, single-, double- and triple-indirect blocks, and files past
//! 4 GiB -- as big as Linux's ext2 makes them (`max_size`). What it will not
//! parse it refuses at mount rather than misreading -- ext3 and ext4 share
//! ext2's magic, so the magic alone says little -- and what it could read
//! but not safely write it mounts read-only.
//!
//! Every call arrives with its mount's lock held (see `FileSystem`), so there
//! is no locking here: two calls never overlap on the same filesystem.
//!
//! The commit order is what e2fsck judges, and it is the same everywhere: the
//! allocation bitmap, then the data and the indirect blocks, then the device
//! flush, then the inode that leads to them, and last the counts in the group
//! descriptors and the superblock. A machine that stops midway leaves at
//! worst something unreferenced for e2fsck to reclaim, never a block that is
//! both in use and free.
//!
//! A file's data is written the same way, but a write pays for only what it
//! changes. One that allocated nothing -- a disk image's, rewriting blocks
//! it has -- moved no pointer and changed no bit, so nothing is ordered
//! against it: its blocks go down with plain writes, and its inode only when
//! the size or the second of its mtime changed, plainly too; `sync` is what
//! puts them on the medium. One that allocated flushes the device once --
//! the bitmap and the data it has written then on the medium -- and only
//! after that writes what points at them: the indirect blocks it filled in,
//! each once however many of its pointers the write set, the inode and the
//! counts. Where a write has to move on to another indirect block before it
//! is done, the one it leaves goes down the same way, after a flush.

use alloc::boxed::Box;
use alloc::vec::Vec;

use block::{Disk, Piece};
use kcore::consts::PAGE_SIZE;
use kcore::dma::DmaBuffer;
use kcore::pod::{self, Pod};
use kcore::time::wall_clock_secs;
use kcore::klog;

use crate::vfs::{FileSystem, Space};
use crate::vnode::{Kind, NodeId, Tree, NAME_MAX};

pub const MAGIC: u16 = 0xEF53;

const MODE_TYPE_MASK: u16 = 0xF000;
const MODE_DIR: u16 = 0x4000;
const MODE_FILE: u16 = 0x8000;
/// What a file and a directory made here get: 0644 and 0755
const MODE_FILE_DEFAULT: u16 = MODE_FILE | 0o644;
const MODE_DIR_DEFAULT: u16 = MODE_DIR | 0o755;

const DIR_TYPE_UNKNOWN: u8 = 0;
const DIR_TYPE_FILE: u8 = 1;
const DIR_TYPE_DIR: u8 = 2;

const ROOT_INODE: u32 = 2;

/* FeatureIncompat bits. FileType is required: load_dir keys directory
 * detection off the dirent FileType byte, which without this feature is the
 * high half of a 16-bit name length. Any other incompat bit (ext3 journal
 * recovery, ext4 extents/64bit, meta_bg, ...) changes the on-disk format in
 * ways this driver cannot parse and must refuse. */
const INCOMPAT_FILETYPE: u32 = 0x0002;
const INCOMPAT_SUPPORTED: u32 = INCOMPAT_FILETYPE;

/* FeatureRoCompat bits this driver maintains when writing. SparseSuper only
 * changes where the backup superblocks are (this driver updates the primary
 * alone, as Linux does); LargeFile lets a regular file's size be 64 bits,
 * which this driver reads and writes -- and sets the bit itself when it
 * makes the first file that needs it, as Linux does (`allow_size`).
 * Anything else -- gdt_csum with its group checksums and uninitialised-group
 * flags above all -- would be silently broken by a write, so an image
 * carrying it is mounted read-only. */
const RO_COMPAT_SPARSE_SUPER: u32 = 0x0001;
const RO_COMPAT_LARGE_FILE: u32 = 0x0002;
const RO_COMPAT_WRITABLE: u32 = RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE;

/// Superblock State: off while the filesystem is mounted for writing
const STATE_VALID: u16 = 0x0001;

/// An htree-indexed directory (compat dir_index). This driver modifies
/// directories linearly and clears the flag when it does, which is what
/// Linux expects of a writer that does not maintain the index.
const INODE_FLAG_INDEX: u32 = 0x0000_1000;

/// BlockSize = 1024 << LogBlockSize must not exceed a page
const MAX_LOG_BLOCK_SIZE: u32 = 2;

const DIRECT_BLOCKS: u32 = 12;
/// The inode's slot for the single indirect block; the double and the
/// triple one's are the next two
const INDIRECT_SLOT: usize = 12;

/// The levels of indirect block a file's tree has. A block of level 0 is
/// an indirect block, whose entries point at data blocks; one of level 1 a
/// double indirect block, pointing at blocks of level 0; one of level 2 a
/// triple indirect block. The inode's slot for level `l` is
/// `INDIRECT_SLOT + l`.
const LEVELS: usize = 3;

/// What an indirect block of each level is called, in a trace
const LEVEL_NAMES: [&str; LEVELS] = ["indirect", "double indirect", "triple indirect"];

/// A regular file this big or bigger needs large_file: a size past what a
/// signed 32-bit word holds, which is where Linux and e2fsck draw the line.
const LARGE_FILE_SIZE: u64 = 1 << 31;

/* A file here can be past 4 GiB, and the VFS has sizes and offsets as
 * usize: what a 64-bit word holds, which the kernel is on both
 * architectures. */
const _: () = assert!(usize::BITS >= 64);

const SUPER_BLOCK_OFFSET: usize = 1024;
const SUPER_BLOCK_SIZE: usize = 1024;
const GROUP_DESC_SIZE: usize = 32;
const INODE_SIZE: usize = 128;

/// inode.blocks counts units of this many bytes, whatever the block size
const BLOCKS_UNIT: u32 = 512;

const DIR_ENTRY_HEADER: usize = 8;
const DIR_ENTRY_ALIGN: usize = 4;
const MAX_NAME_LEN: usize = 255;

/// Blocks a truncate releases between two inode commits (see `truncate_inode`)
const FREE_BATCH: usize = 512;

/// A file's data goes to and from the disk in batches of this many blocks,
/// a block to a page of the batch's buffer (`Piece`): 256 KiB of 4 KiB
/// blocks, a guest disk's largest request, in one go. A buffer this size may
/// not be there to be had; the largest that is, down to a page, will do.
const BATCH_PAGES: usize = 64;

/* ---- on-disk structures ---- */

#[repr(C)]
#[derive(Clone, Copy)]
struct SuperBlock {
    inode_count: u32,
    block_count: u32,
    reserved_block_count: u32,
    free_block_count: u32,
    free_inode_count: u32,
    first_data_block: u32,
    log_block_size: u32,
    log_frag_size: u32,
    blocks_per_group: u32,
    frags_per_group: u32,
    inodes_per_group: u32,
    mount_time: u32,
    write_time: u32,
    mount_count: u16,
    max_mount_count: u16,
    magic: u16,
    state: u16,
    errors: u16,
    minor_rev_level: u16,
    last_check: u32,
    check_interval: u32,
    creator_os: u32,
    rev_level: u32,
    def_res_uid: u16,
    def_res_gid: u16,
    /* Rev 1+ */
    first_inode: u32,
    inode_size: u16,
    block_group_nr: u16,
    feature_compat: u32,
    feature_incompat: u32,
    feature_ro_compat: u32,
    uuid: [u8; 16],
    volume_name: [u8; 16],
    padding: [u8; 888],
}

const _: () = assert!(core::mem::size_of::<SuperBlock>() == SUPER_BLOCK_SIZE);

/* Integers and arrays of bytes, and the size above leaves no room for
 * padding: the fields add up to it. */
unsafe impl Pod for SuperBlock {}

#[repr(C)]
#[derive(Clone, Copy)]
struct Inode {
    mode: u16,
    uid: u16,
    size: u32,
    access_time: u32,
    create_time: u32,
    modify_time: u32,
    delete_time: u32,
    gid: u16,
    links_count: u16,
    blocks: u32,
    flags: u32,
    osd1: u32,
    block: [u32; 15],
    generation: u32,
    file_acl: u32,
    /// A regular file's size, its high 32 bits (i_size_high); a
    /// directory's i_dir_acl, which nothing sets
    size_high: u32,
    frag_addr: u32,
    osd2: [u8; 12],
}

const _: () = assert!(core::mem::size_of::<Inode>() == INODE_SIZE);

/* As the superblock: integers, and a size with no room for padding. */
unsafe impl Pod for Inode {}

/// A regular file's size, both of its words; anything else's -- a
/// directory's -- the low word alone, as Linux reads one.
fn size_of(inode: &Inode) -> u64 {
    if inode.mode & MODE_TYPE_MASK == MODE_FILE {
        u64::from(inode.size_high) << 32 | u64::from(inode.size)
    } else {
        u64::from(inode.size)
    }
}

/// A file's size, into both of its words. Only a regular file's is set past
/// 4 GiB; a directory's is set here only to 0, when it is removed.
fn set_size(inode: &mut Inode, size: u64) {
    inode.size = size as u32;
    inode.size_high = (size >> 32) as u32;
}

/// What `probe` reads off an unmounted superblock: enough to pick a root
/// filesystem by label or UUID.
pub struct Identity {
    pub uuid: [u8; 16],
    pub label: [u8; 17],
}

/* ---- little-endian scalars in a buffer ---- */

fn rd_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn rd_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn wr_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn wr_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/* The superblock and an inode are read and written whole, as `kcore::pod`
 * does it. The kernel is little-endian on both architectures, which is the
 * byte order ext2 is written in. */

/* ---- bitmaps ---- */

/* Little-endian bit order: bit i of the map is bit (i % 8) of byte (i / 8),
 * the same numbering the x86 bit instructions use. */

fn bit_test(map: &[u8], bit: usize) -> bool {
    map[bit / 8] & (1u8 << (bit % 8)) != 0
}

fn bit_set(map: &mut [u8], bit: usize) {
    map[bit / 8] |= 1u8 << (bit % 8);
}

fn bit_clear(map: &mut [u8], bit: usize) {
    map[bit / 8] &= !(1u8 << (bit % 8));
}

/* ---- directory entries ---- */

fn dir_entry_size(name_len: usize) -> usize {
    (DIR_ENTRY_HEADER + name_len + DIR_ENTRY_ALIGN - 1) & !(DIR_ENTRY_ALIGN - 1)
}

fn de_inode(b: &[u8], p: usize) -> u32 {
    rd_u32(b, p)
}

fn de_rec_len(b: &[u8], p: usize) -> usize {
    rd_u16(b, p + 4) as usize
}

fn de_name_len(b: &[u8], p: usize) -> usize {
    b[p + 6] as usize
}

fn de_file_type(b: &[u8], p: usize) -> u8 {
    b[p + 7]
}

fn de_name(b: &[u8], p: usize) -> &[u8] {
    &b[p + DIR_ENTRY_HEADER..p + DIR_ENTRY_HEADER + de_name_len(b, p)]
}

fn de_set_inode(b: &mut [u8], p: usize, v: u32) {
    wr_u32(b, p, v);
}

fn de_set_rec_len(b: &mut [u8], p: usize, v: usize) {
    wr_u16(b, p + 4, v as u16);
}

/// Fill a record's header and name, leaving its length alone.
fn de_fill(b: &mut [u8], p: usize, ino: u32, name: &[u8], file_type: u8) {
    de_set_inode(b, p, ino);
    b[p + 6] = name.len() as u8;
    b[p + 7] = file_type;
    b[p + DIR_ENTRY_HEADER..p + DIR_ENTRY_HEADER + name.len()].copy_from_slice(name);
}

/* ---- block I/O ---- */

/// What it takes to read and write a block: everything here is fixed once
/// the filesystem is mounted, which is what lets a caller hold a buffer of
/// its own across a call.
struct Io {
    dev: Disk,
    block_size: usize,
    sector_size: usize,
    first_data_block: u32,
    block_count: u32,
}

impl Io {
    fn read_block(&self, block: u32, buf: &mut [u8]) -> bool {
        if block >= self.block_count {
            klog!(0, "ext2: read of block {} beyond {}", block, self.block_count);
            return false;
        }
        let sectors = self.block_size / self.sector_size;
        let start = block as u64 * sectors as u64;
        self.dev.read(start, &mut buf[..self.block_size]).is_ok()
    }

    fn write_block(&self, block: u32, buf: &[u8], fua: bool) -> bool {
        if block >= self.block_count {
            klog!(0, "ext2: write of block {} beyond {}", block, self.block_count);
            return false;
        }
        let sectors = self.block_size / self.sector_size;
        let start = block as u64 * sectors as u64;
        self.dev.write(start, &buf[..self.block_size], fua).is_ok()
    }

    /// Block `block` as a piece of a batch, at `at` in its buffer; None past
    /// the filesystem's end.
    fn piece(&self, block: u32, at: usize) -> Option<Piece> {
        if block >= self.block_count {
            klog!(0, "ext2: block {} beyond {} in a batch", block, self.block_count);
            return None;
        }
        let sectors = (self.block_size / self.sector_size) as u64;
        Some(Piece { sector: block as u64 * sectors, at, len: self.block_size })
    }

    fn write_pieces(&self, buf: &DmaBuffer, pieces: &[Piece]) -> bool {
        self.dev.write_pieces(buf, pieces).is_ok()
    }

    fn read_pieces(&self, buf: &mut DmaBuffer, pieces: &[Piece]) -> bool {
        self.dev.read_pieces(buf, pieces).is_ok()
    }

    /// A block number read off the disk (an inode or indirect block pointer)
    /// must land inside the filesystem and past the boot block; anything else
    /// is corruption, and following it would read or overwrite metadata.
    /// Block 0 is the boot block whatever the block size -- of 4 KiB blocks,
    /// where the first data block is 0, it holds the superblock too.
    fn is_data_block(&self, block: u32) -> bool {
        block != 0 && block >= self.first_data_block && block < self.block_count
    }

    fn flush(&self) -> bool {
        self.dev.flush().is_ok()
    }
}

/* ---- the filesystem ---- */

pub struct Ext2 {
    io: Io,
    read_only: bool,
    mounted: bool,

    sb: SuperBlock,
    /// The group descriptor table, as it is on disk: `group_count` records of
    /// 32 bytes, in a buffer rounded up to whole blocks.
    gdt: Vec<u8>,
    gdt_blocks: usize,
    gdt_block: u32,
    group_count: u32,
    inode_size: usize,
    ptrs_per_block: u32,
    /// What has been looked at of the tree on disk, so far
    tree: Tree,
    root: Option<NodeId>,
    /// Free counts in the descriptors and the superblock changed in memory
    meta_dirty: bool,

    /* Page-aligned scratch, one block used of each. `tmp` serves the
     * superblock and the group descriptors; `itab` caches the inode table
     * block last used, so that a file written a piece at a time does not
     * read its inode back from the disk for every piece; `data` the data
     * block read-modify-write and directory blocks; `ptrs` caches the
     * indirect block of each level last used, so a sequential pass over a
     * file does not re-read them per data block; `bitmap` holds the bitmap
     * block being allocated from. */
    tmp: DmaBuffer,
    itab: DmaBuffer,
    itab_block: u32,
    data: DmaBuffer,
    ptrs: [PtrCache; LEVELS],
    bitmap: DmaBuffer,
    bitmap_block: u32,
    bitmap_dirty: bool,
    /// Blocks allocated since the mount: a write that finds it unchanged
    /// allocated nothing, and has nothing to order.
    allocations: u64,
    /// A file's data on its way to or from the disk, a block to a page
    /// (`BATCH_PAGES`), and the pieces of it one batch is -- room taken
    /// with the buffer, so that no read or write allocates.
    batch: DmaBuffer,
    pieces: Vec<Piece>,
}

/// The indirect block of one level a walk down a file's tree last went
/// through, cached.
struct PtrCache {
    buf: DmaBuffer,
    /// The block it holds; 0 for none
    block: u32,
    /// Pointers set in it that are not on disk yet: a write that allocates
    /// fills them in and puts each block down once, after the flush that
    /// puts what they point at on the medium first (`retire_pointers`).
    dirty: bool,
}

impl PtrCache {
    fn new() -> Option<PtrCache> {
        Some(PtrCache { buf: DmaBuffer::new(1)?, block: 0, dirty: false })
    }
}

/// Where a logical block of a file is mapped: in a slot of the inode's
/// own, or in the tree under the indirect slot of `level` (`LEVELS`), at
/// `rel` blocks from the first logical block that tree maps.
enum Place {
    Direct(usize),
    Tree { level: usize, rel: u64 },
}

/// The data path's buffer: `BATCH_PAGES`, or the largest run of pages that
/// can be had short of it, down to one.
fn batch_buffer() -> Option<DmaBuffer> {
    let mut pages = BATCH_PAGES;
    loop {
        if let Some(buf) = DmaBuffer::new(pages) {
            return Some(buf);
        }
        if pages == 1 {
            return None;
        }
        pages /= 2;
    }
}

/// The superblock, off a device that is not mounted. None when the device
/// carries no ext2 this driver would recognise.
fn read_super_block(dev: &Disk, scratch: &mut [u8], probing: bool) -> Option<SuperBlock> {
    let sector_size = dev.sector_size() as usize;
    if sector_size == 0 || sector_size > PAGE_SIZE || !sector_size.is_power_of_two() {
        klog!(0, "ext2: unsupported sector size {}", sector_size);
        return None;
    }

    let start = SUPER_BLOCK_OFFSET / sector_size;
    let off = SUPER_BLOCK_OFFSET % sector_size;
    let count = (off + SUPER_BLOCK_SIZE + sector_size - 1) / sector_size;

    scratch.fill(0);
    let data = &mut scratch[..count * sector_size];
    let ok = if probing {
        block::probe_header(*dev, start as u64, data)
    } else {
        dev.read(start as u64, data).is_ok()
    };
    if !ok {
        klog!(0, "ext2: failed to read the superblock");
        return None;
    }

    pod::read::<SuperBlock>(scratch, off)
}

/// Does the device carry an ext2 superblock this driver would mount?
pub fn probe(dev: &Disk, id: &mut Identity) -> bool {
    let mut scratch = match DmaBuffer::new(1) {
        Some(buf) => buf,
        None => return false,
    };

    let sb = match read_super_block(dev, scratch.as_mut_slice(), true) {
        Some(sb) => sb,
        None => return false,
    };
    if sb.magic != MAGIC || sb.rev_level < 1 {
        return false;
    }

    id.uuid = sb.uuid;
    id.label[..16].copy_from_slice(&sb.volume_name);
    id.label[16] = 0;
    true
}

impl Ext2 {
    /// A filesystem over a device, not yet mounted.
    pub fn new(dev: Disk) -> Option<Ext2> {
        let sector_size = dev.sector_size() as usize;
        if sector_size == 0 || sector_size > PAGE_SIZE {
            return None;
        }

        let batch = batch_buffer()?;
        let mut pieces = Vec::new();
        pieces.try_reserve_exact(batch.pages()).ok()?;

        Some(Ext2 {
            io: Io {
                dev,
                block_size: 0,
                sector_size,
                first_data_block: 0,
                block_count: 0,
            },
            read_only: false,
            mounted: false,
            sb: pod::zeroed(),
            gdt: Vec::new(),
            gdt_blocks: 0,
            gdt_block: 0,
            group_count: 0,
            inode_size: INODE_SIZE,
            ptrs_per_block: 0,
            tree: Tree::new(),
            root: None,
            meta_dirty: false,
            tmp: DmaBuffer::new(1)?,
            itab: DmaBuffer::new(1)?,
            itab_block: 0,
            data: DmaBuffer::new(1)?,
            ptrs: [PtrCache::new()?, PtrCache::new()?, PtrCache::new()?],
            bitmap: DmaBuffer::new(1)?,
            bitmap_block: 0,
            bitmap_dirty: false,
            allocations: 0,
            batch,
            pieces,
        })
    }

    fn block_size(&self) -> usize {
        self.io.block_size
    }

    /* ---- group descriptors ---- */

    fn gd_off(&self, group: u32) -> usize {
        group as usize * GROUP_DESC_SIZE
    }

    fn gd_block_bitmap(&self, group: u32) -> u32 {
        rd_u32(&self.gdt, self.gd_off(group))
    }

    fn gd_inode_bitmap(&self, group: u32) -> u32 {
        rd_u32(&self.gdt, self.gd_off(group) + 4)
    }

    fn gd_inode_table(&self, group: u32) -> u32 {
        rd_u32(&self.gdt, self.gd_off(group) + 8)
    }

    fn gd_free_blocks(&self, group: u32) -> u16 {
        rd_u16(&self.gdt, self.gd_off(group) + 12)
    }

    fn gd_set_free_blocks(&mut self, group: u32, v: u16) {
        let off = self.gd_off(group) + 12;
        wr_u16(&mut self.gdt, off, v);
    }

    fn gd_free_inodes(&self, group: u32) -> u16 {
        rd_u16(&self.gdt, self.gd_off(group) + 14)
    }

    fn gd_set_free_inodes(&mut self, group: u32, v: u16) {
        let off = self.gd_off(group) + 14;
        wr_u16(&mut self.gdt, off, v);
    }

    fn gd_used_dirs(&self, group: u32) -> u16 {
        rd_u16(&self.gdt, self.gd_off(group) + 16)
    }

    fn gd_set_used_dirs(&mut self, group: u32, v: u16) {
        let off = self.gd_off(group) + 16;
        wr_u16(&mut self.gdt, off, v);
    }

    /// The primary superblock only. Linux does the same on an ordinary write;
    /// the backups are refreshed by e2fsck and resize2fs. With `fua`, on the
    /// medium when this returns.
    fn write_super(&mut self, fua: bool) -> bool {
        let block = (SUPER_BLOCK_OFFSET / self.block_size()) as u32;
        let off = SUPER_BLOCK_OFFSET % self.block_size();

        if !self.io.read_block(block, self.tmp.as_mut_slice()) {
            klog!(0, "ext2: read of the superblock's block failed");
            return false;
        }

        let sb = self.sb;
        if !pod::write(self.tmp.as_mut_slice(), off, &sb) {
            return false;
        }
        if !self.io.write_block(block, self.tmp.as_slice(), fua) {
            klog!(0, "ext2: write of the superblock failed");
            return false;
        }
        true
    }

    fn write_group_descs(&mut self, fua: bool) -> bool {
        let bs = self.block_size();
        for i in 0..self.gdt_blocks {
            /* Through tmp: a block-sized slice of the table is not
             * page-aligned for block sizes under a page, and DMA needs it so */
            self.tmp.as_mut_slice()[..bs].copy_from_slice(&self.gdt[i * bs..(i + 1) * bs]);
            if !self.io.write_block(self.gdt_block + i as u32, self.tmp.as_slice(), fua) {
                klog!(0, "ext2: write of group descriptor block {} failed", i);
                return false;
            }
        }
        true
    }

    /// Put the in-memory free counts on disk: group descriptors first, then
    /// the superblock that summarises them -- on the medium when this
    /// returns.
    fn commit_meta(&mut self) -> bool {
        self.commit_meta_as(true)
    }

    /// `commit_meta`, and with `fua` false plain writes: after a flush that
    /// ordered everything they count, and before the next one, which is
    /// soon enough for a summary e2fsck recomputes.
    fn commit_meta_as(&mut self, fua: bool) -> bool {
        if !self.meta_dirty {
            return true;
        }

        self.sb.write_time = wall_clock_secs() as u32;
        if !self.write_group_descs(fua) || !self.write_super(fua) {
            return false;
        }

        self.meta_dirty = false;
        true
    }

    fn blocks_in_group(&self, group: u32) -> u32 {
        let first = self.sb.first_data_block + group * self.sb.blocks_per_group;
        if first >= self.sb.block_count {
            return 0;
        }
        let left = self.sb.block_count - first;
        left.min(self.sb.blocks_per_group)
    }

    /* ---- mount ---- */

    pub fn mount(&mut self, read_only: bool) -> bool {
        if self.mounted {
            klog!(0, "ext2: already mounted");
            return false;
        }
        self.read_only = read_only;

        let sb = match read_super_block(&self.io.dev, self.tmp.as_mut_slice(), false) {
            Some(sb) => sb,
            None => return false,
        };
        self.sb = sb;

        if self.sb.magic != MAGIC {
            klog!(0, "ext2: bad magic {:#x}", self.sb.magic);
            return false;
        }

        /* Refuse formats this driver cannot parse: mounting e.g. an ext4
         * image (same magic) would return unrelated disk blocks as file data
         * with success status. Rev 0 lacks the required filetype feature. */
        if self.sb.rev_level < 1
            || self.sb.feature_incompat & !INCOMPAT_SUPPORTED != 0
            || self.sb.feature_incompat & INCOMPAT_FILETYPE == 0
        {
            klog!(0, "ext2: unsupported rev {} / incompat features {:#x}",
                self.sb.rev_level, self.sb.feature_incompat);
            return false;
        }

        /* log_block_size is raw disk data feeding a shift: bound it before
         * shifting, a count past the word size being undefined. */
        if self.sb.log_block_size > MAX_LOG_BLOCK_SIZE {
            klog!(0, "ext2: unsupported log block size {}", self.sb.log_block_size);
            return false;
        }

        let block_size = (1024usize) << self.sb.log_block_size;
        if block_size > PAGE_SIZE
            || block_size < self.io.sector_size
            || block_size % self.io.sector_size != 0
        {
            klog!(0, "ext2: unsupported block size {} (sector size {})",
                block_size, self.io.sector_size);
            return false;
        }
        self.io.block_size = block_size;
        self.ptrs_per_block = (block_size / 4) as u32;

        self.inode_size = if self.sb.inode_size > 0 {
            self.sb.inode_size as usize
        } else {
            INODE_SIZE
        };

        /* inode_size is on-disk data. read_inode copies a fixed 128 bytes
         * from an offset within a single block-sized buffer, so inode_size
         * must be at least that and divide the block size evenly -- otherwise
         * a crafted image could make the copy straddle the end of tmp. */
        if self.inode_size < INODE_SIZE || block_size % self.inode_size != 0 {
            klog!(0, "ext2: unsupported inode size {} (block size {})",
                self.inode_size, block_size);
            return false;
        }

        /* Both are divisors (here and in read_inode); a corrupt image with
         * either at 0 would divide by zero. */
        let bits = (block_size * 8) as u32;
        if self.sb.blocks_per_group == 0
            || self.sb.inodes_per_group == 0
            || self.sb.inodes_per_group > bits
            || self.sb.blocks_per_group > bits
        {
            klog!(0, "ext2: bad blocks/inodes per group {}/{}",
                self.sb.blocks_per_group, self.sb.inodes_per_group);
            return false;
        }

        if self.sb.first_data_block >= self.sb.block_count {
            klog!(0, "ext2: first data block {} beyond {}",
                self.sb.first_data_block, self.sb.block_count);
            return false;
        }

        /* The filesystem fits its device, as Linux refuses one that does
         * not: every block the superblock's numbers lead to is then one
         * the device has. */
        let device_blocks = self.io.dev.sectors() / (block_size / self.io.sector_size) as u64;
        if self.sb.block_count as u64 > device_blocks {
            klog!(0, "ext2: {} blocks do not fit the device's {}", self.sb.block_count, device_blocks);
            return false;
        }
        self.io.first_data_block = self.sb.first_data_block;
        self.io.block_count = self.sb.block_count;

        self.group_count = (self.sb.block_count - self.sb.first_data_block)
            .div_ceil(self.sb.blocks_per_group);
        if self.group_count == 0 {
            klog!(0, "ext2: zero groups");
            return false;
        }

        /* Every group holds the same number of inodes, and every inode is
         * in a group: what e2fsck and Linux hold an image to, and what makes
         * an inode's number, its group and its place in the table sums that
         * cannot overflow. */
        if self.group_count as u64 * self.sb.inodes_per_group as u64 != self.sb.inode_count as u64 {
            klog!(0, "ext2: {} inodes, where {} groups of {} make {}", self.sb.inode_count,
                self.group_count, self.sb.inodes_per_group,
                self.group_count as u64 * self.sb.inodes_per_group as u64);
            return false;
        }

        /* The group descriptor table starts at block first_data_block + 1:
         * for 1 KiB blocks that is block 2 (0 boot, 1 superblock), for 4 KiB
         * blocks block 1 (the superblock is inside block 0 at offset 1024). */
        self.gdt_block = self.sb.first_data_block + 1;
        let gdt_size = self.group_count as usize * GROUP_DESC_SIZE;
        self.gdt_blocks = (gdt_size + block_size - 1) / block_size;

        let bytes = self.gdt_blocks * block_size;
        if self.gdt.try_reserve_exact(bytes).is_err() {
            klog!(0, "ext2: no memory for {} bytes of group descriptors", bytes);
            return false;
        }
        self.gdt.resize(bytes, 0);

        for i in 0..self.gdt_blocks {
            if !self.io.read_block(self.gdt_block + i as u32, self.tmp.as_mut_slice()) {
                klog!(0, "ext2: failed to read group descriptor block {}",
                    self.gdt_block as usize + i);
                return self.mount_failed();
            }
            self.gdt[i * block_size..(i + 1) * block_size]
                .copy_from_slice(&self.tmp.as_slice()[..block_size]);
        }

        /* A group's inode table, the whole of it, inside the filesystem. */
        let table_blocks = (self.sb.inodes_per_group as u64 * self.inode_size as u64)
            .div_ceil(block_size as u64);
        for g in 0..self.group_count {
            let table = self.gd_inode_table(g);
            if !self.io.is_data_block(self.gd_block_bitmap(g))
                || !self.io.is_data_block(self.gd_inode_bitmap(g))
                || !self.io.is_data_block(table)
                || table as u64 + table_blocks > self.sb.block_count as u64
            {
                klog!(0, "ext2: group {} descriptor points outside the filesystem", g);
                return self.mount_failed();
            }
        }

        self.root = self.new_vnode(None, b"/", Kind::Dir, ROOT_INODE, 0);
        if self.root.is_none() {
            klog!(0, "ext2: no memory for the root vnode");
            return self.mount_failed();
        }

        if !self.read_only && self.sb.feature_ro_compat & !RO_COMPAT_WRITABLE != 0 {
            klog!(0, "ext2: ro_compat features {:#x} are not maintained by this driver, mounting read-only",
                self.sb.feature_ro_compat);
            self.read_only = true;
        }

        if !self.read_only {
            /* Like Linux: the valid bit is off while the filesystem is
             * mounted for writing, so a crash shows as "not cleanly
             * unmounted" to the next mount and to e2fsck. */
            if self.sb.state & STATE_VALID == 0 {
                klog!(0, "ext2: the filesystem was not cleanly unmounted");
            }

            self.sb.state &= !STATE_VALID;
            self.sb.mount_count = self.sb.mount_count.wrapping_add(1);
            self.sb.mount_time = wall_clock_secs() as u32;
            if !self.write_super(true) {
                klog!(0, "ext2: cannot write the superblock, mounting read-only");
                self.read_only = true;
            }
        }

        self.mounted = true;
        klog!(0, "ext2: mounted {} blocks, {} inodes, blocksize {}, {} groups, {}",
            self.sb.block_count, self.sb.inode_count, block_size, self.group_count,
            if self.read_only { "ro" } else { "rw" });
        true
    }

    /// Give back what a failed mount took, and say so.
    fn mount_failed(&mut self) -> bool {
        self.tree.clear();
        self.root = None;
        self.gdt = Vec::new();
        false
    }

    pub fn unmount(&mut self) {
        if !self.mounted {
            return;
        }

        if !self.read_only {
            self.retire_pointers();
            self.flush_bitmap();
            self.commit_meta();
            self.sb.state |= STATE_VALID;
            self.sb.write_time = wall_clock_secs() as u32;
            self.write_super(true);
            self.io.flush();
        }

        self.tree.clear();
        self.root = None;

        self.gdt = Vec::new();
        self.itab_block = 0;
        for cache in &mut self.ptrs {
            cache.block = 0;
            cache.dirty = false;
        }
        self.bitmap_block = 0;
        self.bitmap_dirty = false;
        self.meta_dirty = false;
        self.mounted = false;
    }

    /// Everything written so far on the medium: what a file's writes left to
    /// the cache -- a rewritten block, an inode that only its mtime changed
    /// -- and the counts.
    pub fn sync(&mut self) -> bool {
        if !self.mounted || self.read_only {
            return true;
        }

        self.retire_pointers() && self.flush_bitmap() && self.commit_meta() && self.io.flush()
    }

    /* ---- inodes ---- */

    fn inode_group(&self, ino: u32) -> u32 {
        (ino - 1) / self.sb.inodes_per_group
    }

    /// Where an inode sits: the block of the inode table holding it, and the
    /// offset within that block.
    fn inode_place(&self, ino: u32) -> Option<(u32, usize)> {
        if ino == 0 || ino > self.sb.inode_count {
            klog!(0, "ext2: inode {} out of range", ino);
            return None;
        }

        let group = self.inode_group(ino);
        if group >= self.group_count {
            klog!(0, "ext2: group {} out of range for inode {}", group, ino);
            return None;
        }

        let index = (ino - 1) % self.sb.inodes_per_group;
        let byte_offset = index as usize * self.inode_size;
        let block = self.gd_inode_table(group) + (byte_offset / self.block_size()) as u32;
        Some((block, byte_offset % self.block_size()))
    }

    /// The inode table block `block` into `itab`, unless it is there already.
    /// Every inode read and written goes through `itab`, so what it holds is
    /// what the disk has -- or, between a failed write and the next load,
    /// nothing at all.
    fn load_itab(&mut self, block: u32) -> bool {
        if self.itab_block == block {
            return true;
        }
        self.itab_block = 0;
        if !self.io.read_block(block, self.itab.as_mut_slice()) {
            return false;
        }
        self.itab_block = block;
        true
    }

    fn read_inode(&mut self, ino: u32) -> Option<Inode> {
        let (block, off) = self.inode_place(ino)?;
        if !self.load_itab(block) {
            klog!(0, "ext2: read of the block holding inode {} failed", ino);
            return None;
        }
        pod::read::<Inode>(self.itab.as_slice(), off)
    }

    /// Read-modify-write of the inode table block, with FUA: an inode commit
    /// is the point a change becomes real. Pointers an allocation left in
    /// the cached indirect blocks go down before it, after a flush.
    fn write_inode(&mut self, ino: u32, inode: &Inode) -> bool {
        self.retire_pointers() && self.put_inode(ino, inode, true)
    }

    /// The inode into its table block, and the block to the disk: with
    /// `fua` on the medium when this returns, else in the device's cache.
    /// Nothing is ordered before it here; that is the caller's.
    fn put_inode(&mut self, ino: u32, inode: &Inode, fua: bool) -> bool {
        let (block, off) = match self.inode_place(ino) {
            Some(place) => place,
            None => return false,
        };

        if !self.load_itab(block) {
            klog!(0, "ext2: read of the block holding inode {} failed", ino);
            return false;
        }

        if !pod::write(self.itab.as_mut_slice(), off, inode) {
            return false;
        }
        if !self.io.write_block(block, self.itab.as_slice(), fua) {
            klog!(0, "ext2: write of the block holding inode {} failed", ino);
            /* The cache holds what the disk may not: read it again. */
            self.itab_block = 0;
            return false;
        }
        true
    }

    fn new_inode(mode: u16) -> Inode {
        let now = wall_clock_secs() as u32;
        let mut inode: Inode = pod::zeroed();
        inode.mode = mode;
        inode.links_count = 1;
        inode.access_time = now;
        inode.create_time = now;
        inode.modify_time = now;
        inode
    }

    /* ---- allocation ---- */

    fn load_bitmap(&mut self, block: u32) -> bool {
        if self.bitmap_block == block {
            return true;
        }

        if !self.flush_bitmap() {
            return false;
        }

        if !self.io.read_block(block, self.bitmap.as_mut_slice()) {
            klog!(0, "ext2: read of bitmap block {} failed", block);
            self.bitmap_block = 0;
            return false;
        }

        self.bitmap_block = block;
        true
    }

    fn flush_bitmap(&mut self) -> bool {
        self.flush_bitmap_as(true)
    }

    /// The loaded bitmap block to the disk if it changed: with `fua` on the
    /// medium when this returns, else ahead of the flush the caller makes
    /// next.
    fn flush_bitmap_as(&mut self, fua: bool) -> bool {
        if !self.bitmap_dirty {
            return true;
        }

        if !self.io.write_block(self.bitmap_block, self.bitmap.as_slice(), fua) {
            klog!(0, "ext2: write of bitmap block {} failed", self.bitmap_block);
            return false;
        }

        self.bitmap_dirty = false;
        true
    }

    /// The first clear bit of the loaded bitmap at or after `from` and below
    /// `count`, or None. A full byte is stepped over whole, which is most of
    /// them on a filesystem with anything on it.
    fn free_bit_from(&self, from: u32, count: u32) -> Option<u32> {
        let map = &self.bitmap.as_slice()[..self.block_size()];
        for byte in from as usize / 8..(count as usize + 7) / 8 {
            if map[byte] == 0xFF {
                continue;
            }
            for bit in 0..8 {
                let idx = byte * 8 + bit;
                if idx >= count as usize {
                    break;
                }
                if idx >= from as usize && !bit_test(map, idx) {
                    return Some(idx as u32);
                }
            }
        }
        None
    }

    /// Whether group `g` starts with a copy of the superblock and the group
    /// descriptors: every group, or with sparse_super groups 0 and 1 and the
    /// powers of 3, 5 and 7.
    fn has_super(&self, g: u32) -> bool {
        if self.sb.feature_ro_compat & RO_COMPAT_SPARSE_SUPER == 0 || g <= 1 {
            return true;
        }
        [3u32, 5, 7].iter().any(|&base| {
            let mut n = g;
            while n % base == 0 {
                n /= base;
            }
            n == 1
        })
    }

    /// Whether `block` is the filesystem's own: the boot block, or in its
    /// group a copy of the superblock and the descriptors, a bitmap or the
    /// inode table -- what a damaged bitmap may have free, and an allocation
    /// must never hand out: written over, the filesystem is gone.
    fn is_metadata(&self, block: u32) -> bool {
        if !self.io.is_data_block(block) {
            return true;
        }
        let g = (block - self.sb.first_data_block) / self.sb.blocks_per_group;
        let start = self.sb.first_data_block + g * self.sb.blocks_per_group;
        if self.has_super(g) && u64::from(block) <= u64::from(start) + self.gdt_blocks as u64 {
            return true;
        }
        let table = u64::from(self.gd_inode_table(g));
        let table_blocks = (u64::from(self.sb.inodes_per_group) * self.inode_size as u64)
            .div_ceil(self.block_size() as u64);
        block == self.gd_block_bitmap(g) || block == self.gd_inode_bitmap(g)
            || (u64::from(block) >= table && u64::from(block) < table + table_blocks)
    }

    /// A free block, from `goal_group` if it has one (keeping a file near its
    /// inode), else from the first group that does. None when the disk is full.
    fn alloc_block(&mut self, goal_group: u32) -> Option<u32> {
        for k in 0..self.group_count {
            let g = (goal_group + k) % self.group_count;
            if self.gd_free_blocks(g) == 0 {
                continue;
            }

            if !self.load_bitmap(self.gd_block_bitmap(g)) {
                return None;
            }

            let count = self.blocks_in_group(g);
            let mut from = 0;
            while let Some(idx) = self.free_bit_from(from, count) {
                let bs = self.block_size();
                bit_set(&mut self.bitmap.as_mut_slice()[..bs], idx as usize);
                self.bitmap_dirty = true;
                let free = self.gd_free_blocks(g);
                self.gd_set_free_blocks(g, free.saturating_sub(1));
                self.sb.free_block_count = self.sb.free_block_count.saturating_sub(1);
                self.meta_dirty = true;
                let block = self.sb.first_data_block + g * self.sb.blocks_per_group + idx;
                /* Free in a damaged bitmap, and the filesystem's own: kept in
                 * use, as Linux keeps a block "in system zone", and the next
                 * one looked for */
                if self.is_metadata(block) {
                    klog!(0, "ext2: block {} is the filesystem's own and was free in its bitmap: marked in use",
                        block);
                    from = idx + 1;
                    continue;
                }
                self.allocations += 1;
                return Some(block);
            }

            /* The descriptor's count and the bitmap disagree: trust the
             * bitmap and stop the descriptor from sending us here again */
            klog!(0, "ext2: group {} claims {} free blocks but its bitmap is full",
                g, self.gd_free_blocks(g));
            self.gd_set_free_blocks(g, 0);
            self.meta_dirty = true;
        }

        klog!(0, "ext2: no free blocks");
        None
    }

    fn free_block(&mut self, block: u32) -> bool {
        if !self.io.is_data_block(block) {
            klog!(0, "ext2: free of block {} outside the filesystem", block);
            return false;
        }

        let rel = block - self.sb.first_data_block;
        let g = rel / self.sb.blocks_per_group;
        let idx = (rel % self.sb.blocks_per_group) as usize;

        if !self.load_bitmap(self.gd_block_bitmap(g)) {
            return false;
        }

        let bs = self.block_size();
        if !bit_test(&self.bitmap.as_slice()[..bs], idx) {
            klog!(0, "ext2: block {} is free already", block);
            return false;
        }

        bit_clear(&mut self.bitmap.as_mut_slice()[..bs], idx);
        self.bitmap_dirty = true;
        let free = self.gd_free_blocks(g);
        self.gd_set_free_blocks(g, free.saturating_add(1));
        self.sb.free_block_count = self.sb.free_block_count.saturating_add(1);
        self.meta_dirty = true;

        /* A cached indirect block that is no longer one: whatever it held
         * that is not on disk is nobody's now, and written later it would
         * land in whatever the block is next. */
        self.forget_ptrs(block);
        true
    }

    fn alloc_inode(&mut self, goal_group: u32, is_dir: bool) -> Option<u32> {
        for k in 0..self.group_count {
            let g = (goal_group + k) % self.group_count;
            if self.gd_free_inodes(g) == 0 {
                continue;
            }

            if !self.load_bitmap(self.gd_inode_bitmap(g)) {
                return None;
            }

            let count = self.sb.inodes_per_group;
            let mut taken = None;
            let mut from = 0;
            while let Some(idx) = self.free_bit_from(from, count) {
                let ino = g * self.sb.inodes_per_group + idx + 1;
                if ino < self.sb.first_inode || ino > self.sb.inode_count {
                    from = idx + 1;
                    continue;
                }
                taken = Some((idx, ino));
                break;
            }

            if let Some((idx, ino)) = taken {
                let bs = self.block_size();
                bit_set(&mut self.bitmap.as_mut_slice()[..bs], idx as usize);
                self.bitmap_dirty = true;
                let free = self.gd_free_inodes(g);
                self.gd_set_free_inodes(g, free.saturating_sub(1));
                self.sb.free_inode_count = self.sb.free_inode_count.saturating_sub(1);
                if is_dir {
                    let dirs = self.gd_used_dirs(g);
                    self.gd_set_used_dirs(g, dirs.saturating_add(1));
                }
                self.meta_dirty = true;
                return Some(ino);
            }

            klog!(0, "ext2: group {} claims {} free inodes but its bitmap is full",
                g, self.gd_free_inodes(g));
            self.gd_set_free_inodes(g, 0);
            self.meta_dirty = true;
        }

        klog!(0, "ext2: no free inodes");
        None
    }

    fn free_inode(&mut self, ino: u32, is_dir: bool) -> bool {
        if ino < self.sb.first_inode || ino > self.sb.inode_count {
            klog!(0, "ext2: free of inode {} out of range", ino);
            return false;
        }

        let g = self.inode_group(ino);
        let idx = ((ino - 1) % self.sb.inodes_per_group) as usize;

        if !self.load_bitmap(self.gd_inode_bitmap(g)) {
            return false;
        }

        let bs = self.block_size();
        if !bit_test(&self.bitmap.as_slice()[..bs], idx) {
            klog!(0, "ext2: inode {} is free already", ino);
            return false;
        }

        bit_clear(&mut self.bitmap.as_mut_slice()[..bs], idx);
        self.bitmap_dirty = true;
        let free = self.gd_free_inodes(g);
        self.gd_set_free_inodes(g, free.saturating_add(1));
        self.sb.free_inode_count = self.sb.free_inode_count.saturating_add(1);
        if is_dir {
            let dirs = self.gd_used_dirs(g);
            self.gd_set_used_dirs(g, dirs.saturating_sub(1));
        }
        self.meta_dirty = true;
        true
    }
}

/* ---- block mapping ---- */

impl Ext2 {
    /// Put down the pointers an allocation set in the cached indirect blocks
    /// and has not written yet -- after the bitmap that marks what they point
    /// at, and after a flush, so that what they point at is on the medium,
    /// marked in use, before anything on it does. Nothing to do, and no
    /// flush, when no pointer is waiting.
    fn retire_pointers(&mut self) -> bool {
        if !self.ptrs.iter().any(|cache| cache.dirty) {
            return true;
        }
        if !self.flush_bitmap_as(false) || !self.io.flush() {
            klog!(0, "ext2: the flush before an indirect block's pointers failed");
            return false;
        }
        self.write_pointers()
    }

    /// The cached indirect blocks with pointers not yet on disk, written
    /// plainly: the caller has flushed what they point at to the medium.
    fn write_pointers(&mut self) -> bool {
        for level in 0..LEVELS {
            if self.ptrs[level].dirty {
                if !self.write_ptrs(level) {
                    return false;
                }
                self.ptrs[level].dirty = false;
            }
        }
        true
    }

    /// The indirect block `block` into the cache of its level, unless it is
    /// there already. What the caches hold that the disk does not goes down
    /// first.
    fn load_ptrs(&mut self, level: usize, block: u32) -> bool {
        if self.ptrs[level].block == block {
            return true;
        }
        if !self.retire_pointers() {
            return false;
        }
        let cache = &mut self.ptrs[level];
        cache.block = 0;
        if !self.io.read_block(block, cache.buf.as_mut_slice()) {
            klog!(0, "ext2: read of {} block {} failed", LEVEL_NAMES[level], block);
            return false;
        }
        cache.block = block;
        true
    }

    /* Indirect blocks go down with a plain write. One with pointers an
     * allocation set waits in its cache, marked dirty, until the flush that
     * puts what they point at on the medium (`retire_pointers`); one freshly
     * allocated is written zeroed at once, so that whatever comes to point
     * at it finds no pointer it did not set. Every path that commits an
     * inode flushes the device first, so they are on disk before the inode
     * that leads to them. */

    fn write_ptrs(&self, level: usize) -> bool {
        let cache = &self.ptrs[level];
        /* A cache that holds no block has nothing to put anywhere: written,
         * it would land on block 0 -- of 4 KiB blocks, the superblock's. */
        assert!(cache.block != 0, "ext2: a write of an indirect block cache that holds no block");
        if self.io.write_block(cache.block, cache.buf.as_slice(), false) {
            return true;
        }
        klog!(0, "ext2: write of {} block {} failed", LEVEL_NAMES[level], cache.block);
        false
    }

    fn ptr(&self, level: usize, index: u32) -> u32 {
        rd_u32(self.ptrs[level].buf.as_slice(), index as usize * 4)
    }

    /// An entry an allocation sets: it waits in the cache for the flush that
    /// puts what it points at on the medium first.
    fn set_ptr(&mut self, level: usize, index: u32, v: u32) {
        let cache = &mut self.ptrs[level];
        wr_u32(cache.buf.as_mut_slice(), index as usize * 4, v);
        cache.dirty = true;
    }

    /// An entry a release clears: the release puts the block down itself,
    /// ahead of the flush that comes before its inode (`release_tail`).
    fn clear_ptr(&mut self, level: usize, index: u32) {
        wr_u32(self.ptrs[level].buf.as_mut_slice(), index as usize * 4, 0);
    }

    /// Forget `block` wherever it is cached, with whatever was waiting in
    /// it: it is no indirect block any more.
    fn forget_ptrs(&mut self, block: u32) {
        for cache in &mut self.ptrs {
            if cache.block == block {
                cache.block = 0;
                cache.dirty = false;
            }
        }
    }

    /// A fresh indirect block of `level`, zeroed in its cache and on disk,
    /// for a level of the tree that was missing. What the caches have
    /// waiting goes down first.
    fn fresh_ptrs(&mut self, level: usize, goal_group: u32) -> Option<u32> {
        if !self.retire_pointers() {
            return None;
        }
        let block = self.alloc_block(goal_group)?;
        let bs = self.block_size();
        let cache = &mut self.ptrs[level];
        cache.buf.as_mut_slice()[..bs].fill(0);
        cache.block = block;
        if !self.write_ptrs(level) {
            return None;
        }
        Some(block)
    }

    fn block_units(&self) -> u32 {
        (self.block_size() / BLOCKS_UNIT as usize) as u32
    }

    /// How many logical blocks an indirect block of `level` maps.
    fn span(&self, level: usize) -> u64 {
        u64::from(self.ptrs_per_block).pow(level as u32 + 1)
    }

    /// The first logical block the tree under the inode's indirect slot of
    /// `level` maps; for `LEVELS`, the first that none does.
    fn tree_start(&self, level: usize) -> u64 {
        let mut start = u64::from(DIRECT_BLOCKS);
        for below in 0..level {
            start += self.span(below);
        }
        start
    }

    /// Where logical block `logical` is mapped; None past what the triple
    /// indirect block maps.
    fn place(&self, logical: u64) -> Option<Place> {
        if logical < u64::from(DIRECT_BLOCKS) {
            return Some(Place::Direct(logical as usize));
        }
        /* At each level past the first, the block is past the trees of the
         * levels before it */
        for level in 0..LEVELS {
            let rel = logical - self.tree_start(level);
            if rel < self.span(level) {
                return Some(Place::Tree { level, rel });
            }
        }
        None
    }

    /// The biggest a file can be, as Linux's ext2 has it (`ext2_max_size`):
    /// what the direct blocks and the trees of every level map -- unless a
    /// file that size written whole would count more blocks than its
    /// i_blocks holds, 2^32 - 1 units of 512 bytes with the indirect blocks
    /// among them, as one of 4 KiB blocks would. Then it is that many blocks,
    /// less what it takes to map them.
    fn max_size(&self) -> u64 {
        let bs = self.block_size() as u64;
        let ppb = u64::from(self.ptrs_per_block);
        let mapped = self.tree_start(LEVELS);
        let countable = u64::from(u32::MAX) / u64::from(self.block_units());
        /* The indirect blocks a file mapping all of it has */
        let meta = 1 + (1 + ppb) + (1 + ppb + ppb * ppb);
        let blocks = if mapped + meta <= countable {
            mapped
        } else {
            /* Linux's count of them: the single indirect block; the double
             * one and those under it; and the triple one and those under it,
             * for the rest */
            let rest = countable - u64::from(DIRECT_BLOCKS) - ppb;
            let meta = if rest < ppb * ppb {
                1 + 1 + rest.div_ceil(ppb)
            } else {
                let rest = rest - ppb * ppb;
                1 + (1 + ppb) + 1 + rest.div_ceil(ppb) + rest.div_ceil(ppb * ppb)
            };
            countable - meta
        };
        blocks * bs
    }

    /// The physical block behind logical block `logical` of `inode`, and
    /// whether it is fresh -- holding nothing worth reading. With `allocate`,
    /// a missing data block is allocated, and so is a missing indirect block
    /// on the way, zeroed on disk; without it a hole comes back as block 0.
    /// None means an I/O error or corruption: an on-disk pointer that points
    /// outside the filesystem, or a block past what the triple indirect
    /// block maps -- failing beats silently answering with zeros for the
    /// block's data.
    fn map_block(
        &mut self, inode: &mut Inode, goal_group: u32, logical: u32, allocate: bool,
    ) -> Option<(u32, bool)> {
        let units = self.block_units();

        let (top, rel) = match self.place(u64::from(logical)) {
            /* Direct blocks (0..11) */
            Some(Place::Direct(slot)) => {
                let b = inode.block[slot];
                if b != 0 {
                    if !self.io.is_data_block(b) {
                        klog!(0, "ext2: direct block {} points outside the filesystem", b);
                        return None;
                    }
                    return Some((b, false));
                }
                if !allocate {
                    return Some((0, false));
                }
                let b = self.alloc_block(goal_group)?;
                inode.block[slot] = b;
                inode.blocks = inode.blocks.saturating_add(units);
                return Some((b, true));
            }
            Some(Place::Tree { level, rel }) => (level, rel),
            None => {
                klog!(0, "ext2: logical block {} is past what the triple indirect block maps", logical);
                return None;
            }
        };

        /* The top of the tree, in the inode */
        let slot = INDIRECT_SLOT + top;
        let mut block = inode.block[slot];
        if block == 0 {
            if !allocate {
                return Some((0, false));
            }
            block = self.fresh_ptrs(top, goal_group)?;
            inode.block[slot] = block;
            inode.blocks = inode.blocks.saturating_add(units);
        } else if !self.io.is_data_block(block) {
            klog!(0, "ext2: {} block {} points outside the filesystem", LEVEL_NAMES[top], block);
            return None;
        }

        /* Down it a level at a time: each level's block loaded, and its
         * entry on the way to the logical block followed -- or, missing,
         * made when allocating */
        let ppb = u64::from(self.ptrs_per_block);
        let mut level = top;
        loop {
            if !self.load_ptrs(level, block) {
                return None;
            }
            let index = (rel / ppb.pow(level as u32) % ppb) as u32;
            let next = self.ptr(level, index);
            if next != 0 && !self.io.is_data_block(next) {
                klog!(0, "ext2: block {} in {} block {} points outside the filesystem", next,
                    LEVEL_NAMES[level], block);
                return None;
            }

            if level == 0 {
                if next != 0 {
                    return Some((next, false));
                }
                if !allocate {
                    return Some((0, false));
                }
                let b = self.alloc_block(goal_group)?;
                self.set_ptr(0, index, b);
                inode.blocks = inode.blocks.saturating_add(units);
                return Some((b, true));
            }

            block = if next != 0 {
                next
            } else if !allocate {
                return Some((0, false));
            } else {
                /* This level's block stays loaded: `fresh_ptrs` puts down
                 * what it has waiting, and keeps it. */
                let b = self.fresh_ptrs(level - 1, goal_group)?;
                self.set_ptr(level, index, b);
                inode.blocks = inode.blocks.saturating_add(units);
                b
            };
            level -= 1;
        }
    }

    /// Walk the file's blocks downward from `last_kept - 1` to `from_block`,
    /// clearing each pointer and collecting the block for release -- an
    /// indirect block too, once the walk has come down to the first block it
    /// maps, which leaves nothing in it. A missing indirect block is a run of
    /// holes, stepped over whole: a sparse file of terabytes costs what it
    /// has, not what it could have. Stops when the batch is full; `last_kept`
    /// says where to resume. The indirect blocks it changed and keeps are
    /// written before it returns, so the inode the caller commits next leads
    /// to a consistent tree.
    fn release_tail(
        &mut self, inode: &mut Inode, from_block: u32, batch: &mut Vec<u32>, last_kept: &mut u32,
    ) -> bool {
        /* What an allocation left waiting goes down now, in its own order,
         * and not mixed in with what this writes */
        if !self.retire_pointers() {
            return false;
        }
        let units = self.block_units();
        let ppb = u64::from(self.ptrs_per_block);
        let from = u64::from(from_block);
        let mut at = u64::from(*last_kept);
        /* The cached indirect blocks this round cleared entries of, by level */
        let mut changed = [false; LEVELS];

        /* Room for a data block, and an indirect block of each level that the
         * walk can come down to the first block of with it */
        while at > from && batch.len() + 1 + LEVELS <= FREE_BATCH {
            let logical = at - 1;
            let (top, rel) = match self.place(logical) {
                Some(Place::Direct(slot)) => {
                    let p = inode.block[slot];
                    if p != 0 {
                        batch.push(p);
                        inode.block[slot] = 0;
                        inode.blocks = inode.blocks.saturating_sub(units);
                    }
                    at = logical;
                    continue;
                }
                Some(Place::Tree { level, rel }) => (level, rel),
                /* Past what the trees map there is nothing to release */
                None => {
                    at = self.tree_start(LEVELS);
                    continue;
                }
            };

            /* Down the tree to the logical block, noting each level's block
             * and the first logical block it maps: to the data block, or to
             * the first level missing, which is where a run of holes is */
            let slot = INDIRECT_SLOT + top;
            let mut block = inode.block[slot];
            if block != 0 && !self.io.is_data_block(block) {
                klog!(0, "ext2: {} block {} points outside the filesystem, dropped", LEVEL_NAMES[top], block);
                inode.block[slot] = 0;
                block = 0;
            }
            let mut first = self.tree_start(top);
            if block == 0 {
                at = first.max(from);
                continue;
            }

            let mut path = [(0u32, 0u64); LEVELS];
            let mut level = top;
            loop {
                path[level] = (block, first);
                if !self.release_load(level, block, &mut changed) {
                    return false;
                }
                let below = ppb.pow(level as u32);
                let index = (rel / below % ppb) as u32;
                let next = self.ptr(level, index);

                if level == 0 {
                    if next != 0 {
                        batch.push(next);
                        self.clear_ptr(0, index);
                        changed[0] = true;
                        inode.blocks = inode.blocks.saturating_sub(units);
                    }
                    at = logical;
                    break;
                }

                let child_first = first + u64::from(index) * below;
                let valid = next != 0 && self.io.is_data_block(next);
                if next != 0 && !valid {
                    klog!(0, "ext2: {} block {} points outside the filesystem, dropped",
                        LEVEL_NAMES[level - 1], next);
                    self.clear_ptr(level, index);
                    changed[level] = true;
                }
                if !valid {
                    /* A run of holes: all that the missing block would map */
                    at = child_first.max(from);
                    break;
                }
                block = next;
                first = child_first;
                level -= 1;
            }

            /* Each block on the way whose first logical block the walk has
             * come down to has nothing left in it: it goes too, from the
             * bottom up, and so does the entry that leads to it */
            for l in level..=top {
                let (b, first) = path[l];
                if at != first {
                    break;
                }
                batch.push(b);
                if l == top {
                    inode.block[slot] = 0;
                } else {
                    let index = ((first - path[l + 1].1) / self.span(l)) as u32;
                    self.clear_ptr(l + 1, index);
                    changed[l + 1] = true;
                }
                inode.blocks = inode.blocks.saturating_sub(units);
                self.forget_ptrs(b);
                /* A cache that holds nothing has nothing to put down */
                for x in 0..LEVELS {
                    if self.ptrs[x].block == 0 {
                        changed[x] = false;
                    }
                }
            }
        }

        /* What this round changed in the blocks it keeps goes down ahead of
         * the caller's flush, and the inode after it */
        for level in 0..LEVELS {
            if changed[level] && !self.write_ptrs(level) {
                return false;
            }
        }
        *last_kept = at as u32;
        true
    }

    /// The indirect block `block` into the cache of its level for a release:
    /// what the release changed in the block there before goes down first.
    fn release_load(&mut self, level: usize, block: u32, changed: &mut [bool; LEVELS]) -> bool {
        if self.ptrs[level].block != block && changed[level] {
            if !self.write_ptrs(level) {
                return false;
            }
            changed[level] = false;
        }
        self.load_ptrs(level, block)
    }

    /* ---- data ---- */

    fn read_inode_data(&mut self, inode: &Inode, buf: &mut [u8], offset: usize) -> bool {
        let file_size = size_of(inode);
        if offset as u64 >= file_size {
            return false;
        }
        /* Past it a block's number would not fit the word that numbers
         * them: no file of this filesystem's is that big */
        if file_size > self.max_size() {
            klog!(0, "ext2: a file of {} bytes is past what one can be here", file_size);
            return false;
        }
        let file_size = file_size as usize;

        let bs = self.block_size();
        let len = buf.len().min(file_size - offset);
        let mut done = 0;
        let mut block_idx = (offset / bs) as u32;
        let mut byte_off = offset % bs;

        /* A read maps but never allocates, so the inode is not modified */
        let mut scratch = *inode;

        /* A batch at a time: the blocks mapped, a page of the buffer each, the
         * ones that are there read in one go -- a hole has no piece and reads
         * as zeros -- and then what was asked for copied out. */
        while done < len {
            let first_done = done;
            let first_off = byte_off;
            let mut blocks = 0;
            self.pieces.clear();
            while done < len && blocks < self.batch.pages() {
                let (phys, _) = match self.map_block(&mut scratch, 0, block_idx, false) {
                    Some(mapped) => mapped,
                    None => {
                        klog!(0, "ext2: logical block {} is unmappable", block_idx);
                        return false;
                    }
                };
                if phys != 0 {
                    match self.io.piece(phys, blocks * PAGE_SIZE) {
                        Some(piece) => self.pieces.push(piece),
                        None => return false,
                    }
                }
                done += (bs - byte_off).min(len - done);
                byte_off = 0;
                block_idx += 1;
                blocks += 1;
            }

            if !self.pieces.is_empty() && !self.io.read_pieces(&mut self.batch, &self.pieces) {
                klog!(0, "ext2: a read of {} blocks failed", self.pieces.len());
                return false;
            }

            let mut out = first_done;
            let mut off = first_off;
            let mut next_piece = 0;
            for block in 0..blocks {
                let chunk = (bs - off).min(len - out);
                let at = block * PAGE_SIZE;
                if self.pieces.get(next_piece).is_some_and(|piece| piece.at == at) {
                    buf[out..out + chunk].copy_from_slice(&self.batch.as_slice()[at + off..at + off + chunk]);
                    next_piece += 1;
                } else {
                    /* A hole reads as zeros */
                    buf[out..out + chunk].fill(0);
                }
                out += chunk;
                off = 0;
            }
        }

        true
    }

    /// Which pointer block leads to logical block `logical`: 0 for the
    /// inode's own, 1 for the single indirect block, and 2 on for the
    /// indirect blocks under the double and the triple indirect blocks, one
    /// each -- each maps the next run of a block's worth of pointers. A
    /// batch of a write stays inside one: a write that moves on to another
    /// indirect block puts the one it leaves down after a flush
    /// (`retire_pointers`), and what that block points at has to be on the
    /// disk by then -- written, not waiting in the batch.
    fn pointer_block(&self, logical: u32) -> u64 {
        let logical = logical as u64;
        let direct = DIRECT_BLOCKS as u64;
        let ppb = self.ptrs_per_block as u64;
        if logical < direct {
            0
        } else if logical < direct + ppb {
            1
        } else {
            2 + (logical - direct - ppb) / ppb
        }
    }

    /// Write `data` at `offset`, allocating what the range needs. Data blocks
    /// go down with plain writes; when any was allocated the caller flushes
    /// the device and then commits the inode, so the content is on disk
    /// before anything points at it -- and the pointers set in indirect
    /// blocks wait in their buffers for that flush too. On failure the inode
    /// still describes every block allocated so far, and the caller commits
    /// it as it is, which keeps the bitmap honest.
    fn write_inode_data(
        &mut self, inode: &mut Inode, goal_group: u32, data: &[u8], offset: usize,
    ) -> bool {
        let bs = self.block_size();
        let mut done = 0;
        let mut block_idx = (offset / bs) as u32;
        let mut byte_off = offset % bs;

        /* A batch at a time, each inside one pointer block (`pointer_block`):
         * every block mapped -- allocated if it is missing -- and put in a
         * page of the buffer, a partial one over what the disk has there or
         * over zeros for a fresh one, and the lot written in one go. */
        while done < data.len() {
            let pointers = self.pointer_block(block_idx);
            let mut failed = false;
            self.pieces.clear();
            while done < data.len() && self.pieces.len() < self.batch.pages()
                && self.pointer_block(block_idx) == pointers
            {
                let (phys, fresh) = match self.map_block(inode, goal_group, block_idx, true) {
                    Some(mapped) => mapped,
                    None => {
                        klog!(0, "ext2: logical block {} is unmappable", block_idx);
                        failed = true;
                        break;
                    }
                };

                let at = self.pieces.len() * PAGE_SIZE;
                let Some(piece) = self.io.piece(phys, at) else {
                    failed = true;
                    break;
                };
                let chunk = (bs - byte_off).min(data.len() - done);
                if chunk < bs {
                    if fresh {
                        self.batch.as_mut_slice()[at..at + bs].fill(0);
                    } else if self.io.read_block(phys, self.data.as_mut_slice()) {
                        self.batch.as_mut_slice()[at..at + bs].copy_from_slice(&self.data.as_slice()[..bs]);
                    } else {
                        klog!(0, "ext2: read of block {} failed", phys);
                        failed = true;
                        break;
                    }
                }
                self.batch.as_mut_slice()[at + byte_off..at + byte_off + chunk]
                    .copy_from_slice(&data[done..done + chunk]);
                self.pieces.push(piece);

                done += chunk;
                byte_off = 0;
                block_idx += 1;
            }

            /* What the batch has is written even when it stopped short: a
             * block it allocated then holds what was meant for it, not
             * whatever the disk had there before. */
            if !self.pieces.is_empty() && !self.io.write_pieces(&self.batch, &self.pieces) {
                klog!(0, "ext2: a write of {} blocks failed", self.pieces.len());
                return false;
            }
            if failed {
                return false;
            }
        }

        let end = offset as u64 + data.len() as u64;
        if end > size_of(inode) {
            set_size(inode, end);
        }
        inode.modify_time = wall_clock_secs() as u32;
        true
    }

    /// Cut an inode down to `new_size`, or grow it there sparsely. Cut, it
    /// loses every block past the new end -- all its tree has there, past
    /// its old size too, as Linux's truncate has it -- in batches: each batch
    /// is cut off the tree, the inode committed without it, and only then
    /// are its blocks freed in the bitmap, so a crash leaks at most one batch
    /// to e2fsck and never leaves a block both in use and free.
    fn truncate_inode(&mut self, ino: u32, inode: &mut Inode, new_size: u64) -> bool {
        if new_size > self.max_size() {
            klog!(0, "ext2: size {} is too large", new_size);
            return false;
        }

        inode.modify_time = wall_clock_secs() as u32;
        let old_size = size_of(inode);
        set_size(inode, new_size);
        if new_size > old_size {
            /* Growth is a hole: reads see zeros, no block is spent */
            return true;
        }

        let bs = self.block_size() as u64;
        let keep_blocks = new_size.div_ceil(bs) as u32;
        /* From the end of what the tree maps, a run of holes stepped over
         * whole: a block of 4 KiB numbers its trees within a 32-bit word */
        let mut last_kept = self.tree_start(LEVELS).min(u64::from(u32::MAX)) as u32;

        let mut batch: Vec<u32> = Vec::new();
        if batch.try_reserve_exact(FREE_BATCH).is_err() {
            klog!(0, "ext2: no memory for the batch of blocks to free");
            return false;
        }

        while last_kept > keep_blocks {
            batch.clear();
            if !self.release_tail(inode, keep_blocks, &mut batch, &mut last_kept) {
                return false;
            }
            if batch.is_empty() {
                /* Holes to the end: nothing to free, nor to commit for it */
                break;
            }

            if !self.io.flush() || !self.write_inode(ino, inode) {
                return false;
            }

            for i in 0..batch.len() {
                self.free_block(batch[i]);
            }
        }

        /* The kept tail block: zero what lies past the new end, or a later
         * write inside that block would leave old bytes in the gap */
        let tail = (new_size % bs) as usize;
        if tail != 0 {
            let (phys, _) = match self.map_block(inode, 0, keep_blocks - 1, false) {
                Some(mapped) => mapped,
                None => return false,
            };
            if phys != 0 {
                if !self.io.read_block(phys, self.data.as_mut_slice()) {
                    return false;
                }
                self.data.as_mut_slice()[tail..bs as usize].fill(0);
                if !self.io.write_block(phys, self.data.as_slice(), false) {
                    return false;
                }
            }
        }

        true
    }

    /// Walk the data blocks of logical blocks `[*next, to)` upward, clearing
    /// each one's pointer and collecting it in `batch` to be freed once the
    /// pointers are on the disk, until the batch is full; `next` says where
    /// to go on from. A missing indirect block is a run of holes, stepped
    /// over whole. The indirect blocks stay, whatever is left in them: they
    /// map what is past the range too, and one with nothing in it is a run
    /// of holes as a missing one is. The ones changed are written before
    /// this returns, so the inode the caller commits next leads to a
    /// consistent tree (`release_tail`'s rule).
    fn release_range(&mut self, inode: &mut Inode, to: u64, next: &mut u64, batch: &mut Vec<u32>) -> bool {
        /* What an allocation left waiting goes down now, in its own order,
         * and not mixed in with what this writes */
        if !self.retire_pointers() {
            return false;
        }
        let units = self.block_units();
        let ppb = u64::from(self.ptrs_per_block);
        let mut changed = [false; LEVELS];
        let mut at = *next;

        while at < to && batch.len() < FREE_BATCH {
            let (top, rel) = match self.place(at) {
                Some(Place::Direct(slot)) => {
                    let p = inode.block[slot];
                    if p != 0 {
                        if !self.io.is_data_block(p) {
                            klog!(0, "ext2: direct block {} points outside the filesystem", p);
                            return false;
                        }
                        batch.push(p);
                        inode.block[slot] = 0;
                        inode.blocks = inode.blocks.saturating_sub(units);
                    }
                    at += 1;
                    continue;
                }
                Some(Place::Tree { level, rel }) => (level, rel),
                /* Past what the trees map there is nothing to release */
                None => {
                    at = to;
                    continue;
                }
            };

            let mut block = inode.block[INDIRECT_SLOT + top];
            let mut first = self.tree_start(top);
            if block == 0 {
                at = first + self.span(top);
                continue;
            }
            if !self.io.is_data_block(block) {
                klog!(0, "ext2: {} block {} points outside the filesystem", LEVEL_NAMES[top], block);
                return false;
            }

            /* Down the tree to the logical block: to its data block, or to
             * the first level missing, which is where a run of holes is */
            let mut level = top;
            loop {
                if !self.release_load(level, block, &mut changed) {
                    return false;
                }
                let below = ppb.pow(level as u32);
                let index = (rel / below % ppb) as u32;
                let next_block = self.ptr(level, index);
                if next_block != 0 && !self.io.is_data_block(next_block) {
                    klog!(0, "ext2: block {} in {} block {} points outside the filesystem", next_block,
                        LEVEL_NAMES[level], block);
                    return false;
                }

                if level == 0 {
                    if next_block != 0 {
                        batch.push(next_block);
                        self.clear_ptr(0, index);
                        changed[0] = true;
                        inode.blocks = inode.blocks.saturating_sub(units);
                    }
                    at += 1;
                    break;
                }

                let child_first = first + u64::from(index) * below;
                if next_block == 0 {
                    /* A run of holes: all that the missing block would map */
                    at = child_first + below;
                    break;
                }
                block = next_block;
                first = child_first;
                level -= 1;
            }
        }

        /* What this round changed in the blocks it keeps goes down ahead of
         * the caller's flush, and the inode after it */
        for level in 0..LEVELS {
            if changed[level] && !self.write_ptrs(level) {
                return false;
            }
        }
        *next = at;
        true
    }

    /// Give back the data blocks of logical blocks `[from, to)` of an inode:
    /// a hole punched, the file's size as it was. In batches, as a truncate
    /// cuts (`truncate_inode`): each batch's pointers cleared and on the
    /// disk, the inode committed without the blocks, and only then are they
    /// freed in the bitmap -- so a crash leaks at most one batch to e2fsck
    /// and never leaves a block both in use and free. How many were given
    /// back, or None.
    fn punch_inode(&mut self, ino: u32, inode: &mut Inode, from: u64, to: u64) -> Option<u64> {
        let mut batch: Vec<u32> = Vec::new();
        if batch.try_reserve_exact(FREE_BATCH).is_err() {
            klog!(0, "ext2: no memory for the batch of blocks to free");
            return None;
        }
        let mut freed = 0;
        let mut next = from;
        while next < to {
            batch.clear();
            if !self.release_range(inode, to, &mut next, &mut batch) {
                return None;
            }
            if batch.is_empty() {
                continue;
            }
            if !self.io.flush() || !self.write_inode(ino, inode) {
                return None;
            }
            for &block in &batch {
                self.free_block(block);
            }
            freed += batch.len() as u64;
        }
        Some(freed)
    }
}

/* ---- vnodes ---- */

impl Ext2 {
    /// A vnode of this filesystem, linked into its parent's children. None
    /// when there is no memory for it: a directory with more entries than the
    /// kernel has room for is a failure to report, not one to panic on.
    fn new_vnode(
        &mut self, parent: Option<NodeId>, name: &[u8], kind: Kind, ino: u32, size: usize,
    ) -> Option<NodeId> {
        let node = match self.tree.alloc(name, kind) {
            Some(node) => node,
            None => {
                klog!(0, "ext2: no memory for a vnode");
                return None;
            }
        };

        {
            let made = &mut self.tree[node];
            made.size = if kind == Kind::File { size } else { 0 };
            made.ino = ino as usize;
        }
        if let Some(parent) = parent {
            self.tree.insert_child(parent, node);
        }
        Some(node)
    }

    /// The inode a directory's vnode is of, or None for what is not one.
    fn dir_ino(&self, dir: NodeId) -> Option<u32> {
        match self.tree.get(dir) {
            Some(node) if node.is_dir() => Some(node.ino as u32),
            _ => None,
        }
    }
}

/* ---- directories ---- */

impl Ext2 {
    /// Read a directory's entries into its vnode the first time it is needed.
    /// Only what a path walk touches is ever loaded, so a big tree costs
    /// memory in proportion to what is used, not to what is on disk.
    ///
    /// All of it or none: a directory that fails part way -- a block that
    /// will not read, one past what the driver maps -- is left with no
    /// children and not loaded, as it was. What it had adopted before the
    /// failure would otherwise be adopted again by every look at it, the
    /// tree growing with each.
    pub fn load_dir(&mut self, dir: NodeId) -> bool {
        match self.tree.get(dir) {
            Some(node) if node.is_dir() => {
                if node.dir_loaded {
                    return true;
                }
            }
            _ => return false,
        }
        if self.read_dir_entries(dir) {
            return true;
        }
        /* An unloaded directory has no children of its own: none can be
         * made in it, and nothing under it opened, before it loads. */
        while let Some(child) = self.tree.first_child(dir) {
            self.tree.free_tree(child);
        }
        false
    }

    /// The directory's entries, adopted as its children, and the directory
    /// marked loaded: false, with what was adopted so far left for the
    /// caller, at the first failure.
    fn read_dir_entries(&mut self, dir: NodeId) -> bool {
        let dir_ino = match self.tree.get(dir) {
            Some(node) => node.ino as u32,
            None => return false,
        };

        let inode = match self.read_inode(dir_ino) {
            Some(inode) => inode,
            None => {
                klog!(0, "ext2: read of directory inode {} failed", dir_ino);
                return false;
            }
        };

        if inode.mode & MODE_TYPE_MASK != MODE_DIR {
            klog!(0, "ext2: inode {} is not a directory", dir_ino);
            return false;
        }

        let bs = self.block_size();
        let dir_blocks = ((inode.size as usize + bs - 1) / bs) as u32;
        let mut scratch = inode;

        for blk in 0..dir_blocks {
            let (phys, _) = match self.map_block(&mut scratch, 0, blk, false) {
                Some(mapped) => mapped,
                None => return false,
            };
            if phys == 0 {
                continue;
            }
            if !self.io.read_block(phys, self.data.as_mut_slice()) {
                klog!(0, "ext2: read of block {} of inode {} failed", blk, dir_ino);
                return false;
            }

            let mut pos = 0;
            while pos + DIR_ENTRY_HEADER <= bs {
                let (ino, rec_len, name_len, file_type) = {
                    let b = self.data.as_slice();
                    (de_inode(b, pos), de_rec_len(b, pos), de_name_len(b, pos), de_file_type(b, pos))
                };

                if rec_len < DIR_ENTRY_HEADER + name_len
                    || rec_len > bs - pos
                    || rec_len % DIR_ENTRY_ALIGN != 0
                {
                    klog!(0, "ext2: bad directory entry at offset {} of inode {}",
                        blk as usize * bs + pos, dir_ino);
                    break;
                }

                if ino != 0 && name_len > 0 && ino <= self.sb.inode_count {
                    let mut name = [0u8; NAME_MAX];
                    let skip = {
                        let b = self.data.as_slice();
                        let raw = de_name(b, pos);
                        if raw == b"." || raw == b".." {
                            true
                        } else if name_len >= NAME_MAX {
                            /* A truncated name would collide with other long
                             * names in a lookup; skip the entry instead of
                             * silently shortening it */
                            klog!(0, "ext2: a name of {} bytes in inode {} is too long, skipped",
                                name_len, dir_ino);
                            true
                        } else {
                            name[..name_len].copy_from_slice(raw);
                            false
                        }
                    };

                    if !skip && !self.adopt(dir, &name[..name_len], ino, file_type) {
                        return false;
                    }
                }

                pos += rec_len;
            }
        }

        self.tree[dir].dir_loaded = true;
        true
    }

    /// Make a vnode for one directory entry, if it names something this
    /// driver puts in the tree. False only when there is no memory for it.
    fn adopt(&mut self, dir: NodeId, name: &[u8], ino: u32, file_type: u8) -> bool {
        /* Everything but files and directories -- symlinks, devices -- is
         * left out of the tree */
        let mut is_dir = file_type == DIR_TYPE_DIR;
        let mut is_file = file_type == DIR_TYPE_FILE;
        let mut size = 0;

        if is_file || file_type == DIR_TYPE_UNKNOWN {
            match self.read_inode(ino) {
                Some(child) => {
                    let mode = child.mode & MODE_TYPE_MASK;
                    is_dir = mode == MODE_DIR;
                    is_file = mode == MODE_FILE;
                    size = size_of(&child);
                    if is_file && size > self.max_size() {
                        klog!(0, "ext2: inode {} is {} bytes, past what a file can be here, skipped", ino,
                            size);
                        is_file = false;
                    }
                }
                None => {
                    is_dir = false;
                    is_file = false;
                }
            }
        }

        /* A directory entry that leads back up the tree is a cycle in the
         * image; following it would never end */
        if is_dir {
            let mut up = Some(dir);
            while let Some(at) = up {
                let node = &self.tree[at];
                if node.ino == ino as usize {
                    klog!(0, "ext2: an entry of inode {} is an ancestor, skipped",
                        self.tree[dir].ino);
                    is_dir = false;
                    break;
                }
                up = node.parent();
            }
        }

        if !is_dir && !is_file {
            return true;
        }

        let kind = if is_dir { Kind::Dir } else { Kind::File };
        self.new_vnode(Some(dir), name, kind, ino, size as usize).is_some()
    }

    /// Put (ino, name) into `dir`: in the first slack big enough in a block
    /// it has, else in a new block appended to it. `dir_inode` is updated in
    /// memory (size, mtime, the htree flag dropped); the caller commits it.
    fn add_dir_entry(
        &mut self, dir_ino: u32, dir_inode: &mut Inode, ino: u32, name: &[u8], file_type: u8,
    ) -> bool {
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return false;
        }
        let need = dir_entry_size(name.len());
        let bs = self.block_size();

        dir_inode.flags &= !INODE_FLAG_INDEX;
        dir_inode.modify_time = wall_clock_secs() as u32;

        let goal_group = self.inode_group(dir_ino);
        let dir_blocks = ((dir_inode.size as usize + bs - 1) / bs) as u32;

        for blk in 0..dir_blocks {
            let (phys, _) = match self.map_block(dir_inode, goal_group, blk, false) {
                Some(mapped) => mapped,
                None => return false,
            };
            if phys == 0 {
                continue;
            }
            if !self.io.read_block(phys, self.data.as_mut_slice()) {
                return false;
            }

            let mut pos = 0;
            while pos + DIR_ENTRY_HEADER <= bs {
                let (at_ino, rec_len, name_len) = {
                    let b = self.data.as_slice();
                    (de_inode(b, pos), de_rec_len(b, pos), de_name_len(b, pos))
                };

                /* An occupied record must hold its own name, or the slack
                 * computed below would wrap and place the new entry past the
                 * end of the block */
                if rec_len < DIR_ENTRY_HEADER
                    || rec_len > bs - pos
                    || rec_len % DIR_ENTRY_ALIGN != 0
                    || (at_ino != 0 && rec_len < DIR_ENTRY_HEADER + name_len)
                {
                    klog!(0, "ext2: bad directory entry at offset {} of inode {}",
                        blk as usize * bs + pos, dir_ino);
                    return false;
                }

                let used = if at_ino == 0 { 0 } else { dir_entry_size(name_len) };
                if rec_len - used >= need {
                    let b = self.data.as_mut_slice();
                    let at = if used == 0 {
                        /* A free slot: take it whole */
                        pos
                    } else {
                        de_set_rec_len(b, pos, used);
                        de_set_rec_len(b, pos + used, rec_len - used);
                        pos + used
                    };
                    de_fill(b, at, ino, name, file_type);
                    return self.io.write_block(phys, self.data.as_slice(), true);
                }

                pos += rec_len;
            }
        }

        /* No room: a new block holding this one entry -- while the size
         * the directory is given, its low word alone, holds it */
        let Some(grown) = dir_inode.size.checked_add(bs as u32) else {
            klog!(0, "ext2: directory {} is as big as one can be", dir_ino);
            return false;
        };
        let (phys, _) = match self.map_block(dir_inode, goal_group, dir_blocks, true) {
            Some(mapped) => mapped,
            None => return false,
        };

        let b = self.data.as_mut_slice();
        b[..bs].fill(0);
        de_set_rec_len(b, 0, bs);
        de_fill(b, 0, ino, name, file_type);
        if !self.io.write_block(phys, self.data.as_slice(), true) {
            return false;
        }

        dir_inode.size = grown;
        true
    }

    /// Take (ino, name) out of `dir`: the entry is folded into its
    /// predecessor's record, or emptied if it leads its block.
    fn remove_dir_entry(
        &mut self, dir_ino: u32, dir_inode: &mut Inode, ino: u32, name: &[u8],
    ) -> bool {
        let bs = self.block_size();
        let dir_blocks = ((dir_inode.size as usize + bs - 1) / bs) as u32;

        dir_inode.flags &= !INODE_FLAG_INDEX;
        dir_inode.modify_time = wall_clock_secs() as u32;

        for blk in 0..dir_blocks {
            let (phys, _) = match self.map_block(dir_inode, 0, blk, false) {
                Some(mapped) => mapped,
                None => return false,
            };
            if phys == 0 {
                continue;
            }
            if !self.io.read_block(phys, self.data.as_mut_slice()) {
                return false;
            }

            let mut pos = 0;
            let mut prev: Option<usize> = None;
            while pos + DIR_ENTRY_HEADER <= bs {
                let (rec_len, name_len) = {
                    let b = self.data.as_slice();
                    (de_rec_len(b, pos), de_name_len(b, pos))
                };

                if rec_len < DIR_ENTRY_HEADER + name_len
                    || rec_len > bs - pos
                    || rec_len % DIR_ENTRY_ALIGN != 0
                {
                    klog!(0, "ext2: bad directory entry at offset {} of inode {}",
                        blk as usize * bs + pos, dir_ino);
                    return false;
                }

                let matches = {
                    let b = self.data.as_slice();
                    de_inode(b, pos) == ino && de_name(b, pos) == name
                };

                if matches {
                    let b = self.data.as_mut_slice();
                    match prev {
                        Some(before) => {
                            let grown = de_rec_len(b, before) + rec_len;
                            de_set_rec_len(b, before, grown);
                        }
                        None => de_set_inode(b, pos, 0),
                    }
                    return self.io.write_block(phys, self.data.as_slice(), true);
                }

                prev = Some(pos);
                pos += rec_len;
            }
        }

        klog!(0, "ext2: an entry to remove is not in inode {}", dir_ino);
        false
    }

    /// Point a moved directory's ".." at its new parent
    fn set_dot_dot(&mut self, dir_inode: &mut Inode, parent_ino: u32) -> bool {
        let bs = self.block_size();
        let (phys, _) = match self.map_block(dir_inode, 0, 0, false) {
            Some(mapped) => mapped,
            None => return false,
        };
        if phys == 0 || !self.io.read_block(phys, self.data.as_mut_slice()) {
            return false;
        }

        let dot_len = de_rec_len(self.data.as_slice(), 0);
        if dot_len < DIR_ENTRY_HEADER || dot_len + DIR_ENTRY_HEADER + 2 > bs {
            return false;
        }

        let b = self.data.as_slice();
        if de_name_len(b, dot_len) != 2 || &b[dot_len + DIR_ENTRY_HEADER..dot_len + 10] != b".." {
            klog!(0, "ext2: the second entry of a directory is not ..");
            return false;
        }

        de_set_inode(self.data.as_mut_slice(), dot_len, parent_ino);
        self.io.write_block(phys, self.data.as_slice(), true)
    }

    fn link_count_adjust(&mut self, ino: u32, delta: i32) -> bool {
        let mut inode = match self.read_inode(ino) {
            Some(inode) => inode,
            None => return false,
        };

        if delta < 0 {
            inode.links_count = inode.links_count.saturating_sub((-delta) as u16);
        } else {
            inode.links_count = inode.links_count.saturating_add(delta as u16);
        }
        inode.modify_time = wall_clock_secs() as u32;
        self.write_inode(ino, &inode)
    }
}

/* ---- what the VFS calls ---- */

impl Ext2 {
    pub fn root(&self) -> Option<NodeId> {
        self.root
    }

    pub fn lookup(&mut self, dir: NodeId, name: &[u8]) -> Option<NodeId> {
        if !self.tree.get(dir)?.is_dir() || !self.load_dir(dir) {
            return None;
        }
        self.tree.find_child(dir, name)
    }

    /// The inode a file's vnode is of, or None for what is not a file.
    fn file_ino(&self, file: NodeId) -> Option<u32> {
        match self.tree.get(file) {
            Some(node) if node.is_file() => Some(node.ino as u32),
            _ => None,
        }
    }

    pub fn read(&mut self, file: NodeId, buf: &mut [u8], offset: usize) -> bool {
        let ino = match self.file_ino(file) {
            Some(ino) => ino,
            None => {
                klog!(0, "ext2: a read of something that is not a file");
                return false;
            }
        };
        if buf.is_empty() {
            return true;
        }

        let inode = match self.read_inode(ino) {
            Some(inode) => inode,
            None => {
                klog!(0, "ext2: read of inode {} failed", ino);
                return false;
            }
        };

        self.read_inode_data(&inode, buf, offset)
    }

    /// The device sector each of `out.len()` blocks of `file` from block
    /// `first` begins at, 0 for a hole: what a disk's image reads and
    /// writes off the VFS's lock (`image`). A walk of the file's tree as a
    /// read's is -- through the indirect blocks cached and the pointers a
    /// write has set and not yet put down -- with nothing allocated.
    pub fn map_blocks(&mut self, file: NodeId, first: u64, out: &mut [u64]) -> bool {
        let Some(ino) = self.file_ino(file) else { return false };
        let Some(inode) = self.read_inode(ino) else {
            klog!(0, "ext2: read of inode {} failed", ino);
            return false;
        };
        /* A walk maps but never allocates, so the inode is not modified */
        let mut scratch = inode;
        let sectors = (self.io.block_size / self.io.sector_size) as u64;
        for (k, slot) in out.iter_mut().enumerate() {
            let Some(logical) = first.checked_add(k as u64).and_then(|l| u32::try_from(l).ok()) else {
                return false;
            };
            *slot = match self.map_block(&mut scratch, 0, logical, false) {
                Some((block, _)) => u64::from(block) * sectors,
                None => {
                    klog!(0, "ext2: logical block {} is unmappable", logical);
                    return false;
                }
            };
        }
        true
    }

    pub fn write(&mut self, file: NodeId, data: &[u8], offset: usize) -> bool {
        let ino = match self.file_ino(file) {
            Some(ino) => ino,
            None => {
                klog!(0, "ext2: a write to something that is not a file");
                return false;
            }
        };
        if self.read_only {
            klog!(0, "ext2: read-only");
            return false;
        }
        if data.is_empty() {
            return true;
        }

        /* Refused whole, before anything is allocated: a write that ran into
         * the end part way would leave the blocks it had allocated past the
         * size, which it never got to move. */
        let end = offset as u64 + data.len() as u64;
        if end > self.max_size() {
            klog!(0, "ext2: a write of {} bytes at {} is past what ext2 holds here",
                data.len(), offset);
            return false;
        }

        let mut inode = match self.read_inode(ino) {
            Some(inode) => inode,
            None => {
                klog!(0, "ext2: read of inode {} failed", ino);
                return false;
            }
        };

        if inode.mode & MODE_TYPE_MASK != MODE_FILE {
            klog!(0, "ext2: inode {} is not a regular file", ino);
            return false;
        }
        if !self.allow_size(end) {
            return false;
        }

        let before = inode;
        let allocations = self.allocations;
        let group = self.inode_group(ino);
        let ok = self.write_inode_data(&mut inode, group, data, offset);

        let committed = if self.allocations != allocations {
            /* Blocks changed hands. Commit order: the allocation bits and the
             * data and indirect blocks, on the medium by one flush; then what
             * points at them -- the indirect blocks' new pointers, the inode
             * -- and the counts, plainly, for the next flush to put down.
             * Also on failure: the blocks the inode picked up are then owned
             * rather than leaked. */
            self.flush_bitmap_as(false) && self.io.flush() && self.write_pointers()
                && self.put_inode(ino, &inode, false) && self.commit_meta_as(false)
        } else if pod::bytes_of(&inode) != pod::bytes_of(&before) {
            /* Written in place: no pointer moved and no bit changed, so
             * nothing is ordered against the data. The inode goes down
             * plainly for what it says of it -- the size, the mtime when its
             * second changed -- and is left alone when it says nothing new. */
            self.put_inode(ino, &inode, false)
        } else {
            true
        };
        if !committed {
            klog!(0, "ext2: commit of inode {} failed", ino);
            return false;
        }

        /* A write that failed part way -- the disk full, a block that would
         * not read -- may have allocated blocks past the file's end, which
         * it never got to move, and written past the end into the last
         * block, what the batch held when it stopped short, allocating
         * nothing for it. Both go again, and the file keeps the size it
         * had: nothing is left past it for e2fsck to find, nor for the file
         * to show once it grows over it. */
        if !ok && end > size_of(&before) {
            if !self.truncate_inode(ino, &mut inode, size_of(&before))
                || !self.flush_bitmap() || !self.commit_meta()
            {
                klog!(0, "ext2: the blocks a failed write took past the end of inode {} were not given back", ino);
            }
        }

        self.sized(file, &inode);
        ok
    }

    /// The vnodes of the file `file` is a name of given the size `inode`
    /// says: `file`'s, and -- for a file of more than one name, a hard link
    /// Linux made -- every loaded one of its others, which would go on
    /// showing the size they had.
    fn sized(&mut self, file: NodeId, inode: &Inode) {
        let size = size_of(inode) as usize;
        let Some(ino) = self.tree.get_mut(file).map(|n| {
            n.size = size;
            n.ino
        }) else {
            return;
        };
        if inode.links_count <= 1 {
            return;
        }
        let Some(root) = self.root else { return };
        let mut stack = alloc::vec![root];
        while let Some(at) = stack.pop() {
            let Some(n) = self.tree.get_mut(at) else { continue };
            if n.is_file() && n.ino == ino {
                n.size = size;
            }
            if n.is_dir() {
                stack.extend(self.tree.children(at));
            }
        }
    }

    pub fn truncate(&mut self, file: NodeId, size: usize) -> bool {
        let ino = match self.file_ino(file) {
            Some(ino) => ino,
            None => {
                klog!(0, "ext2: a truncate of something that is not a file");
                return false;
            }
        };
        if self.read_only {
            klog!(0, "ext2: read-only");
            return false;
        }

        let mut inode = match self.read_inode(ino) {
            Some(inode) => inode,
            None => {
                klog!(0, "ext2: read of inode {} failed", ino);
                return false;
            }
        };

        if inode.mode & MODE_TYPE_MASK != MODE_FILE {
            klog!(0, "ext2: inode {} is not a regular file", ino);
            return false;
        }

        /* Refused whole, as a write past the end is, before anything has
         * changed */
        let size = size as u64;
        if size > self.max_size() {
            klog!(0, "ext2: a size of {} is past what a file can be here", size);
            return false;
        }
        if !self.allow_size(size) {
            return false;
        }

        let ok = self.truncate_inode(ino, &mut inode, size);

        if !self.io.flush() || !self.write_inode(ino, &inode) || !self.flush_bitmap()
            || !self.commit_meta()
        {
            klog!(0, "ext2: commit of inode {} failed", ino);
            return false;
        }

        self.sized(file, &inode);
        ok
    }

    /// Give back the data blocks of `count` blocks of `file` from block
    /// `first` -- holes from here on, reading as zeros; the file's size as
    /// it was -- of those inside the file: what a disk's image a guest
    /// discards gives back (`image`). How many were given back, or None.
    pub fn punch(&mut self, file: NodeId, first: u64, count: u64) -> Option<u64> {
        let Some(ino) = self.file_ino(file) else {
            klog!(0, "ext2: a punch of something that is not a file");
            return None;
        };
        if self.read_only {
            klog!(0, "ext2: read-only");
            return None;
        }
        let mut inode = match self.read_inode(ino) {
            Some(inode) => inode,
            None => {
                klog!(0, "ext2: read of inode {} failed", ino);
                return None;
            }
        };
        if inode.mode & MODE_TYPE_MASK != MODE_FILE {
            klog!(0, "ext2: inode {} is not a regular file", ino);
            return None;
        }
        let blocks = size_of(&inode).div_ceil(self.block_size() as u64);
        let to = first.saturating_add(count).min(blocks);
        if first >= to {
            return Some(0);
        }

        inode.modify_time = wall_clock_secs() as u32;
        let freed = self.punch_inode(ino, &mut inode, first, to);

        if !self.io.flush() || !self.write_inode(ino, &inode) || !self.flush_bitmap() || !self.commit_meta() {
            klog!(0, "ext2: commit of inode {} failed", ino);
            return None;
        }
        freed
    }

    /// Ready the filesystem for a regular file of `size` bytes. One of 2 GiB
    /// or more needs large_file, which Linux sets in the superblock when it
    /// makes the first such file, and e2fsck wants of a filesystem that has
    /// one; set here, the superblock is on the medium before this returns,
    /// and so before any inode that needs it. False when it could not be
    /// written: nothing may be made that big then.
    fn allow_size(&mut self, size: u64) -> bool {
        if size < LARGE_FILE_SIZE || self.sb.feature_ro_compat & RO_COMPAT_LARGE_FILE != 0 {
            return true;
        }
        self.sb.feature_ro_compat |= RO_COMPAT_LARGE_FILE;
        if self.write_super(true) {
            klog!(0, "ext2: a file of 2 GiB or more: large_file set");
            return true;
        }
        self.sb.feature_ro_compat &= !RO_COMPAT_LARGE_FILE;
        klog!(0, "ext2: the superblock with large_file set could not be written");
        false
    }

    /// The name a create is given, checked: empty and over-long ones are
    /// refused rather than truncated into a collision.
    fn usable_name(&self, name: &[u8]) -> bool {
        !name.is_empty() && name.len() < NAME_MAX
    }

    /// The checks every create shares. The inode of the directory, or None
    /// when nothing may be made there.
    fn create_into(&mut self, dir: NodeId, name: &[u8]) -> Option<u32> {
        let dir_ino = match self.dir_ino(dir) {
            Some(dir_ino) => dir_ino,
            None => {
                klog!(0, "ext2: something made somewhere that is not a directory");
                return None;
            }
        };
        if self.read_only {
            klog!(0, "ext2: read-only");
            return None;
        }
        if !self.usable_name(name) {
            klog!(0, "ext2: a name of {} bytes cannot be made", name.len());
            return None;
        }
        if self.lookup(dir, name).is_some() {
            klog!(0, "ext2: there is something by that name already");
            return None;
        }
        Some(dir_ino)
    }

    pub fn create_file(&mut self, dir: NodeId, name: &[u8]) -> Option<NodeId> {
        let dir_ino = self.create_into(dir, name)?;
        let mut dir_inode = self.read_inode(dir_ino)?;

        let group = self.inode_group(dir_ino);
        let ino = self.alloc_inode(group, false)?;

        /* Its allocation bit, then the inode, both on disk before anything
         * names it: a crash in between leaves an unreferenced inode for
         * e2fsck, not a name leading nowhere -- nor an inode in use that the
         * bitmap has free, for the next create to take. */
        let inode = Ext2::new_inode(MODE_FILE_DEFAULT);
        if !self.flush_bitmap() || !self.write_inode(ino, &inode) || !self.commit_meta() {
            klog!(0, "ext2: commit of inode {} failed", ino);
            self.give_back(ino, None, false);
            return None;
        }

        if !self.add_dir_entry(dir_ino, &mut dir_inode, ino, name, DIR_TYPE_FILE) {
            klog!(0, "ext2: the directory entry could not be added");
            self.give_back(ino, None, false);
            return None;
        }

        if !self.flush_bitmap() || !self.io.flush()
            || !self.write_inode(dir_ino, &dir_inode) || !self.commit_meta()
        {
            klog!(0, "ext2: commit of directory inode {} failed", dir_ino);
            return None;
        }

        self.new_vnode(Some(dir), name, Kind::File, ino, 0)
    }

    /// Undo an allocation a create could not finish -- the inode, and the
    /// directory's block if it had one -- and put what that changed on
    /// disk. The inode goes down deleted first: it may be on disk in use
    /// already, and freed bits under an inode in use would be handed out
    /// again while it still held them. Should that write fail, the bits stay
    /// taken: a leak for e2fsck, not a block two files come to share.
    fn give_back(&mut self, ino: u32, block: Option<u32>, is_dir: bool) {
        let mut dead: Inode = pod::zeroed();
        dead.delete_time = wall_clock_secs() as u32;
        if !self.write_inode(ino, &dead) {
            klog!(0, "ext2: inode {} could not be undone, and stays taken", ino);
            return;
        }
        if let Some(block) = block {
            self.free_block(block);
        }
        self.free_inode(ino, is_dir);
        self.flush_bitmap();
        self.commit_meta();
    }

    pub fn create_dir(&mut self, dir: NodeId, name: &[u8]) -> Option<NodeId> {
        let dir_ino = self.create_into(dir, name)?;
        let mut dir_inode = self.read_inode(dir_ino)?;

        let group = self.inode_group(dir_ino);
        let ino = self.alloc_inode(group, true)?;

        let goal = self.inode_group(ino);
        let block = match self.alloc_block(goal) {
            Some(block) => block,
            None => {
                self.free_inode(ino, true);
                return None;
            }
        };

        /* "." and "..", the latter spanning the rest of the block */
        let bs = self.block_size();
        let dot_len = dir_entry_size(1);
        {
            let b = self.data.as_mut_slice();
            b[..bs].fill(0);
            de_set_rec_len(b, 0, dot_len);
            de_fill(b, 0, ino, b".", DIR_TYPE_DIR);
            de_set_rec_len(b, dot_len, bs - dot_len);
            de_fill(b, dot_len, dir_ino, b"..", DIR_TYPE_DIR);
        }

        let mut inode = Ext2::new_inode(MODE_DIR_DEFAULT);
        inode.links_count = 2;
        inode.size = bs as u32;
        inode.blocks = self.block_units();
        inode.block[0] = block;

        /* The commit order: the block's content and its allocation bit,
         * then the inode that holds it. The other way round, a crash
         * between leaves a block in use that the bitmap has free. */
        if !self.io.write_block(block, self.data.as_slice(), true)
            || !self.flush_bitmap()
            || !self.write_inode(ino, &inode)
            || !self.commit_meta()
        {
            klog!(0, "ext2: commit of inode {} failed", ino);
            self.give_back(ino, Some(block), true);
            return None;
        }

        if !self.add_dir_entry(dir_ino, &mut dir_inode, ino, name, DIR_TYPE_DIR) {
            klog!(0, "ext2: the directory entry could not be added");
            self.give_back(ino, Some(block), true);
            return None;
        }

        /* The new directory's ".." is a link to the parent */
        dir_inode.links_count = dir_inode.links_count.saturating_add(1);
        if !self.flush_bitmap() || !self.io.flush()
            || !self.write_inode(dir_ino, &dir_inode) || !self.commit_meta()
        {
            klog!(0, "ext2: commit of directory inode {} failed", dir_ino);
            return None;
        }

        let node = self.new_vnode(Some(dir), name, Kind::Dir, ino, 0)?;
        /* Made here, with nothing in it: there is nothing to load */
        self.tree[node].dir_loaded = true;
        Some(node)
    }

    pub fn rename(&mut self, node: NodeId, new_dir: NodeId, new_name: &[u8]) -> bool {
        let (ino, is_dir) = match self.tree.get(node) {
            Some(found) => (found.ino as u32, found.is_dir()),
            None => {
                klog!(0, "ext2: a rename of nothing");
                return false;
            }
        };
        if self.read_only {
            klog!(0, "ext2: read-only");
            return false;
        }
        let old_dir = match self.tree.parent(node) {
            Some(old_dir) => old_dir,
            None => {
                klog!(0, "ext2: the root cannot be renamed");
                return false;
            }
        };
        let new_dir_ino = match self.dir_ino(new_dir) {
            Some(new_dir_ino) => new_dir_ino,
            None => {
                klog!(0, "ext2: the target of a rename is not a directory");
                return false;
            }
        };
        if !self.usable_name(new_name) {
            klog!(0, "ext2: a name of {} bytes cannot be made", new_name.len());
            return false;
        }
        if self.lookup(new_dir, new_name).is_some() {
            klog!(0, "ext2: there is something by that name already");
            return false;
        }

        let moved = old_dir != new_dir;
        let old_dir_ino = self.tree[old_dir].ino as u32;

        let mut old_name = [0u8; NAME_MAX];
        let old_len = {
            let name = self.tree[node].name();
            old_name[..name.len()].copy_from_slice(name);
            name.len()
        };

        let mut new_dir_inode = match self.read_inode(new_dir_ino) {
            Some(inode) => inode,
            None => return false,
        };

        /* The new name first, the old one second: a crash between the two
         * leaves the file reachable under both, which e2fsck reduces to one,
         * rather than under neither */
        let file_type = if is_dir { DIR_TYPE_DIR } else { DIR_TYPE_FILE };
        if !self.add_dir_entry(new_dir_ino, &mut new_dir_inode, ino, new_name, file_type) {
            klog!(0, "ext2: the directory entry could not be added");
            return false;
        }

        if moved {
            if !self.flush_bitmap() || !self.io.flush()
                || !self.write_inode(new_dir_ino, &new_dir_inode)
            {
                return false;
            }

            let mut old_dir_inode = match self.read_inode(old_dir_ino) {
                Some(inode) => inode,
                None => return false,
            };
            if !self.remove_dir_entry(old_dir_ino, &mut old_dir_inode, ino, &old_name[..old_len]) {
                return false;
            }

            if is_dir {
                /* The moved directory's ".." now links the new parent */
                let mut inode = match self.read_inode(ino) {
                    Some(inode) => inode,
                    None => return false,
                };
                if !self.set_dot_dot(&mut inode, new_dir_ino) {
                    return false;
                }
                old_dir_inode.links_count = old_dir_inode.links_count.saturating_sub(1);
                if !self.link_count_adjust(new_dir_ino, 1) {
                    return false;
                }
            }

            if !self.write_inode(old_dir_ino, &old_dir_inode) || !self.commit_meta() {
                return false;
            }
        } else {
            if !self.remove_dir_entry(old_dir_ino, &mut new_dir_inode, ino, &old_name[..old_len]) {
                return false;
            }
            if !self.flush_bitmap() || !self.io.flush()
                || !self.write_inode(new_dir_ino, &new_dir_inode) || !self.commit_meta()
            {
                return false;
            }
        }

        self.tree.rename(node, new_dir, new_name);
        true
    }

    /// Take `top` away with everything under it, deepest first: each time
    /// down to something with nothing under it, and that removed. A walk
    /// and not a recursion, so that a tree as deep as the paths allow --
    /// which is what a directory made here can be -- costs no stack.
    fn remove_tree(&mut self, top: NodeId) -> bool {
        loop {
            let mut at = top;
            loop {
                match self.tree.get(at) {
                    Some(found) if found.is_dir() => {}
                    Some(_) => break,
                    None => return false,
                }
                if !self.load_dir(at) {
                    return false;
                }
                match self.tree.first_child(at) {
                    Some(child) => at = child,
                    None => break,
                }
            }
            if !self.remove_node(at) {
                return false;
            }
            if at == top {
                return true;
            }
        }
    }

    /// Take `node` -- a file, or a directory with nothing left in it --
    /// out of its parent, release its blocks and inode, and free the vnode.
    /// The name goes first, so a crash leaves at worst an orphan for
    /// e2fsck. A file another name has still -- a hard link, which nos
    /// makes none of and Linux does -- loses one link and nothing else: its
    /// blocks and its inode are that other name's.
    fn remove_node(&mut self, node: NodeId) -> bool {
        let (ino, is_dir) = match self.tree.get(node) {
            Some(found) => (found.ino as u32, found.is_dir()),
            None => return false,
        };
        if self.tree.first_child(node).is_some() {
            return false;
        }

        let parent_ino = match self.tree.parent(node) {
            Some(parent) => self.tree[parent].ino as u32,
            None => return false,
        };

        let mut name = [0u8; NAME_MAX];
        let len = {
            let from = self.tree[node].name();
            name[..from.len()].copy_from_slice(from);
            from.len()
        };

        let mut parent_inode = match self.read_inode(parent_ino) {
            Some(inode) => inode,
            None => return false,
        };
        if !self.remove_dir_entry(parent_ino, &mut parent_inode, ino, &name[..len]) {
            return false;
        }
        if is_dir {
            parent_inode.links_count = parent_inode.links_count.saturating_sub(1);
        }
        if !self.write_inode(parent_ino, &parent_inode) {
            return false;
        }

        let mut inode = match self.read_inode(ino) {
            Some(inode) => inode,
            None => return false,
        };
        if !is_dir && inode.links_count > 1 {
            inode.links_count -= 1;
            inode.create_time = wall_clock_secs() as u32;
            if !self.write_inode(ino, &inode) {
                return false;
            }
            self.tree.free_tree(node);
            return true;
        }
        if !self.truncate_inode(ino, &mut inode, 0) {
            return false;
        }
        inode.links_count = 0;
        inode.delete_time = wall_clock_secs() as u32;
        if !self.io.flush() || !self.write_inode(ino, &inode) {
            return false;
        }
        self.free_inode(ino, is_dir);

        /* Nothing is under it any more: this takes the one node away */
        self.tree.free_tree(node);
        true
    }

    pub fn remove(&mut self, node: NodeId) -> bool {
        if self.tree.get(node).is_none() {
            klog!(0, "ext2: a remove of nothing");
            return false;
        }
        if self.read_only {
            klog!(0, "ext2: read-only");
            return false;
        }
        if self.tree.parent(node).is_none() {
            klog!(0, "ext2: the root cannot be removed");
            return false;
        }

        let ok = self.remove_tree(node);
        if !self.flush_bitmap() || !self.commit_meta() {
            return false;
        }
        ok
    }
}

impl FileSystem for Ext2 {
    fn name(&self) -> &'static str {
        "ext2"
    }

    /// The device and the label, for `mounts`.
    fn info(&self, out: &mut dyn core::fmt::Write) {
        let _ = out.write_str(self.io.dev.name());

        let label = &self.sb.volume_name;
        let end = label.iter().position(|b| *b == 0).unwrap_or(label.len());
        if let Ok(label) = core::str::from_utf8(&label[..end]) {
            if !label.is_empty() {
                let _ = write!(out, " label={}", label);
            }
        }
    }

    /// The blocks past the first data block, and those the group
    /// descriptors count free: what is kept in memory as every allocation
    /// and free changes it.
    fn space(&self) -> Option<Space> {
        if !self.mounted {
            return None;
        }
        let block = self.block_size() as u64;
        let data = u64::from(self.io.block_count.saturating_sub(self.io.first_data_block));
        let free: u64 = (0..self.group_count).map(|g| u64::from(self.gd_free_blocks(g))).sum();
        Some(Space { total_bytes: data * block, free_bytes: free.min(data) * block })
    }

    fn device(&self) -> usize {
        self.io.dev.handle()
    }

    /// The image may be one this driver can read but must not write.
    fn mount(&mut self, read_only: bool) -> Option<bool> {
        if Ext2::mount(self, read_only) { Some(self.read_only) } else { None }
    }

    fn unmount(&mut self) {
        Ext2::unmount(self);
    }

    fn tree(&self) -> &Tree {
        &self.tree
    }

    fn tree_mut(&mut self) -> &mut Tree {
        &mut self.tree
    }

    fn root(&self) -> Option<NodeId> {
        self.root
    }

    fn load_dir(&mut self, dir: NodeId) -> bool {
        Ext2::load_dir(self, dir)
    }

    fn lookup(&mut self, dir: NodeId, name: &[u8]) -> Option<NodeId> {
        Ext2::lookup(self, dir, name)
    }

    fn create_file(&mut self, dir: NodeId, name: &[u8]) -> Option<NodeId> {
        Ext2::create_file(self, dir, name)
    }

    fn create_dir(&mut self, dir: NodeId, name: &[u8]) -> Option<NodeId> {
        Ext2::create_dir(self, dir, name)
    }

    fn read(&mut self, file: NodeId, buf: &mut [u8], offset: usize) -> bool {
        Ext2::read(self, file, buf, offset)
    }

    fn write(&mut self, file: NodeId, data: &[u8], offset: usize) -> bool {
        Ext2::write(self, file, data, offset)
    }

    fn truncate(&mut self, file: NodeId, size: usize) -> bool {
        Ext2::truncate(self, file, size)
    }

    fn rename(&mut self, node: NodeId, dir: NodeId, name: &[u8]) -> bool {
        Ext2::rename(self, node, dir, name)
    }

    fn remove(&mut self, node: NodeId) -> bool {
        Ext2::remove(self, node)
    }

    fn sync(&mut self) -> bool {
        Ext2::sync(self)
    }

    /// A hole costs no block: a file is as big as its tree and its i_blocks
    /// let it be.
    fn sparse_max(&self) -> usize {
        if self.mounted { self.max_size() as usize } else { 0 }
    }

    /// A file's data is in blocks of the filesystem's on its device: 1, 2
    /// or 4 KiB (`MAX_LOG_BLOCK_SIZE`), never more than a page.
    fn data_block_size(&self) -> usize {
        if self.mounted { self.block_size() } else { 0 }
    }

    fn map_blocks(&mut self, file: NodeId, first: u64, out: &mut [u64]) -> bool {
        Ext2::map_blocks(self, file, first, out)
    }

    fn punch(&mut self, file: NodeId, first: u64, count: u64) -> Option<u64> {
        Ext2::punch(self, file, first, count)
    }
}

/* ---- what the kernel calls ---- */

/// Mount the device's ext2 at `path`: 0 mounted for writing, 1 read-only --
/// asked for, or all the image allows -- and -1 not mounted.
pub fn mount_at(path: &str, device: usize, read_only: bool) -> i32 {
    mount_bytes(path.as_bytes(), device, read_only)
}

fn mount_bytes(at: &[u8], device: usize, read_only: bool) -> i32 {
    let dev = match Disk::from_handle(device) {
        Some(dev) => dev,
        None => return -1,
    };
    let vfs = match crate::vfs_instance() {
        Some(vfs) => vfs,
        None => return -1,
    };

    let fs = match Ext2::new(dev) {
        Some(fs) => fs,
        None => {
            klog!(0, "ext2: no memory for the filesystem");
            return -1;
        }
    };

    /* Not mounted, it is released by whoever refused it */
    match vfs.mount(at, Box::new(fs), read_only) {
        Some(true) => 1,
        Some(false) => 0,
        None => -1,
    }
}
