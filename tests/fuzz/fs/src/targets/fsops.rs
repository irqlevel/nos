//! A filesystem mounted at "/", worked through the VFS as the kernel's
//! callers work it -- the shell, a module's file ABI -- and the model of
//! what each call should do: the tree, the files open on it, and the rules
//! the VFS and the filesystem under it document. Every call's answer is
//! held to the model's, and so is the whole tree, read back through the
//! VFS, whenever a target asks.
//!
//! Among the files open, disks' images (`fs::image`): a file held, read and
//! written off the VFS's lock where its filesystem keeps blocks on a device
//! -- and while it is held, everything else that would write it refused.
//! An image's queue may be made on an event, as a task that waits for more
//! than its disk has it (plans/ipc.md I2): its disk's completions, made in
//! the disk's interrupt, signal the event, which the queue holds until it
//! goes, whoever let go of it first.

use std::sync::{Arc, Weak};

use events::SharedEvent;
use fs::image::{Image, Started};
use fs::vfs::{FileStat, Handle, Vfs, OPEN_APPEND, OPEN_CREATE, OPEN_EXCLUSIVE, OPEN_READ, OPEN_TRUNCATE, OPEN_WRITE};
use fs::vnode::Kind;

use crate::model::{join, show, Data, Node};
use crate::{reached, Input};

/// A name is shorter than this, in the VFS and every filesystem under it.
pub const NAME_MAX: usize = 64;

/// A path, a component at a time.
pub type Path = Vec<Vec<u8>>;

/// Second names for some of the files of `tree`, each beside what it names:
/// the tree given them, and the pairs (the link, what it names) for a mkfs.
pub fn add_links(r: &mut Input, tree: &mut Node) -> Vec<(Path, Path)> {
    fn walk(r: &mut Input, n: &mut Node, at: &mut Path, out: &mut Vec<(Path, Path)>) {
        let Some(children) = n.children_mut() else { return };
        let files: Vec<Vec<u8>> = children.iter().filter(|(_, c)| !c.is_dir()).map(|(k, _)| k.clone()).collect();
        for name in files {
            if r.u8() % 4 != 1 {
                continue;
            }
            let mut link = name.clone();
            link.extend_from_slice(b"-ln");
            if link.len() >= NAME_MAX || children.contains_key(&link) {
                continue;
            }
            let Some(content) = children.get(&name).cloned() else { continue };
            children.insert(link.clone(), content);
            let mut l = at.clone();
            l.push(link);
            let mut t = at.clone();
            t.push(name);
            out.push((l, t));
        }
        let dirs: Vec<Vec<u8>> = children.iter().filter(|(_, c)| c.is_dir()).map(|(k, _)| k.clone()).collect();
        for d in dirs {
            at.push(d.clone());
            if let Some(c) = children.get_mut(&d) {
                walk(r, c, at, out);
            }
            at.pop();
        }
    }
    let mut out = Vec::new();
    walk(r, tree, &mut Vec::new(), &mut out);
    out
}

/// The names of one file each, as `Model::links` keeps them, from mkfs's
/// pairs.
pub fn link_groups(links: &[(Path, Path)]) -> Vec<Vec<Path>> {
    let mut groups: std::collections::BTreeMap<Path, Vec<Path>> = std::collections::BTreeMap::new();
    for (link, target) in links {
        groups.entry(target.clone()).or_insert_with(|| vec![target.clone()]).push(link.clone());
    }
    groups.into_values().collect()
}

/// Power cuts set going into a discard, a request apart: more than a punch
/// of a few batches takes.
const PUNCH_CUTS: u64 = 48;
/// The most calls an extent walk makes: a few windows of the image's.
const EXTENT_CALLS: usize = 64;

/// What the filesystem under the VFS holds at most.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// A file's size: a write or a truncate past it is refused whole.
    pub max_file: u64,
    /// A directory's entries.
    pub max_entries: usize,
    /// How far into a file the input's offsets go: the limit, where there
    /// is one, and what memory is sure to hold where there is none.
    pub span: u64,
}

impl Limits {
    /// A filesystem's limits where it has them.
    pub fn fixed(max_file: u64, max_entries: usize) -> Limits {
        Limits { max_file, max_entries, span: max_file }
    }

    /// A filesystem in memory: none but memory's.
    pub fn memory() -> Limits {
        Limits { max_file: u64::MAX, max_entries: usize::MAX, span: 16 << 20 }
    }
}

/// A file open, as the model has it.
#[derive(Clone, Debug)]
pub struct Opened {
    pub path: Vec<Vec<u8>>,
    pub pos: u64,
    pub flags: usize,
}

/// What a path comes to, as the VFS resolves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Res {
    /// Nothing: no mount holds it, a name too long, a component missing or
    /// not a directory.
    Invalid,
    /// A node, by its path from the root.
    Node(Vec<Vec<u8>>),
    /// Nothing yet, where something could be made: the directory, and the
    /// name.
    Absent(Vec<Vec<u8>>, Vec<u8>),
}

pub struct Model {
    pub tree: Node,
    pub read_only: bool,
    pub limits: Limits,
    /// The kernel's handles, and the model's view of each.
    pub open: Vec<(Handle, Opened)>,
    /// The files held as images -- `Fs::images`, one for one -- and whether
    /// each is held for writing.
    pub holds: Vec<(Vec<Vec<u8>>, bool)>,
    /// The blocks a discard of an image gives back whole -- holes, reading
    /// as zeros -- or 0 where the filesystem gives nothing back and a
    /// discard changes nothing.
    pub punch_block: u64,
    /// Paths that are one file, a group each: the names of an inode with
    /// more than one -- what holds and writers are counted by, and what
    /// writing one of them writes.
    pub links: Vec<Vec<Vec<Vec<u8>>>>,
}

impl Model {
    pub fn new(tree: Node, read_only: bool, limits: Limits) -> Model {
        Model { tree, read_only, limits, open: Vec::new(), holds: Vec::new(), punch_block: 0, links: Vec::new() }
    }

    /// The names of the file at `p`: its other ones, and itself.
    pub fn names_of(&self, p: &[Vec<u8>]) -> Vec<Vec<Vec<u8>>> {
        match self.links.iter().find(|g| g.iter().any(|q| q == p)) {
            Some(g) => g.clone(),
            None => vec![p.to_vec()],
        }
    }

    /// The content of the file at `p` given to its other names, as the
    /// inode they share has it.
    pub fn propagate(&mut self, p: &[Vec<u8>]) {
        let Some(Node::File(d)) = self.node(p).cloned() else { return };
        for q in self.names_of(p) {
            if q != p {
                if let Some(t) = self.file_mut(&q) {
                    *t = d.clone();
                }
            }
        }
    }

    /// What every name of a file of several holds, by its path: what
    /// `propagate_changed` holds them to after a call.
    pub fn linked_contents(&self) -> std::collections::BTreeMap<Path, Data> {
        let mut out = std::collections::BTreeMap::new();
        for g in self.links.iter().filter(|g| g.len() > 1) {
            for p in g {
                if let Some(Node::File(d)) = self.node(p) {
                    out.insert(p.clone(), d.clone());
                }
            }
        }
        out
    }

    /// After a call: the content of whichever name of a file it changed --
    /// held to what it held before (`linked_contents`) -- given to the
    /// file's other names, as the inode they share has it.
    pub fn propagate_changed(&mut self, before: &std::collections::BTreeMap<Path, Data>) {
        let groups = self.links.clone();
        for g in groups {
            let changed = g.iter().find(|p| match (before.get(*p), self.node(p)) {
                (Some(b), Some(Node::File(d))) => b != d,
                _ => false,
            });
            if let Some(p) = changed.cloned() {
                self.propagate(&p);
            }
        }
    }

    /// The groups after a rename of `from` to `to`, or -- `to` None -- a
    /// remove of `from`: every name at or under it moved, or gone.
    fn relink(&mut self, from: &[Vec<u8>], to: Option<&[Vec<u8>]>) {
        for g in self.links.iter_mut() {
            g.retain_mut(|q| {
                if !q.starts_with(from) {
                    return true;
                }
                match to {
                    Some(to) => {
                        let mut n = to.to_vec();
                        n.extend_from_slice(&q[from.len()..]);
                        *q = n;
                        true
                    }
                    None => false,
                }
            });
        }
        self.links.retain(|g| g.len() > 1);
    }

    pub fn resolve(&self, path: &[u8]) -> Res {
        let Some(rest) = path.strip_prefix(b"/") else { return Res::Invalid };
        let rest = rest.strip_prefix(b"/").unwrap_or(rest);
        let comps: Vec<&[u8]> = rest.split(|b| *b == b'/').filter(|c| !c.is_empty()).collect();
        let mut at: Vec<Vec<u8>> = Vec::new();
        for (k, c) in comps.iter().enumerate() {
            if c.len() >= NAME_MAX || c.contains(&0) {
                return Res::Invalid;
            }
            let last = k + 1 == comps.len();
            if *c == b"." || *c == b".." {
                if *c == b".." {
                    at.pop();
                }
                if last {
                    return Res::Node(at);
                }
                continue;
            }
            let mut child = at.clone();
            child.push(c.to_vec());
            match self.tree.get(&child) {
                Some(_) if last => return Res::Node(child),
                None if last => return Res::Absent(at, c.to_vec()),
                Some(n) if n.is_dir() => at = child,
                _ => return Res::Invalid,
            }
        }
        Res::Node(at)
    }

    pub fn node(&self, p: &[Vec<u8>]) -> Option<&Node> {
        self.tree.get(p)
    }

    pub fn size(&self, p: &[Vec<u8>]) -> u64 {
        match self.node(p) {
            Some(Node::File(d)) => d.len(),
            _ => 0,
        }
    }

    /// Whether anything at or under `p` is open -- an image among them.
    pub fn busy(&self, p: &[Vec<u8>]) -> bool {
        self.open.iter().any(|(_, o)| o.path.starts_with(p)) || self.holds.iter().any(|(h, _)| h.starts_with(p))
    }

    /// Whether the file at `p` -- by any of its names -- is held as an
    /// image: nothing but the image may write it.
    pub fn held(&self, p: &[Vec<u8>]) -> bool {
        let names = self.names_of(p);
        self.holds.iter().any(|(h, _)| names.contains(h))
    }

    /// What `Image::open` should do, done to the model: the file it holds.
    /// Only a file nobody else writes is held -- for writing, by nobody else
    /// at all -- and never on a read-only mount for writing.
    pub fn hold(&self, p: &[u8], write: bool) -> Option<Vec<Vec<u8>>> {
        let Res::Node(path) = self.resolve(p) else { return None };
        if !matches!(self.node(&path), Some(Node::File(_))) || (write && self.read_only) {
            return None;
        }
        let names = self.names_of(&path);
        let written = self.open.iter().any(|(_, o)| names.contains(&o.path) && o.flags & OPEN_WRITE != 0)
            || self.holds.iter().any(|(h, w)| names.contains(h) && *w);
        if written || (write && self.held(&path)) {
            return None;
        }
        Some(path)
    }

