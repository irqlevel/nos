//! Pinned RDB routing and the user KV interface. A bound control database
//! is mandatory for every journal write until the context is changed.
use super::*;
use api::Api;
use config::Context;
use inventory::{registry, target};

pub fn status(api: &mut Api, name: &str, expected: Option<&str>) -> Result<V> {
    let v = api.call("rdb", "status", &obj!("name"=>string(name)), "read")?;
    let id = v.field("group_id")?;
    config::check_hex(id, 32)?;
    let local = groups::uint(&v, "member")?;
    if v.at("confirmed") != &V::Bool(true)
        || v.text("name") != name
        || expected.is_some_and(|pin| pin != id)
        || !v
            .list("hosts")?
            .iter()
            .any(|h| h.text("host") == api.name && h.at("member").as_u64() == Some(local))
    {
        return Err("unconfirmed or different RDB instance".into());
    }
    Ok(v)
}

pub fn control(ctx: &Context) -> Result<Api> {
    let end = Instant::now() + ctx.timeout;
    let (_, view) = registry(ctx, None, end)?;
    let mut why = String::new();
    for h in ctx
        .hosts
        .values()
        .filter(|h| h.name == ctx.control_seed)
        .chain(
            ctx.hosts
                .values()
                .filter(|h| h.name != ctx.control_seed && h.seed),
        )
    {
        let until = end.min(Instant::now() + Duration::from_secs(5));
        match target(ctx, &h.name, &view, until).and_then(|mut api| {
            status(&mut api, "control", Some(&ctx.control))?;
            api.io.get_mut().sock.until = end;
            Ok(api)
        }) {
            Ok(api) => return Ok(api),
            Err(e) => why = e.1,
        }
    }
    Err(format!("bound control database unavailable ({why})").into())
}

pub fn params(ctx: &Context) -> V {
    obj!("name"=>string("control"),"group_id"=>string(&ctx.control))
}

pub fn scan(api: &mut Api, base: &V, prefix: &str) -> Result<Vec<V>> {
    let mut out = vec![];
    let mut revision = None;
    let mut after = String::new();
    let mut bytes = 0;
    loop {
        let mut p = base.clone();
        if !prefix.is_empty() {
            p.put("prefix", string(prefix))?
        }
        if let Some(r) = revision {
            p.put("after", string(&after))?;
            p.put("revision", V::Int(r))?;
        }
        let page = api.call("rdb", "scan", &p, "read")?;
        let current = i128::from(groups::uint(&page, "revision")?);
        if revision.is_some_and(|r| r != current) {
            return Err("RDB scan changed revision".into());
        }
        revision = Some(current);
        let rows = page.list("entries")?;
        for entry in rows {
            let k = entry.field("key")?;
            if !k.starts_with(prefix) || k <= after.as_str() {
                return Err("invalid RDB page".into());
            }
            bytes += entry.json().len();
            if bytes > 32 * 1024 * 1024 || out.len() >= 65536 {
                return Err("RDB listing too large, narrow the prefix".into());
            }
            after = k.into();
            out.push(entry.clone());
        }
        match page.at("more").as_bool() {
            Some(false) => return Ok(out),
            Some(true) if !rows.is_empty() => {}
            _ => return Err("invalid RDB cursor".into()),
        }
    }
}

pub fn current(api: &mut Api, base: &V, key: &str) -> Result<Option<V>> {
    let mut body = base.clone();
    body.put("key", string(key))?;
    let page = api.call("rdb", "get", &body, "read")?;
    match page.list("entries")? {
        [] => Ok(None),
        [row] if row.text("key") == key => Ok(Some(row.clone())),
        _ => Err("wrong RDB key".into()),
    }
}

pub fn checkpoint(ctx: &Context, id: u64) -> Result<(V, u64)> {
    let mut api = control(ctx)?;
    let entry = current(&mut api, &params(ctx), &format!("operations/{id}"))?
        .ok_or("operation not found")?;
    let value = parse(entry.field("value")?.as_bytes(), &Limits::PARAMS)?;
    Ok((value, groups::uint(&entry, "modified")?))
}

