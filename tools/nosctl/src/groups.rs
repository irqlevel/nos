//! Group reads must cross a Raft read barrier. Keep the group UUID across retries.
use super::*;
use api::Api;
use config::Context;
use inventory::{member, method, parallel, target};

pub fn uint(v: &V, k: &str) -> Result<u64> {
    v.at(k)
        .as_u64()
        .ok_or_else(|| format!("missing number {k}").into())
}

pub fn read(api: &mut Api, p: &str, expected: Option<&str>) -> Result<V> {
    let v = api.call(p, "inventory", &obj!(), "read")?;
    let id = v.field("group_id")?;
    let local = uint(&v, "member")?;
    if v.at("confirmed") != &V::Bool(true)
        || uint(&v, "applied")? == 0
        || expected.is_some_and(|want| want != id)
        || !v
            .list("hosts")?
            .iter()
            .any(|h| h.text("host") == api.name && h.at("member").as_u64() == Some(local))
    {
        return Err(format!("unconfirmed or different {p} group on {}", api.name).into());
    }
    Ok(v)
}

// New log entry types require matching decoders on every member, including learners.
pub fn compatible(
    ctx: &Context,
    view: &V,
    group: &V,
    p: &str,
    action: &str,
    end: Instant,
) -> Result<()> {
    for result in parallel(group.list("hosts")?, |h| {
        let name = h.field("host")?;
        let mut api = target(ctx, name, view, end)?;
        if method(&api.get("/v1/providers")?, p, action)? != "action" {
            return Err(format!("upgrade {p} on {name} first").into());
        }
        let peer = read(&mut api, p, Some(group.field("group_id")?))?;
        if uint(&peer, "member")? != uint(h, "member")? {
            return Err("group member changed".into());
        }
        Ok(())
    }) {
        result?;
    }
    Ok(())
}

pub fn identity(view: &V, name: &str) -> Result<V> {
    let h = member(view, name)?;
    if h.at("moving_to") != &V::Null {
        return Err(format!("{name} is rotating keys").into());
    }
    Ok(
        obj!("name"=>string(name),"node"=>V::Int(uint(h,"node")?.into()),"key"=>string(h.field("key")?)),
    )
}
pub fn verify(view: &V, pin: &V) -> Result<()> {
    if identity(view, pin.field("name")?)? != *pin {
        return Err("registry identity changed".into());
    }
    Ok(())
}
pub fn volume(api: &mut Api, name: &str) -> Result<V> {
    let row = api.call(
        "nbs",
        "volume",
        &obj!("name"=>string(name),"confirmed"=>V::Bool(true)),
        "read",
    )?;
    if row.field("name")? != name || uint(&row, "volume")? == 0 {
        return Err("volume identity mismatch".into());
    }
    Ok(row)
}
