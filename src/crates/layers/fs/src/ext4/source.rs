//! Where the walks read metadata from: the filesystem as it stands
//! (`Reader` -- a journal's newer copies a read-only mount reads through,
//! the blocks committed and not yet home, the clean ones, the device), or
//! as a transaction has it so far (`Txn`). The same walks over either, so
//! that what a call changes is read back the way any read reads it: every
//! inode and every extent node held to its checksum on the way.

use alloc::vec;
use alloc::vec::Vec;

use extfmt::group::{Desc, INODE_UNINIT};
use extfmt::inode::{self as xinode, Inode, EXTENTS_FL};
use extfmt::{blockmap, extent, Map};
use kcore::klog;

use super::cache::Cache;
use super::io::Io;
use super::journal::Overlay;
use super::meta::Meta;

pub(super) trait Source {
    fn meta(&self) -> &Meta;
    /// Group `g`'s descriptor as this source has it.
    fn group(&self, g: u64) -> Option<Desc<'_>>;
    /// Metadata block `b` into `out`, a block long.
    fn block(&mut self, b: u64, out: &mut [u8]) -> bool;
}

pub(super) struct Reader<'a> {
    pub io: &'a mut Io,
    pub cache: &'a mut Cache,
    pub overlay: &'a Overlay,
    pub m: &'a Meta,
}

/// Block `b` as a read sees it: a journal's newer copy where a read-only
/// mount has one, else the newest held, else its home -- kept clean when
/// `keep`.
pub(super) fn read_block(io: &mut Io, cache: &mut Cache, overlay: &Overlay, b: u64, out: &mut [u8], keep: bool)
    -> bool {
    if let Some(&(copy, escaped)) = overlay.get(&b) {
        if !io.read(copy, out) {
            return false;
        }
        if escaped {
            out[..4].copy_from_slice(&extfmt::jbd2::MAGIC.to_be_bytes());
        }
        return true;
    }
    if let Some(held) = cache.get(b) {
        out[..held.len()].copy_from_slice(held);
        return true;
    }
    if !io.read(b, out) {
        return false;
    }
    if keep {
        cache.insert_clean(b, &out[..io.bs]);
    }
    true
}

impl Source for Reader<'_> {
    fn meta(&self) -> &Meta {
        self.m
    }

    fn group(&self, g: u64) -> Option<Desc<'_>> {
        self.m.desc(g)
    }

    fn block(&mut self, b: u64, out: &mut [u8]) -> bool {
        read_block(self.io, self.cache, self.overlay, b, out, true)
    }
}

/// A directory can skip an invalid inode. An I/O failure leaves the
/// directory incomplete and the next lookup must retry the read.
pub(super) enum InodeError {
    Invalid,
    Read,
}

/// Inode `ino`'s bytes, checked against the table bounds and checksum.
pub(super) fn inode(src: &mut dyn Source, ino: u32) -> Result<Vec<u8>, InodeError> {
    let (count, ipg, isz, bs, uninit, csum, seed) = {
        let m = src.meta();
        (m.sb.inodes_count(), m.ipg, m.inode_size, m.bs, m.uninit, m.csum, m.seed)
    };
    if ino == 0 || ino > count {
        klog!(0, "ext4: inode {} of {}", ino, count);
        return Err(InodeError::Invalid);
    }
    let (group, index) = (u64::from((ino - 1) / ipg), (ino - 1) % ipg);
    let (flags, unused, table) = src.group(group)
        .map(|d| (d.flags(), d.itable_unused(), d.inode_table())).ok_or(InodeError::Invalid)?;
    if uninit && (flags & INODE_UNINIT != 0 || index >= ipg.saturating_sub(unused)) {
        klog!(0, "ext4: inode {} is in a part of its group's table never written", ino);
        return Err(InodeError::Invalid);
    }
    let at = u64::from(index) * isz as u64;
    let block = table + at / bs as u64;
    let within = (at % bs as u64) as usize;
    let mut blk = vec![0u8; bs];
    if !src.block(block, &mut blk) {
        return Err(InodeError::Read);
    }
    let raw = blk.get(within..within + isz).ok_or(InodeError::Invalid)?.to_vec();
    let zero = raw[..xinode::GOOD_OLD_SIZE].iter().all(|&b| b == 0);
    if csum && !zero && !xinode::csum_matches(seed, ino, &raw) {
        klog!(0, "ext4: inode {} fails its checksum", ino);
        return Err(InodeError::Invalid);
    }
    Ok(raw)
}

/// Where block `lblock` of the file inode `ino` (`raw`) is: through its
/// extent tree, every node of it held to its checksum, or its block map.
/// An unwritten run is a hole: it reads as zeros. A run on blocks no file
/// may own (`Meta::file_may_own`) is refused, said: what is read there, or
/// written in place -- a guest's disk off the VFS's lock -- would be the
/// filesystem's own metadata.
pub(super) fn map(src: &mut dyn Source, ino: u32, raw: &[u8], lblock: u64) -> Option<Map> {
    match map_any(src, ino, raw, lblock)? {
        Map::Blocks { block, run } if !src.meta().file_may_own(block, run) => {
            klog!(0, "ext4: inode {}: blocks {}..+{} are the filesystem's own, which no file may hold", ino, block,
                   run);
            None
        }
        m => Some(m),
    }
}

