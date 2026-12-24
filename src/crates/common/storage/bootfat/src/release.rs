//! The bounded system manifest in a nos SquashFS. An archive name is
//! never used as a destination unless it belongs to this closed set.
use alloc::vec::Vec;
use super::{Result, SLOT_BYTES, state::Release};

pub const MAX_BYTES: usize = 32768;
pub const KERNEL: &str = "/boot/kernel64.elf";
const REQUIRED: &[&str] = &[
    KERNEL, "/VERSION", "/lib/modules/sshd.ko", "/lib/modules/edit.ko", "/lib/hvboot",
    "/lib/CLOUDHV.fd", "/lib/licenses/CLOUDHV", "/lib/licenses/CRYPTOGAMS",
    "/lib/licenses/MLX4", "/lib/licenses/MLX4-NOTICE", "/lib/licenses/MLX5", "/lib/licenses/MLX5-NOTICE",
];
const BAD: &str = "invalid system manifest";

pub struct Manifest<'a> {
    pub version: Release,
    pub revision: &'a str,
    pub abi: &'a str,
    pub entries: Vec<Entry<'a>>,
    pub total: usize,
}

pub struct Entry<'a> {
    pub path: &'a str,
    pub bytes: usize,
    pub descriptor: usize,
    pub sha: [u8; 32],
}

pub fn digest(text: &str) -> Result<[u8; 32]> {
    if text.len() != 64 || !text.as_bytes().iter().all(u8::is_ascii_hexdigit) { return Err("invalid SHA-256"); }
    let mut sha = [0; 32];
    for (i, dst) in sha.iter_mut().enumerate() {
        *dst = u8::from_str_radix(&text[i*2..i*2+2], 16).map_err(|_| "invalid SHA-256")?;
    }
    Ok(sha)
}

impl Entry<'_> {
    pub fn module(&self) -> Option<&str> {
        self.path.strip_prefix("/lib/modules/")?.strip_suffix(".ko")
    }

    fn validate(&self) -> Result<()> {
        if self.bytes == 0 || self.bytes > SLOT_BYTES { return Err(BAD); }
        if let Some(name) = self.module() {
            if name.is_empty() || name.len() > 31 || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                || self.bytes > 16 * 1024 * 1024 || self.descriptor < 64
                || self.descriptor.checked_add(128).is_none_or(|n| n > self.bytes) { return Err(BAD); }
        } else if self.descriptor != 0 || (!REQUIRED.contains(&self.path) && self.path != "/lib/panel/bundle")
            || (self.path == "/VERSION" && self.bytes > 1024) { return Err(BAD); }
        Ok(())
    }

    pub fn check_module(&self, header: &[u8], info: &[u8], abi: &str) -> Result<()> {
        let name = self.module().ok_or(BAD)?.as_bytes();
        if header.get(..7) != Some(b"\x7fELF\x02\x01\x01") || header.get(16..20) != Some(b"\x03\0\x3e\0")
            || info.len() != 128 || &info[..8] != b"NOSM\x03\0\0\0" || &info[8..72] != abi.as_bytes()
            || info[72..104].split(|&c| c == 0).next() != Some(name) {
            return Err("wrong module architecture, descriptor or ABI");
        }
        Ok(())
    }
}

impl<'a> Manifest<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() > MAX_BYTES || !bytes.is_ascii() { return Err(BAD); }
        let mut lines = core::str::from_utf8(bytes).map_err(|_| BAD)?.lines();
        let mut header = lines.next().ok_or(BAD)?.split(' ');
        if header.next() != Some("nos-system-1") || header.next() != Some("x86_64") {
            return Err("unsupported system image or architecture");
        }
        let version = Release::parse(header.next().ok_or(BAD)?)?;
        let revision = header.next().ok_or(BAD)?;
        let abi = header.next().ok_or(BAD)?;
        digest(abi)?;
        if header.next().is_some() || revision.is_empty() || revision.len() > 72
            || !revision.bytes().all(|b| b.is_ascii_graphic()) { return Err(BAD); }
        let mut entries: Vec<Entry<'_>> = Vec::new();
        let mut total = 0usize;
        for line in lines {
            let mut fields = line.split(' ');
            let item = Entry {
                sha: digest(fields.next().ok_or(BAD)?)?,
                bytes: fields.next().ok_or(BAD)?.parse().map_err(|_| BAD)?,
                descriptor: fields.next().ok_or(BAD)?.parse().map_err(|_| BAD)?,
                path: fields.next().ok_or(BAD)?,
            };
            item.validate()?;
            if fields.next().is_some() || entries.len() >= 192 || entries.iter().any(|e| e.path == item.path) {
                return Err(BAD);
            }
            total = total.checked_add(item.bytes).filter(|n| *n <= 512 << 20).ok_or(BAD)?;
            entries.try_reserve(1).map_err(|_| "out of memory")?;
            entries.push(item);
        }
        if !REQUIRED.iter().all(|p| entries.iter().any(|e| e.path == *p)) {
            return Err("incomplete system manifest");
        }
        Ok(Self { version, revision, abi, entries, total })
    }
}
