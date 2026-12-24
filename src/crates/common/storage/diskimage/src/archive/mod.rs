//! Read individual files from nos release images. No mount, recursive
//! extraction, link following or output names taken from an image.
mod iso;
mod squash;

use alloc::vec::Vec;
use crate::{buffer, Source};

pub type Result<T> = core::result::Result<T, &'static str>;
const BAD: &str = "invalid or truncated image";
const UNSUPPORTED: &str = "unsupported image feature";
const OOM: &str = "no memory for image";
const LIMIT: &str = "image exceeds reader limits";
const MAX_DIR: u64 = 4 << 20;
const MAX_FILE: u64 = 512 << 20;
const MAX_ENTRIES: usize = 16384;

type Visit<'a> = dyn FnMut(&str, Node) -> Result<()> + 'a;
type Emit<'a> = dyn FnMut(&[u8]) -> Result<()> + 'a;

fn alloc_bytes(len: usize) -> Result<Vec<u8>> {
    buffer(len).ok_or(OOM)
}

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from(u16le(b, at)) | u32::from(u16le(b, at + 2)) << 16
}
fn u64le(b: &[u8], at: usize) -> u64 {
    u64::from(u32le(b, at)) | u64::from(u32le(b, at + 4)) << 32
}

fn name(raw: &[u8]) -> Result<&str> {
    let n = core::str::from_utf8(raw).map_err(|_| BAD)?;
    if matches!(n, "" | "." | "..") || n.len() > 256 || n.contains('/') || n.chars().any(char::is_control) {
        return Err("invalid image path");
    }
    Ok(n)
}

struct Reader<'a> {
    src: &'a mut dyn Source<Error = &'static str>,
    end: u64,
}

impl Reader<'_> {
    fn read(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
        if pos > self.end || buf.len() as u64 > self.end - pos { return Err(BAD); }
        self.src.read_at(pos, buf)
    }
}

#[derive(Clone, Copy)]
struct Node {
    id: u64, // ISO byte offset or SquashFS inode reference
    len: u64, // ISO extent length
    dir: bool,
}

enum Format {
    Iso,
    Squash(squash::Super),
}

pub struct Image<'a> {
    reader: Reader<'a>,
    format: Format,
    root: Node,
}

impl<'a> Image<'a> {
    pub fn open(src: &'a mut dyn Source<Error = &'static str>) -> Result<Self> {
        let end = src.len();
        if end > i64::MAX as u64 { return Err(LIMIT); }
        let mut reader = Reader { src, end };
        let mut header = [0; 96];
        reader.read(0, &mut header)?;
        let (format, root) = if &header[..4] == b"hsqs" {
            let (fs, root) = squash::Super::open(&mut reader, &header)?;
            (Format::Squash(fs), root)
        } else {
            (Format::Iso, iso::open(&mut reader)?)
        };
        Ok(Self { reader, format, root })
    }

    fn entries(&mut self, node: Node, visit: &mut Visit<'_>) -> Result<()> {
        if !node.dir { return Err("expected a directory"); }
        match &self.format {
            Format::Iso => iso::entries(&mut self.reader, node, visit),
            Format::Squash(fs) => fs.entries(&mut self.reader, node, visit),
        }
    }

    fn lookup(&mut self, path: &str) -> Result<Node> {
        let mut node = self.root;
        for (i, part) in path.split('/').filter(|p| !p.is_empty()).enumerate() {
            if i >= 32 { return Err(LIMIT); }
            name(part.as_bytes())?;
            let mut found = None;
            self.entries(node, &mut |n, child| {
                if n == part && found.replace(child).is_some() { return Err("ambiguous image path"); }
                Ok(())
            })?;
            node = found.ok_or("path not found in image")?;
        }
        Ok(node)
    }

    pub fn list(&mut self, path: &str, mut visit: impl FnMut(&str, bool) -> Result<()>) -> Result<()> {
        let node = self.lookup(path)?;
        self.entries(node, &mut |name, child| visit(name, child.dir))
    }

    pub fn extract(&mut self, path: &str, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<u64> {
        let node = self.lookup(path)?;
        if node.dir { return Err("expected a regular file"); }
        match &self.format {
            Format::Iso => iso::extract(&mut self.reader, node, &mut emit),
            Format::Squash(fs) => fs.extract(&mut self.reader, node, &mut emit),
        }
    }
}
