//! Change a port's policy and assign a free public address in one VNet
//! revision. A move, even back to the same host, invalidates the plan.
use super::*;
use api::Api;

pub(super) fn id(name: &str) -> Result<u64> {
    let n = number(name)?;
    if n == 0 || n.to_string() != name {
        return Err("expected a positive decimal port ID".into());
    }
    Ok(n)
}

fn read(api: &mut Api, g: &V, params: &V) -> Result<V> {
    let mut query = obj!("port"=>params.at("port").clone());
    for key in ["firewall_id", "public_ip"] {
        if let Some(value) = params.get(key) {
            query.put(key, value.clone())?;
        }
    }
    let row = api.call("vnet", "port_state", &query, "read")?;
    if row.at("confirmed") != &V::Bool(true)
        || row.field("group_id")? != g.field("group_id")?
        || uint(&row, "revision")? != uint(g, "revision")?
        || uint(&row, "port")? != uint(params, "port")?
        || uint(&row, "generation")? == 0
        || uint(&row, "node")? == 0
        || uint(&row, "firewall_id")? == 0
        || row.get("public_ip").is_some() != row.get("gateway").is_some()
    {
        return Err("unconfirmed or changed port table".into());
    }
    row.field("uuid")?;
    if params.get("uuid").is_some()
        && (row.field("uuid")? != params.field("uuid")?
            || uint(&row, "generation")? != uint(params, "generation")?)
    {
        return Err("port moved or replaced, review its identity".into());
    }
    if params.get("public_ip").is_some()
        && uint(&row, "candidate_gateway")? != uint(params, "gateway")?
    {
        return Err("address belongs to a different gateway".into());
    }
    Ok(row)
}

fn matches(row: &V, desired: &V) -> bool {
    ["firewall_id", "gateway"]
        .iter()
        .all(|k| desired.get(k).is_none() || desired.at(k).as_u64() == row.at(k).as_u64())
        && (desired.get("public_ip").is_none() || desired.at("public_ip") == row.at("public_ip"))
}

// Registry node numbers and Raft member numbers are independent. Require
// the owner and gateway to be represented before accepting installation.
fn hosts(view: &V, g: &V, row: &V, writing: bool) -> Result<Vec<u64>> {
    let mut nodes = vec![uint(row, "node")?];
    if row.get("candidate_gateway").is_some() {
        nodes.push(uint(row, "candidate_gateway")?);
    } else if row.get("gateway").is_some() {
        nodes.push(uint(row, "gateway")?);
    }
    for &node in &nodes {
        let h = view
            .list("hosts")?
            .iter()
            .find(|h| h.at("node").as_u64() == Some(node))
            .ok_or("port owner or gateway outside registry")?;
        if !g
            .list("hosts")?
            .iter()
            .any(|m| m.text("host") == h.text("name"))
        {
            return Err("port owner or gateway outside VNet group".into());
        }
        if writing
            && (h.at("moving_to") != &V::Null
                || h.at("maintenance") == &V::Bool(true)
                || g.list("holds")?
                    .iter()
                    .any(|d| d.at("node").as_u64() == Some(node)))
        {
            return Err("port owner or gateway in maintenance or rotating keys".into());
        }
    }
    Ok(nodes)
}

