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
    let (api, view) = registry(ctx, None, end)?;
    Ok(control_member(ctx, &view, api, end)?.0)
}

fn control_member(ctx: &Context, view: &V, seed: Api, end: Instant) -> Result<(Api, V)> {
    let mut why = String::new();
    let mut seed = Some(seed);
    static LAST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let mut hosts: Vec<_> = ctx
        .hosts
        .values()
        .filter(|h| h.name == ctx.control_seed || h.seed)
        .collect();
    let last = LAST.lock().ok().and_then(|v| v.clone());
    hosts.sort_by_key(|h| (last.as_ref() != Some(&h.name), h.name != ctx.control_seed));
    for (i, h) in hosts.iter().enumerate() {
        let now = Instant::now();
        let budget = end.saturating_duration_since(now) / (hosts.len() - i) as u32;
        let until = now + budget.min(Duration::from_secs(5));
        let mut attempt = || -> Result<_> {
            inventory::member(view, &h.name)?;
            // Registry discovery just verified this session against the
            // very same view. Still require the bound RDB group and membership.
            let mut api = if let Some(mut api) = seed.take_if(|api| api.name == h.name) {
                api.io.get_mut().sock.until = until;
                api
            } else {
                let mut api = Api::connect_candidate(ctx, h, until, i + 1 < hosts.len())?;
                inventory::verify(&mut api, view)?;
                api
            };
            let state = status(&mut api, "control", Some(&ctx.control))?;
            api.io.get_mut().sock.until = end;
            Ok((api, state))
        };
        match attempt() {
            Ok(pair) => {
                if let Ok(mut last) = LAST.lock() {
                    *last = Some(h.name.clone());
                }
                return Ok(pair);
            }
            Err(e) => why = e.1,
        }
    }
    Err(format!("bound control database unavailable ({why})").into())
}

pub fn params(ctx: &Context) -> V {
    obj!("name"=>string("control"),"group_id"=>string(&ctx.control))
}

pub fn scan(api: &mut Api, base: &V, prefix: &str) -> Result<Vec<V>> {
    Ok(scan_at(api, base, prefix)?.0)
}

pub fn scan_at(api: &mut Api, base: &V, prefix: &str) -> Result<(Vec<V>, u64)> {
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
            // Account for decoded data. Escaped text can use six JSON
            // bytes per byte and binary values are returned in hex.
            bytes += k.len() + 128 + entry.text("value").len() + entry.text("hex").len() / 2;
            if bytes > 32 * 1024 * 1024 || out.len() >= 65536 {
                return Err("RDB listing too large, narrow the prefix".into());
            }
            after = k.into();
            out.push(entry.clone());
        }
        match page.at("more").as_bool() {
            Some(false) => return Ok((out, current as u64)),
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
    find_checkpoint(ctx, id)?.ok_or_else(|| "operation not found".into())
}

pub fn find_checkpoint(ctx: &Context, id: u64) -> Result<Option<(V, u64)>> {
    let mut api = control(ctx)?;
    let Some(entry) = current(&mut api, &params(ctx), &format!("operations/{id}"))? else {
        return Ok(None);
    };
    let value = parse(entry.field("value")?.as_bytes(), &Limits::PARAMS)?;
    Ok(Some((value, groups::uint(&entry, "modified")?)))
}

// The control group reserves an alias before anyone initializes its
// first slot. Never overwrite an existing UUID after a lost response.
struct Alias {
    host: String,
    node: u64,
    uuid: Option<String>,
    revision: u64,
}

fn alias(ctx: &Context, name: &str) -> Result<Option<Alias>> {
    if name == "control" || ctx.control.is_empty() {
        return Ok(None);
    }
    let Some(row) = current(&mut control(ctx)?, &params(ctx), &format!("catalog/{name}"))? else {
        return Ok(None);
    };
    let fields = row.field("value")?.split(':').collect::<Vec<_>>();
    let [host, node, id] = fields.as_slice() else {
        return Err("invalid database alias".into());
    };
    let uuid = if id.is_empty() {
        None
    } else {
        config::check_hex(id, 32)?;
        Some((*id).to_owned())
    };
    Ok(Some(Alias {
        host: label(host)?.into(),
        node: number(node)?,
        uuid,
        revision: groups::uint(&row, "modified")?,
    }))
}

fn register(
    ctx: &Context,
    name: &str,
    host: &str,
    node: u64,
    expected: u64,
    id: Option<&str>,
) -> Result<u64> {
    let mut db = control(ctx)?;
    let mut p = params(ctx);
    p.put("database", string(name))?;
    p.put("host", string(host))?;
    p.put("node", V::Int(node.into()))?;
    p.put("cluster_id", string(&ctx.cluster))?;
    p.put("expected", V::Int(expected.into()))?;
    if let Some(uuid) = id {
        p.put("database_id", string(uuid))?;
    }
    let v = db.call("rdb", "catalog", &p, "action")?;
    if v.at("matched") != &V::Bool(true) || groups::uint(&v, "changed")? != 1 {
        return Err("catalog reservation changed".into());
    }
    groups::uint(&v, "revision")
}

