//! Host firewall files belong to one API host. Verify its TLS identity,
//! registry incarnation and saved bytes before any effect. A matching
//! file can still need installation after an interruption.
use super::*;
use api::Api;

fn read(api: &mut Api, name: &str) -> Result<V> {
    let mut row = api.call("fw", "inspect", &obj!("name"=>string(name)), "read")?;
    if row.field("name")? != name || row.list("rules")?.len() > firewall::RULES_MAX {
        return Err("invalid host policy".into());
    }
    let version = row.field("file_sha256")?;
    if version != "absent" || name != "default" {
        config::check_hex(version, 64)?;
    }
    row.list("ports")?;
    let cached = row.at("cached").as_bool().ok_or("missing cache state")?;
    let installed = row
        .at("installed")
        .as_bool()
        .ok_or("missing switch state")?;
    row.put("ready", V::Bool(cached && installed))?;
    row.put("host", string(&api.name))?;
    row.put("host_id", string(api.host.field("id")?))?;
    Ok(row)
}

fn same(a: &V, b: &V) -> bool {
    ["name", "in", "out", "rules"]
        .iter()
        .all(|k| a.at(k) == b.at(k))
}

fn observe(api: &mut Api, mut row: V, wait: bool, end: Instant) -> Result<V> {
    let version = row.at("file_sha256").clone();
    while wait && row.at("ready") != &V::Bool(true) {
        if Instant::now() + Duration::from_millis(400) >= end {
            return Err(Error(
                4,
                "installation pending, inspect the saved file and reapply".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(400));
        row = read(api, row.field("name")?)?;
        if row.at("file_sha256") != &version {
            return Err("file changed while waiting".into());
        }
    }
    Ok(row)
}

pub(super) fn status(ctx: &Context, o: &Options, name: &str, wait: bool) -> Result<()> {
    let host = o.node.as_deref().ok_or("select --node HOST")?;
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let mut api = target(ctx, host, &view, end)?;
    let old = read(&mut api, name)?;
    commands::show(observe(&mut api, old, wait, end)?)
}

pub(super) fn command(
    ctx: &Context,
    o: &Options,
    cmd: &str,
    m: Manifest,
    exit: bool,
) -> Result<()> {
    let host = m.host.ok_or("missing host")?;
    let id = m.host_id.ok_or("missing API host id")?;
    let sha = m.file_sha256.ok_or("missing file version")?;
    if sha != "absent" || m.name != "default" {
        config::check_hex(&sha, 64)?;
    }
    let rules = policy::validated(m.rules, 512)?;
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let mut api = target(ctx, &host, &view, end)?;
    if api.host.field("id")? != id {
        return Err("different API host".into());
    }
    let old = read(&mut api, &m.name)?;
    let matches_version = old.field("file_sha256")? == sha;
    let params = obj!("name"=>string(m.name),"file_sha256"=>old.at("file_sha256").clone(),
        "in"=>string(m.inbound.ok_or("missing inbound")?),"out"=>string(m.outbound.ok_or("missing outbound")?),
        "rule_count"=>V::Int(rules.len() as i128),"rules"=>V::List(rules));
    let write = !same(&old, &params);
    if write && !matches_version {
        return Err("firewall file changed, inspect and review its version".into());
    }
    let install = old.at("ready") != &V::Bool(true);
    let change = write || install;
    let plan = obj!("kind"=>string("host_firewall"),"owner"=>identity(&view,&host)?,
        "host_id"=>string(id),"params"=>params.clone(),"wait_ready"=>V::Bool(o.wait==Some(true)));
    if change && !ctx.control.is_empty() && plan.json().len() > 7900 {
        return Err("policy exceeds the control journal record limit".into());
    }
    if cmd == "diff" || o.dry {
        commands::show(
            obj!("kind"=>string("HostFirewall"),"current"=>old,"desired"=>params,
            "change"=>V::Bool(change),"rewrite_file"=>V::Bool(write),"repair_installation"=>V::Bool(install)),
        )?;
        if exit && change {
            return Err(Error(5, "changes pending".into()));
        }
        return Ok(());
    }
    if !change {
        return commands::show(old);
    }
    commands::ready(&mut api, "fw", "replace", "action")?;
    let mut record = Record::new(ctx, plan.clone())?;
    commands::show(run(ctx, o, &mut record, &plan)?)
}

pub(crate) fn run(ctx: &Context, o: &Options, r: &mut Record, plan: &V) -> Result<V> {
    let end = o.deadline();
    let owner = plan.at("owner");
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    verify(&view, owner)?;
    let mut api = target(ctx, owner.field("name")?, &view, end)?;
    if api.host.field("id")? != plan.field("host_id")? {
        return Err("different API host".into());
    }
    let params = plan.at("params");
    let name = params.field("name")?;
    let mut now = read(&mut api, name)?;
    let mut effect = None;
    if r.data.get("accepted").is_none()
        && (!same(&now, params) || now.at("ready") != &V::Bool(true))
    {
        if r.observing() {
            return Err("manual installation required".into());
        }
        let mut body = params.clone();
        if now.at("file_sha256") != params.at("file_sha256") {
            if !same(&now, params) {
                return Err("firewall file changed, run diff again".into());
            }
            // A saved replacement can be repaired, never reverted.
            body = obj!("name"=>string(name),"file_sha256"=>now.at("file_sha256").clone(),
                "in"=>params.at("in").clone(),"out"=>params.at("out").clone(),
                "rule_count"=>params.at("rule_count").clone(),"rules"=>params.at("rules").clone());
        }
        commands::ready(&mut api, "fw", "replace", "action")?;
        effect = Some(api.call("fw", "replace", &body, "action")?);
        now = read(&mut api, name).map_err(|e| Error(4, e.1))?;
    }
    if !same(&now, params)
        || r.data
            .get("accepted")
            .is_some_and(|v| v != now.at("file_sha256"))
    {
        return Err("saved firewall changed".into());
    }
    if r.data.get("accepted").is_none() {
        r.mark("accepted", now.at("file_sha256").clone())?;
    }
    let wait = o.wait == Some(true) || plan.at("wait_ready") == &V::Bool(true);
    let mut result = observe(&mut api, now, wait && !r.observing(), end)?;
    if let Some(reply) = effect {
        result.put("effect", reply)?;
    }
    if result.at("ready") != &V::Bool(true) {
        return Err(Error(5, "saved policy is not installed, reapply".into()));
    }
    if r.data.get("complete").is_none() {
        r.finish()?;
    }
    Ok(result)
}
