//! ISO 9660 primary volume, single extents and inline Rock Ridge names.
use super::{alloc_bytes, name, u16le, u32le, Emit, Node, Reader, Result, Visit,
            BAD, LIMIT, MAX_DIR, MAX_ENTRIES, MAX_FILE, UNSUPPORTED};

const SECTOR: usize = 2048;

fn number(b: &[u8], at: usize) -> Result<u64> {
    let n = u32le(b, at);
    if b[at + 4..at + 8] != n.to_be_bytes() { return Err(BAD); }
    Ok(u64::from(n))
}

fn extent(b: &[u8], end: u64) -> Result<Node> {
    if b.len() < 34 || b[1] != 0 || b[25] & 0x80 != 0 || b[26] != 0 || b[27] != 0 {
        return Err(UNSUPPORTED);
    }
    let id = number(b, 2)? * SECTOR as u64;
    let len = number(b, 10)?;
    if id + len > end { return Err(BAD); }
    Ok(Node { id, len, dir: b[25] & 2 != 0 })
}

pub(super) fn open(r: &mut Reader<'_>) -> Result<Node> {
    let mut b = [0; 190];
    for i in 16..32 {
        r.read(i * SECTOR as u64, &mut b)?;
        if &b[1..7] != b"CD001\x01" { break; }
        if b[0] == 255 { break; }
        if b[0] != 1 { continue; }
        if u16le(&b, 128) != SECTOR as u16 || b[130..132] != (SECTOR as u16).to_be_bytes() {
            return Err(UNSUPPORTED);
        }
        let end = number(&b, 80)? * SECTOR as u64;
        if end > r.end || b[156] != 34 { return Err(BAD); }
        r.end = end;
        let root = extent(&b[156..], end)?;
        if !root.dir { return Err(BAD); }
        return Ok(root);
    }
    Err("expected ISO 9660 or SquashFS")
}

fn filename(record: &[u8]) -> Result<Option<&str>> {
    let len = record[32] as usize;
    let raw = record.get(33..33 + len).ok_or(BAD)?;
    if matches!(raw, [0] | [1]) { return Ok(None); }
    let mut extra = record.get((33 + len).next_multiple_of(2)..).ok_or(BAD)?;
    let mut nm = None;
    while extra.len() >= 4 {
        let n = extra[2] as usize;
        if extra[3] != 1 || n < 4 || n > extra.len() { return Err(BAD); }
        match &extra[..2] {
            b"NM" if n > 5 && extra[4] == 0 && nm.is_none() => nm = Some(&extra[5..n]),
            b"NM" | b"CE" | b"SL" | b"CL" | b"RE" => return Ok(None),
            b"ST" => break,
            _ => {}
        }
        extra = &extra[n..];
    }
    if let Some(n) = nm { return name(n).map(Some); }
    let base = raw.strip_suffix(b";1").unwrap_or(raw);
    name(base.strip_suffix(b".").unwrap_or(base)).map(Some)
}

pub(super) fn entries(r: &mut Reader<'_>, node: Node, visit: &mut Visit<'_>) -> Result<()> {
    if node.len > MAX_DIR { return Err(LIMIT); }
    let mut buf = alloc_bytes(SECTOR)?;
    let mut count = 0;
    for offset in (0..node.len).step_by(SECTOR) {
        let len = (node.len - offset).min(SECTOR as u64) as usize;
        r.read(node.id + offset, &mut buf[..len])?;
        let mut bytes = &buf[..len];
        while let Some(&size) = bytes.first() {
            if size == 0 { break; }
            let record = bytes.get(..size as usize).ok_or(BAD)?;
            let child = extent(record, r.end)?;
            if let Some(n) = filename(record)? {
                count += 1;
                if count > MAX_ENTRIES { return Err(LIMIT); }
                visit(n, child)?;
            }
            bytes = &bytes[record.len()..];
        }
    }
    Ok(())
}

pub(super) fn extract(r: &mut Reader<'_>, node: Node, emit: &mut Emit<'_>) -> Result<u64> {
    if node.len > MAX_FILE { return Err(LIMIT); }
    let mut buf = alloc_bytes(crate::CHUNK)?;
    for pos in (0..node.len).step_by(crate::CHUNK) {
        let n = (node.len - pos).min(buf.len() as u64) as usize;
        r.read(node.id + pos, &mut buf[..n])?;
        emit(&buf[..n])?;
    }
    Ok(node.len)
}
