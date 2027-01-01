//! CPU and RAM changes are explicit edits to an unmanaged, stopped VM.
//! Only values and exact file digests enter the operation record.
use super::*;
use api::Api;

fn read(api: &mut Api, params: &V) -> Result<V> {
    let mut row = api.call("vmctl", "settings_check", params, "read")?;
    if row.field("name")? != params.field("name")?
        || (params.get("uuid").is_some() && row.field("uuid")? != params.field("uuid")?)
    {
        return Err("VM identity changed".into());
    }
    for k in ["config_sha256", "proposed_sha256"] {
        config::check_hex(row.field(k)?, 64)?;
    }
    let mut change = false;
    let mut restart = false;
    let state = row.field("state")?;
    for (saved, live) in [("cpus", "live_cpus"), ("memory_mib", "live_memory_mib")] {
        let old = uint(&row, saved)?;
        let wanted = params.at(saved).as_u64().unwrap_or(old);
        change |= old != wanted;
        if state == "running" {
            let active = uint(&row, live)?;
            restart |= active != old || active != wanted;
        }
    }
    if change != (row.at("config_sha256") != row.at("proposed_sha256")) {
        return Err("configuration preview disagrees with saved settings".into());
    }
    let ready = !change && !restart && matches!(state, "running" | "off");
    row.put("host", string(&api.name))?;
    row.put("host_id", api.host.at("id").clone())?;
    row.put("change", V::Bool(change))?;
    row.put("restart_required", V::Bool(restart))?;
    row.put("ready", V::Bool(ready))?;
    Ok(row)
}

fn observe(api: &mut Api, pin: &V, expected: &V, wait: bool, end: Instant) -> Result<V> {
    loop {
        let row = read(api, pin)?;
        if row.at("config_sha256") != expected || row.at("change") != &V::Bool(false) {
            return Err("saved settings changed, inspect the VM".into());
        }
        if !wait || row.at("ready") == &V::Bool(true) {
            return Ok(row);
        }
        if Instant::now() + Duration::from_millis(500) >= end {
            return Err(Error(4, row.json()));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub(super) fn status(ctx: &Context, o: &Options, name: &str, wait: bool) -> Result<V> {
    let host = o.node.as_deref().ok_or("select --node HOST")?;
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let mut api = target(ctx, host, &view, end)?;
    let row = read(&mut api, &obj!("name"=>string(name)))?;
    if !wait || row.at("ready") == &V::Bool(true) {
        return Ok(row);
    }
    let pin = obj!("name"=>string(name),"uuid"=>string(row.field("uuid")?));
    observe(&mut api, &pin, row.at("config_sha256"), true, end)
}

pub(super) fn command(
    ctx: &Context,
    o: &Options,
    cmd: &str,
    m: Manifest,
    exit: bool,
) -> Result<()> {
    let host = m.host.ok_or("missing host")?;
    let host_id = m.host_id.ok_or("missing host ID")?;
    let mut pin = obj!("name"=>string(&m.name),"uuid"=>string(m.uuid.ok_or("missing VM UUID")?));
    if let Some(n) = m.cpus {
        pin.put("cpus", V::Int(n.into()))?;
    }
    if let Some(n) = m.memory_mib {
        pin.put("memory_mib", V::Int(n.into()))?;
    }
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let mut api = target(ctx, &host, &view, end)?;
    if api.host.field("id")? != host_id {
        return Err("different API host".into());
    }
    let current = read(&mut api, &pin)?;
    let change = current.at("change") == &V::Bool(true);
    if change && Some(current.field("config_sha256")?) != m.config_sha256.as_deref() {
        return Err("vm.toml changed, inspect the VM before applying".into());
    }
    let blocked = change
        && (current.text("state") != "off"
            || inventory::member(&view, &host)?.at("maintenance") != &V::Bool(false));
    if cmd == "diff" || o.dry {
        let action = if current.at("restart_required") == &V::Bool(true) {
            "RestartRequired"
        } else if blocked {
            "blocked"
        } else if change {
            "update"
        } else {
            "unchanged"
        };
        commands::show(
            obj!("kind"=>string("VMSettings"),"action"=>string(action),"change"=>V::Bool(change),
            "blocked"=>V::Bool(blocked),"current"=>current,"desired"=>pin),
        )?;
        if exit && change {
            return Err(Error(5, "changes pending".into()));
        }
        return Ok(());
    }
    if !change {
        return commands::show(observe(
            &mut api,
            &pin,
            current.at("config_sha256"),
            o.wait == Some(true),
            end,
        )?);
    }
    if blocked {
        return Err(Error(
            1,
            "settings require a stopped VM on a host outside maintenance".into(),
        ));
    }
    commands::ready(&mut api, "vmctl", "settings_apply", "action")?;
    let plan = obj!("kind"=>string("vm_settings"),"owner"=>identity(&view,&host)?,"host"=>string(&host),
        "host_id"=>string(host_id),"pin"=>pin,"resource"=>string(&m.name),"before"=>current.at("config_sha256").clone(),
        "after"=>current.at("proposed_sha256").clone(),"wait_ready"=>V::Bool(o.wait==Some(true)));
    let mut record = Record::new(ctx, plan.clone())?;
    commands::show(run(ctx, o, &mut record, &plan)?)
}

pub(crate) fn run(ctx: &Context, o: &Options, r: &mut Record, plan: &V) -> Result<V> {
    let end = o.deadline();
    let owner = plan.at("owner");
    let host = owner.field("name")?;
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    verify(&view, owner)?;
    let mut api = target(ctx, host, &view, end)?;
    if api.host.field("id")? != plan.field("host_id")? {
        return Err("different API host".into());
    }
    let pin = plan.at("pin");
    let current = read(&mut api, pin)?;
    let after = plan.at("after");
    if current.at("proposed_sha256") != after || r.data.get("accepted").is_some_and(|v| v != after)
    {
        return Err("VM settings changed since review".into());
    }
    if current.at("config_sha256") != after {
        if r.observing()
            || r.data.get("accepted").is_some()
            || current.text("state") != "off"
            || inventory::member(&view, host)?.at("maintenance") != &V::Bool(false)
            || current.at("config_sha256") != plan.at("before")
        {
            return Err("VM busy or configuration changed".into());
        }
        let mut body = pin.clone();
        body.put("config_sha256", plan.at("before").clone())?;
        commands::ready(&mut api, "vmctl", "settings_apply", "action")?;
        let reply = api.call("vmctl", "settings_apply", &body, "action")?;
        if reply.at("config_sha256") != after {
            return Err(Error(4, "unconfirmed configuration, inspect the VM".into()));
        }
    }
    if r.data.get("accepted").is_none() {
        r.mark("accepted", after.clone())?;
    }
    let wait = o.wait == Some(true) || plan.at("wait_ready") == &V::Bool(true);
    let result = observe(&mut api, pin, after, wait && !r.observing(), end)?;
    if wait && result.at("ready") != &V::Bool(true) {
        return Err(Error(5, "VM settings pending".into()));
    }
    if r.data.get("complete").is_none() {
        r.finish()?;
    }
    Ok(result)
}