    /// A node made in directory `dir`: whether the filesystem has room for
    /// the entry.
    pub fn make(&mut self, dir: &[Vec<u8>], name: &[u8], node: Node) -> bool {
        let limit = self.limits.max_entries;
        let Some(children) = self.tree.get_mut(dir).and_then(Node::children_mut) else { return false };
        if children.len() >= limit {
            return false;
        }
        children.insert(name.to_vec(), node);
        true
    }

    /// What `Vfs::open` should do, done to the model: the file open.
    pub fn open(&mut self, p: &[u8], flags: usize) -> Option<Opened> {
        let m = self;
        let mut flags = flags;
        if flags & OPEN_APPEND != 0 {
            flags |= OPEN_WRITE;
        }
        if flags & OPEN_EXCLUSIVE != 0 {
            flags |= OPEN_CREATE;
        }
        if flags & (OPEN_READ | OPEN_WRITE) == 0 {
            return None;
        }
        let writes = flags & (OPEN_WRITE | OPEN_CREATE | OPEN_TRUNCATE) != 0;
        let res = m.resolve(p);
        if res == Res::Invalid || (writes && m.read_only) {
            return None;
        }
        let path = match res {
            /* Something there already, which an exclusive open did not make */
            Res::Node(_) if flags & OPEN_EXCLUSIVE != 0 => return None,
            Res::Node(n) => n,
            Res::Absent(dir, name) => {
                if flags & OPEN_CREATE == 0 || !m.make(&dir, &name, Node::File(Data::new())) {
                    return None;
                }
                let mut n = dir;
                n.push(name);
                n
            }
            Res::Invalid => return None,
        };
        let size = match m.node(&path) {
            Some(Node::File(d)) => d.len(),
            _ => return None,
        };
        /* A disk's image is its holder's alone to write -- by whatever name. */
        if writes && m.held(&path) {
            if !m.holds.iter().any(|(h, _)| *h == path) {
                reached("a write refused, its file held as an image by another name");
            }
            return None;
        }
        if flags & OPEN_TRUNCATE != 0 && size != 0 {
            m.file_mut(&path).expect("a file").truncate(0);
        }
        let pos = if flags & OPEN_APPEND != 0 { m.size(&path) } else { 0 };
        Some(Opened { path, pos, flags })
    }

    /// What `Vfs::rename` should do, done to the model: whether it is.
    pub fn rename(&mut self, from: &[u8], to: &[u8]) -> bool {
        let m = self;
        if !from.starts_with(b"/") || !to.starts_with(b"/") {
            return false;
        }
        let Res::Node(src) = m.resolve(from) else { return false };
        if m.read_only || src.is_empty() || m.busy(&src) {
            return false;
        }
        let Res::Absent(dir, name) = m.resolve(to) else { return false };
        if dir.starts_with(&src) {
            return false;
        }
        let (sname, sdir) = src.split_last().expect("not the root");
        let full = m.tree.get(&dir).and_then(Node::children).is_some_and(|c| c.len() >= m.limits.max_entries)
            && sdir != dir.as_slice();
        if full {
            return false;
        }
        let node = m.tree.get_mut(sdir).and_then(Node::children_mut).and_then(|c| c.remove(sname));
        let Some(node) = node else { return false };
        let mut moved = dir.clone();
        moved.push(name.clone());
        m.tree.get_mut(&dir).and_then(Node::children_mut).expect("resolved").insert(name, node);
        m.relink(&src, Some(&moved));
        true
    }

    /// What `Vfs::write_file` should do, done to the model.
    pub fn write_file(&mut self, p: &[u8], data: &[u8]) -> bool {
        let m = self;
        let res = m.resolve(p);
        if res == Res::Invalid || m.read_only {
            return false;
        }
        if let Res::Node(n) = &res {
            if m.held(n) {
                return false;
            }
        }
        let path = match res {
            Res::Node(n) => n,
            Res::Absent(dir, name) => {
                if !m.make(&dir, &name, Node::File(Data::new())) {
                    return false;
                }
                let mut n = dir;
                n.push(name);
                n
            }
            Res::Invalid => return false,
        };
        let limit = m.limits.max_file;
        let Some(d) = m.file_mut(&path) else { return false };
        d.truncate(0);
        if data.len() as u64 > limit {
            return false;
        }
        d.write(0, data);
        true
    }


    /// What `Vfs::create` should do, done to the model.
    pub fn create(&mut self, p: &[u8], dir: bool) -> bool {
        match self.resolve(p) {
            Res::Absent(d, name) if !self.read_only => {
                self.make(&d, &name, if dir { Node::dir() } else { Node::File(Data::new()) })
            }
            _ => false,
        }
    }

    /// What `Vfs::remove` should do, done to the model.
    pub fn remove(&mut self, p: &[u8]) -> bool {
        match self.resolve(p) {
            Res::Node(n) if !n.is_empty() && !self.read_only && !self.busy(&n) => {
                let (name, dir) = n.split_last().expect("not the root");
                let gone = self.tree.get_mut(dir).and_then(Node::children_mut).is_some_and(|c| c.remove(name).is_some());
                if gone {
                    self.relink(&n, None);
                }
                gone
            }
            _ => false,
        }
    }

    /// What `Vfs::remove_one` should do, done to the model: the file -- or,
    /// with `dir`, the empty directory -- at `p` removed, and nothing else.
    pub fn remove_one(&mut self, p: &[u8], dir: bool) -> bool {
        let Res::Node(n) = self.resolve(p) else { return false };
        match self.node(&n) {
            Some(Node::File(_)) if !dir => self.remove(p),
            Some(Node::Dir(c)) if dir && c.is_empty() => self.remove(p),
            _ => false,
        }
    }

    /// What `Vfs::stat` should answer: a directory or not, and the size.
    pub fn stat(&self, p: &[u8]) -> Option<(bool, u64)> {
        match self.resolve(p) {
            Res::Node(n) => self.node(&n).map(|x| (x.is_dir(), self.size(&n))),
            _ => None,
        }
    }