fn observe(
    ctx: &Context,
    view: &V,
    api: &mut Api,
    accepted: &V,
    min_revision: u64,
    wait: bool,
    end: Instant,
) -> Result<V> {
    loop {
        let g = groups::read(api, "vnet", Some(accepted.field("group_id")?))?;
        let row = read(api, &g, accepted)?;
        if !matches(&row, accepted) || uint(&row, "revision")? < min_revision {
            return Err("port binding changed since acceptance".into());
        }
        let nodes = hosts(view, &g, &row, false)?;
        let mut result = installation(ctx, view, &g, end, |node| nodes.contains(&node))?;
        result.put("binding", row)?;
        if !wait || result.at("ready") == &V::Bool(true) {
            return Ok(result);
        }
        if Instant::now() + Duration::from_millis(500) >= end {
            return Err(Error(4, result.json()));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub(super) fn status(
    ctx: &Context,
    view: &V,
    api: &mut Api,
    g: &V,
    name: &str,
    wait: bool,
    end: Instant,
) -> Result<V> {
    let row = read(api, g, &obj!("port"=>V::Int(id(name)?.into())))?;
    observe(ctx, view, api, &row, uint(g, "revision")?, wait, end)
}

pub(super) fn command(
    ctx: &Context,
    o: &Options,
    cmd: &str,
    m: Manifest,
    exit: bool,
) -> Result<()> {
    let gid = m.group_id.ok_or("missing group_id")?;
    config::check_hex(&gid, 32)?;
    let revision = m.revision.ok_or("missing revision")?;
    let mut params = obj!("group_id"=>string(&gid),"port"=>V::Int(id(&m.name)?.into()),
        "generation"=>V::Int(m.generation.ok_or("missing generation")?.into()),
        "uuid"=>string(m.uuid.ok_or("missing VM UUID")?),"revision"=>V::Int(revision.into()));
    if let Some(f) = m.firewall_id {
        params.put("firewall_id", V::Int(f.into()))?;
    }
    if let Some(ip) = m.public_ip {
        params.put("public_ip", string(ip))?;
        params.put(
            "gateway",
            V::Int(m.gateway.ok_or("missing gateway")?.into()),
        )?;
    }
    let end = o.deadline();
    let (mut api, view) = registry(ctx, o.via.as_deref(), end)?;
    let g = groups::read(&mut api, "vnet", Some(&gid))?;
    let current = read(&mut api, &g, &params)?;
    let change = !matches(&current, &params);
    let actual = uint(&current, "revision")?;
    if actual < revision || (change && actual != revision) {
        return Err("port table changed, review status and update revision".into());
    }
    hosts(&view, &g, &current, change)?;
    if cmd == "diff" || o.dry {
        commands::show(
            obj!("kind"=>string("VNetPort"),"current"=>current,"desired"=>params,
            "change"=>V::Bool(change)),
        )?;
        if exit && change {
            return Err(Error(5, "changes pending".into()));
        }
        return Ok(());
    }
    if !change {
        return commands::show(observe(
            ctx,
            &view,
            &mut api,
            &params,
            actual,
            o.wait == Some(true),
            end,
        )?);
    }
    groups::compatible(ctx, &view, &g, "vnet", "port_apply", end)?;
    let plan = obj!("kind"=>string("port_apply"),"via"=>identity(&view,&api.name)?,
        "params"=>params,"wait_ready"=>V::Bool(o.wait==Some(true)));
    let mut record = Record::new(ctx, plan.clone())?;
    commands::show(run(ctx, o, &mut record, &plan)?)
}

pub(crate) fn run(ctx: &Context, o: &Options, r: &mut Record, plan: &V) -> Result<V> {
    let end = o.deadline();
    let via = plan.at("via");
    let (mut api, view) = registry(ctx, Some(via.field("name")?), end)?;
    verify(&view, via)?;
    let b = plan.at("params");
    let before = uint(b, "revision")?;
    let expected = before
        .checked_add(1)
        .ok_or("port table revision exhausted")?;
    let g = groups::read(&mut api, "vnet", Some(b.field("group_id")?))?;
    let row = read(&mut api, &g, b)?;
    let revision = uint(&row, "revision")?;
    if let Some(accepted) = r.data.get("accepted") {
        if accepted.as_u64() != Some(expected) || revision < expected || !matches(&row, b) {
            return Err("port changed since the accepted update".into());
        }
    } else {
        if r.observing() {
            return Err("port update needs explicit resume".into());
        }
        if !matches(&row, b) && revision == before {
            hosts(&view, &g, &row, true)?;
            groups::compatible(ctx, &view, &g, "vnet", "port_apply", end)?;
            commands::ready(&mut api, "vnet", "port_apply", "action")?;
            let reply = api.call("vnet", "port_apply", b, "action")?;
            if uint(&reply, "revision")? != expected || uint(&reply, "port")? != uint(b, "port")? {
                return Err(Error(4, "unconfirmed port receipt".into()));
            }
        } else if revision != expected || !matches(&row, b) {
            return Err("cannot confirm the reviewed port change, inspect status".into());
        }
        r.mark("accepted", V::Int(expected.into()))?;
    }
    let wait = o.wait == Some(true) || plan.at("wait_ready") == &V::Bool(true);
    let result = observe(
        ctx,
        &view,
        &mut api,
        b,
        expected,
        wait && !r.observing(),
        end,
    )?;
    if wait && result.at("ready") != &V::Bool(true) {
        return Err(Error(5, "port installation pending".into()));
    }
    if r.data.get("complete").is_none() {
        r.finish()?;
    }
    Ok(result)
}
