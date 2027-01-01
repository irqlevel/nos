//! Resolve a resource to one endpoint before any action or job is sent.
use super::*;
use api::Api;
use config::Context;
use inventory::{member, method, registry, scan, target};
use request::Request;

pub fn show(v: V) -> Result<()> {
    println!("{}", v.json());
    Ok(())
}
pub fn job_id(v: &V) -> Result<u64> {
    v.at("id")
        .as_u64()
        .ok_or_else(|| Error(4, "missing job ID, check jobs before retrying".into()))
}
pub fn boot(api: &mut Api) -> Result<String> {
    Ok(api
        .call("system", "info", &obj!(), "read")?
        .field("boot_id")?
        .into())
}
pub fn ready(api: &mut Api, p: &str, m: &str, kind: &str) -> Result<()> {
    if kind != "read" && api.host.at("client").text("role") != "admin" {
        return Err(Error(1, "administrator role required".into()));
    }
    if method(&api.get("/v1/providers")?, p, m)? != kind {
        return Err(format!("method kind changed for {p}.{m}").into());
    }
    Ok(())
}
pub fn job(api: &mut Api, p: &str, m: &str, params: &V, wait: bool, direct: bool) -> Result<V> {
    let epoch = if direct { None } else { Some(boot(api)?) };
    let mut reply = api.call(p, m, params, "job")?;
    let id = job_id(&reply)?;
    if let Some(epoch) = epoch {
        let handle = format!("{}/{}/{}/{}", api.name, api.host.field("id")?, epoch, id);
        eprintln!("accepted {handle}");
        if !wait {
            reply.put("handle", string(handle))?
        }
    }
    if wait {
        api.follow(id)
    } else {
        Ok(reply)
    }
}
fn raw(ctx: &Context, o: &Options, cmd: &str, mut a: Args) -> Result<()> {
    if o.dry || o.wait.is_some() || o.via.is_some() {
        return Err("unexpected dry-run, wait or via flag".into());
    }
    let mut node = o.node.as_deref();
    if matches!(cmd, "job" | "wait" | "cancel") {
        let mut action = cmd.to_string();
        let mut handle = a.pop()?;
        if cmd == "job" && matches!(handle.as_str(), "wait" | "cancel" | "get") {
            action = handle;
            handle = a.pop()?
        }
        let parts: Vec<_> = handle.split('/').collect();
        let (id, identity) = match parts.as_slice() {
            [n] if ctx.direct => (number(n)?, None),
            [host, id, epoch, n] if !ctx.direct && node.is_none_or(|x| x == *host) => {
                node = Some(host);
                (number(n)?, Some((*id, *epoch)))
            }
            _ => return Err("expected handle NODE/HOST_UUID/BOOT_ID/JOB".into()),
        };
        let mut api = ctx.one(node, o.deadline())?;
        if let Some((id, epoch)) = identity {
            if api.host.text("id") != id || boot(&mut api)? != epoch {
                return Err("host has changed or rebooted".into());
            }
        }
        let since = if (action == "job" || action == "get") && !a.0.is_empty() {
            format!("?notes_since={}", number(&a.pop()?)?)
        } else {
            String::new()
        };
        a.done()?;
        return show(match action.as_str() {
            "cancel" => api.cancel(id)?,
            "wait" => api.follow(id)?,
            _ => api.get(&format!("/v1/jobs/{id}{since}"))?,
        });
    }
    let mut api = ctx.one(node, o.deadline())?;
    match cmd {
        "host" => {
            a.done()?;
            show(api.host)
        }
        "providers" | "describe" | "jobs" => {
            let path = if cmd == "describe" {
                format!("/v1/providers/{}", label(&a.pop()?)?)
            } else {
                format!("/v1/{cmd}")
            };
            a.done()?;
            show(api.get(&path)?)
        }
        "call" | "start" => {
            let p = a.pop()?;
            let m = a.pop()?;
            let body = if a.0.is_empty() {
                obj!()
            } else {
                parse(a.pop()?.as_bytes(), &Limits::PARAMS)?
            };
            a.done()?;
            if cmd == "start" {
                show(job(&mut api, &p, &m, &body, false, ctx.direct)?)
            } else {
                show(api.call(&p, &m, &body, "action")?)
            }
        }
        "stream" => {
            let query = if !a.0.is_empty() {
                let channels = a.pop()?;
                for c in channels.split(',') {
                    label(c)?;
                }
                format!("?channels={channels}")
            } else {
                String::new()
            };
            let duration = if a.0.is_empty() {
                None
            } else {
                let n = a.pop()?.parse::<f64>().map_err(|_| "invalid seconds")?;
                Some(Duration::try_from_secs_f64(n).map_err(|_| "invalid duration")?)
            };
            a.done()?;
            stream::run(&mut api, &query, false, o.timeout, duration)
        }
        _ => Err("unknown command".into()),
    }
}
fn list(ctx: &Context, o: &Options, vms: bool, mut args: Args) -> Result<()> {
    let watch = args.flag("--watch");
    let selector = if ctx.direct {
        None
    } else {
        args.opt("--selector")?
    };
    args.done()?;
    if o.dry || o.wait.is_some() {
        return Err("unexpected dry-run or wait flag".into());
    }
    loop {
        if ctx.direct {
            let mut api = ctx.one(None, o.deadline())?;
            if vms {
                let body = api.call("vm", "list", &obj!(), "read")?;
                if o.format == "json" {
                    show(body)?
                } else {
                    for v in body.list("vms")? {
                        let name = v
                            .at("name")
                            .as_str()
                            .map_or_else(|| format!("vm{}", v.at("id").json()), str::to_owned);
                        let uptime = v
                            .at("uptime_ms")
                            .as_u64()
                            .map_or_else(String::new, |ms| format!("{} s", ms / 1000));
                        println!(
                            "{name:20} {:9} {:>2} cpu  {:>5} MiB  {:15} {uptime}",
                            v.text("state"),
                            v.at("cpus").json(),
                            v.at("memory_mib").json(),
                            v.at("ip").as_str().unwrap_or("-")
                        )
                    }
                }
            } else {
                show(api.call("cluster", "inventory", &obj!(), "read")?)?
            }
        } else {
            let mut result = scan(ctx, o, vms, o.deadline())?;
            if let Some(s) = &selector {
                result.select(s, vms)?;
            }
            result.display(o, vms)?
        }
        if !watch {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}
fn candidate(api: &mut Api) -> Result<V> {
    let status = api.call("cluster", "status", &obj!(), "read")?;
    let me = status.at("this_host");
    if status.at("member") != &V::Bool(false)
        || status.get("stopped") != Some(&V::Null)
        || me.text("name") != api.name
        || me.at("serving") != &V::Bool(true)
    {
        return Err("expected a nonmember with ipcnet serving under its enrolled name".into());
    }
    Ok(me.clone())
}
fn join(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    let name = a.pop()?;
    a.done()?;
    if ctx.direct || o.node.is_some() || o.via.is_none() || o.wait == Some(false) {
        return Err("use node join NAME --via MEMBER in a context".into());
    }
    let end = o.deadline();
    let (mut source, view) = registry(ctx, o.via.as_deref(), end)?;
    let mut dest = ctx.one(Some(&name), end)?;
    if member(&view, &name).is_ok() {
        inventory::verify(&mut dest, &view)?;
        return show(member(&view, &name)?.clone());
    }
    if view
        .list("invitations")?
        .iter()
        .any(|i| i.text("host") == name)
    {
        return Err("pending invitation, inspect cluster hosts before revoking by ID".into());
    }
    let me = candidate(&mut dest)?;
    config::check_hex(me.field("key")?, 64)?;
    let mut params =
        obj!("host"=>string(&name),"key"=>me.at("key").clone(),"ip"=>string(me.field("ip")?));
    if let Some(port) = me.at("port").as_u64() {
        params.put("port", V::Int(port.into()))?
    }
    ready(&mut source, "cluster", "invite", "action")?;
    ready(&mut dest, "cluster", "join", "job")?;
    boot(&mut dest)?;
    if o.dry {
        return show(params);
    }
    let invitation = source.call("cluster", "invite", &params, "action")?;
    eprintln!("invitation {} for {name}", invitation.at("id").json());
    let token = invitation
        .field("token")
        .map_err(|_| Error(4, "check cluster hosts for the pending invitation".into()))?;
    let body = obj!("token"=>string(token));
    job(&mut dest, "cluster", "join", &body, true, false).map_err(|e| {
        Error(
            e.0,
            "join interrupted or refused, inspect cluster hosts and candidate jobs".into(),
        )
    })?;
    let (_, next) = registry(ctx, o.via.as_deref(), end).map_err(|e| Error(4, e.1))?;
    inventory::verify(&mut dest, &next).map_err(|e| Error(4, e.1))?;
    show(member(&next, &name)?.clone())
}
fn node_read(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    let (p, m) = match a.pop()?.as_str() {
        "net" => ("net", a.pop()?),
        "api" => ("api", a.pop()?),
        "disks" => ("block", "disks".into()),
        "mounts" => ("fs", "mounts".into()),
        _ => return Err("unknown node read".into()),
    };
    if !matches!(
        (p, m.as_str()),
        ("net", "interfaces" | "tcp" | "arp")
            | ("api", "status" | "clients")
            | ("fs", "mounts")
            | ("block", "disks")
    ) {
        return Err("unknown node read".into());
    }
    let node = if o.node.is_none() && !ctx.direct {
        Some(a.pop()?)
    } else {
        o.node.clone()
    };
    a.done()?;
    if o.dry || o.wait.is_some() {
        return Err("unexpected flags for read".into());
    }
    let mut api = ctx.one(node.as_deref(), o.deadline())?;
    ready(&mut api, p, &m, "read")?;
    show(api.call(p, &m, &obj!(), "read")?)
}
pub fn execute(ctx: &Context, o: &Options, cmd: &str, mut a: Args) -> Result<()> {
    match cmd {
        "controller" => return controller::command(ctx, o, a),
        "db" => return database::command(ctx, o, a),
        "image" => return image::command(ctx, o, a),
        "operation" | "op" => return operations::command(ctx, o, a),
        "diff" | "apply" | "status" => return reconcile::command(ctx, o, cmd, a),
        "wait"
            if a.0.first().is_some_and(|s| {
                matches!(
                    s.as_str(),
                    "vnet" | "vm" | "vnetport" | "vnetfirewall" | "hostfirewall" | "tcpforward"
                )
            }) =>
        {
            return reconcile::command(ctx, o, cmd, a)
        }
        _ => {}
    }
    if matches!(
        cmd,
        "host"
            | "providers"
            | "describe"
            | "call"
            | "start"
            | "jobs"
            | "job"
            | "wait"
            | "cancel"
            | "stream"
    ) {
        return raw(ctx, o, cmd, a);
    }
    if cmd == "nodes" {
        return list(ctx, o, false, a);
    }
    let verb = a.0.first().map(String::as_str);
    if matches!(cmd, "vm" | "node") && verb == Some("list") {
        a.pop()?;
        return list(ctx, o, cmd == "vm", a);
    }
    if cmd == "vm"
        && matches!(
            verb,
            Some("manage" | "managed" | "desired" | "unmanage" | "relocate")
        )
    {
        return managed::command(ctx, o, a);
    }
    if cmd == "node" {
        match verb {
            Some("join") => {
                a.pop()?;
                return join(ctx, o, a);
            }
            Some("remove" | "drain") => return drain::command(ctx, o, a),
            Some("config") => {
                a.pop()?;
                return node::settings(ctx, o, a);
            }
            Some("net" | "api" | "disks" | "mounts") => return node_read(ctx, o, a),
            _ => {}
        }
    }
    let automatic = cmd == "vm" && verb == Some("create") && !ctx.direct && o.node.is_none();
    let policy = if automatic {
        a.opt("--placement")?
    } else {
        None
    };
    let mut r = Request::parse(cmd, a, o, ctx.direct)?;
    let (p, m) = (r.provider, r.method.as_str());
    if p == "vm"
        && !ctx.direct
        && r.body.get("name").is_some()
        && managed::manual(ctx, o, m, r.body.field("name")?, r.node.as_deref())?
    {
        return Ok(());
    }
    if p == "vm" && m == "migrate" {
        return migration::command(ctx, o, r.node.as_deref().ok_or("choose --from")?, r.body);
    }
    let end = o.deadline();
    if automatic {
        let (mut owner, plan) = placement::select(ctx, o, &r.body, policy.as_deref(), end)?;
        if o.dry {
            return show(plan);
        }
        // Exactly one submission. A lost response must never move a
        // possibly successful request to a second host.
        r.body.put("check_capacity", V::Bool(true))?;
        if !ctx.control.is_empty() {
            r.body.put("budget_group", string(&ctx.control))?;
            for key in ["reserved_cpus", "reserved_mib"] {
                r.body.put(key, plan.at(key).clone())?;
            }
        }
        eprintln!("selected {}", owner.name);
        let mut reply = operations::submit_reserved(
            ctx,
            &mut owner,
            m,
            &r.body,
            o.wait.unwrap_or(true),
            plan.get("capacity_revision"),
        )?;
        reply.put("node", string(owner.name))?;
        return show(reply);
    }
    let mut expected = None;
    let view;
    let mut api = if ctx.direct {
        ctx.one(None, end)?
    } else if p == "cluster" && m == "init" {
        if !ctx.cluster.is_empty() {
            return Err("context already bound".into());
        }
        let mut api = ctx.one(r.node.as_deref(), end)?;
        candidate(&mut api)?;
        api
    } else if p == "cluster" {
        if r.node.is_some() && o.via.is_some() {
            return Err("choose --node or --via".into());
        }
        if m == "status" && r.node.is_some() {
            ctx.one(r.node.as_deref(), end)?
        } else {
            let (api, v) = registry(ctx, o.via.as_deref().or(r.node.as_deref()), end)?;
            if m == "inventory" {
                return show(v);
            }
            if m == "maintenance" || m == "address" {
                member(&v, r.body.field("host")?)?;
            }
            api
        }
    } else if matches!(p, "nbs" | "vnet") {
        if r.node.is_some() && o.via.is_some() {
            return Err("choose a single group endpoint".into());
        }
        let name = o
            .via
            .as_deref()
            .or(r.node.as_deref())
            .ok_or("choose --via GROUP_MEMBER")?;
        let (_, v) = registry(ctx, None, end)?;
        let mut api = target(ctx, name, &v, end)?;
        if m != "status" {
            let status = api.call(p, "status", &obj!(), "read")?;
            if status.get("stopped") != Some(&V::Null)
                || status.at("member").as_bool() != Some(m != "init")
            {
                return Err("wrong group membership or stopped member".into());
            }
        }
        api
    } else {
        let owner = p == "vm" && r.body.get("name").is_some() && !matches!(m, "create" | "image");
        let name = if owner && r.node.is_none() {
            let inventory = scan(ctx, o, true, end)?;
            let found = inventory.unique(r.body.field("name")?)?;
            let name = found.field("owner")?.to_owned();
            expected = Some(found.at("uuid").clone());
            view = inventory.view;
            name
        } else {
            let name = r.node.clone().ok_or("choose --node")?;
            view = registry(ctx, o.via.as_deref(), end)?.1;
            name
        };
        if p == "vm"
            && matches!(m, "create" | "start" | "clone")
            && member(&view, &name)?.at("maintenance") == &V::Bool(true)
        {
            return Err("host is in maintenance".into());
        }
        target(ctx, &name, &view, end)?
    };
    ready(&mut api, p, m, &r.kind)?;
    if r.console {
        return stream::run(
            &mut api,
            &format!("?channels=console&vm={}", label(r.body.field("name")?)?),
            true,
            o.timeout,
            None,
        );
    }
    if p == "vm"
        && !ctx.direct
        && r.kind != "read"
        && r.body.get("name").is_some()
        && !matches!(m, "create" | "image")
    {
        let name = r.body.field("name")?.to_string();
        let before = api.call("vm", "get", &obj!("name"=>string(&name)), "read")?;
        let uuid = before.at("vm").field("uuid")?.to_string();
        if expected.is_some_and(|v| v.as_str() != Some(&uuid)) {
            return Err("VM identity changed during lookup".into());
        }
        if matches!(m, "start" | "stop" | "restart" | "delete") {
            let descriptor = api.get("/v1/providers/vm")?;
            if descriptor
                .at("methods")
                .at(m)
                .at("params")
                .get("expected_uuid")
                .is_none()
            {
                return Err("owner lacks UUID check".into());
            }
            r.body.put("expected_uuid", string(&uuid))?;
        }
    }
    if o.dry {
        if let V::Object(fields) = &mut r.body {
            for (k, v) in fields {
                if matches!(k.as_str(), "password" | "user_data") {
                    *v = string("[redacted]")
                }
            }
        }
        return show(
            obj!("node"=>string(&api.name),"provider"=>string(p),"method"=>string(m),"params"=>r.body,"checks"=>string("client only, runtime checks pending")),
        );
    }
    let wait = o.wait.unwrap_or(true);
    let response = if p == "vm" && r.kind == "job" {
        operations::submit(ctx, &mut api, m, &r.body, wait)?
    } else if r.kind == "job" {
        job(&mut api, p, m, &r.body, wait, ctx.direct)?
    } else {
        api.call(p, m, &r.body, &r.kind)?
    };
    if p == "cluster" && m == "init" && !ctx.direct {
        eprintln!("bind this registry with nosctl config bind {}", api.name)
    }
    show(response)
}
