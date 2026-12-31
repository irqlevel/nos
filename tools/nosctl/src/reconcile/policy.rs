//! Replace the complete ordered policy of one existing VNet firewall.
//! VNet owns its revision. The operation journal retains the reviewed
//! parameters across a lost response and never replays over a newer edit.

use super::*;
use api::Api;

fn read(api: &mut Api, g: &V, name: &str) -> Result<V> {
    let v = api.call(
        "vnet",
        "firewall",
        &obj!("name"=>string(name),"confirmed"=>V::Bool(true)),
        "read",
    )?;
    if v.at("confirmed") != &V::Bool(true)
        || v.field("name")? != name
        || v.field("group_id")? != g.field("group_id")?
        || uint(&v, "table_revision")? != uint(g, "revision")?
        || uint(&v, "id")? == 0
        || uint(&v, "revision")? == 0
    {
        return Err("firewall or port table changed, refresh the plan".into());
    }
    let rules = v
        .list("rules")?
        .iter()
        .enumerate()
        .map(|(i, r)| {
            if uint(r, "n")? != i as u64 + 1 {
                return Err("incomplete rule list".into());
            }
            Ok(string(r.field("rule")?))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut result = obj!("rules"=>V::List(rules));
    for field in [
        "group_id",
        "table_revision",
        "name",
        "id",
        "revision",
        "in",
        "out",
    ] {
        result.put(field, v.at(field).clone())?;
    }
    Ok(result)
}

fn ports(g: &V, policy: &V) -> Result<Vec<V>> {
    let id = uint(policy, "id")?;
    let mut attached = Vec::new();
    for port in g.list("ports")? {
        if uint(port, "firewall_id")? == id {
            uint(port, "node")?;
            attached.push(port.clone());
        }
    }
    Ok(attached)
}

fn same(a: &V, b: &V) -> bool {
    ["group_id", "id", "name", "in", "out", "rules"]
        .iter()
        .all(|k| a.at(k) == b.at(k))
}

fn observe(
    ctx: &Context,
    view: &V,
    api: &mut Api,
    accepted: &V,
    wait: bool,
    end: Instant,
) -> Result<V> {
    loop {
        let g = groups::read(api, "vnet", Some(accepted.field("group_id")?))?;
        let now = read(api, &g, accepted.field("name")?)?;
        if !same(&now, accepted) || now.at("revision") != accepted.at("revision") {
            return Err("policy changed after acceptance".into());
        }
        let attached = ports(&g, &now)?;
        let mut result = installation(ctx, view, &g, end, |node| {
            attached.iter().any(|p| p.at("node").as_u64() == Some(node))
        })?;
        result.put("firewall", now)?;
        result.put("ports", V::List(attached))?;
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
    let policy = read(api, g, name)?;
    observe(ctx, view, api, &policy, wait, end)
}

pub(super) fn validated(input: Option<Vec<String>>, max: usize) -> Result<Vec<V>> {
    input
        .ok_or("provide every rule in order")?
        .into_iter()
        .map(|s| {
            if s.len() > max || s.chars().any(char::is_control) {
                return Err("invalid rule text".into());
            }
            let rule = firewall::Rule::parse(&s)?.to_string();
            if rule.len() > max {
                return Err("rule too long".into());
            }
            Ok(string(rule))
        })
        .collect()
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
    let rules = validated(m.rules, 256)?;
    let end = o.deadline();
    let (mut api, view) = registry(ctx, o.via.as_deref(), end)?;
    let g = groups::read(&mut api, "vnet", Some(&gid))?;
    let old = read(&mut api, &g, &m.name)?;
    if Some(uint(&old, "id")?) != m.id {
        return Err("firewall replaced".into());
    }
    let body = obj!("group_id"=>string(gid),"name"=>string(m.name),"id"=>old.at("id").clone(),
        "table_revision"=>old.at("table_revision").clone(),"revision"=>old.at("revision").clone(),
        "in"=>string(m.inbound.ok_or("missing inbound")?),"out"=>string(m.outbound.ok_or("missing outbound")?),
        "rule_count"=>V::Int(rules.len() as i128),"rules"=>V::List(rules));
    let change = !same(&old, &body);
    let attached = ports(&g, &old)?;
    if change && Some(uint(&old, "revision")?) != m.revision {
        return Err("newer policy, inspect status and review its revision".into());
    }
    let plan = obj!("kind"=>string("firewall_apply"),"via"=>identity(&view,&api.name)?,
        "params"=>body.clone(),"wait_ready"=>V::Bool(o.wait==Some(true)));
    if change && !ctx.control.is_empty() && plan.json().len() > 7900 {
        return Err("policy exceeds the control journal record limit".into());
    }
    if cmd == "diff" || o.dry {
        commands::show(
            obj!("kind"=>string("VNetFirewall"),"current"=>old,"desired"=>body,
            "change"=>V::Bool(change),"ports"=>V::List(attached),
            "flow_effect"=>string(if change {"existing flows denied by the new rules close when installed"}else{"unchanged"})),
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
            &old,
            o.wait == Some(true),
            end,
        )?);
    }
    groups::compatible(ctx, &view, &g, "vnet", "firewall_apply", end)?;
    let mut r = Record::new(ctx, plan.clone())?;
    commands::show(run(ctx, o, &mut r, &plan)?)
}

pub(crate) fn run(ctx: &Context, o: &Options, r: &mut Record, plan: &V) -> Result<V> {
    let end = o.deadline();
    let via = plan.at("via");
    let (mut api, view) = registry(ctx, Some(via.field("name")?), end)?;
    verify(&view, via)?;
    let b = plan.at("params");
    let gid = b.field("group_id")?;
    let name = b.field("name")?;
    let g = groups::read(&mut api, "vnet", Some(gid))?;
    let mut policy = read(&mut api, &g, name)?;
    let before = uint(b, "revision")?;
    let expected = before.checked_add(1).ok_or("policy revision exhausted")?;
    if r.data.get("accepted").is_none() && !same(&policy, b) {
        if r.observing()
            || policy.at("id") != b.at("id")
            || policy.at("table_revision") != b.at("table_revision")
            || uint(&policy, "revision")? != before
        {
            return Err("firewall or port table changed, run diff again".into());
        }
        groups::compatible(ctx, &view, &g, "vnet", "firewall_apply", end)?;
        commands::ready(&mut api, "vnet", "firewall_apply", "action")?;
        let receipt = api.call("vnet", "firewall_apply", b, "action")?;
        if uint(&receipt, "revision")? != expected || receipt.at("id") != b.at("id") {
            return Err(Error(4, "unconfirmed firewall receipt".into()));
        }
        r.mark("accepted", receipt.at("revision").clone())?;
        let now = groups::read(&mut api, "vnet", Some(gid))?;
        policy = read(&mut api, &now, name)?;
    }
    if !same(&policy, b)
        || uint(&policy, "revision")? != expected
        || r.data
            .get("accepted")
            .is_some_and(|v| v != policy.at("revision"))
    {
        return Err("policy changed since the reviewed replacement".into());
    }
    if r.data.get("accepted").is_none() {
        r.mark("accepted", policy.at("revision").clone())?;
    }
    let wait = o.wait == Some(true) || plan.at("wait_ready") == &V::Bool(true);
    let result = observe(ctx, &view, &mut api, &policy, wait && !r.observing(), end)?;
    if wait && result.at("ready") != &V::Bool(true) {
        return Err(Error(5, "firewall installation pending".into()));
    }
    if r.data.get("complete").is_none() {
        r.finish()?;
    }
    Ok(result)
}
