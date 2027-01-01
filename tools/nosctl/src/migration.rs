//! Capture immutable VM, volume and port identities before submitting any move.
use super::*;
use api::Api;
use config::Context;
use groups::{identity, read, uint, verify, volume};
use inventory::{member, registry, target};
use operations::Record;

mod transfer;

fn matching(api: &mut Api, params: &V) -> Result<Vec<V>> {
    let rows = api.call("vm", "list", &obj!(), "read")?;
    Ok(rows
        .list("vms")?
        .iter()
        .filter(|v| {
            v.text("name") == params.text("name") || v.text("uuid") == params.text("expected_uuid")
        })
        .cloned()
        .collect())
}
fn running(rows: &[V], params: &V) -> bool {
    matches!(rows,[v] if v.text("uuid")==params.text("expected_uuid") &&
        v.text("name")==params.text("name") && v.text("state")=="running")
}
fn port(net: &V, params: &V, node: u64) -> Result<V> {
    let ports: Vec<_> = net
        .list("ports")?
        .iter()
        .filter(|p| p.text("vm") == params.text("expected_uuid"))
        .collect();
    if ports.len() != 1 || uint(ports[0], "node")? != node {
        return Err("ambiguous VNet port or wrong owner".into());
    }
    Ok(ports[0].clone())
}

