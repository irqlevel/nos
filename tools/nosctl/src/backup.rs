//! Portable snapshots contain the user namespace at a single confirmed
//! revision. A new group gets new revisions. No membership, outstanding
//! lease, shard decision or VM execution authority is copied.
use super::*;
use api::Api;
use groups::uint;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const MAGIC: &[u8] = b"NOSRDB01";
const MAX: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq)]
struct Backup {
    source: [u8; 16],
    revision: u64,
    rows: Vec<(String, Vec<u8>)>,
}

fn bytes(e: &V) -> Result<Vec<u8>> {
    if let Some(s) = e.at("value").as_str() {
        return Ok(s.as_bytes().to_vec());
    }
    let h = e.field("hex")?;
    if h.len() % 2 != 0 || !h.is_ascii() {
        return Err("invalid binary row".into());
    }
    (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16).map_err(|_| "invalid hex".into()))
        .collect()
}

impl Backup {
    fn read(api: &mut Api, params: &V) -> Result<Self> {
        let (rows, revision) = database::scan_at(api, params, "user/")?;
        let source = codec::unhex(params.field("group_id")?).ok_or("invalid group ID")?;
        let rows = rows
            .iter()
            .map(|e| Ok((e.field("key")?.to_owned(), bytes(e)?)))
            .collect::<Result<_>>()?;
        Ok(Self {
            source,
            revision,
            rows,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = codec::Writer::new();
        w.fixed(MAGIC);
        w.fixed(&self.source);
        w.u64(self.revision);
        w.u32(self.rows.len() as u32);
        for (key, value) in &self.rows {
            w.u16(key.len() as u16);
            w.u16(value.len() as u16);
            w.fixed(key.as_bytes());
            w.fixed(value);
        }
        let digest = web::x509::sha256(&w.buf);
        w.fixed(&digest);
        w.buf
    }

    fn decode(b: &[u8]) -> Option<Self> {
        if b.len() > MAX + 68 {
            return None;
        }
        let (data, hash) = b.split_at_checked(b.len().checked_sub(32)?)?;
        if web::x509::sha256(data) != hash {
            return None;
        }
        let mut r = codec::Reader::new(data);
        if r.bytes(MAGIC.len())? != MAGIC {
            return None;
        }
        let source = r.fixed::<16>()?;
        let revision = r.u64()?;
        let count = r.u32()? as usize;
        if count > 65536 || source == [0; 16] || data.len().checked_sub(36)? + 24 * count > MAX {
            return None;
        }
        let mut rows: Vec<(String, Vec<u8>)> = Vec::new();
        for _ in 0..count {
            let k = r.u16()? as usize;
            let v = r.u16()? as usize;
            if k > 256 || v > 8192 {
                return None;
            }
            let key = std::str::from_utf8(r.bytes(k)?).ok()?;
            if !key.starts_with("user/")
                || key.chars().any(char::is_control)
                || rows.last().is_some_and(|(prev, _)| prev.as_str() >= key)
            {
                return None;
            }
            rows.push((key.to_owned(), r.bytes(v)?.to_vec()));
        }
        r.done().then_some(Self {
            source,
            revision,
            rows,
        })
    }
}

fn save(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = dir.join(format!(".nosctl-snapshot-{}", operations::ticket()?));
    let mut out = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        out.write_all(data)?;
        out.sync_all()?;
        std::fs::hard_link(&tmp, path)?;
        Ok(())
    })();
    std::fs::remove_file(tmp)?;
    result?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

pub fn command(api: &mut Api, p: &V, status: &V, op: &str, mut a: Args, o: &Options) -> Result<()> {
    let name = p.field("name")?;
    if op == "snapshot" {
        let path = a.need("--out")?;
        a.done()?;
        let copy = Backup::read(api, p)?;
        let b = copy.encode();
        if Backup::decode(&b).as_ref() != Some(&copy) {
            return Err("snapshot failed validation".into());
        }
        if !o.dry {
            save(Path::new(&path), &b)?;
        }
        return commands::show(
            obj!("snapshot"=>string(path),"revision"=>V::Int(copy.revision.into()),
            "rows"=>V::Int(copy.rows.len() as i128),"source"=>string(codec::hex(&copy.source))),
        );
    }
    let path = a.need("-f")?;
    if !o.dry && a.need("--confirm")? != name {
        return Err("confirm the target database".into());
    }
    a.done()?;
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take((MAX + 69) as u64)
        .read_to_end(&mut data)?;
    let copy = Backup::decode(&data).ok_or("damaged or invalid application snapshot")?;
    let source = codec::hex(&copy.source);
    let digest = codec::hex(&web::x509::sha256(&data));
    let count = copy.rows.len();
    if name == "control" || p.field("group_id")? == source || status.at("stable") != &V::Bool(true)
    {
        return Err("choose a fresh, stable application database".into());
    }
    let mut offset = 0;
    if let Some(marker) = status.at("restoring").as_str() {
        let cursor = marker
            .strip_prefix(&format!("{source}:{digest}:{count}:"))
            .ok_or("different import active")?;
        offset = cursor
            .parse::<usize>()
            .map_err(|_| "invalid import offset")?;
        if offset >= count {
            return Err("restore cursor out of bounds".into());
        }
    } else if uint(status, "revision")? != 0 {
        // A final commit can succeed just before its response is lost.
        if uint(status, "keys")? != count as u64 || Backup::read(api, p)?.rows != copy.rows {
            return Err("target already contains other data".into());
        }
        offset = count;
    }
    if !o.dry {
        commands::ready(api, "rdb", "restore", "action")?;
        while offset < count {
            let mut keys = Vec::new();
            let mut values = Vec::new();
            let mut size = 0;
            for (key, value) in copy.rows.iter().skip(offset).take(63) {
                let n = key.len() * 2 + value.len() * 2 + 32;
                if size + n > 44 * 1024 {
                    break;
                }
                size += n;
                keys.push(string(key));
                values.push(string(codec::hex(value)));
            }
            let mut b = p.clone();
            b.put("source", string(&source))?;
            b.put("digest", string(&digest))?;
            b.put("offset", V::Int(offset as i128))?;
            b.put("count", V::Int(count as i128))?;
            offset += keys.len();
            b.put("keys", V::List(keys))?;
            b.put("hex_rows", V::List(values))?;
            api.io.get_mut().sock.until = o.deadline();
            let ack = api.call("rdb", "restore", &b, "action")?;
            if ack.at("matched") != &V::Bool(true) {
                return Err("restore lost its cursor".into());
            }
        }
        if Backup::read(api, p)?.rows != copy.rows {
            return Err("restore verification failed".into());
        }
    }
    commands::show(
        obj!("source"=>string(source),"group_id"=>p.at("group_id").clone(),
        "rows"=>V::Int(count as i128),"verified"=>V::Bool(!o.dry)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_user_snapshot() {
        let db = Backup {
            source: [3; 16],
            revision: u64::MAX,
            rows: vec![("user/a".into(), vec![0, 255]), ("user/b".into(), vec![])],
        };
        let mut bytes = db.encode();
        assert_eq!(Backup::decode(&bytes), Some(db));
        for n in 0..bytes.len() {
            assert!(Backup::decode(&bytes[..n]).is_none());
        }
        bytes[39] ^= 1;
        assert!(Backup::decode(&bytes).is_none());
    }
}
