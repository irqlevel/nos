//! The shared alias reservation precedes bootstrap. An interrupted restore
//! leaves a durable cursor and keeps the new target unavailable to readers.
use super::*;
use alloc::{format, vec};

// Keep desired state separate from user/ (including application restore)
// and the bounded history of completed operations. A worker checks its
// lease and the reviewed version together before each repair.
pub(super) fn intent(state: &rdb::State, p: &mut Params) -> ResultOf<Transaction> {
    let id = p.str("id", 64)?;
    if codec::unhex::<32>(id).is_none() || id.bytes().any(|c| c.is_ascii_uppercase()) {
        return Err(bad("invalid resource id"));
    }
    let key = format!("intents/{}", id).into_bytes();
    let expected = p.uint("expected", 0, u64::MAX)?;
    let mut compare = vec![Compare::Modified(key.clone(), expected)];
    let success = match p.str("action", 10)? {
        "put" => {
            let value = p.any("value", rdb::VALUE_MAX)?;
            let doc = mgmtwire::json::parse(value.as_bytes(), &Limits::PARAMS)
                .map_err(|_| bad("invalid resource intent"))?;
            if doc.get("id").and_then(Value::as_str) != Some(id)
                || !matches!(doc.get("mode").and_then(Value::as_str), Some("observe" | "enforce"))
                || doc.get("manifest").and_then(Value::as_str).is_none_or(str::is_empty) {
                return Err(bad("invalid resource intent"));
            }
            vec![Mutation::Put(key, value.as_bytes().to_vec())]
        }
        "forget" if expected != 0 => vec![Mutation::Delete(key)],
        "authorize" if expected != 0 => {
            let epoch = p.uint("controller_epoch", 1, u64::MAX)?;
            compare.push(Compare::Created(b"leases/nosctl-controller".to_vec(), epoch));
            Vec::new()
        }
        _ => return Err(bad("expected put, forget or authorize at a reviewed version")),
    };
    Ok(Transaction { db: state.id(), compare, success, failure: Vec::new() })
}

pub(super) fn catalog(state: &rdb::State, p: &mut Params) -> ResultOf<Transaction> {
    let alias = p.str("database", NAME_MAX)?;
    let host = p.str("host", members::NAME_MAX)?;
    let node = p.uint("node", 1, u64::MAX)?;
    let cluster = p.str("cluster_id", 32)?;
    if !members::valid_name(alias) || !members::valid_name(host) || alias == "control" {
        return Err(bad("invalid application alias or bootstrap host"));
    }
    available(host, Some((cluster, node)))?;
    let key = format!("catalog/{}", alias).into_bytes();
    let expected = p.uint("expected", 0, u64::MAX)?;
    let mut value = format!("{}:{}:", host, node);
    if expected != 0 {
        let id = p.str("database_id", 32)?;
        if codec::unhex::<16>(id).is_none_or(|id| id == [0;16])
            || !state.get(&key).is_some_and(|e| e.modified == expected && e.value.as_ref() == value.as_bytes()) {
            return Err(conflict("alias has another owner or is already published"));
        }
        value.push_str(id);
    }
    Ok(Transaction { db: state.id(), compare: vec![Compare::Modified(key.clone(), expected)],
                     success: vec![Mutation::Put(key, value.into_bytes())], failure: Vec::new() })
}

fn unhex(data: &str) -> ResultOf<Vec<u8>> {
    if data.len() > rdb::VALUE_MAX * 2 || data.len() % 2 != 0 || !data.is_ascii() {
        return Err(bad("bad restore data"));
    }
    (0..data.len()).step_by(2).map(|i| u8::from_str_radix(&data[i..i+2],16)
        .map_err(|_| bad("bad restore digit"))).collect()
}

pub(super) fn restore(state: &rdb::State, p: &mut Params) -> ResultOf<Transaction> {
    let digest = p.str("digest", 64)?;
    let source = p.str("source",32)?;
    if codec::unhex::<32>(digest).is_none() || codec::unhex::<16>(source).is_none_or(|id| id == state.id()) {
        return Err(bad("expected snapshot checksum and a fresh destination UUID"));
    }
    let count = p.uint("count",1,rdb::KEYS_MAX as u64)?;
    let offset = p.uint("offset",0,count - 1)?;
    let keys = p.list("keys",rdb::OPS_MAX - 1)?;
    let values = p.list("hex_rows",rdb::OPS_MAX - 1)?;
    let next = offset + keys.len() as u64;
    let marker = rdb::replica::RESTORING.to_vec();
    let tag = |at| format!("{}:{}:{}:{}",source,digest,count,at);
    if keys.is_empty() || keys.len() != values.len() || next > count {
        return Err(bad("invalid restore batch"));
    }
    if offset == 0 {
        if state.revision() != 0 || state.keys() != 0 { return Err(conflict("restore needs a fresh target")); }
    } else if !state.get(&marker).is_some_and(|e| e.value.as_ref() == tag(offset).as_bytes()) {
        return Err(conflict("different snapshot or restore cursor"));
    }
    let mut success = Vec::new();
    for (key,value) in keys.iter().zip(values) {
        let k = key.as_str().ok_or_else(|| bad("missing backup key"))?;
        if !k.starts_with("user/") || k.len() > rdb::KEY_MAX || k.chars().any(char::is_control)
            || state.get(k.as_bytes()).is_some() { return Err(bad("duplicate or invalid backup key")); }
        let bytes = unhex(value.as_str().ok_or_else(|| bad("missing value"))?)?;
        success.push(Mutation::Put(k.as_bytes().to_vec(), bytes));
    }
    success.push(if next == count { Mutation::Delete(marker) }
                 else { Mutation::Put(marker, tag(next).into_bytes()) });
    Ok(Transaction { db: state.id(), compare: vec![Compare::Revision(state.revision())], success, failure: Vec::new() })
}