    /// A file's content, if `p` is one.
    pub fn content(&self, p: &[u8]) -> Option<Data> {
        match self.resolve(p) {
            Res::Node(n) => match self.node(&n) {
                Some(Node::File(d)) => Some(d.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn file_mut(&mut self, p: &[Vec<u8>]) -> Option<&mut Data> {
        match self.tree.get_mut(p) {
            Some(Node::File(d)) => Some(d),
            _ => None,
        }
    }
}

/// The filesystem as a target drives it: the VFS, the model, and whether
/// the model is to be held to (a filesystem whose image is damaged has
/// none).
pub struct Fs {
    pub vfs: &'static Vfs,
    pub model: Model,
    /// Every answer held to the model's.
    pub strict: bool,
    /// The images held: `model.holds`, one for one.
    pub images: Vec<Image>,
    /// The event each image's queue was made on: `images`, one for one.
    pub queue_events: Vec<QueueEvent>,
    /// Whether an image's discard may be refused for want of a block: the
    /// filesystem had fewer free when it was mounted than it keeps for a
    /// punch's split, a disk another system filled.
    pub punch_room: bool,
    /// Whether the filesystem gives an image blocks ahead of its writes, a
    /// chunk at a time (`FileSystem::allocates`): ext4's, whose refusal of a
    /// chunk for no reason is a finding (`chunks_held`).
    pub allocates: bool,
}

impl Fs {
    pub fn new(vfs: &'static Vfs, model: Model, strict: bool) -> Fs {
        Fs { vfs, model, strict, images: Vec::new(), queue_events: Vec::new(), punch_room: false, allocates: false }
    }
}

/// The event an image's queue was made on, if it was: the fuzzer's own hold
/// of it -- let go of now and then while the queue is open, which holds it
/// still -- and what says whether it is still there.
#[derive(Default)]
pub struct QueueEvent {
    held: Option<Arc<SharedEvent>>,
    weak: Option<Weak<SharedEvent>>,
}

impl QueueEvent {
    /// Its image let go of, and with it the queue's hold of the event: the
    /// fuzzer's let go of too, the event is gone -- not a moment longer.
    fn gone_with_its_image(self) {
        let QueueEvent { held, weak } = self;
        drop(held);
        if let Some(weak) = weak {
            invariant!(weak.upgrade().is_none(), "the event an image's queue was made on outlived the image");
            reached("the event an image's queue was made on gone with it");
        }
    }
}

/// What a chunk refused around an image's write may have had for a reason:
/// requests failed and allocations the kernel heap's ceiling refused so far
/// (`chunks_held`).
fn reasons_so_far() -> (u64, u64) {
    (crate::machine::disk::failures(), crate::machine::heap::refusals())
}

/* ---- what the input chooses ---- */

const NAMES: &[&[u8]] = &[b"a", b"b", b"c", b"dir", b"file", b"x.txt", b"lost+found", b"sub", b"\xff\xfe", b"a b"];

pub fn name(r: &mut Input) -> Vec<u8> {
    match r.u8() % 16 {
        0 => vec![b'n'; 63],
        1 => vec![b'n'; 64],
        2 => r.pick(&[&b"."[..], b"..", b"a\0b", b"\0"]).to_vec(),
        3 => (0..r.range(1, 12)).map(|_| b'a' + (r.u8() % 26)).collect(),
        _ => r.pick(NAMES).to_vec(),
    }
}

/// A path: most often one the tree has, or one beside it; now and then one
/// with dots in it, or doubled slashes, or none at the start.
pub fn path(r: &mut Input, m: &Model) -> Vec<u8> {
    /* A node of the tree's: down from the root, a child at a time, as
     * far as the input says. */
    let mut comps: Vec<Vec<u8>> = Vec::new();
    let mut at = &m.tree;
    while let Some(children) = at.children() {
        if children.is_empty() || r.u8() % 4 == 3 {
            break;
        }
        let k = r.below(children.len() as u64) as usize;
        let (name, child) = children.iter().nth(k).expect("in range");
        comps.push(name.clone());
        at = child;
    }
    match r.u8() % 8 {
        0 | 1 => comps.push(name(r)),
        2 => {
            if !comps.is_empty() {
                comps.pop();
            }
        }
        _ => {}
    }
    let mut p = join(&comps);
    match r.u8() % 16 {
        0 => p.extend_from_slice(b"/"),
        1 => p.extend_from_slice(b"/."),
        2 => p.extend_from_slice(b"/.."),
        3 => p.insert(0, b'/'),
        4 => {
            p.remove(0);
        }
        5 => {
            let mut q = b"/./".to_vec();
            q.extend_from_slice(&p);
            p = q;
        }
        6 => p = r.pick(&[&b""[..], b"/", b"//", b"/..", b"/../..", b"x"]).to_vec(),
        _ => {}
    }
    p
}

/// One request of a batch through an image's queue (`Fs::image_queue_batch`).
#[derive(Clone)]
pub enum QueueReq {
    Read(u64, usize),
    Write(u64, Vec<u8>),
    /// A flush among them.
    Sync,
}

/// What an image's queue has here: a few buffers of a few pages -- fewer
/// than a batch's requests, so that a batch waits for some.
pub const QUEUE_BUFFERS: usize = 6;
pub const QUEUE_PAGES: usize = 16;
pub const QUEUE_BYTES: usize = QUEUE_PAGES * 4096;

/// A batch's requests in flight: the buffers free, which request each of
/// the others is, and how each request went.
struct Batch {
    free: Vec<usize>,
    flying: Vec<Option<usize>>,
    got: Vec<Option<bool>>,
}

/// A batch of a guest's disk's requests at `size` bytes into a file: whole
/// blocks mostly -- the queue's asynchronous path -- now and then a part of
/// one, a run longer than a buffer, one past the end, and a flush; no two
/// reaching the same block.
pub fn queue_batch(r: &mut Input, size: u64, block: u64, span: u64, focus: Option<(u64, u64)>) -> Vec<QueueReq> {
    let mut reqs = Vec::new();
    let mut taken: Vec<(u64, u64)> = Vec::new();
    /* The blocks most requests fall in: `focus`'s -- blocks the file has,
     * written just before -- or the whole file's. */
    let (lo, hi) = focus.map_or((0, size / 4096), |(from, to)| (from / 4096, to.min(size) / 4096));
    for _ in 0..r.range(1, 24) {
        if r.chance(16) {
            reqs.push(QueueReq::Sync);
            continue;
        }
        let (at, len) = if hi > lo && r.chance(192) {
            /* Whole blocks inside the file: the asynchronous path's. */
            let b = lo + r.below(hi - lo);
            (b * 4096, 4096 * r.range(1, (hi - b).min(QUEUE_PAGES as u64)) as usize)
        } else if r.chance(160) {
            let at = offset(r, size, block, span) / 4096 * 4096;
            /* Now and then a page longer than a buffer: refused. */
            let most = QUEUE_PAGES as u64 + u64::from(r.chance(16));
            (at, 4096 * r.range(1, most) as usize)
        } else {
            (offset(r, size, block, span), length(r).max(1))
        };
        let (b0, b1) = (at / 4096, at.saturating_add(len as u64).div_ceil(4096));
        if taken.iter().any(|&(x0, x1)| b0 < x1 && x0 < b1) {
            continue;
        }
        taken.push((b0, b1));
        reqs.push(if r.bool() { QueueReq::Write(at, crate::input::noise(r.u32(), len)) } else { QueueReq::Read(at, len) });
    }
    reqs
}

/// How much a write writes.
pub fn length(r: &mut Input) -> usize {
    match r.u8() % 8 {
        0 => 0,
        1 => 1,
        2 => r.pick(&[511, 512, 513, 1023, 1024, 1025, 4095, 4096, 4097]),
        3 => r.below(65536) as usize,
        _ => r.below(3000) as usize,
    }
}

/// Where in a file something happens: its start, its end, a block's edge
/// near either, an edge of ext2's tree -- where the indirect, the double
/// and the triple indirect blocks start -- or of a size's words, at 2 and
/// 4 GiB, or somewhere far past it.
pub fn offset(r: &mut Input, size: u64, block: u64, max: u64) -> u64 {
    let edge = |r: &mut Input, at: u64| (at + r.below(3)).saturating_sub(1);
    let ppb = block / 4;
    let at = match r.u8() % 12 {
        0 => 0,
        1 => size,
        2 => size.saturating_sub(r.below(3)),
        3 => {
            let k = size / block + r.below(3);
            edge(r, k * block)
        }
        4 => edge(r, 12 * block),
        5 => edge(r, (12 + ppb) * block),
        6 => edge(r, (12 + ppb + ppb * ppb) * block),
        7 => {
            let at = r.pick(&[1u64 << 31, 1 << 32]);
            edge(r, at)
        }
        8 => max.saturating_sub(r.below(8192)),
        9 => r.below(1 << 20),
        _ => r.below(size + 8192),
    };
    at.min(max.saturating_add(4096))
}

/* ---- the calls, each held to the model ---- */

/// Whether the filesystem ran out of room -- blocks, inodes -- in what was
/// traced since `mark`: what makes a call fail that the model, which does
/// not count them, has succeed.
pub fn out_of_room(mark: u64) -> bool {
    crate::machine::traced_since(mark).iter().any(|l| {
        let l = String::from_utf8_lossy(l);
        l.contains("no free blocks") || l.contains("no free inodes") || l.contains("no free data blocks")
    })
}

/// Whether `got` is what a write of `data` at `at` that stopped part way
/// may leave of `old`: its size, and within it the first bytes of `data`
/// and then what was there.
fn partial_write(old: &Data, got: &Data, at: u64, data: &[u8]) -> bool {
    if got.len() != old.len() {
        return false;
    }
    let end = (at + data.len() as u64).min(old.len()).max(at.min(old.len()));
    let start = at.min(old.len());
    if !got.same_range(old, 0, start) || !got.same_range(old, end, u64::MAX) {
        return false;
    }
    let mid = got.read(start, end - start);
    let k = mid.iter().zip(data).position(|(g, d)| g != d).unwrap_or(mid.len());
    mid[k..] == old.read(start + k as u64, end - start - k as u64)[..]
}

/// Whether `got` is `old` with each of `writes` -- apart, none reaching
/// another's bytes -- done in part, as a run of writes that met a lack of
/// room leaves it: every byte no write reaches the old one, and each write's
/// range a first part of its new bytes and the old ones after.
fn partial_writes(old: &Data, got: &Data, writes: &[(u64, &[u8])]) -> bool {
    if got.len() != old.len() {
        return false;
    }
    let size = old.len();
    let mut ranges: Vec<(u64, u64, &[u8])> = writes.iter()
        .map(|&(at, d)| (at.min(size), (at + d.len() as u64).min(size).max(at.min(size)), d)).collect();
    ranges.sort_by_key(|r| r.0);
    let mut from = 0;
    for &(start, end, data) in &ranges {
        if start < from || !got.same_range(old, from, start) {
            return false;
        }
        let mid = got.read(start, end - start);
        let k = mid.iter().zip(data).position(|(g, d)| g != d).unwrap_or(mid.len());
        if mid[k..] != old.read(start + k as u64, end - start - k as u64)[..] {
            return false;
        }
        from = end;
    }
    got.same_range(old, from, u64::MAX)
}

impl Fs {
    fn check(&self, ok: bool, what: std::fmt::Arguments) {
        if self.strict && !ok {
            panic!("invariant: {}", what);
        }
    }

    /// Whether the model takes a change the kernel answered `got` to and
    /// the model `want`: where both did it -- or, with requests failing,
    /// wherever the model does, as `write`, `truncate` and `write_file`
    /// take theirs: a call that met a failure may have done part of it, and
    /// what it may leave is judged between the tree before it and the tree
    /// it was asked for.
    fn takes(&self, got: bool, want: bool) -> bool {
        want && (got || !self.strict)
    }

    /// A call the kernel refused and the model did not, for want of room:
    /// the model as it was before, `saved`, and true -- or false, when it
    /// was no such thing.
    fn refused_for_room(&mut self, got: bool, want: bool, mark: u64, saved: &Node) -> bool {
        if got || !want || !out_of_room(mark) {
            return false;
        }
        self.model.tree = saved.clone();
        reached("a call refused for want of room");
        true
    }

    /// Bytes of the file open as `file` from `off` into `buf`, how many:
    /// through `file`, or -- where the write being taken back was image
    /// `image`'s -- through the image, as its guest reads them. The VFS reads
    /// what an image wrote over unwritten extents as zeros until the image's
    /// next sync makes them written (`Image::make_written`); the model has
    /// what the guest wrote from its write on, as the VFS does from that
    /// sync on.
    fn read_back(&mut self, file: &fs::vfs::Open, image: Option<usize>, off: u64, buf: &mut [u8]) -> usize {
        if let Some(i) = image {
            if buf.is_empty() {
                return 0;
            }
            return if self.images[i].read_vec(&mut [(off, &mut buf[..])]) { buf.len() } else { 0 };
        }
        let mut k = 0;
        if file.seek(off as usize) {
            while k < buf.len() {
                match file.read(&mut buf[k..]) {
                    Some(0) | None => break,
                    Some(r) => k += r,
                }
            }
        }
        k
    }

    /// A write to `path` refused for want of room -- image `image`'s, or
    /// one through the VFS: the file must be as a write that stopped part
    /// way leaves it, and the model takes what it is.
    fn resync_partial(&mut self, path: &[Vec<u8>], old: &Data, at: u64, data: &[u8], image: Option<usize>) {
        /* What the kernel has of the file: the stretch the write was at,
         * and the rest of it where it is not zeros, or should not be. */
        let p = join(path);
        let Some(file) = fs::vfs::Open::new(self.vfs, &p, OPEN_READ) else {
            self.check(false, format_args!("{} does not open after a write to it ran out of room", show(&p)));
            return;
        };
        let size = file.size() as u64;
        let start = at.min(size);
        let end = (at + data.len() as u64).min(size);
        let mut got = old.clone();
        got.truncate(size);
        let mut ranges = vec![(start, end - start)];
        for b in old.nonzero_blocks(4096) {
            ranges.push((b * 4096, 4096));
        }
        for (off, n) in ranges {
            let n = n.min(size.saturating_sub(off));
            /* The fuzzer's own: no allocation of the kernel's to be held to
             * the kernel heap's ceiling. */
            let mut buf = crate::machine::sched::harness(|| vec![0u8; n as usize]);
            let k = self.read_back(&file, image, off, &mut buf);
            got.write(off, &buf[..k]);
        }
        drop(file);
        self.check(partial_write(old, &got, at, data), format_args!("a write of {} bytes at {} to {} ({} bytes) that \
                   ran out of room left {} bytes, not the old ones with a first part of the new", data.len(), at,
                   show(&p), old.len(), got.len()));
        if let Some(d) = self.model.file_mut(path) {
            *d = got;
        }
    }

    /// Writes of a batch to `path` refused for want of room, some of them
    /// done and some not, as the image answered each: every one answered
    /// done there whole, and the rest as `partial_writes` has them -- read
    /// back through image `image` while it holds the file (`read_back`) --
    /// and the model takes what the file is.
    fn resync_batch(&mut self, path: &[Vec<u8>], old: &Data, writes: &[(u64, &[u8], bool)], image: Option<usize>) {
        let p = join(path);
        let Some(file) = fs::vfs::Open::new(self.vfs, &p, OPEN_READ) else {
            self.check(false, format_args!("{} does not open after writes to it ran out of room", show(&p)));
            return;
        };
        let size = file.size() as u64;
        let mut got = old.clone();
        got.truncate(size);
        let mut ranges: Vec<(u64, u64)> = writes.iter().map(|&(at, d, _)| (at.min(size), d.len() as u64)).collect();
        for b in old.nonzero_blocks(4096) {
            ranges.push((b * 4096, 4096));
        }
        for (off, n) in ranges {
            let n = n.min(size.saturating_sub(off));
            let mut buf = crate::machine::sched::harness(|| vec![0u8; n as usize]);
            let k = self.read_back(&file, image, off, &mut buf);
            got.write(off, &buf[..k]);
        }
        drop(file);
        let parts: Vec<(u64, &[u8])> = writes.iter().map(|&(at, d, _)| (at, d)).collect();
        self.check(partial_writes(old, &got, &parts), format_args!("{} writes to {} ({} bytes) that ran out of room \
                   left it not the old bytes with a first part of each's new ones", writes.len(), show(&p), old.len()));
        for &(at, d, done) in writes {
            /* Inside the file, as every write the image takes is. */
            let n = (d.len() as u64).min(size.saturating_sub(at));
            self.check(!done || got.read(at, n)[..] == d[..n as usize], format_args!("a write of {} bytes at {} to {} \
                       its image answered done is not there whole after its batch ran out of room", d.len(), at,
                       show(&p)));
        }
        if writes.iter().any(|w| w.2) {
            reached("a batch that ran out of room with writes of it done, each there whole");
        }
        if let Some(d) = self.model.file_mut(path) {
            *d = got;
        }
    }

    /// A punch of bytes `first..end` of the file at `path` that was refused
    /// part way: the file must be `old` but for some last part of the range
    /// -- what the transactions before the refusal gave back, from its end
    /// -- made zeros; and the model takes what it is.
    fn resync_punch(&mut self, path: &[Vec<u8>], old: &Data, first: u64, end: u64) {
        let p = join(path);
        let Some(file) = fs::vfs::Open::new(self.vfs, &p, OPEN_READ) else {
            self.check(false, format_args!("{} does not open after a punch of it was refused", show(&p)));
            return;
        };
        let mut got = old.clone();
        let mut ranges = vec![(first, end - first)];
        for b in old.nonzero_blocks(4096) {
            ranges.push((b * 4096, 4096));
        }
        for (off, n) in ranges {
            let n = n.min(old.len().saturating_sub(off));
            let mut buf = vec![0u8; n as usize];
            let mut k = 0;
            if file.seek(off as usize) {
                while k < buf.len() {
                    match file.read(&mut buf[k..]) {
                        Some(0) | None => break,
                        Some(r) => k += r,
                    }
                }
            }
            got.write(off, &buf[..k]);
        }
        let size = file.size() as u64;
        drop(file);
        let inside = got.read(first, end - first);
        let was = old.read(first, end - first);
        let k = inside.iter().zip(&was).position(|(g, o)| g != o).unwrap_or(inside.len());
        let ok = size == old.len() && got.same_range(old, 0, first) && got.same_range(old, end, u64::MAX)
            && inside[k..].iter().all(|&b| b == 0);
        self.check(ok, format_args!("a punch of {}..{} of {} ({} bytes) refused for room left it other than as \
                   it was with an end of the range given back", first, end, show(&p), old.len()));
        if let Some(d) = self.model.file_mut(path) {
            *d = got;
        }
    }

    pub fn stat(&mut self, p: &[u8]) {
        let got = self.vfs.stat(p);
        let want = match self.model.resolve(p) {
            Res::Node(n) => self.model.node(&n).map(|x| (x.is_dir(), self.model.size(&n))),
            _ => None,
        };
        let got2 = got.as_ref().map(|s: &FileStat| (s.kind == Kind::Dir, s.size as u64));
        self.check(got2 == want, format_args!("stat {} is {:?}, and the model has {:?}", show(p), got2, want));
    }

    /// Every entry of the directory, as `read_dir` gives them.
    pub fn list(&mut self, p: &[u8]) -> Vec<(Vec<u8>, bool, u64)> {
        let mut got = Vec::new();
        let mut index = 0;
        while let Some(e) = self.vfs.read_dir(p, index) {
            got.push((e.name().to_vec(), e.kind == Kind::Dir, e.size as u64));
            index += 1;
            if index > 100_000 {
                panic!("invariant: read_dir of {} goes on past {} entries", show(p), index);
            }
        }
        got.sort();
        if self.strict {
            let want: Vec<(Vec<u8>, bool, u64)> = match self.model.resolve(p) {
                Res::Node(n) => match self.model.node(&n) {
                    Some(Node::Dir(c)) => c.iter().map(|(k, v)| {
                        (k.clone(), v.is_dir(), match v { Node::File(d) => d.len(), _ => 0 })
                    }).collect(),
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            self.check(got == want, format_args!("the directory {} lists {:?}, and the model has {:?}", show(p),
                                                 got.iter().map(|e| show(&e.0)).collect::<Vec<_>>(),
                                                 want.iter().map(|e| show(&e.0)).collect::<Vec<_>>()));
        }
        got
    }

    pub fn open(&mut self, p: &[u8], flags: usize) {
        say(format_args!("open {} {:#x}", show(p), flags));
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let got = self.vfs.open(p, flags);
        let want = self.model.open(p, flags);
        if self.refused_for_room(got.is_some(), want.is_some(), mark, &saved) {
            return;
        }
        self.check(got.is_some() == want.is_some(), format_args!("open {} with flags {:#x} {}, where the model {}", show(p),
                   flags, if got.is_some() { "succeeded" } else { "failed" }, if want.is_some() { "opens it" } else { "does not" }));
        say(format_args!("  -> {:#x}", Handle::into_raw(got)));
        match (got, want) {
            (Some(h), Some(o)) => {
                reached("a file opened");
                self.model.open.push((h, o));
            }
            (Some(h), None) => self.vfs.close(h),
            _ => {}
        }
    }

    pub fn close(&mut self, i: usize) {
        if i < self.model.open.len() {
            let (h, _) = self.model.open.remove(i);
            say(format_args!("close {:#x}", Handle::into_raw(Some(h))));
            self.vfs.close(h);
        }
    }

    pub fn close_all(&mut self) {
        while !self.model.open.is_empty() {
            self.close(0);
        }
        while !self.images.is_empty() {
            self.image_close(0);
        }
    }

    /// Whether anything is open -- a file, or an image: what refuses an
    /// unmount.
    pub fn busy(&self) -> bool {
        !self.model.open.is_empty() || !self.images.is_empty()
    }

    /* ---- images ---- */

    /// `p` held as a disk's image, its chunk `chunk` blocks -- 0 for the
    /// kernel's own: small ones, so that a file of kilobytes grows a chunk
    /// at a time and gives chunks back whole as a disk of gigabytes does.
    pub fn image_open(&mut self, p: &[u8], write: bool, chunk: u64) {
        say(format_args!("image_open {} write {} chunk {}", show(p), write, chunk));
        let got = Image::open(self.vfs, p, write).map(|mut image| {
            if chunk != 0 {
                image.set_chunk(chunk);
            }
            image
        });
        let want = self.model.hold(p, write);
        self.check(got.is_some() == want.is_some(), format_args!("an image of {} for {} {}, where the model {}",
                   show(p), if write { "writing" } else { "reading" }, if got.is_some() { "was held" } else { "was refused" },
                   if want.is_some() { "holds it" } else { "does not" }));
        if let (Some(image), Some(path)) = (got, want) {
            reached(if write { "a file held as an image to write" } else { "a file held as an image to read" });
            if self.images.iter().any(|i| i.identity() == image.identity()) {
                reached("a file held as two images at once");
            }
            self.images.push(image);
            self.queue_events.push(QueueEvent::default());
            self.model.holds.push((path, write));
            self.image_map_held(self.images.len() - 1);
        }
    }

    /// The chunks image `i`'s filesystem gave around a write, held: where it
    /// gives an image blocks ahead of its writes and the answers are the
    /// model's, a chunk refused is a finding unless the filesystem ran out
    /// of room, a request failed or the kernel heap's ceiling refused an
    /// allocation meanwhile. A refusal for no reason sends every write into
    /// a hole through the VFS, a commit each, with every answer right -- so
    /// nothing else here would see it: an allocation's read of the extent
    /// tree it was changing, held to a checksum the change had not put on
    /// it yet, refused every chunk past the first hole of each so.
    fn chunks_held(&mut self, i: usize, refused: u64, reasons: (u64, u64), mark: u64) {
        let Some(image) = self.images.get(i) else { return };
        if !self.allocates || image.chunks_refused() == refused {
            return;
        }
        if reasons_so_far() != reasons || out_of_room(mark) {
            reached("an image's chunk refused for a reason");
            return;
        }
        self.check(false, format_args!("image {}'s filesystem refused a chunk ahead of a write, with room for it, no \
                                        request failed and no allocation refused", i));
    }

    /// The map image `i` holds held to its filesystem's: what it reads and
    /// writes off the VFS's lock is resolved there.
    fn image_map_held(&mut self, i: usize) {
        let Some(image) = self.images.get_mut(i) else { return };
        let ok = image.map_is_the_filesystems();
        /* Even an image with its own map must be able to fall back to
         * map_blocks. Compare a batch with single lookups, including
         * holes and the unwritten runs a growing image has. */
        if self.strict && self.allocates {
            let handle = image.handle();
            if let Some((_, block, _)) = self.vfs.geometry(handle) {
                let count = image.size().div_ceil(block as u64);
                let first = count.saturating_sub(32);
                let mut batch = vec![0; (count - first) as usize];
                if self.vfs.map(handle, first, &mut batch) {
                    for (k, sector) in batch.iter().enumerate() {
                        let at = first + k as u64;
                        let mut one = [0];
                        if self.vfs.map(handle, at, &mut one) {
                            invariant!(*sector == one[0], "block {} mapped to {} in a batch and {} alone", at,
                                       sector, one[0]);
                        }
                    }
                }
            }
        }
        let (aheads, waits) = image.grown_ahead();
        if aheads > 0 {
            reached("an image grown ahead of its writes by its own task");
        }
        if waits > 0 {
            reached("a write into a hole that waited for the image's growth ahead");
        }
        self.check(ok, format_args!("image {}'s map is not its filesystem's", i));
    }

    pub fn image_close(&mut self, i: usize) {
        if i < self.images.len() {
            say(format_args!("image_close {}", i));
            drop(self.images.remove(i));
            self.queue_events.remove(i).gone_with_its_image();
            self.model.holds.remove(i);
        }
    }

    pub fn image_read(&mut self, i: usize, at: u64, n: usize) {
        let Some((path, _)) = self.model.holds.get(i).cloned() else { return };
        say(format_args!("image_read {} bytes of {} at {}", n, show(&join(&path)), at));
        let mut buf = vec![0u8; n];
        let got = self.images[i].read_at(at, &mut buf);
        let size = self.model.size(&path);
        let want = at.checked_add(n as u64).is_some_and(|end| end <= size);
        self.check(got == want, format_args!("an image's read of {} bytes of {} ({} bytes) at {} {}", n,
                   show(&join(&path)), size, at, if got { "succeeded" } else { "failed" }));
        if got && want {
            let d = match self.model.node(&path) {
                Some(Node::File(d)) => d.read(at, n as u64),
                _ => Vec::new(),
            };
            self.check(buf == d, format_args!("an image's read of {} at {} gave other bytes than were written",
                                              show(&join(&path)), at));
            if n != 0 {
                reached("an image read");
            }
        }
    }

    pub fn image_write(&mut self, i: usize, at: u64, data: &[u8]) {
        let Some((path, write)) = self.model.holds.get(i).cloned() else { return };
        say(format_args!("image_write {} bytes to {} at {}", data.len(), show(&join(&path)), at));
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let (refused, reasons) = (self.images[i].chunks_refused(), reasons_so_far());
        let got = self.images[i].write_at(at, data);
        self.chunks_held(i, refused, reasons, mark);
        let size = self.model.size(&path);
        let want = write && at.checked_add(data.len() as u64).is_some_and(|end| end <= size);
        if self.refused_for_room(got, want, mark, &saved) {
            let old = match self.model.node(&path) {
                Some(Node::File(d)) => d.clone(),
                _ => Data::new(),
            };
            self.resync_partial(&path, &old, at, data, Some(i));
            return;
        }
        self.check(got == want, format_args!("an image's write of {} bytes to {} ({} bytes) at {} {}", data.len(),
                   show(&join(&path)), size, at, if got { "succeeded" } else { "failed" }));
        if self.takes(got, want) && !data.is_empty() {
            if let Some(d) = self.model.file_mut(&path) {
                d.write(at, data);
            }
            if got {
                reached("an image written");
                self.image_map_held(i);
            }
        }
    }

    /// Reads of image `i` at once (`Image::read_vec`): every part held to
    /// the model, as a read of each alone would be.
    pub fn image_read_vec(&mut self, i: usize, parts: &[(u64, usize)]) {
        let Some((path, _)) = self.model.holds.get(i).cloned() else { return };
        say(format_args!("image_read_vec {} parts of {}", parts.len(), show(&join(&path))));
        let mut bufs: Vec<Vec<u8>> = parts.iter().map(|&(_, n)| vec![0u8; n]).collect();
        let got = {
            let mut ios: Vec<(u64, &mut [u8])> = parts.iter().zip(bufs.iter_mut()).map(|(&(at, _), b)| (at, &mut b[..])).collect();
            self.images[i].read_vec(&mut ios)
        };
        let size = self.model.size(&path);
        let want = parts.iter().all(|&(at, n)| at.checked_add(n as u64).is_some_and(|end| end <= size));
        self.check(got == want, format_args!("an image's read of {} parts of {} ({} bytes) {}", parts.len(),
                   show(&join(&path)), size, if got { "succeeded" } else { "failed" }));
        if got && want {
            for (&(at, n), buf) in parts.iter().zip(&bufs) {
                let d = match self.model.node(&path) {
                    Some(Node::File(d)) => d.read(at, n as u64),
                    _ => Vec::new(),
                };
                self.check(*buf == d, format_args!("an image's read of {} parts of {} gave other bytes at {} than \
                           were written", parts.len(), show(&join(&path)), at));
            }
            reached("an image read a vector at a time");
        }
    }

    /// Writes of image `i` at once (`Image::write_vec`), in their order:
    /// the model's, a later part over an earlier where two meet -- in one
    /// block above all, which the image reads and writes back whole.
    pub fn image_write_vec(&mut self, i: usize, parts: &[(u64, Vec<u8>)]) {
        let Some((path, write)) = self.model.holds.get(i).cloned() else { return };
        say(format_args!("image_write_vec {} parts of {}", parts.len(), show(&join(&path))));
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let ios: Vec<(u64, &[u8])> = parts.iter().map(|(at, d)| (*at, &d[..])).collect();
        let (refused, reasons) = (self.images[i].chunks_refused(), reasons_so_far());
        let got = self.images[i].write_vec(&ios);
        self.chunks_held(i, refused, reasons, mark);
        let size = self.model.size(&path);
        let want = write && parts.iter().all(|(at, d)| at.checked_add(d.len() as u64).is_some_and(|end| end <= size));
        if self.refused_for_room(got, want, mark, &saved) {
            for (at, d) in parts {
                let old = match self.model.node(&path) {
                    Some(Node::File(d)) => d.clone(),
                    _ => Data::new(),
                };
                self.resync_partial(&path, &old, *at, d, Some(i));
            }
            return;
        }
        self.check(got == want, format_args!("an image's write of {} parts to {} ({} bytes) {}", parts.len(),
                   show(&join(&path)), size, if got { "succeeded" } else { "failed" }));
        if self.takes(got, want) {
            if let Some(file) = self.model.file_mut(&path) {
                for (at, d) in parts {
                    file.write(*at, d);
                }
            }
            if got {
                let block = parts.first().map_or(0, |(at, _)| at / 4096);
                if parts.len() > 1 && parts.iter().all(|(at, _)| at / 4096 == block) {
                    reached("an image's vector wrote one block twice");
                }
                reached("an image written a vector at a time");
                self.image_map_held(i);
            }
        }
    }

    /// A guest's disk's requests through image `i`'s queue (`Image::start`,
    /// `Image::reap`), the queue made the first time: as many with the disk
    /// at once as there are buffers, each done when it is, a read's bytes
    /// held to the model as it comes back and the writes the model's at the
    /// end -- the asynchronous path's whole blocks among the synchronous
    /// path's, which waits for them (a part of a block, a write into a
    /// hole), and flushes. With `close`, the image let go of with them in
    /// flight: its drop waits for them, and they are written. No two of
    /// them reach one block (`queue_batch`), as a guest has it. The queue
    /// made on an event of the fuzzer's for a first batch of an odd number
    /// of requests, which the fuzzer then waits on for what is in flight --
    /// and lets go of first at a batch of a multiple of four. Chosen by the
    /// batch, not read from the input: the targets' inputs go on to do what
    /// they did before the queues had events.
    pub fn image_queue_batch(&mut self, i: usize, reqs: &[QueueReq], close: bool) {
        let (on_event, let_go) = (reqs.len() % 2 == 1, reqs.len() % 4 == 0);
        let Some((path, writable)) = self.model.holds.get(i).cloned() else { return };
        say(format_args!("image_queue_batch {} requests of {}{}{}", reqs.len(), show(&join(&path)),
                         if close { ", let go of with them in flight" } else { "" },
                         if self.queue_events[i].weak.is_some() { ", its queue on an event" } else { "" }));
        if self.images[i].queue_entry().is_none() {
            let event = on_event.then(|| SharedEvent::new().expect("an event"));
            if !self.images[i].make_queue(QUEUE_BUFFERS, QUEUE_PAGES, event.clone()) {
                self.check(false, format_args!("image {}'s queue could not be made", i));
                return;
            }
            if let Some(ev) = event {
                reached("an image's queue made on an event");
                self.queue_events[i] = QueueEvent { weak: Some(Arc::downgrade(&ev)), held: Some(ev) };
            }
        }
        if let_go && self.queue_events[i].held.take().is_some() {
            /* The queue holds it still */
            let there = self.queue_events[i].weak.as_ref().is_some_and(|w| w.upgrade().is_some());
            invariant!(there, "the event image {}'s queue was made on gone with the queue open", i);
            reached("the event an image's queue was made on let go of first");
        }
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let (refused, reasons) = (self.images[i].chunks_refused(), reasons_so_far());
        let size = self.model.size(&path);
        let before = match self.model.node(&path) {
            Some(Node::File(d)) => d.clone(),
            _ => Data::new(),
        };
        let want = |req: &QueueReq| match req {
            QueueReq::Sync => true,
            QueueReq::Read(at, len) => *len != 0 && *len <= QUEUE_BYTES
                && at.checked_add(*len as u64).is_some_and(|end| end <= size),
            QueueReq::Write(at, d) => writable && !d.is_empty() && d.len() <= QUEUE_BYTES
                && at.checked_add(d.len() as u64).is_some_and(|end| end <= size),
        };
        let mut q = Batch {
            free: (0..QUEUE_BUFFERS).rev().collect(),
            flying: vec![None; QUEUE_BUFFERS],
            got: vec![None; reqs.len()],
        };
        let mut aside = false;
        for (n, req) in reqs.iter().enumerate() {
            let (write, at, len) = match req {
                QueueReq::Sync => {
                    q.got[n] = Some(self.images[i].sync());
                    continue;
                }
                QueueReq::Read(at, len) => (false, *at, *len),
                QueueReq::Write(at, d) => (true, *at, d.len()),
            };
            let k = loop {
                if let Some(k) = q.free.pop() {
                    break k;
                }
                if !self.queue_reap(i, &mut q, reqs, &before) {
                    /* What was started goes to the device before a wait for
                     * one of it to be done, as the guest's disk task kicks
                     * before it waits: a device fetches nothing before its
                     * doorbell -- which a synchronous request of a commit's
                     * used to ring by the way, every transaction one. */
                    self.images[i].kick();
                    self.images[i].wait(kcore::time::Duration::from_millis(1));
                }
            };
            if let QueueReq::Write(_, d) = req {
                let Some(buf) = self.images[i].buffer(k) else {
                    self.check(false, format_args!("image {}'s buffer {} not to be had between its requests", i, k));
                    return;
                };
                let m = d.len().min(buf.len());
                buf[..m].copy_from_slice(&d[..m]);
            }
            match self.images[i].start(k, write, at, len) {
                Started::InFlight => {
                    reached("an image's request with its disk asynchronously");
                    q.flying[k] = Some(n);
                }
                Started::Done(ok) => {
                    if q.flying.iter().any(Option::is_some) {
                        aside = true;
                    }
                    q.got[n] = Some(ok);
                    if ok && !write {
                        self.queue_read_held(i, k, at, len, &before);
                    }
                    q.free.push(k);
                }
            }
        }
        self.images[i].kick();
        if aside {
            reached("an image's request served by the batch while others were with its disk");
        }
        if close {
            /* Whatever was in flight done by the drop, and written: its
             * answers nobody's to hear, so taken as the model's. */
            if q.flying.iter().any(Option::is_some) {
                reached("an image let go of with requests in flight");
            }
            for (n, req) in reqs.iter().enumerate() {
                if q.got[n].is_none() {
                    q.got[n] = Some(want(req));
                }
            }
            drop(self.images.remove(i));
            self.queue_events.remove(i).gone_with_its_image();
            self.model.holds.remove(i);
        } else {
            while q.flying.iter().any(Option::is_some) {
                if !self.queue_reap(i, &mut q, reqs, &before) {
                    self.queue_wait(i);
                }
            }
            self.chunks_held(i, refused, reasons, mark);
        }

        let (mut got_all, mut want_all) = (true, true);
        for (n, req) in reqs.iter().enumerate() {
            let (got, want) = (q.got[n].unwrap_or(false), want(req));
            match req {
                QueueReq::Sync => self.check(got || !self.strict, format_args!("an image's sync among its queue's \
                                                                                requests failed")),
                QueueReq::Read(at, len) => self.check(got == want, format_args!("an image's queued read of {} \
                    bytes of {} ({} bytes) at {} {}", len, show(&join(&path)), size, at,
                    if got { "succeeded" } else { "failed" })),
                QueueReq::Write(..) if want => {
                    got_all &= got;
                }
                QueueReq::Write(at, d) => self.check(!got, format_args!("an image's queued write of {} bytes to {} \
                    ({} bytes) at {} succeeded", d.len(), show(&join(&path)), size, at)),
            }
            want_all &= want || !matches!(req, QueueReq::Write(..));
        }
        /* Each write the model wants, with what the image answered it. */
        let writes: Vec<(u64, &Vec<u8>, bool)> = reqs.iter().enumerate().filter_map(|(n, r)| match r {
            QueueReq::Write(at, d) if want(r) => Some((*at, d, q.got[n].unwrap_or(false))),
            _ => None,
        }).collect();
        if self.refused_for_room(got_all, !writes.is_empty(), mark, &saved) {
            let parts: Vec<(u64, &[u8], bool)> = writes.iter().map(|&(at, d, done)| (at, &d[..], done)).collect();
            /* Let go of, the image made what it wrote written: the VFS reads
             * it as the guest did. */
            self.resync_batch(&path, &before, &parts, (!close).then_some(i));
            return;
        }
        self.check(got_all, format_args!("an image's queued writes to {} ({} bytes) failed", show(&join(&path)),
                                         size));
        let _ = want_all;
        if self.takes(got_all, true) {
            if let Some(file) = self.model.file_mut(&path) {
                for (at, d, _) in &writes {
                    file.write(*at, d);
                }
            }
        }
        if !close {
            self.image_map_held(i);
        }
    }

    /// A wait for image `i`'s queue, what it has in flight kicked: on the
    /// event it was made on while the fuzzer holds that -- every command out
    /// is done within its disk's latency, in the disk's interrupt, and each
    /// signals the event, so a wait of a second that runs out is a
    /// completion that did not -- and on the queue's own otherwise.
    fn queue_wait(&mut self, i: usize) {
        match self.queue_events[i].held.clone() {
            Some(ev) => {
                let signalled = ev.wait_for(kcore::time::Duration::from_secs(1));
                invariant!(signalled, "image {}'s queue: a command done that did not signal the event it was made on",
                           i);
                reached("an image's queue waited for through the event it was made on");
            }
            None => {
                self.images[i].wait(kcore::time::Duration::from_millis(1));
            }
        }
    }

    /// What image `i`'s queue has done given back to the batch's requests,
    /// a read's bytes held to the model: whether anything was.
    fn queue_reap(&mut self, i: usize, q: &mut Batch, reqs: &[QueueReq], before: &Data) -> bool {
        let mut any = false;
        while let Some((k, ok)) = self.images[i].reap() {
            any = true;
            let Some(n) = q.flying.get_mut(k).and_then(Option::take) else {
                self.check(false, format_args!("image {} gave back buffer {}, which had no request out", i, k));
                continue;
            };
            q.got[n] = Some(ok);
            if let (QueueReq::Read(at, len), true) = (&reqs[n], ok) {
                self.queue_read_held(i, k, *at, *len, before);
            }
            q.free.push(k);
        }
        any
    }

    /// Buffer `k` of image `i`, a read of `len` bytes at `at` done in it:
    /// what the model has there.
    fn queue_read_held(&mut self, i: usize, k: usize, at: u64, len: usize, before: &Data) {
        let want = crate::machine::sched::harness(|| before.read(at, len as u64));
        let same = self.images[i].buffer(k).is_some_and(|b| b.len() >= len && b[..len] == want[..]);
        self.check(same, format_args!("an image's queued read of {} bytes at {} gave other bytes than were \
                                       written", len, at));
    }

    /// An image's discard (`zeroes` None) or write of zeros: a discard's
    /// whole blocks become holes where the filesystem gives blocks back, and
    /// what it covers of a block only in part is left; a write of zeros
    /// makes the whole range zeros, its blocks given back or not.
    pub fn image_discard(&mut self, i: usize, at: u64, len: u64, zeroes: Option<bool>, cut: bool) {
        let Some((path, write)) = self.model.holds.get(i).cloned() else { return };
        say(format_args!("image_{} {} bytes of {} at {}", if zeroes.is_some() { "write_zeroes" } else { "discard" }, len,
            show(&join(&path)), at));
        if cut {
            /* The power cut before each of its requests, one after another:
             * every point of the order blocks are given back in -- pointers
             * down, the inode committed, and only then the bitmap -- held to
             * leaving the image at worst unclean, as the target judges every
             * cut. */
            crate::machine::disk::with(0, |d| {
                let n = d.log.len() as u64;
                d.crash_at.extend(n..n + PUNCH_CUTS);
            });
            reached("an image's blocks given back with the power cut at each request");
        }
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let got = match zeroes {
            None => self.images[i].discard(at, len),
            Some(unmap) => self.images[i].write_zeroes(at, len, unmap),
        };
        let size = self.model.size(&path);
        let want = write && at.checked_add(len).is_some_and(|end| end <= size);
        if zeroes.is_some() && self.refused_for_room(got, want, mark, &saved) {
            /* Zeros written into a hole take blocks: the write stopped part
             * way, as any other. */
            let old = match self.model.node(&path) {
                Some(Node::File(d)) => d.clone(),
                _ => Data::new(),
            };
            self.resync_partial(&path, &old, at, &vec![0u8; len as usize], Some(i));
            return;
        }
        if zeroes.is_none() && self.punch_room && self.refused_for_room(got, want, mark, &saved) {
            /* A punch gives back from the range's end, a transaction at a
             * time: what it gave back before the refusal is the kernel's
             * to say. */
            let old = match self.model.node(&path) {
                Some(Node::File(d)) => d.clone(),
                _ => Data::new(),
            };
            let unit = self.images[i].discard_unit().max(1);
            let (first, end) = (at.div_ceil(unit) * unit, ((at + len) / unit * unit).min(size));
            self.resync_punch(&path, &old, first, end.max(first));
            reached("an image's discard refused for room, on a disk filled past what ext4 keeps for one");
            return;
        }
        self.check(got == want, format_args!("an image's {} of {} bytes of {} ({} bytes) at {} {}",
                   if zeroes.is_some() { "write of zeros" } else { "discard" }, len, show(&join(&path)), size, at,
                   if got { "succeeded" } else { "failed" }));
        if !self.takes(got, want) {
            return;
        }
        if got && !cut {
            self.image_map_held(i);
        }
        let zeroed = match zeroes {
            Some(_) => Some((at, at + len)),
            None if self.model.punch_block != 0 => {
                /* The whole chunks inside, the rest as it was */
                let unit = self.images[i].discard_unit().max(1);
                let (first, end) = (at.div_ceil(unit) * unit, (at + len) / unit * unit);
                (first < end).then_some((first, end.min(size)))
            }
            None => None,
        };
        if let Some((from, to)) = zeroed {
            if let Some(d) = self.model.file_mut(&path) {
                d.write(from, &vec![0u8; (to - from) as usize]);
            }
            if got {
                reached(if zeroes.is_some() { "an image's range made zeros" } else { "an image's blocks given back" });
            }
        }
    }

    /// Where an image has data, walked from `at` (`Image::extent`), a call
    /// at a time to its end or `EXTENT_CALLS`: what each call says is holes
    /// is zeros in the model -- a copy that leaves it out loses nothing --
    /// and the walk goes on, inside the file, without going back.
    pub fn image_extent(&mut self, i: usize, at: u64) {
        let Some((path, _)) = self.model.holds.get(i).cloned() else { return };
        say(format_args!("image_extent of {} from {}", show(&join(&path)), at));
        let size = self.model.size(&path);
        let d = match self.model.node(&path) {
            Some(Node::File(d)) => d.clone(),
            _ => Data::new(),
        };
        let mut from = at;
        for _ in 0..EXTENT_CALLS {
            let got = self.images[i].extent(from);
            let Some((start, end)) = got else {
                self.check(false, format_args!("an image's extent of {} at {} failed", show(&join(&path)), from));
                return;
            };
            if from >= size {
                self.check((start, end) == (size, size), format_args!("an image's extent of {} ({} bytes) at {}, \
                           past its end, was {}..{}", show(&join(&path)), size, from, start, end));
                return;
            }
            self.check(from <= start && start <= end && end <= size && end > from,
                       format_args!("an image's extent of {} ({} bytes) at {} was {}..{}: backwards, outside, or \
                                     nowhere", show(&join(&path)), size, from, start, end));
            if !(from <= start && start <= end && end <= size && end > from) {
                return;
            }
            self.check(d.zeros(from, start - from), format_args!("an image's extent of {} at {} said {}..{} was \
                       holes, and the model has data there", show(&join(&path)), from, from, start));
            if start > from {
                reached("an image's hole skipped");
            }
            if start < end {
                reached("an image's data found");
            }
            from = end;
            if from >= size {
                reached("an image's extents walked to its end");
                return;
            }
        }
    }

    pub fn image_sync(&mut self, i: usize) {
        if let Some(image) = self.images.get_mut(i) {
            let ok = image.sync();
            self.check(ok, format_args!("an image's sync failed"));
        }
    }

    pub fn read(&mut self, i: usize, n: usize) {
        let Some((h, o)) = self.model.open.get(i).cloned() else { return };
        let mut buf = vec![0u8; n];
        let got = self.vfs.read(h, &mut buf);
        let want = if o.flags & OPEN_READ == 0 {
            None
        } else {
            let d = match self.model.node(&o.path) {
                Some(Node::File(d)) => d.clone(),
                _ => Data::new(),
            };
            Some(d.read(o.pos, n as u64))
        };
        self.check(got == want.as_ref().map(Vec::len), format_args!("a read of {} bytes of {} at {} gave {:?}, and \
                   the model {:?}", n, show(&join(&o.path)), o.pos, got, want.as_ref().map(Vec::len)));
        if let (Some(k), Some(w)) = (got, want) {
            self.check(buf[..k] == w[..], format_args!("a read of {} at {} gave other bytes than were written",
                                                       show(&join(&o.path)), o.pos));
            self.model.open[i].1.pos += k as u64;
            if k != 0 {
                reached("a file read back");
            }
        }
    }

    pub fn write(&mut self, i: usize, data: &[u8]) {
        let Some((h, o)) = self.model.open.get(i).cloned() else { return };
        say(format_args!("write {} bytes to {} at {}", data.len(), show(&join(&o.path)), o.pos));
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let got = self.vfs.write(h, data);
        let want = self.model_write(i, data);
        if self.refused_for_room(got, want, mark, &saved) {
            self.model.open[i].1.pos = o.pos;
            let at = if o.flags & OPEN_APPEND != 0 { self.model.size(&o.path) } else { o.pos };
            let old = match self.model.node(&o.path) {
                Some(Node::File(d)) => d.clone(),
                _ => Data::new(),
            };
            self.resync_partial(&o.path, &old, at, data, None);
            return;
        }
        self.check(got == want, format_args!("a write of {} bytes to {} at {} {}, where the model {}", data.len(),
                   show(&join(&o.path)), o.pos, if got { "succeeded" } else { "failed" }, if want { "writes it" } else { "does not" }));
    }

    pub fn model_write(&mut self, i: usize, data: &[u8]) -> bool {
        let limit = self.model.limits.max_file;
        let o = self.model.open[i].1.clone();
        if o.flags & (OPEN_WRITE | OPEN_APPEND) == 0 {
            return false;
        }
        if data.is_empty() {
            return true;
        }
        let at = if o.flags & OPEN_APPEND != 0 { self.model.size(&o.path) } else { o.pos };
        let Some(end) = at.checked_add(data.len() as u64) else { return false };
        if end > limit {
            return false;
        }
        match self.model.file_mut(&o.path) {
            Some(d) => d.write(at, data),
            None => return false,
        }
        self.model.open[i].1.pos = end;
        if at > 12 * 4096 {
            reached("a write past the direct blocks");
        }
        true
    }

    pub fn seek(&mut self, i: usize, pos: u64) {
        let Some((h, _)) = self.model.open.get(i).cloned() else { return };
        let Ok(p) = usize::try_from(pos) else { return };
        let ok = self.vfs.seek(h, p);
        self.check(ok, format_args!("a seek of an open file failed"));
        self.model.open[i].1.pos = pos;
        let size = self.vfs.size(h) as u64;
        let want = self.model.size(&self.model.open[i].1.path);
        self.check(size == want, format_args!("an open file's size is {}, and the model's {}", size, want));
    }

    pub fn read_at(&mut self, i: usize, at: u64, n: usize) {
        let Some((h, o)) = self.model.open.get(i).cloned() else { return };
        let Ok(off) = usize::try_from(at) else { return };
        let mut buf = vec![0u8; n];
        let got = self.vfs.read_at(h, off, &mut buf);
        let want = if o.flags & OPEN_READ == 0 {
            None
        } else {
            match self.model.node(&o.path) {
                Some(Node::File(d)) => Some(d.read(at, n as u64)),
                _ => Some(Vec::new()),
            }
        };
        self.check(got == want.as_ref().map(Vec::len), format_args!("read_at {} of {} bytes of {} gave {:?}, and the \
                   model {:?}", at, n, show(&join(&o.path)), got, want.as_ref().map(Vec::len)));
        if let (Some(k), Some(w)) = (got, want) {
            self.check(buf[..k] == w[..], format_args!("read_at {} of {} gave other bytes than were written", at,
                                                       show(&join(&o.path))));
        }
    }

    pub fn write_within(&mut self, i: usize, at: u64, data: &[u8]) {
        let Some((h, o)) = self.model.open.get(i).cloned() else { return };
        let Ok(off) = usize::try_from(at) else { return };
        say(format_args!("write_within {} bytes to {} at {}", data.len(), show(&join(&o.path)), at));
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let got = self.vfs.write_within(h, off, data);
        let size = self.model.size(&o.path);
        let want = o.flags & OPEN_WRITE != 0
            && at.checked_add(data.len() as u64).is_some_and(|end| end <= size);
        if self.refused_for_room(got, want, mark, &saved) {
            let old = match self.model.node(&o.path) {
                Some(Node::File(d)) => d.clone(),
                _ => Data::new(),
            };
            self.resync_partial(&o.path, &old, at, data, None);
            return;
        }
        self.check(got == want, format_args!("write_within {} of {} bytes to {} ({} bytes) {}", at, data.len(),
                   show(&join(&o.path)), size, if got { "succeeded" } else { "failed" }));
        if self.takes(got, want) && !data.is_empty() {
            if let Some(d) = self.model.file_mut(&o.path) {
                d.write(at, data);
            }
        }
    }

    pub fn create(&mut self, p: &[u8], dir: bool) {
        say(format_args!("create {} dir {}", show(p), dir));
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let got = self.vfs.create(p, dir);
        let want = self.model.create(p, dir);
        if self.refused_for_room(got, want, mark, &saved) {
            return;
        }
        self.check(got == want, format_args!("create {} ({}) {}, where the model {}", show(p),
                   if dir { "a directory" } else { "a file" }, if got { "succeeded" } else { "failed" },
                   if want { "makes it" } else { "does not" }));
        if got && dir {
            reached("a directory made");
        }
    }

    pub fn remove(&mut self, p: &[u8]) {
        say(format_args!("remove {}", show(p)));
        let got = self.vfs.remove(p);
        let want = self.model.remove(p);
        self.check(got == want, format_args!("remove {} {}, where the model {}", show(p),
                   if got { "succeeded" } else { "failed" }, if want { "removes it" } else { "does not" }));
        if got {
            reached("something removed");
        }
    }

    pub fn truncate(&mut self, p: &[u8], size: u64) {
        let Ok(s) = usize::try_from(size) else { return };
        say(format_args!("truncate {} to {}", show(p), size));
        let got = self.vfs.truncate(p, s);
        let limit = self.model.limits.max_file;
        let want = match self.model.resolve(p) {
            Res::Node(n) if !self.model.read_only && size <= limit && !self.model.held(&n) => match self.model.file_mut(&n) {
                Some(d) => {
                    if d.len() > u32::MAX as u64 && size < d.len() && got {
                        reached("a file past 4 GiB cut down");
                    }
                    d.truncate(size);
                    true
                }
                None => false,
            },
            _ => false,
        };
        self.check(got == want, format_args!("truncate {} to {} {}, where the model {}", show(p), size,
                   if got { "succeeded" } else { "failed" }, if want { "does it" } else { "does not" }));
    }

    /// A file cut or grown through a handle (`Vfs::set_length`, a module's
    /// `File::set_len`): only one open for writing, as a disk image is
    /// given its disk's size before anything is written into it.
    pub fn set_length(&mut self, i: usize, size: u64) {
        let Some((h, o)) = self.model.open.get(i).cloned() else { return };
        let Ok(s) = usize::try_from(size) else { return };
        say(format_args!("set_length {} to {}", show(&join(&o.path)), size));
        let old = self.model.size(&o.path);
        let got = self.vfs.set_length(h, s);
        let want = o.flags & OPEN_WRITE != 0 && !self.model.read_only && size <= self.model.limits.max_file
            && matches!(self.model.node(&o.path), Some(Node::File(_)));
        self.check(got == want, format_args!("set_length {} to {} {}, where the model {}", show(&join(&o.path)), size,
                   if got { "succeeded" } else { "failed" }, if want { "does it" } else { "does not" }));
        if self.takes(got, want) {
            if let Some(d) = self.model.file_mut(&o.path) {
                d.truncate(size);
            }
            if got && size > old {
                reached("a file grown through its handle");
            }
        }
    }

    pub fn rename(&mut self, from: &[u8], to: &[u8]) {
        say(format_args!("rename {} to {}", show(from), show(to)));
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let got = self.vfs.rename(from, to);
        let want = self.model.rename(from, to);
        if self.refused_for_room(got, want, mark, &saved) {
            return;
        }
        self.check(got == want, format_args!("rename {} to {} {}, where the model {}", show(from), show(to),
                   if got { "succeeded" } else { "failed" }, if want { "does it" } else { "does not" }));
        if got {
            reached("something renamed");
        }
    }

    pub fn write_file(&mut self, p: &[u8], data: &[u8]) {
        say(format_args!("write_file {} of {} bytes", show(p), data.len()));
        let (mark, saved) = (crate::machine::trace_mark(), self.model.tree.clone());
        let got = self.vfs.write_file(p, data);
        let want = self.model.write_file(p, data);
        if self.refused_for_room(got, want, mark, &saved) {
            /* Made, or not for want of an inode; emptied, and then the
             * write of the new content stopped part way. */
            if let (Res::Node(n), Some(st)) = (self.model.resolve(p), self.vfs.stat(p)) {
                let _ = st;
                self.model.file_mut(&n).map(|d| d.truncate(0));
                self.resync_partial(&n, &Data::new(), 0, data, None);
            } else if let (Res::Absent(dir, name), Some(_)) = (self.model.resolve(p), self.vfs.stat(p)) {
                self.model.make(&dir, &name, Node::File(Data::new()));
                let mut n = dir;
                n.push(name);
                self.resync_partial(&n, &Data::new(), 0, data, None);
            }
            return;
        }
        self.check(got == want, format_args!("write_file {} of {} bytes {}, where the model {}", show(p), data.len(),
                   if got { "succeeded" } else { "failed" }, if want { "writes it" } else { "does not" }));
    }

    pub fn sync(&mut self) {
        let ok = self.vfs.sync();
        self.check(ok, format_args!("sync failed"));
    }

    /// The whole tree, read back through the VFS, held to the model's: every
    /// directory's entries, every file's size, and its content -- all of
    /// it for a file of a megabyte or less; for a bigger one, every piece
    /// the model has written in it, its end, and holes here and there.
    pub fn compare(&mut self) {
        if !self.strict {
            self.read_tree(b"/", 0);
            return;
        }
        self.identities();
        let model = self.model.tree.clone();
        if let Some(d) = self.compare_at(b"/", &model, 0) {
            panic!("invariant: the tree read back is not the model's: {}", d);
        }
    }

    /// The tree mounted at `top` read back and held to the model's: where
    /// they differ, or None.
    pub fn differs_under(&mut self, top: &[u8]) -> Option<String> {
        let model = self.model.tree.clone();
        self.compare_at(top, &model, 0)
    }

    /// Which file each open handle is, through the file ABI a guest's disk
    /// claims its image by (`kernel_file_mount`, `kernel_file_key`): one
    /// for two handles on one path, another for two on two -- a sound tree
    /// has no file under two names.
    fn identities(&self) {
        let ids: Vec<(Vec<Vec<u8>>, Option<(u64, u64)>)> = self.model.open.iter().map(|(h, o)| {
            let w = Handle::into_raw(Some(*h));
            let (mount, key) = (fs::files::kernel_file_mount(w), fs::files::kernel_file_key(w));
            (o.path.clone(), (mount != 0 && key != 0).then_some((mount, key)))
        }).collect();
        for (i, (pc, id)) in ids.iter().enumerate() {
            let p = join(pc);
            self.check(id.is_some(), format_args!("the open file {} is no file, by its identity", show(&p)));
            for (qc, other) in &ids[..i] {
                let q = join(qc);
                let one = self.model.names_of(pc).contains(qc);
                self.check(one == (id == other), format_args!("the open files {} and {} are {:?} and {:?}",
                                                              show(&p), show(&q), id, other));
                if p == q {
                    reached("one file open twice, one identity");
                } else if one {
                    reached("two names of one file open, one identity");
                } else if id.map(|x| x.0) == other.map(|x| x.0) {
                    reached("two files open on one mount, two identities");
                }
            }
        }
    }

    fn compare_at(&mut self, p: &[u8], model: &Node, depth: usize) -> Option<String> {
        let at = |name: &[u8]| {
            let mut c = p.to_vec();
            if !c.ends_with(b"/") {
                c.push(b'/');
            }
            c.extend_from_slice(name);
            c
        };
        match model {
            Node::Dir(children) => {
                let listed = self.list_raw(p);
                let want: Vec<(Vec<u8>, bool)> = children.iter().map(|(k, v)| (k.clone(), v.is_dir())).collect();
                let got: Vec<(Vec<u8>, bool)> = listed.iter().map(|e| (e.0.clone(), e.1)).collect();
                if got != want {
                    return Some(format!("{} lists {:?}, and the model {:?}", show(p),
                                        got.iter().map(|e| show(&e.0)).collect::<Vec<_>>(),
                                        want.iter().map(|e| show(&e.0)).collect::<Vec<_>>()));
                }
                if depth > 64 {
                    return None;
                }
                for (name, child) in children {
                    if let Some(d) = self.compare_at(&at(name), child, depth + 1) {
                        return Some(d);
                    }
                }
                None
            }
            Node::File(data) => {
                let file = match fs::vfs::Open::new(self.vfs, p, OPEN_READ) {
                    Some(file) => file,
                    None => return Some(format!("{} does not open", show(p))),
                };
                if file.size() as u64 != data.len() {
                    return Some(format!("{} is {} bytes, and the model's {}", show(p), file.size(), data.len()));
                }
                let ranges: Vec<(u64, u64)> = crate::machine::sched::harness(|| {
                    let mut ranges = Vec::new();
                    if data.len() <= 1 << 20 {
                        ranges.push((0, data.len()));
                    } else {
                        for b in data.nonzero_blocks(4096) {
                            ranges.push((b * 4096, 4096));
                        }
                        ranges.push((data.len().saturating_sub(4096), 4096));
                        for k in 1..8u64 {
                            ranges.push((data.len() / 8 * k, 4096));
                        }
                    }
                    ranges
                });
                for (off, n) in ranges {
                    let n = n.min(data.len().saturating_sub(off));
                    let mut buf = crate::machine::sched::harness(|| vec![0u8; n as usize]);
                    let mut got = 0usize;
                    if !file.seek(off as usize) {
                        return Some(format!("{} does not seek to {}", show(p), off));
                    }
                    while got < buf.len() {
                        match file.read(&mut buf[got..]) {
                            Some(0) | None => break,
                            Some(k) => got += k,
                        }
                    }
                    if got != buf.len() || buf != data.read(off, n) {
                        return Some(format!("{}: {} bytes at {} read back as {} other bytes", show(p), n, off, got));
                    }
                }
                None
            }
        }
    }

    /// The directory's entries, sorted, with nothing held to the model.
    fn list_raw(&mut self, p: &[u8]) -> Vec<(Vec<u8>, bool, u64)> {
        let mut got = Vec::new();
        let mut index = 0;
        while let Some(e) = self.vfs.read_dir(p, index) {
            got.push((e.name().to_vec(), e.kind == Kind::Dir, e.size as u64));
            index += 1;
            if index > 100_000 {
                panic!("invariant: read_dir of {} goes on past {} entries", show(p), index);
            }
        }
        got.sort();
        got
    }

    /// The tree under `p`, as the VFS shows it.
    pub fn read_tree(&mut self, p: &[u8], depth: usize) -> Node {
        let mut children = std::collections::BTreeMap::new();
        if depth > 64 {
            return Node::Dir(children);
        }
        let mut index = 0;
        while let Some(e) = self.vfs.read_dir(p, index) {
            index += 1;
            if index > 100_000 {
                break;
            }
            let name = e.name().to_vec();
            if name.contains(&b'/') || name == b"." || name == b".." || name.is_empty() {
                continue;
            }
            let mut child = p.to_vec();
            if !child.ends_with(b"/") {
                child.push(b'/');
            }
            child.extend_from_slice(&name);
            let node = if e.kind == Kind::Dir {
                self.read_tree(&child, depth + 1)
            } else {
                Node::File(self.read_file_upto(&child, 1 << 20).unwrap_or_default())
            };
            children.insert(name, node);
        }
        Node::Dir(children)
    }

    /// The first `limit` bytes of a file, at most, through the VFS.
    pub fn read_file_upto(&mut self, p: &[u8], limit: u64) -> Option<Data> {
        let file = fs::vfs::Open::new(self.vfs, p, OPEN_READ)?;
        let size = (file.size() as u64).min(limit);
        let mut d = Data::new();
        let mut buf = vec![0u8; 65536];
        let mut at = 0u64;
        while at < size {
            let got = match file.read(&mut buf) {
                Some(0) | None => break,
                Some(k) => k,
            };
            d.write(at, &buf[..got]);
            at += got as u64;
        }
        d.truncate(at);
        Some(d)
    }
}

/// Says what the target does, in a replay's `--trace`.
pub fn say(what: std::fmt::Arguments) {
    if crate::machine::ECHO_TRACE.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("[{:>12}] -- {}", crate::machine::sched::now() / 1000, what);
    }
}

/// One operation of the input's on the filesystem.
pub fn step(f: &mut Fs, r: &mut Input, block: u64) {
    /* A file of several names: what one of them is given, every one has. */
    let before = f.model.linked_contents();
    step_once(f, r, block);
    f.model.propagate_changed(&before);
}

/// An image's chunk, in blocks: a few now and then the kernel's own (0).
pub fn chunk(r: &mut Input) -> u64 {
    if r.chance(8) { 0 } else { 1 << r.below(7) }
}

fn step_once(f: &mut Fs, r: &mut Input, block: u64) {
    let open = f.model.open.len() as u64;
    let pick_open = |r: &mut Input| r.below(open.max(1)) as usize;
    let held = f.images.len() as u64;
    let pick_held = |r: &mut Input| r.below(held.max(1)) as usize;
    match r.u8() % 23 {
        /* A disk's image: held, read and written, synced and let go of --
         * and everything above tried on it meanwhile. */
        20 => {
            let p = path(r, &f.model);
            if f.images.len() < 4 {
                let write = !r.chance(4);
                let chunk = chunk(r);
                f.image_open(&p, write, chunk);
            }
        }
        21 | 22 if held != 0 => {
            let i = pick_held(r);
            let size = f.model.holds.get(i).map_or(0, |(p, _)| f.model.size(p));
            match r.u8() % 11 {
                0 => f.image_sync(i),
                1 => f.image_close(i),
                10 => {
                    let at = if r.bool() { 0 } else { offset(r, size, block, f.model.limits.span) };
                    f.image_extent(i, at);
                }
                6 if r.chance(4) => {
                    /* A guest writing its disk on from one end: batches of
                     * whole blocks through the image's queue, each going on
                     * where the last ended -- what has an image grown ahead
                     * of its writes by its own task, and a write meet that
                     * growth still under way. */
                    let mut at = offset(r, size, block, f.model.limits.span) / 4096 * 4096;
                    for _ in 0..r.range(2, 6) {
                        let mut reqs = Vec::new();
                        for _ in 0..r.range(1, 8) {
                            let len = 4096 * r.range(1, QUEUE_PAGES as u64);
                            if at.saturating_add(len) > size {
                                break;
                            }
                            reqs.push(QueueReq::Write(at, crate::input::noise(r.u32(), len as usize)));
                            at += len;
                        }
                        if reqs.is_empty() {
                            break;
                        }
                        f.image_queue_batch(i, &reqs, false);
                    }
                }
                7 if r.chance(128) => {
                    /* A guest's disk's requests through the image's queue */
                    let reqs = queue_batch(r, size, block, f.model.limits.span, None);
                    let close = r.chance(16);
                    f.image_queue_batch(i, &reqs, close);
                }
                8 | 9 => {
                    /* A discard, or a write of zeros, over a few blocks */
                    let at = offset(r, size, block, f.model.limits.span);
                    let len = (length(r) as u64).saturating_mul(1 + r.below(4));
                    let zeroes = if r.bool() { None } else { Some(r.bool()) };
                    /* Where the filesystem gives blocks back -- ext2, on the
                     * target's disk -- now and then with the power cut at
                     * each of the discard's requests. */
                    let cut = f.model.punch_block != 0 && r.chance(8);
                    f.image_discard(i, at, len, zeroes, cut);
                }
                k if r.chance(48) => {
                    /* A vector: what a guest's disk has out at once -- now and
                     * then all of it in one block, sectors apart or on top
                     * of each other. */
                    let n = 2 + r.below(7) as usize;
                    let near = r.bool().then(|| offset(r, size, block, f.model.limits.span));
                    let mut at_len = Vec::new();
                    for _ in 0..n {
                        let (at, len) = match near {
                            Some(base) => (base + 512 * r.below(8), 512 * (1 + r.below(2) as usize)),
                            None => (offset(r, size, block, f.model.limits.span), length(r)),
                        };
                        at_len.push((at, len));
                    }
                    if k % 2 == 0 {
                        f.image_read_vec(i, &at_len);
                    } else {
                        let parts: Vec<(u64, Vec<u8>)> =
                            at_len.iter().map(|&(at, len)| (at, crate::input::noise(r.u32(), len))).collect();
                        f.image_write_vec(i, &parts);
                    }
                }
                k => {
                    let at = offset(r, size, block, f.model.limits.span);
                    let n = length(r);
                    if k % 2 == 0 {
                        f.image_read(i, at, n);
                    } else {
                        let data = crate::input::noise(r.u32(), n);
                        f.image_write(i, at, &data);
                    }
                }
            }
        }
        0 => {
            let p = path(r, &f.model);
            f.stat(&p);
        }
        1 => {
            let p = path(r, &f.model);
            f.list(&p);
        }
        2 | 3 => {
            let p = path(r, &f.model);
            let flags = match r.u8() % 6 {
                0 => OPEN_READ,
                1 => OPEN_WRITE | OPEN_CREATE,
                2 => OPEN_READ | OPEN_WRITE,
                3 => OPEN_APPEND | OPEN_CREATE,
                4 => OPEN_WRITE | OPEN_TRUNCATE,
                _ => r.u8() as usize & 31,
            };
            if f.model.open.len() < 16 {
                f.open(&p, flags);
            }
        }
        4 => {
            let i = pick_open(r);
            f.close(i);
        }
        5 | 6 => {
            let i = pick_open(r);
            let n = length(r);
            f.read(i, n);
        }
        7 | 8 => {
            let i = pick_open(r);
            let n = length(r);
            let data = crate::input::noise(r.u32(), n);
            f.write(i, &data);
        }
        9 => {
            let i = pick_open(r);
            let size = f.model.open.get(i).map_or(0, |(_, o)| f.model.size(&o.path));
            let at = offset(r, size, block, f.model.limits.span);
            f.seek(i, at);
        }
        10 => {
            let i = pick_open(r);
            let size = f.model.open.get(i).map_or(0, |(_, o)| f.model.size(&o.path));
            let at = offset(r, size, block, f.model.limits.span);
            let n = length(r);
            if r.bool() {
                f.read_at(i, at, n);
            } else {
                let data = crate::input::noise(r.u32(), n);
                f.write_within(i, at, &data);
            }
        }
        11 | 12 => {
            let p = path(r, &f.model);
            let dir = r.bool();
            f.create(&p, dir);
        }
        13 => {
            let p = path(r, &f.model);
            f.remove(&p);
        }
        14 if r.bool() => {
            let i = pick_open(r);
            let size = f.model.open.get(i).map_or(0, |(_, o)| f.model.size(&o.path));
            let to = offset(r, size, block, f.model.limits.span);
            f.set_length(i, to);
        }
        14 => {
            let p = path(r, &f.model);
            let size = match f.model.resolve(&p) {
                Res::Node(n) => f.model.size(&n),
                _ => 0,
            };
            let to = offset(r, size, block, f.model.limits.span);
            f.truncate(&p, to);
        }
        15 => {
            let a = path(r, &f.model);
            let b = path(r, &f.model);
            f.rename(&a, &b);
        }
        16 => {
            let p = path(r, &f.model);
            let n = length(r);
            let data = crate::input::noise(r.u32(), n);
            f.write_file(&p, &data);
        }
        17 => f.sync(),
        18 => {
            /* A chain of directories, deep: what a tree a remount must read
             * back looks like at its deepest. */
            let mut p = b"/".to_vec();
            for k in 0..r.range(1, 40) {
                if k > 0 {
                    p.push(b'/');
                }
                p.push(b'd');
                f.create(&p, true);
            }
        }
        19 if r.chance(64) => crate::targets::find::find(f, r),
        _ => f.compare(),
    }
}
