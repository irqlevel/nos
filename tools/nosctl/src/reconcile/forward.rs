//! Ensure one host TCP port belongs to the reviewed VM. Existing
//! destinations are immutable here. Removal stays an explicit operation.
use super::*;
use api::Api;

fn read(api: &mut Api, pin: &V) -> Result<V> {
    let mut row = api.call("vmctl", "forward_check", pin, "read")?;
    if ["name", "uuid", "port"]
        .iter()
        .any(|k| row.at(k) != pin.at(k))
    {
        return Err("forward identity changed".into());
    }
    config::check_hex(row.field("config_sha256")?, 64)?;
    let running = row.at("running").as_bool().ok_or("missing VM state")?;
    for field in ["saved", "listener"] {
        if row.get(field) != Some(&V::Null) && !(1..=65535).contains(&uint(&row, field)?) {
            return Err("invalid forward destination".into());
        }
    }
    let saved = row.at("saved") != &V::Null;
    let live = row.at("listener") != &V::Null;
    if live && (!running || (saved && row.at("saved") != row.at("listener"))) {
        return Err("active listener differs from saved mapping".into());
    }
    row.put("host", string(&api.name))?;
    row.put("host_id", string(api.host.field("id")?))?;
    row.put("ready", V::Bool(saved && live))?;
    row.put("deferred", V::Bool(saved && !running))?;
    Ok(row)
}

fn check(row: &V, guest: &V) -> Result<bool> {
    for field in ["saved", "listener"] {
        if row.at(field) != &V::Null && row.at(field) != guest {
            return Err("port already points at another destination".into());
        }
    }
    Ok(row.at("saved") == guest
        && (row.at("deferred") == &V::Bool(true) || row.at("ready") == &V::Bool(true)))
}

pub(super) fn status(ctx: &Context, o: &Options, name: &str, port: u64, wait: bool) -> Result<()> {
    let host = o.node.as_deref().ok_or("select --node HOST")?;
    if !(1..=65535).contains(&port) {
        return Err("invalid TCP port".into());
    }
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let mut api = target(ctx, host, &view, end)?;
    let vm = api.call("vm", "get", &obj!("name"=>string(name)), "read")?;
    let pin = obj!("name"=>string(name),"uuid"=>string(vm.at("vm").field("uuid")?),"port"=>V::Int(port.into()));
    let mut row = read(&mut api, &pin)?;
    let saved = row.at("saved").clone();
    while wait && row.at("ready") != &V::Bool(true) {
        if saved == V::Null {
            return Err("no saved TCP forward".into());
        }
        if Instant::now() + Duration::from_millis(400) >= end {
            return Err(Error(5, "waiting for TCP listener".into()));
        }
        std::thread::sleep(Duration::from_millis(400));
        row = read(&mut api, &pin)?;
        if row.at("saved") != &saved {
            return Err("saved forward changed".into());
        }
    }
    commands::show(row)
}

pub(super) fn command(
    ctx: &Context,
    o: &Options,
    cmd: &str,
    m: Manifest,
    exit: bool,
) -> Result<()> {
    let host = m.host.ok_or("missing host")?;
    let id = m.host_id.ok_or("missing host ID")?;
    let pin = obj!("name"=>string(m.name),"uuid"=>string(m.uuid.ok_or("missing VM UUID")?),
        "port"=>V::Int(m.port.ok_or("missing port")?.into()));
    let guest = V::Int(m.guest_port.ok_or("missing guest port")?.into());
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let mut api = target(ctx, &host, &view, end)?;
    if api.host.field("id")? != id {
        return Err("different API host".into());
    }
    let old = read(&mut api, &pin)?;
    let change = !check(&old, &guest)?;
    if cmd == "diff" || o.dry {
        commands::show(
            obj!("kind"=>string("TCPForward"),"current"=>old,"guest_port"=>guest,"change"=>V::Bool(change)),
        )?;
        if exit && change {
            return Err(Error(5, "changes pending".into()));
        }
        return Ok(());
    }
    if !change {
        return commands::show(old);
    }
    commands::ready(&mut api, "vmctl", "forward_apply", "action")?;
    let plan = obj!("kind"=>string("tcp_forward"),"owner"=>identity(&view,&host)?,"host_id"=>string(id),
        "pin"=>pin,"guest_port"=>guest,"config_sha256"=>old.at("config_sha256").clone());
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
    let pin = plan.at("pin");
    let guest = plan.at("guest_port");
    let mut now = read(&mut api, pin)?;
    if !check(&now, guest)? {
        if r.observing()
            || r.data.get("accepted").is_some()
            || now.at("config_sha256") != plan.at("config_sha256")
        {
            return Err("mapping changed or incomplete, run diff again".into());
        }
        let mut body = pin.clone();
        body.put("guest_port", guest.clone())?;
        body.put("config_sha256", plan.at("config_sha256").clone())?;
        commands::ready(&mut api, "vmctl", "forward_apply", "action")?;
        if let Err(e) = api.call("vmctl", "forward_apply", &body, "action") {
            // A bind refusal with both preconditions still intact is
            // terminal. Never close an indeterminate or partial publication.
            if e.0 == 1
                && e.1.starts_with("HTTP 409 ")
                && read(&mut api, pin).is_ok_and(|v| v == now)
            {
                r.data.put("outcome", string("refused"))?;
                r.finish()?;
            }
            return Err(e);
        }
        now = read(&mut api, pin).map_err(|e| Error(4, e.1))?;
        if !check(&now, guest)? {
            return Err(Error(
                4,
                "forward not confirmed, inspect saved and active ports".into(),
            ));
        }
    }
    if r.data.get("accepted").is_none() {
        r.mark("accepted", now.at("config_sha256").clone())?;
    }
    if r.data.get("complete").is_none() {
        r.finish()?;
    }
    Ok(now)
}