fn discover(ctx: &Context, view: &V, name: &str, pin: &Alias, end: Instant) -> Result<(Api, V)> {
    let id = pin
        .uuid
        .as_deref()
        .ok_or("provisioning pending, retry db create with the original first host")?;
    for host in std::iter::once(&pin.host).chain(ctx.hosts.keys().filter(|h| *h != &pin.host)) {
        let until = end.min(Instant::now() + Duration::from_secs(3));
        if let Ok(mut api) = target(ctx, host, view, until) {
            if let Ok(v) = status(&mut api, name, Some(id)) {
                api.io.get_mut().sock.until = end;
                return Ok((api, v));
            }
        }
        if Instant::now() >= end {
            break;
        }
    }
    Err("no confirmed replica for the catalog UUID".into())
}

pub fn check_slot(api: &mut Api, name: &str, first: bool) -> Result<V> {
    let slots = api.call("rdb", "list", &obj!(), "read")?;
    let host = &api.name;
    let slot = slots
        .list("databases")?
        .iter()
        .find(|d| d.text("name") == name)
        .ok_or_else(|| format!("{host} has no RDB slot {name}"))?;
    if slot
        .at("snapshot_limit")
        .as_u64()
        .zip(slot.at("snapshot_required").as_u64())
        .is_some_and(|(limit, need)| limit < need)
    {
        return Err(format!("insufficient RDB snapshot capacity on {host}").into());
    }
    if first && slot.at("joining") == &V::Bool(true) {
        return Err("choose an initialized member first".into());
    }
    if slot.at("stopped") != &V::Bool(false) {
        return Err(format!("stopped RDB slot on {host}").into());
    }
    Ok(slot.clone())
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
        let slot = check_slot(&mut api, name, host == first)?;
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
    let node = groups::uint(inventory::member(&view, first)?, "node")?;
    let pending = if name != "control" && !ctx.control.is_empty() {
        match alias(ctx, name)? {
            Some(pin) if pin.uuid.is_some() => {
                if pin.uuid != existing {
                    return Err("catalog UUID differs from bootstrap slot".into());
                }
                None
            }
            Some(pin) if pin.host == first && pin.node == node => Some(pin.revision),
            Some(_) => return Err("another bootstrap host owns this alias".into()),
            None if o.dry => None,
            None => Some(register(ctx, name, first, node, 0, None)?),
        }
    } else {
        None
    };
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
    if let Some(rev) = pending {
        status(&mut owner, name, Some(&id))?;
        register(ctx, name, first, node, rev, Some(&id))?;
    }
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

/// A single confirmed page. The cursor is advanced only after the entire
/// page has passed validation and been delivered to the consumer.
pub fn watch(api: &mut Api, base: &V, prefix: &str, after: u64) -> Result<(V, u64, bool)> {
    let mut p = base.clone();
    if !prefix.is_empty() {
        p.put("prefix", string(prefix))?;
    }
    p.put("after", V::Int(after.into()))?;
    let page = api.call("rdb", "watch", &p, "read")?;
    let next = groups::uint(&page, "revision")?;
    let more = page
        .at("more")
        .as_bool()
        .ok_or("missing watch continuation")?;
    let mut last = after;
    for batch in page.list("batches")? {
        let rev = groups::uint(batch, "revision")?;
        if rev <= last || rev > next || batch.list("changes")?.is_empty() {
            return Err("invalid watch batch".into());
        }
        for change in batch.list("changes")? {
            if !change.field("key")?.starts_with(prefix) || change.at("deleted").as_bool().is_none()
            {
                return Err("invalid watch change".into());
            }
        }
        last = rev;
    }
    if next < after || (more && last == after) {
        return Err("invalid watch cursor".into());
    }
    Ok((page, next, more))
}

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    if ctx.direct || o.node.is_some() {
        return Err("use a cluster context and optionally --via MEMBER".into());
    }
    let end = o.deadline();
    let verb = a.pop()?;
    if verb == "catalog" {
        a.done()?;
        if ctx.control.is_empty() {
            return Err("choose a bound control database".into());
        }
        let mut rows = vec![];
        let mut api = if let Some(via) = o.via.as_deref() {
            let (mut api, _) = registry(ctx, Some(via), end)?;
            status(&mut api, "control", Some(&ctx.control))?;
            api
        } else {
            control(ctx)?
        };
        for row in scan(&mut api, &params(ctx), "catalog/")? {
            let name = row
                .field("key")?
                .strip_prefix("catalog/")
                .ok_or("invalid catalog")?;
            let fields = row.field("value")?.split(':').collect::<Vec<_>>();
            let [host, node, id] = fields.as_slice() else {
                return Err("invalid catalog".into());
            };
            rows.push(
                obj!("name"=>string(name),"host"=>string(host),"node"=>string(node),
                "group_id"=>string(id),"pending"=>V::Bool(id.is_empty())),
            );
        }
        return commands::show(obj!("databases"=>V::List(rows)));
    }
    if verb == "shard" {
        return shard::command(ctx, o, a);
    }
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
    let lease = if verb == "lease" {
        Some(a.pop()?)
    } else {
        None
    };
    let name = a.pop()?;
    label(&name)?;
    let mut p = obj!("name"=>string(&name));
    if matches!(verb.as_str(), "init" | "create") {
        a.done()?;
        if name == "control" && !ctx.control.is_empty() {
            return Err("context already bound to control".into());
        }
        if !ctx.control.is_empty() {
            return provision(ctx, o, &name, &api.name, end);
        }
        commands::ready(&mut api, "rdb", "init", "action")?;
        if o.dry {
            return commands::show(p);
        }
        let result = api.call("rdb", "init", &p, "action")?;
        return commands::show(result);
    }
    let catalog = alias(ctx, &name)?;
    let expected = if name == "control" && !ctx.control.is_empty() {
        Some(ctx.control.as_str())
    } else if let Some(pin) = &catalog {
        Some(pin.uuid.as_deref().ok_or("database bootstrap pending")?)
    } else {
        None
    };
    let bound = expected.is_some() && o.via.is_none();
    let state = if let Some(pin) = catalog.as_ref().filter(|_| bound) {
        let (member, state) = discover(ctx, &view, &name, pin, end)?;
        api = member;
        state
    } else if bound {
        // A registry seed need not serve control. Prefer the pinned seed
        // and fail over only to another member of the same database.
        let (member, state) = control_member(ctx, &view, api, end)?;
        api = member;
        state
    } else {
        status(&mut api, &name, expected)?
    };
    p.put("group_id", state.at("group_id").clone())?;
    if matches!(verb.as_str(), "snapshot" | "restore") {
        return backup::command(&mut api, &p, &state, &verb, a, o);
    }
    if verb == "status" {
        a.done()?;
        return commands::show(state);
    }
    if verb == "scan" || verb == "list-keys" {
        let prefix = a.opt("--prefix")?.unwrap_or_else(|| "user/".into());
        a.done()?;
        let (entries, revision) = scan_at(&mut api, &p, &prefix)?;
        return commands::show(
            obj!("entries"=>V::List(entries),"revision"=>V::Int(revision.into()),
            "group_id"=>p.at("group_id").clone()),
        );
    }
    if verb == "watch" {
        let prefix = a.opt("--prefix")?.unwrap_or_else(|| "user/".into());
        let once = a.flag("--once");
        let mut after = match a.opt("--after")? {
            Some(s) => number(&s)?,
            None => groups::uint(&state, "revision")?,
        };
        if let Some(pin) = a.opt("--group-id")? {
            if pin != p.field("group_id")? {
                return Err("database UUID changed".into());
            }
        }
        a.done()?;
        loop {
            let (mut page, next, more) = match watch(&mut api, &p, &prefix, after) {
                Err(e) if !once && e.0 != 1 => {
                    // Retry a disconnected reader once at the last delivered
                    // cursor, keeping the original group ID in every request.
                    drop(api);
                    api = if let Some(pin) = catalog.as_ref().filter(|_| bound) {
                        let view = registry(ctx, None, o.deadline())?.1;
                        discover(ctx, &view, &name, pin, o.deadline())?.0
                    } else if bound {
                        control(ctx)?
                    } else {
                        registry(ctx, o.via.as_deref(), o.deadline())?.0
                    };
                    watch(&mut api, &p, &prefix, after)?
                }
                page => page?,
            };
            if once || after != next {
                page.put("group_id", p.at("group_id").clone())?;
                commands::show(page)?;
            }
            if once {
                return Ok(());
            }
            after = next;
            if !more {
                std::thread::sleep(Duration::from_millis(500));
            }
            api.io.get_mut().sock.until = o.deadline();
        }
    }
    match verb.as_str() {
        "lease" => {
            let action = lease.ok_or("missing lease action")?;
            if !matches!(action.as_str(), "grant" | "renew" | "revoke") {
                return Err("expected grant, renew or revoke".into());
            }
            p.put("lease", string(a.pop()?))?;
            p.put("owner", string(a.need("--owner")?))?;
            if action != "grant" {
                p.put("expected", V::Int(number(&a.need("--expected")?)?.into()))?;
            }
            if action != "revoke" {
                p.put("ttl", V::Int(number(&a.need("--ttl")?)?.into()))?;
            }
            p.put("action", string(action))?;
        }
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