fn provision(ctx: &Context, o: &Options, name: &str, nodes: &str, end: Instant) -> Result<()> {
    let hosts = nodes.split(',').collect::<Vec<_>>();
    if hosts.len() > 16
        || hosts
            .iter()
            .enumerate()
            .any(|(i, h)| h.is_empty() || hosts[..i].contains(h))
    {
        return Err("select 1..16 distinct database members".into());
    }
    if o.wait == Some(false) {
        return Err("provisioning requires waiting for each member".into());
    }
    let first = hosts[0];
    if o.via.as_deref().is_some_and(|s| s != first) {
        return Err("choose the first node as --via".into());
    }
    let (mut owner, view) = registry(ctx, Some(first), end)?;
    // Refuse to bootstrap a second database on another member during a
    // retry. Each node must have explicitly provisioned the requested slot.
    let mut existing = None;
    for &host in &hosts {
        if inventory::member(&view, host)?.at("maintenance") != &V::Bool(false) {
            return Err(format!("{host} is in maintenance").into());
        }
        let mut api = target(ctx, host, &view, end)?;
        commands::ready(&mut api, "rdb", "member_add", "job")?;
        let slots = api.call("rdb", "list", &obj!(), "read")?;
        let slot = slots
            .list("databases")?
            .iter()
            .find(|d| d.text("name") == name)
            .ok_or_else(|| format!("{host} has no RDB slot {name}"))?;
        if slot.at("stopped") != &V::Bool(false) {
            return Err(format!("stopped RDB slot on {host}").into());
        }
        match slot.at("member").as_bool() {
            Some(true) => {
                let id = slot.field("group_id")?;
                if host == first {
                    existing = Some(id.to_owned())
                }
                if existing.as_deref() != Some(id) {
                    return Err("different or orphaned RDB group".into());
                }
            }
            Some(false) => {}
            None => return Err("unknown RDB membership".into()),
        }
    }
    if name == "control"
        && !ctx.control.is_empty()
        && existing.as_deref() != Some(ctx.control.as_str())
    {
        return Err("context already bound to another control database".into());
    }
    if o.dry {
        return commands::show(
            obj!("name"=>string(name),"nodes"=>string(nodes),"bootstrap"=>V::Bool(existing.is_none())),
        );
    }
    let id = match existing {
        Some(id) => id,
        None => {
            commands::ready(&mut owner, "rdb", "init", "action")?;
            owner
                .call("rdb", "init", &obj!("name"=>string(name)), "action")?
                .field("group_id")?
                .to_owned()
        }
    };
    eprintln!("database {name} {id} on {first}");
    for &host in &hosts[1..] {
        let mut sent = false;
        loop {
            let g = status(&mut owner, name, Some(&id))?;
            if g.at("stable") == &V::Bool(true) {
                if let Some(h) = g.list("hosts")?.iter().find(|v| v.text("host") == host) {
                    let mut peer = target(ctx, host, &view, end)?;
                    if let Ok(remote) = status(&mut peer, name, Some(&id)) {
                        if remote.at("member") == h.at("member")
                            && remote.at("stable") == &V::Bool(true)
                        {
                            break;
                        }
                    }
                } else if !sent {
                    let body =
                        obj!("name"=>string(name),"host"=>string(host),"group_id"=>string(&id));
                    commands::job(&mut owner, "rdb", "member_add", &body, true, false)?;
                    sent = true;
                }
            }
            if Instant::now() + Duration::from_millis(300) >= end {
                return Err(Error(4, format!("check {name} membership before retrying")));
            }
            std::thread::sleep(Duration::from_millis(300))
        }
    }
    commands::show(status(&mut owner, name, Some(&id))?)
}

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    if ctx.direct || o.node.is_some() {
        return Err("use a cluster context and --via MEMBER".into());
    }
    let end = o.deadline();
    let verb = a.pop()?;
    if verb == "create" {
        if let Some(nodes) = a.opt("--nodes")? {
            let name = a.pop()?;
            a.done()?;
            return provision(ctx, o, label(&name)?, &nodes, end);
        }
    }
    let (mut api, view) = registry(ctx, o.via.as_deref(), end)?;
    if verb == "list" {
        a.done()?;
        return commands::show(api.call("rdb", "list", &obj!(), "read")?);
    }
    let verb = if verb == "member" {
        format!("member_{}", a.pop()?)
    } else {
        verb
    };
    let name = a.pop()?;
    label(&name)?;
    let mut p = obj!("name"=>string(&name));
    if matches!(verb.as_str(), "init" | "create") {
        a.done()?;
        if name == "control" && !ctx.control.is_empty() {
            return Err("context already bound to control".into());
        }
        commands::ready(&mut api, "rdb", "init", "action")?;
        if o.dry {
            return commands::show(p);
        }
        let result = api.call("rdb", "init", &p, "action")?;
        return commands::show(result);
    }
    let expected = (name == "control" && !ctx.control.is_empty()).then_some(ctx.control.as_str());
    let state = status(&mut api, &name, expected)?;
    p.put("group_id", state.at("group_id").clone())?;
    if verb == "status" {
        a.done()?;
        return commands::show(state);
    }
    if verb == "scan" || verb == "list-keys" {
        let prefix = a.opt("--prefix")?.unwrap_or_else(|| "user/".into());
        a.done()?;
        let entries = scan(&mut api, &p, &prefix)?;
        return commands::show(obj!("entries"=>V::List(entries)));
    }
    match verb.as_str() {
        "member_add" | "member_remove" => {
            let host = a.pop()?;
            let h = inventory::member(&view, &host)?;
            target(ctx, &host, &view, end)?;
            p.put("host", string(&host))?;
            if state.at("stable") != &V::Bool(true) {
                return Err("RDB membership is changing".into());
            }
            if verb == "member_remove" {
                if !o.dry && a.need("--confirm")? != host {
                    return Err("confirmation must match the host".into());
                }
                let old = state
                    .list("hosts")?
                    .iter()
                    .find(|h| h.text("host") == host)
                    .ok_or("not a member")?;
                if !state
                    .list("hosts")?
                    .iter()
                    .any(|h| h.text("host") != host && h.text("vote") == "voter")
                {
                    return Err("last voter".into());
                }
                p.put("member", old.at("member").clone())?;
            } else if h.at("maintenance") != &V::Bool(false) {
                return Err("target in maintenance".into());
            }
        }
        "get" | "put" | "delete" => {
            let key = a.pop()?;
            let entry = current(&mut api, &p, &key)?;
            if verb == "get" {
                a.done()?;
                return commands::show(entry.ok_or("key not found")?);
            }
            if !key.starts_with("user/") {
                return Err("write keys under user/".into());
            }
            if verb == "put" {
                p.put("value", string(a.pop()?))?
            } else if !o.dry && a.need("--confirm")? != key {
                return Err("confirmation must match the key".into());
            }
            let expected = match a.opt("--expected")? {
                Some(s) => number(&s)?,
                None => entry
                    .as_ref()
                    .map_or(Ok(0), |e| groups::uint(e, "modified"))?,
            };
            p.put("key", string(key))?;
            p.put("expected", V::Int(expected.into()))?;
        }
        "txn" => {
            let bytes = std::fs::read(a.need("-f")?)?;
            let v = parse(&bytes, &Limits::PARAMS)?;
            p.put("program", string(v.json()))?;
        }
        _ => return Err("unknown db command".into()),
    }
    a.done()?;
    let kind = if verb == "member_add" {
        "job"
    } else {
        "action"
    };
    commands::ready(&mut api, "rdb", &verb, kind)?;
    if o.dry {
        return commands::show(p);
    }
    let result = if kind == "job" {
        commands::job(&mut api, "rdb", &verb, &p, o.wait.unwrap_or(true), false)?
    } else {
        api.call("rdb", &verb, &p, kind)?
    };
    commands::show(result)
}