pub fn plan(ctx: &Context, view: &V, from: &str, mut params: V, end: Instant) -> Result<V> {
    let to = params.field("host")?.to_owned();
    if to == from || member(view, &to)?.at("maintenance") != &V::Bool(false) {
        return Err("invalid or draining destination".into());
    }
    let mut src = target(ctx, from, view, end)?;
    let mut dst = target(ctx, &to, view, end)?;
    commands::ready(&mut src, "vm", "migrate", "job")?;
    commands::ready(&mut src, "vm", "migrate_check", "read")?;
    if src.host.field("arch")? != dst.host.field("arch")? {
        return Err("incompatible host architectures".into());
    }
    let row = src.call(
        "vm",
        "get",
        &obj!("name"=>params.at("name").clone()),
        "read",
    )?;
    let vm = row.at("vm");
    if vm.field("state")? != "running" || vm.at("protected") == &V::Bool(true) {
        return Err("migration needs an unprotected running VM, including --cold".into());
    }
    let uuid = vm.field("uuid")?;
    if params.get("expected_uuid").is_none() {
        params.put("expected_uuid", string(uuid))?
    }
    if params.field("expected_uuid")? != uuid || !matching(&mut dst, &params)?.is_empty() {
        return Err("VM identity changed or destination occupied".into());
    }
    let check =
        obj!("name"=>params.at("name").clone(),"host"=>string(&to),"expected_uuid"=>string(uuid));
    let proof = src.call("vm", "migrate_check", &check, "read")?;
    let nbs = read(&mut src, "nbs", None)?;
    let group = nbs.field("group_id")?;
    read(&mut dst, "nbs", Some(group))?;
    let mut volumes = Vec::new();
    for key in proof.list("volumes")? {
        let v = volume(&mut src, key.as_str().ok_or("bad volume name")?)?;
        if v.text("writer") != from || v.text("health") != "ok" || uint(&v, "generation")? == 0 {
            return Err(format!(
                "unhealthy volume or unexpected writer for {}",
                v.text("name")
            )
            .into());
        }
        volumes.push(obj!("name"=>key.clone(),"volume"=>v.at("volume").clone(),"generation"=>v.at("generation").clone()));
    }
    if volumes.is_empty() {
        return Err("no NBS ownership proof".into());
    }
    let mut plan = obj!("kind"=>string("migrate"),"source"=>identity(view,from)?,"destination"=>identity(view,&to)?,
        "params"=>params.clone(),"nbs"=>string(group),"volumes"=>V::List(volumes));
    if row.get("control_group").is_some() {
        let guard = transfer::check(ctx, view, &mut src, &mut dst, &row, end)?;
        plan.put("managed", guard)?;
    }
    if proof.at("network").as_bool().ok_or("missing NIC check")? {
        let net = read(&mut src, "vnet", None)?;
        let gid = net.field("group_id")?;
        read(&mut dst, "vnet", Some(gid))?;
        plan.put("vnet", string(gid))?;
        plan.put(
            "port",
            port(&net, &params, uint(member(view, from)?, "node")?)?,
        )?;
    }
    Ok(plan)
}
fn arrived(src: &mut Api, dst: &mut Api, p: &V) -> Result<bool> {
    let params = p.at("params");
    if !running(&matching(dst, params)?, params) || !matching(src, params)?.is_empty() {
        return Ok(false);
    }
    read(dst, "nbs", Some(p.field("nbs")?))?;
    for old in p.list("volumes")? {
        let v = volume(dst, old.field("name")?)?;
        if v.at("volume") != old.at("volume")
            || v.text("writer") != dst.name
            || uint(&v, "generation")? <= uint(old, "generation")?
        {
            return Ok(false);
        }
    }
    if let Some(old) = p.get("port") {
        let net = read(dst, "vnet", Some(p.field("vnet")?))?;
        let now = port(&net, params, uint(p.at("destination"), "node")?)?;
        if now.at("id") != old.at("id")
            || now.at("vni") != old.at("vni")
            || uint(&now, "generation")? <= uint(old, "generation")?
        {
            return Ok(false);
        }
    }
    Ok(true)
}
pub fn step(
    ctx: &Context,
    view: &V,
    r: &mut Record,
    p: &V,
    key: &str,
    end: Instant,
    wait: bool,
) -> Result<V> {
    let from = p.at("source").field("name")?;
    let to = p.at("destination").field("name")?;
    verify(view, p.at("source"))?;
    verify(view, p.at("destination"))?;
    let mut src = target(ctx, from, view, end)?;
    let mut dst = target(ctx, to, view, end)?;
    let sent = r.data.get(&format!("sent-{key}")).is_some();
    let managed = p.get("managed").is_some();
    let token = uint(&r.data, "id")?;
    if sent {
        if arrived(&mut src, &mut dst, p)? {
            if managed {
                transfer::settle(ctx, r, p, &mut dst, true)?;
            }
            return Ok(obj!("verified"=>V::Bool(true),"host"=>string(to)));
        }
    } else {
        let fresh = if r.data.at("plan").at("automatic") == &V::Bool(true) {
            let source = src.call(
                "vm",
                "get",
                &obj!("name"=>p.at("params").at("name").clone()),
                "read",
            )?;
            placement::Evacuation::default().choose(
                ctx,
                view,
                from,
                source.at("vm"),
                Some(to),
                end,
            )?
        } else {
            plan(ctx, view, from, p.at("params").clone(), end)?
        };
        if fresh != *p {
            return Err("migration preconditions changed".into());
        }
    }
    let mut params = p.at("params").clone();
    if managed {
        if !sent {
            transfer::reserve(
                ctx,
                p,
                &mut dst,
                token,
                r.data.at("plan").get("balance_epoch"),
            )?;
        }
        params.put("move_id", V::Int(token.into()))?;
    }
    let reply = match r.job(&mut src, key, "migrate", &params, wait) {
        Err(e) if managed && !r.observing() => {
            // A final failure or an explicit retry can only give the
            // reservation back to a source that still executes the VM.
            if (e.0 == 1 || (sent && r.data.get(&format!("job-{key}")).is_none()))
                && running(&matching(&mut src, &params)?, &params)
                && matching(&mut dst, &params)?.is_empty()
            {
                transfer::settle(ctx, r, p, &mut src, false)?;
                r.mark("outcome", string("source_retained"))?;
                r.finish()?;
            }
            return Err(e);
        }
        result => result?,
    };
    if wait && !arrived(&mut src, &mut dst, p).map_err(|e| Error(4, e.1))? {
        return Err(Error(
            4,
            "move reported success, VM or ownership transfer still unconfirmed".into(),
        ));
    }
    if wait && managed {
        transfer::settle(ctx, r, p, &mut dst, true)?;
    }
    Ok(reply)
}
pub fn run(ctx: &Context, o: &Options, r: &mut Record, p: &V) -> Result<V> {
    let end = o.deadline();
    let view = registry(ctx, o.via.as_deref(), end)?.1;
    let wait = o.wait.unwrap_or(true);
    let response = step(ctx, &view, r, p, "move", end, wait)?;
    if wait {
        r.finish()?
    }
    Ok(response)
}
pub fn command(ctx: &Context, o: &Options, from: Option<String>, mut params: V) -> Result<()> {
    let end = o.deadline();
    let (from, view) = match from {
        Some(name) => (name, registry(ctx, o.via.as_deref(), end)?.1),
        None => {
            let scan = inventory::scan(ctx, o, inventory::Inventory::Vms, end)?;
            let vm = scan.unique_for(params.field("name")?, "--from")?;
            let uuid = vm.field("uuid")?;
            if uuid.is_empty() {
                return Err("missing VM UUID".into());
            }
            params.put("expected_uuid", string(uuid))?;
            (vm.field("owner")?.to_owned(), scan.view)
        }
    };
    let p = plan(ctx, &view, &from, params, end)?;
    if o.dry {
        return commands::show(p);
    }
    let mut r = Record::new(ctx, p.clone())?;
    commands::show(run(ctx, o, &mut r, &p)?)
}