/// `map`, but an unwritten run named as the blocks it has, and as
/// unwritten (true): what a disk's image writes into, its file given them
/// ahead of its writes -- held, as a written run is, to the blocks a file
/// may own. A file mapped by blocks has none.
pub(super) fn map_extent(src: &mut dyn Source, ino: u32, raw: &[u8], lblock: u64) -> Option<(Map, bool)> {
    match walk(src, ino, raw, lblock, true)? {
        (Map::Blocks { block, run }, _) if !src.meta().file_may_own(block, run) => {
            klog!(0, "ext4: inode {}: blocks {}..+{} are the filesystem's own, which no file may hold", ino, block,
                   run);
            None
        }
        m => Some(m),
    }
}

/// `map_extent` of every run from `lblock` up to `end` that one leaf of
/// the file's tree maps, onto `out` in order, each held to the blocks a
/// file may own as `map_extent` holds its one: a walk down the tree for a
/// leaf's runs, where `map_extent` reads -- and holds to its checksum --
/// every node on the way again for each. Where the runs end, from which a
/// call goes on; a file mapped by blocks a run at a time.
pub(super) fn leaf_runs(src: &mut dyn Source, ino: u32, raw: &[u8], lblock: u64, end: u64,
                        out: &mut Vec<(Map, bool)>) -> Option<u64> {
    let node = Inode::new(raw)?;
    if node.flags() & EXTENTS_FL == 0 {
        let (m, unwritten) = map_extent(src, ino, raw, lblock)?;
        let run = match m {
            Map::Blocks { run, .. } | Map::Hole { run } => run.max(1).min(end.saturating_sub(lblock)),
        };
        out.push((m, unwritten));
        return Some(lblock + run);
    }
    let (fs_blocks, bs, csum, seed) = {
        let m = src.meta();
        (m.blocks, m.bs, m.csum, m.seed)
    };
    let iseed = xinode::seed(seed, ino, node.generation());
    let mut read = |b: u64, buf: &mut [u8]| {
        if !src.block(b, buf) {
            return Err(alloc::format!("block {} does not read", b));
        }
        if csum && extent::stored_csum(buf).zip(extent::node_csum(iseed, buf)).is_none_or(|(s, c)| s != c) {
            return Err(alloc::format!("inode {}'s extent block {} fails its checksum", ino, b));
        }
        Ok(())
    };
    let from = out.len();
    let reached = match extent::leaf_runs(node.i_block(), lblock, end, fs_blocks, bs, ino, &mut read, out) {
        Ok(reached) => reached,
        Err(e) => {
            klog!(0, "ext4: {}", e);
            return None;
        }
    };
    for (m, _) in &out[from..] {
        if let Map::Blocks { block, run } = *m {
            if !src.meta().file_may_own(block, run) {
                klog!(0, "ext4: inode {}: blocks {}..+{} are the filesystem's own, which no file may hold", ino,
                      block, run);
                return None;
            }
        }
    }
    Some(reached)
}

/// `map`, but for the journal's inode, whose blocks are the system zone's
/// by what they are: held only to the filesystem's bounds.
pub(super) fn map_any(src: &mut dyn Source, ino: u32, raw: &[u8], lblock: u64) -> Option<Map> {
    walk(src, ino, raw, lblock, false).map(|(m, _)| m)
}

/// The walk the maps share: an unwritten run a hole unless `unwritten`
/// asks for it as its blocks.
fn walk(src: &mut dyn Source, ino: u32, raw: &[u8], lblock: u64, unwritten: bool) -> Option<(Map, bool)> {
    let node = Inode::new(raw)?;
    let (fs_blocks, bs, csum, seed) = {
        let m = src.meta();
        (m.blocks, m.bs, m.csum, m.seed)
    };
    let iseed = xinode::seed(seed, ino, node.generation());
    let extents = node.flags() & EXTENTS_FL != 0;
    let mut read = |b: u64, buf: &mut [u8]| {
        if !src.block(b, buf) {
            return Err(alloc::format!("block {} does not read", b));
        }
        if csum && extents && extent::stored_csum(buf).zip(extent::node_csum(iseed, buf)).is_none_or(|(s, c)| s != c) {
            return Err(alloc::format!("inode {}'s extent block {} fails its checksum", ino, b));
        }
        Ok(())
    };
    let mapped = if extents && unwritten {
        extent::map_extent(node.i_block(), lblock, fs_blocks, bs, ino, &mut read)
    } else if extents {
        extent::map(node.i_block(), lblock, fs_blocks, bs, ino, &mut read).map(|m| (m, false))
    } else {
        blockmap::map(node.i_block(), lblock, bs, ino, &mut read).map(|m| (m, false))
    };
    match mapped {
        Ok((Map::Blocks { block, run }, _)) if block.checked_add(run).is_none_or(|e| e > fs_blocks) => {
            klog!(0, "ext4: inode {}: blocks {}..+{} past the filesystem", ino, block, run);
            None
        }
        Ok(m) => Some(m),
        Err(e) => {
            klog!(0, "ext4: {}", e);
            None
        }
    }
}
