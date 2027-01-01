//! Group reads must cross a Raft read barrier. Keep the group UUID across retries.
use super::*;
use api::Api;
use config::Context;
use inventory::{member, method, parallel, target};

pub mod route;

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

// Registration is local to the host that owns the physical device.
// Read the confirmed membership and cross-check the returned IDs, even
// on retry after the first response was lost. Never request a wipe.
pub fn add_device(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    a.pop()?;
    a.pop()?;
    let id = a.pop()?;
    let expected_group = a.opt("--group-id")?;
    let expected_member = a.opt("--member")?.map(|s| number(&s)).transpose()?;
    if expected_group.is_some() != expected_member.is_some() {
        return Err("supply both --group-id and --member from the same preview".into());
    }
    if !o.dry && a.need("--confirm")? != id {
        return Err("confirm the exact device ID to register".into());
    }
    a.done()?;
    if ctx.direct || o.wait.is_some() || !nbsmeta::valid_ident(&id) {
        return Err("use nbs device add ID --node NAME --dry-run or --confirm ID".into());
    }
    let host = o
        .node
        .as_deref()
        .ok_or("choose the device owner with --node")?;
    let end = o.deadline();
    let (_, view) = inventory::registry(ctx, o.via.as_deref(), end)?;
    if inventory::member(&view, host)?.at("maintenance") != &V::Bool(false) {
        return Err("device owner in maintenance".into());
    }
    let mut api = inventory::target(ctx, host, &view, end)?;
    let group = read(&mut api, "nbs", expected_group.as_deref())?;
    if group.at("stable") != &V::Bool(true)
        || group.list("holds")?.iter().any(|h| h.text("host") == host)
    {
        return Err("NBS membership is changing or the host is draining".into());
    }
    let gid = group.field("group_id")?;
    let member = uint(&group, "member")?;
    if expected_member.is_some_and(|pin| pin != member) {
        return Err("NBS member changed since preview".into());
    }
    let params =
        obj!("device"=>string(&id),"group_id"=>string(gid),"member"=>group.at("member").clone());
    let check = |v: &V| {
        v.text("id") == id
            && v.text("group_id") == gid
            && v.at("member").as_u64() == Some(member)
            && v.at("size").as_u64().is_some_and(|n| n > 0)
    };
    commands::ready(&mut api, "nbs", "device_check", "read")?;
    let mut result = api.call("nbs", "device_check", &params, "read")?;
    if !check(&result) {
        return Err("invalid NBS device preview".into());
    }
    let change = match result.get("device") {
        Some(V::Null) => true,
        Some(n) if n.as_u64().is_some_and(|id| id > 0) => false,
        _ => return Err("invalid device number".into()),
    };
    if change && !o.dry {
        commands::ready(&mut api, "nbs", "device_register", "action")?;
        let reply = api.call("nbs", "device_register", &params, "action")?;
        if !check(&reply)
            || reply.at("size") != result.at("size")
            || reply.at("device").as_u64().is_none_or(|n| n == 0)
        {
            return Err(Error(
                4,
                "unconfirmed registration, check nbs device list".into(),
            ));
        }
        result = reply;
    }
    result.put("host", string(host))?;
    result.put("change", V::Bool(change))?;
    result.put("dry_run", V::Bool(o.dry))?;
    commands::show(result)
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
