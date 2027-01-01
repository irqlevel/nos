//! Opt-in power reconciliation. Ordinary jobs remain observation-only.
//! Crash recovery on another host requires a verified, persistent power
//! fence and a prepared standby. No management outage proves isolation.
use super::*;
use api::Api;
use config::Context;
use groups::uint;
use inventory::{member, registry, target};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

const PREFIX: &str = "resources/vm/";

fn request(ctx: &Context, name: &str, action: &str, revision: u64) -> Result<V> {
    let mut p = database::params(ctx);
    p.put("action", string(action))?;
    p.put("vm", string(label(name)?))?;
    p.put("expected", V::Int(revision.into()))?;
    Ok(p)
}

fn update(db: &mut Api, body: &V) -> Result<u64> {
    let r = db.call("rdb", "placement", body, "action")?;
    if r.at("matched") != &V::Bool(true) {
        return Err("placement conflict".into());
    }
    uint(&r, "revision")
}

fn read(db: &mut Api, ctx: &Context, key: &str) -> Result<Option<V>> {
    database::current(db, &database::params(ctx), key)
}

fn desired(db: &mut Api, ctx: &Context, name: &str, row: &V) -> Result<V> {
    let d = read(db, ctx, &format!("desired/{name}"))?.ok_or("missing desired state")?;
    if uint(&d, "created")? != uint(row, "created")? {
        return Err("placement changed".into());
    }
    Ok(d)
}

pub fn document(ctx: &Context, row: &V) -> Result<V> {
    let doc = parse(row.field("value")?.as_bytes(), &Limits::PARAMS)?;
    if doc.field("cluster")? != ctx.cluster
        || row.field("key")? != format!("{PREFIX}{}", label(doc.field("name")?)?)
    {
        return Err("foreign placement".into());
    }
    Ok(doc)
}

fn endpoint<'a>(view: &'a V, spec: &V, spare: bool) -> Result<&'a V> {
    let h = member(view, spec.field(if spare { "standby" } else { "host" })?)?;
    if uint(h, "node")? != uint(spec, if spare { "standby_id" } else { "node" })?
        || h.at("moving_to") != &V::Null
    {
        return Err("owner identity changed".into());
    }
    Ok(h)
}

fn definition(api: &mut Api, name: &str) -> Result<V> {
    api.call("vm", "get", &obj!("name"=>string(name)), "read")
}

pub fn limit(ctx: &Context, api: &mut Api, vm: &V) -> Result<V> {
    let ask = obj!("budget_group"=>string(&ctx.control),"cpus"=>vm.at("cpus").clone(),"memory_mib"=>vm.at("memory_mib").clone());
    let c = api.call("vm", "capacity", &ask, "read")?;
    if uint(&c, "available_cpus")? < uint(vm, "cpus")?
        || uint(&c, "free_bytes")? < uint(&c, "required_bytes")?
    {
        return Err("host does not fit the VM".into());
    }
    Ok(
        obj!("cpus"=>V::Int(uint(&c,"cpus")?.min(uint(&c,"available_cpus")?.saturating_add(c.at("resident_cpus").as_u64().unwrap_or(0))).into()),
             "memory_mib"=>V::Int((uint(&c,"memory_bytes")? >> 20).min((uint(&c,"free_bytes")? >> 20).saturating_add(c.at("resident_mib").as_u64().unwrap_or(0))).into())),
    )
}

fn stopped(v: &V, uuid: &str) -> Result<()> {
    let vm = v.at("vm");
    if vm.field("uuid")? != uuid
        || vm.text("state") != "off"
        || vm.at("folder") != &V::Bool(true)
        || vm.at("protected") != &V::Bool(false)
    {
        return Err("need an unprotected, powered-off VM with a stable UUID".into());
    }
    Ok(())
}

// Only the digest enters RDB. The host checks it again under the
// configuration lock before acknowledging a durable binding.
fn digest<'a>(row: &'a V, ctx: &Context) -> Result<&'a str> {
    if row.get("control_group").is_some() && row.text("control_group") != ctx.control {
        return Err("VM belongs to another control group".into());
    }
    let digest = row.field("config_sha256")?;
    codec::unhex::<32>(digest).ok_or("invalid VM configuration digest")?;
    Ok(digest)
}

fn portable(
    ctx: &Context,
    view: &V,
    doc: &mut V,
    src: &mut Api,
    dst: &mut Api,
    row: &V,
) -> Result<()> {
    let name = doc.field("name")?.to_owned();
    let staging = doc.at("prepare") == &V::Bool(true);
    if staging {
        commands::ready(src, "vmctl", "standby_prepare", "action")?;
        commands::ready(dst, "vmctl", "standby_prepare", "action")?;
        if dst
            .call("vm", "list", &obj!(), "read")?
            .list("vms")?
            .iter()
            .any(|v| v.text("name") == name || v.at("uuid") == doc.at("uuid"))
        {
            return Err("standby already contains this name or UUID".into());
        }
    } else {
        let other = definition(dst, &name)?;
        stopped(&other, doc.field("uuid")?)?;
        if digest(&other, ctx)? != doc.field("config_sha256")? {
            return Err("standby vm.toml differs".into());
        }
    }
    if row.at("config").at("has_pci") != &V::Bool(false) {
        return Err("standby cannot use PCI passthrough".into());
    }
    doc.put("standby_limit", limit(ctx, dst, row.at("vm"))?)?;
    let nbs = groups::read(src, "nbs", None)?;
    groups::read(dst, "nbs", Some(nbs.field("group_id")?))?;
    let mut volumes = vec![];
    let disks = row.list("disks")?;
    for (index, d) in disks.iter().enumerate() {
        if index + 1 == disks.len()
            && d.text("file") == "seed.iso"
            && d.at("read_only") == &V::Bool(true)
        {
            let args = obj!("name"=>string(&name),"uuid"=>doc.at("uuid").clone());
            let hash = src.call("vmctl", "seed_digest", &args, "read")?;
            config::check_hex(hash.field("seed_sha256")?, 64)?;
            if !staging && dst.call("vmctl", "seed_digest", &args, "read")? != hash {
                return Err("standby seed differs".into());
            }
            doc.put("seed_sha256", hash.at("seed_sha256").clone())?;
            continue;
        }
        let key = d
            .field("path")?
            .strip_prefix("nbs:")
            .ok_or("standby requires NBS storage")?;
        let vol = groups::volume(src, key)?;
        if d.at("read_only") != &V::Bool(false)
            || vol.text("health") != "ok"
            || vol.get("writer") != Some(&V::Null)
            || !vol.list("readers")?.is_empty()
        {
            return Err("standby requires healthy idle writable NBS volumes".into());
        }
        volumes.push(obj!("name"=>string(key),"volume"=>vol.at("volume").clone()));
    }
    if volumes.is_empty() {
        return Err("missing portable storage".into());
    }
    doc.put("volumes", V::List(volumes))?;
    doc.put("nbs", nbs.at("group_id").clone())?;
    if row.at("vm").at("net") == &V::Bool(true) {
        if !row.at("vm").text("network").starts_with("vnet:") {
            return Err("standby requires VNet".into());
        }
        let net = groups::read(src, "vnet", None)?;
        groups::read(dst, "vnet", Some(net.field("group_id")?))?;
        groups::compatible(
            ctx,
            view,
            &net,
            "vnet",
            "port_take",
            Instant::now() + ctx.timeout,
        )?;
        let ports = net
            .list("ports")?
            .iter()
            .filter(|p| p.at("vm") == doc.at("uuid"))
            .collect::<Vec<_>>();
        let [port] = ports.as_slice() else {
            return Err("need exactly one VNet port".into());
        };
        if uint(port, "node")? != uint(doc, "node")? {
            return Err("foreign VNet binding".into());
        }
        doc.put(
            "port",
            obj!("id"=>port.at("id").clone(),"vni"=>port.at("vni").clone(),
                            "generation"=>port.at("generation").clone()),
        )?;
        doc.put("vnet", net.at("group_id").clone())?;
    }
    Ok(())
}

fn binding(ctx: &Context, spec: &V) -> V {
    obj!("name"=>spec.at("name").clone(),"uuid"=>spec.at("uuid").clone(),"group_id"=>string(&ctx.control))
}

pub fn route(ctx: &Context, api: &mut Api, view: &V) -> Result<()> {
    let row = api.call(
        "vmctl",
        "control",
        &obj!("group_id"=>string(&ctx.control)),
        "read",
    )?;
    if row.field("group_id")? != ctx.control
        || row.field("cluster_id")? != ctx.cluster
        || uint(&row, "node")? != uint(member(view, &api.name)?, "node")?
        || uint(&row, "member")? == 0
    {
        return Err("unconfirmed control route".into());
    }
    member(view, row.field("via")?)?;
    Ok(())
}

pub fn adopt(
    ctx: &Context,
    o: &Options,
    mut a: Args,
    name: &str,
    db: &mut Api,
    old: Option<&V>,
    created: Option<(&str, &V, Option<&str>)>,
) -> Result<V> {
    let host = o.node.as_deref().ok_or("select the VM owner with --node")?;
    let policy = a.opt("--restart")?.unwrap_or_else(|| "never".into());
    let mut peer = a.opt("--standby")?;
    let automatic = peer.as_deref() == Some("auto");
    let prepare = a.flag("--prepare") || automatic;
    if prepare && policy != "anywhere" {
        return Err("--prepare requires --restart anywhere".into());
    }
    let power = a.opt("--power")?.unwrap_or_else(|| "stopped".into());
    a.done()?;
    if !matches!(power.as_str(), "running" | "stopped")
        || !matches!(policy.as_str(), "here" | "never" | "anywhere")
        || (policy == "anywhere") != peer.is_some()
        || peer.as_deref() == Some(host)
    {
        return Err("use --restart never|here, or --restart anywhere --standby OTHER".into());
    }
    let end = o.deadline();
    let (_, view) = registry(ctx, None, end)?;
    let mut src = target(ctx, host, &view, end)?;
    let row = definition(&mut src, name)?;
    if automatic {
        peer = Some(if let Some(prev) = old {
            document(ctx, prev)?.field("standby")?.to_owned()
        } else {
            let mut probe = obj!("cpus"=>row.at("vm").at("cpus").clone(),
                "memory_mib"=>row.at("vm").at("memory_mib").clone(),"network"=>row.at("vm").at("network").clone());
            if let Some(model) = row.at("config").get("cpu_model") {
                probe.put("cpu_model", model.clone())?;
            }
            placement::standby(ctx, &view, host, name, &probe, end)?
        });
    }
    let mut dst = peer
        .as_deref()
        .map(|h| target(ctx, h, &view, end))
        .transpose()?;
    for api in std::iter::once(&mut src).chain(dst.iter_mut()) {
        route(ctx, api, &view)?;
        commands::ready(api, "vmctl", "bind", "action")?;
        commands::ready(api, "vmctl", "power", "job")?;
        if member(&view, &api.name)?.at("maintenance") != &V::Bool(false) {
            return Err("member in maintenance".into());
        }
    }
    let vm = row.at("vm");
    let uuid = vm.field("uuid")?;
    stopped(&row, uuid)?;
    let mut doc = obj!("name"=>string(name),"uuid"=>string(uuid),"cluster"=>string(&ctx.cluster),
        "host"=>string(host),"node"=>member(&view,host)?.at("node").clone(),"restart"=>string(&policy),
        "config_sha256"=>string(digest(&row, ctx)?),
        "cpus"=>vm.at("cpus").clone(),"memory_mib"=>vm.at("memory_mib").clone(),"limit"=>if old.is_none() {limit(ctx,&mut src, vm)?}else{V::Null});
    if let Some((expected, recipe, hash)) = created {
        let body = recipe.at("create");
        if expected != uuid
            || expected.is_empty()
            || hash.is_some_and(|h| h != doc.text("config_sha256"))
            || vm.text("name") != name
            || vm.at("cpus") != body.at("cpus")
            || vm.at("memory_mib") != body.at("memory_mib")
            || vm.at("network") != body.at("network")
            || row.at("config").at("cpu_model") != body.at("cpu_model")
            || !row.list("disks")?.iter().any(|d| {
                d.text("path") == format!("nbs:{name}") && d.at("read_only") == &V::Bool(false)
            })
        {
            return Err("created VM no longer matches the requested definition".into());
        }
        // A stopped guest has no live firewall field. Check the actual
        // port and policy in the same confirmed VNet table revision.
        let net = groups::read(&mut src, "vnet", None)?;
        let policy = reconcile::policy::read(&mut src, &net, body.field("firewall")?)?;
        let ports: Vec<_> = net
            .list("ports")?
            .iter()
            .filter(|p| p.text("vm") == uuid)
            .collect();
        let [port] = ports.as_slice() else {
            return Err("missing or ambiguous VNet port".into());
        };
        if uint(port, "firewall_id")? != uint(&policy, "id")?
            || uint(port, "node")? != uint(&doc, "node")?
            || !net.list("networks")?.iter().any(|n| {
                n.at("vni") == port.at("vni")
                    && Some(n.text("name")) == body.text("network").strip_prefix("vnet:")
            })
        {
            return Err("VNet binding or firewall changed".into());
        }
        let disk = groups::volume(&mut src, name)?;
        if disk.field("kind")? != "volume"
            || disk.field("health")? != "ok"
            || disk.get("writer") != Some(&V::Null)
            || Some(disk.field("origin")?) != body.text("image").strip_prefix("nbs:")
            || uint(&disk, "size")? != uint(body, "size_bytes")?
        {
            return Err("NBS root clone differs from the requested image or size".into());
        }
        doc.put("root_volume", disk.at("volume").clone())?;
        doc.put(
            "root_group",
            groups::read(&mut src, "nbs", None)?.at("group_id").clone(),
        )?;
        doc.put("recipe", recipe.clone())?;
    }
    if let Some(api) = dst.as_mut() {
        if prepare {
            doc.put("prepare", V::Bool(true))?;
        }
        doc.put("standby", string(&api.name))?;
        doc.put("standby_id", member(&view, &api.name)?.at("node").clone())?;
        if old.is_none() {
            portable(ctx, &view, &mut doc, &mut src, api, &row)?;
        }
    }
    let revision = if let Some(row) = old {
        let saved = document(ctx, row)?;
        for k in [
            "name",
            "uuid",
            "cluster",
            "host",
            "node",
            "restart",
            "config_sha256",
            "cpus",
            "memory_mib",
            "standby",
            "standby_id",
        ] {
            if saved.at(k) != doc.at(k) {
                return Err("existing placement differs".into());
            }
        }
        doc = saved;
        uint(&desired(db, ctx, name, row)?, "modified")?
    } else {
        if o.dry {
            return Ok(doc);
        }
        let mut p = request(ctx, name, "adopt", 0)?;
        p.put("value", string(doc.json()))?;
        p.put("power", string(power))?;
        update(db, &p)?
    };
    if o.dry {
        return Ok(doc);
    }
    // A client killed here leaves an inert decision. Repeating manage
    // binds any missing copy. Running requires all durable acknowledgements.
    let mut p = binding(ctx, &doc);
    p.put("expected", V::Int(revision.into()))?;
    src.call("vmctl", "bind", &p, "action")?;
    if let Some(api) = dst.as_mut() {
        if doc.at("prepare") == &V::Bool(true) {
            api.call("vmctl", "standby_prepare", &p, "action")?;
        }
        api.call("vmctl", "bind", &p, "action")?;
    }
    Ok(obj!("placement"=>doc,"revision"=>V::Int(revision.into())))
}

// A planned, one-way move uses two stopped and durably bound
// definitions. The decision and its receipt share a single Raft entry.
fn relocate(ctx: &Context, o: &Options, mut a: Args, db: &mut Api, doc: &V, d: &V) -> Result<()> {
    let name = doc.field("name")?;
    let uuid = doc.field("uuid")?;
    let dest = a.need("--to")?;
    let start = a.flag("--start");
    if !o.dry && a.need("--confirm")? != name {
        return Err("confirm the VM name".into());
    }
    a.done()?;
    if doc.text("restart") != "anywhere" || doc.field("standby")? != dest {
        return Err("select the prepared standby of an anywhere placement".into());
    }
    let rev = uint(d, "modified")?;
    if d.text("value").starts_with("standby-") {
        let receipt =
            read(db, ctx, &format!("relocations/{name}"))?.ok_or("already failed over")?;
        if receipt.field("value")? != uuid
            || uint(&receipt, "modified")? < uint(d, "created")?
            || uint(&receipt, "modified")? > rev
        {
            return Err("different relocation receipt".into());
        }
        return commands::show(
            obj!("replay"=>V::Bool(true),"owner"=>string(dest),"decision"=>d.clone()),
        );
    }
    if d.text("value") != "stopped" {
        return Err("set desired stopped and wait for shutdown first".into());
    }
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let owner = endpoint(&view, doc, false)?.field("name")?;
    if endpoint(&view, doc, true)?.at("maintenance") != &V::Bool(false) {
        return Err("standby in maintenance".into());
    }
    let mut src = target(ctx, owner, &view, end)?;
    let mut dst = target(ctx, &dest, &view, end)?;
    let source = definition(&mut src, name)?;
    let standby = definition(&mut dst, name)?;
    for (api, row) in [(&mut src, &source), (&mut dst, &standby)] {
        route(ctx, api, &view)?;
        commands::ready(api, "vmctl", "quiesce", "action")?;
        stopped(row, uuid)?;
        if row.text("control_group") != ctx.control
            || digest(row, ctx)? != doc.field("config_sha256")?
        {
            return Err("sealed definition differs from placement".into());
        }
    }
    let mut check = obj!("name"=>string(name),"uuid"=>string(uuid),"node"=>doc.at("node").clone(),
        "config_sha256"=>doc.at("config_sha256").clone());
    portable(ctx, &view, &mut check, &mut src, &mut dst, &source)?;
    for key in ["volumes", "nbs", "vnet", "port", "seed_sha256"] {
        if check.at(key) != doc.at(key) {
            return Err(format!("changed placement dependency: {key}").into());
        }
    }
    let mut p = request(ctx, name, "relocate", rev)?;
    p.put("host", string(&dest))?;
    p.put("uuid", string(uuid))?;
    p.put("power", string(if start { "running" } else { "stopped" }))?;
    if o.dry {
        return commands::show(p);
    }
    let mut proof = binding(ctx, doc);
    proof.put("expected", V::Int(rev.into()))?;
    for api in [&mut src, &mut dst] {
        api.call("vmctl", "quiesce", &proof, "action")?;
    }
    let revision = update(db, &p)?;
    commands::show(
        obj!("committed"=>V::Bool(true),"owner"=>string(dest),"desired"=>p.at("power").clone(),
        "revision"=>V::Int(revision.into())),
    )
}

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    if ctx.control.is_empty() || ctx.direct {
        return Err("bind the control database first".into());
    }
    let verb = a.pop()?;
    if verb != "manage" && o.node.is_some() {
        return Err("--node is only valid for vm manage, the placement selects the owner".into());
    }
    let mut db = database::control(ctx)?;
    if verb == "managed" {
        a.done()?;
        let mut list = Vec::new();
        for row in database::scan(&mut db, &database::params(ctx), PREFIX)? {
            let doc = document(ctx, &row)?;
            let d = desired(&mut db, ctx, doc.field("name")?, &row)?;
            list.push(obj!("placement"=>doc,"power"=>d.at("value").clone(),"revision"=>d.at("modified").clone()));
        }
        return commands::show(obj!("items"=>V::List(list)));
    }
    let name = a.pop()?;
    let key = format!("{PREFIX}{}", label(&name)?);
    let row = read(&mut db, ctx, &key)?;
    if verb == "manage" {
        return commands::show(adopt(ctx, o, a, &name, &mut db, row.as_ref(), None)?);
    }
    if verb == "unmanage" && row.is_none() {
        if !o.dry && a.need("--confirm")? != name {
            return Err("confirm the VM name".into());
        }
        a.done()?;
        let receipt = read(&mut db, ctx, &format!("released/{name}"))?.ok_or("unmanaged VM")?;
        let doc = parse(receipt.field("value")?.as_bytes(), &Limits::PARAMS)?;
        if doc.text("cluster") != ctx.cluster || doc.text("name") != name {
            return Err("wrong release receipt".into());
        }
        let (_, view) = registry(ctx, None, o.deadline())?;
        let host = endpoint(&view, &doc, false)?.field("name")?;
        if !o.dry {
            target(ctx, host, &view, o.deadline())?.call(
                "vmctl",
                "unbind",
                &binding(ctx, &doc),
                "action",
            )?;
        }
        return commands::show(
            obj!("released"=>string(name),"host"=>string(host),"replay"=>V::Bool(true)),
        );
    }
    let row = row.ok_or("unmanaged VM")?;
    let doc = document(ctx, &row)?;
    let d = desired(&mut db, ctx, &name, &row)?;
    let rev = uint(&d, "modified")?;
    if verb == "relocate" {
        return relocate(ctx, o, a, &mut db, &doc, &d);
    }
    if verb == "desired" {
        if a.0.is_empty() {
            return commands::show(obj!("placement"=>doc,"decision"=>d));
        }
        let value = a.pop()?;
        a.done()?;
        return set(ctx, o, &mut db, &name, rev, &value);
    }
    if !o.dry && a.need("--confirm")? != name {
        return Err("confirm the VM name".into());
    }
    a.done()?;
    if !d.text("value").ends_with("stopped") {
        return Err("set desired stopped first".into());
    }
    let (_, view) = registry(ctx, None, o.deadline())?;
    let spare = d.text("value").starts_with("standby-");
    for s in [false, true] {
        if s && doc.get("standby").is_none() {
            break;
        }
        let host = endpoint(&view, &doc, s)?.field("name")?;
        let mut api = target(ctx, host, &view, o.deadline())?;
        stopped(&definition(&mut api, &name)?, doc.field("uuid")?)?;
        if !o.dry {
            let mut proof = binding(ctx, &doc);
            proof.put("expected", V::Int(rev.into()))?;
            api.call("vmctl", "quiesce", &proof, "action")?;
        }
    }
    let p = request(ctx, &name, "release", rev)?;
    if o.dry {
        return commands::show(p);
    }
    update(&mut db, &p)?;
    // A duplicate cold copy remains sealed. Only the last owner is freed.
    let host = endpoint(&view, &doc, spare)?.field("name")?;
    target(ctx, host, &view, o.deadline())?.call(
        "vmctl",
        "unbind",
        &binding(ctx, &doc),
        "action",
    )?;
    commands::show(obj!("released"=>string(name),"host"=>string(host)))
}

fn set(ctx: &Context, o: &Options, db: &mut Api, name: &str, rev: u64, value: &str) -> Result<()> {
    if !matches!(value, "running" | "stopped") {
        return Err("expected running or stopped".into());
    }
    let mut p = request(ctx, name, "power", rev)?;
    p.put("power", string(value))?;
    if o.dry {
        return commands::show(p);
    }
    update(db, &p)?;
    commands::show(obj!("committed"=>V::Bool(true),"power"=>string(value)))
}

/// Power is the only mutable field of a ManagedVM. Never reset attempts
/// by repeating an unchanged decision. A wait follows the same revision.
pub fn power_manifest(
    ctx: &Context,
    o: &Options,
    cmd: &str,
    name: &str,
    intent: Option<(&str, &str)>,
    reviewed: Option<&V>,
) -> Result<V> {
    if ctx.control.is_empty() {
        return Err("bind the control database first".into());
    }
    let end = o.deadline();
    let mut db = database::control(ctx)?;
    let key = format!("{PREFIX}{}", label(name)?);
    let row = read(&mut db, ctx, &key)?.ok_or("adopt the VM first with vm manage")?;
    let spec = document(ctx, &row)?;
    let uuid = spec.field("uuid")?;
    let d = desired(&mut db, ctx, name, &row)?;
    let decision = d.field("value")?;
    let standby = decision.starts_with("standby-");
    let current = decision.strip_prefix("standby-").unwrap_or(decision);
    if !matches!(current, "running" | "stopped") {
        return Err("owner transition in progress".into());
    }
    let (pin, wanted) = intent.unwrap_or((uuid, current));
    if uuid != pin {
        return Err("managed VM UUID differs".into());
    }
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let owner = endpoint(&view, &spec, standby)?;
    let host = owner.field("name")?;
    let changed = wanted != current;
    let apply = changed && cmd == "apply" && !o.dry;
    if (apply || (changed && cmd == "preflight"))
        && wanted == "running"
        && owner.at("maintenance") != &V::Bool(false)
    {
        return Err("owner in maintenance".into());
    }
    let mut rev = uint(&d, "modified")?;
    if apply {
        if let Some(old) = reviewed {
            if old.at("change") != &V::Bool(true) {
                return Err("resource changed since preflight".into());
            }
            if old.text("owner") != host || old.at("revision").as_u64() != Some(rev) {
                return Err("managed decision changed since preflight".into());
            }
        }
        let mut p = request(ctx, name, "power", rev)?;
        p.put("power", string(wanted))?;
        rev = update(&mut db, &p)?;
    }
    let mut result = obj!("kind"=>string("ManagedVM"),"name"=>string(name),"uuid"=>string(uuid),
        "owner"=>string(host),"current"=>string(current),"desired"=>string(wanted),"revision"=>V::Int(rev.into()),
        "change"=>V::Bool(changed),"applied"=>V::Bool(apply));
    let wait = cmd == "wait" || (cmd == "apply" && !o.dry && o.wait == Some(true));
    if wait || cmd == "status" {
        let mut api = target(ctx, host, &view, end)?;
        loop {
            let actual = definition(&mut api, name)?;
            if actual.at("vm").text("uuid") != uuid
                || actual.text("control_group") != ctx.control
                || digest(&actual, ctx)? != spec.field("config_sha256")?
            {
                return Err("managed definition changed".into());
            }
            if uint(&desired(&mut db, ctx, name, &row)?, "modified")? != rev {
                return Err("decision superseded".into());
            }
            let observed = actual.at("vm").field("state")?;
            let ready = matches!(
                (wanted, observed),
                ("running", "running") | ("stopped", "off")
            );
            if ready || !wait {
                result.put("observed", string(observed))?;
                result.put("ready", V::Bool(ready))?;
                break;
            }
            let delay = Duration::from_millis(400);
            if Instant::now() + delay >= end {
                return Err(Error(5, "waiting for managed power".into()));
            }
            std::thread::sleep(delay);
        }
    }
    Ok(result)
}

pub fn manual(
    ctx: &Context,
    o: &Options,
    verb: &str,
    name: &str,
    node: Option<&str>,
) -> Result<bool> {
    if ctx.control.is_empty()
        || !matches!(verb, "start" | "stop" | "restart" | "delete" | "migrate")
    {
        return Ok(false);
    }
    let mut db = database::control(ctx)?;
    let Some(row) = read(&mut db, ctx, &format!("{PREFIX}{name}"))? else {
        return Ok(false);
    };
    let spec = document(ctx, &row)?;
    let d = desired(&mut db, ctx, name, &row)?;
    let owner = if d.text("value").starts_with("standby-") {
        "standby"
    } else {
        "host"
    };
    if node.is_some_and(|n| n != spec.text(owner)) {
        return Err("managed owner differs".into());
    }
    let power = match verb {
        "migrate" if spec.text("restart") != "anywhere" && d.text("value") == "running" => {
            return Ok(false)
        }
        "start" => "running",
        "stop" => "stopped",
        _ => return Err("release managed VM first".into()),
    };
    set(ctx, o, &mut db, name, uint(&d, "modified")?, power)?;
    Ok(true)
}

/// An operator-installed adapter verifies a persistent external power
/// interlock. It must attest the exact host incarnation and challenge.
/// No program path, command line or environment comes from RDB.
fn proof(agent: &Path, spec: &V, rev: u64) -> Result<String> {
    let host = label(spec.field("host")?)?;
    let challenge = obj!("cluster"=>spec.at("cluster").clone(), "host"=>string(host),
        "node"=>spec.at("node").clone(),"uuid"=>spec.at("uuid").clone(),
        "revision"=>V::Int(rev.into()),"nonce"=>V::Int(operations::ticket()?.into()));
    let (mut reader, writer) = std::os::unix::net::UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let mut child = Command::new(agent)
        .arg("verify-off")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
        .stderr(Stdio::null())
        .spawn()?;
    let end = Instant::now() + Duration::from_secs(5);
    let mut read = || -> Result<Vec<u8>> {
        child
            .stdin
            .take()
            .ok_or("no fence input")?
            .write_all(challenge.json().as_bytes())?;
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err("power isolation unconfirmed".into());
                }
                break;
            }
            if Instant::now() >= end {
                return Err("power verification timed out".into());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut bytes = Vec::new();
        let mut block = [0; 1024];
        while bytes.len() <= 4096 {
            if Instant::now() >= end {
                return Err("fence output timed out".into());
            }
            match reader.read(&mut block) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&block[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(bytes)
    };
    let bytes = match read() {
        Ok(v) => v,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    if bytes.len() > 4096 {
        return Err("oversized power receipt".into());
    }
    let v = parse(&bytes, &Limits::PARAMS)?;
    if v.at("powered_off") != &V::Bool(true)
        || v.at("held") != &V::Bool(true)
        || v.at("challenge").as_object().is_none_or(|fields| {
            fields.len() != 6 || fields.iter().any(|(k, x)| challenge.get(k) != Some(x))
        })
    {
        return Err("external fence did not attest this host and decision".into());
    }
    Ok(label(v.field("receipt")?)?.to_owned())
}

fn failover(
    ctx: &Context,
    db: &mut Api,
    spec: &V,
    decision: &V,
    epoch: u64,
    agent: Option<&Path>,
) -> Result<()> {
    let agent = agent.ok_or("owner unreachable, no external power verifier")?;
    let name = spec.field("name")?;
    let mut rev = uint(decision, "modified")?;
    if decision.text("value") == "running" {
        proof(agent, spec, rev)?;
        let mut p = request(ctx, name, "freeze", rev)?;
        p.put("controller_epoch", V::Int(epoch.into()))?;
        rev = update(db, &p)?;
    }
    let receipt = proof(agent, spec, rev)?;
    let mut p = request(ctx, name, "transfer", rev)?;
    p.put("controller_epoch", V::Int(epoch.into()))?;
    p.put("proof", string(receipt))?;
    update(db, &p)?;
    eprintln!("{name}: standby selected after verified power fencing");
    Ok(())
}

pub fn reconcile(
    ctx: &Context,
    db: &mut Api,
    row: &V,
    epoch: u64,
    agent: Option<&Path>,
) -> Result<()> {
    let spec = document(ctx, row)?;
    let name = spec.field("name")?;
    let d = desired(db, ctx, name, row)?;
    let state = d.field("value")?;
    let standby = state.starts_with("standby-");
    let end = Instant::now() + ctx.timeout;
    let (_, view) = registry(ctx, None, end)?;
    let h = endpoint(&view, &spec, standby)?;
    if state == "fencing" {
        return failover(ctx, db, &spec, &d, epoch, agent);
    }
    if state == "moving" {
        return Ok(());
    }
    let start = state.ends_with("running");
    if start && h.at("maintenance") != &V::Bool(false) {
        return Err("owner in maintenance".into());
    }
    let host = h.field("name")?;
    let until = if agent.is_some() && spec.text("restart") == "anywhere" {
        end.min(Instant::now() + Duration::from_secs(4))
    } else {
        end
    };
    let mut api = match target(ctx, host, &view, until) {
        Ok(api) => api,
        Err(e) if state == "running" && spec.text("restart") == "anywhere" => {
            if agent.is_none() {
                return Err(e);
            }
            let peer = endpoint(&view, &spec, true)?.field("name")?;
            let mut other = target(ctx, peer, &view, end)?;
            route(ctx, &mut other, &view)?;
            stopped(&definition(&mut other, name)?, spec.field("uuid")?)?;
            return failover(ctx, db, &spec, &d, epoch, agent);
        }
        Err(e) => return Err(e),
    };
    api.io.get_mut().sock.until = end;
    let live = definition(&mut api, name)?;
    let vm = live.at("vm");
    if vm.field("uuid")? != spec.field("uuid")? {
        return Err("VM UUID changed".into());
    }
    match (start, vm.field("state")?) {
        (true, "running") | (false, "off") => return Ok(()),
        (true, "off" | "stopped") | (false, "running" | "stopped") => {}
        _ => return Err("power transition in progress".into()),
    }
    let attempt = read(db, ctx, &format!("attempts/{name}"))?;
    let expected = attempt.as_ref().map_or(Ok(0), |e| uint(e, "modified"))?;
    let rev = uint(&d, "modified")?;
    let max = if start && spec.text("restart") == "never" {
        1
    } else {
        5
    };
    if let Some(e) = attempt.as_ref().filter(|_| expected > rev) {
        if number(e.field("value")?)? >= max {
            return Err("attempt budget exhausted".into());
        }
    }
    let mut p = binding(ctx, &spec);
    p.put("expected", V::Int(rev.into()))?;
    p.put("start", V::Bool(start))?;
    p.put("attempt", V::Int(expected.into()))?;
    p.put("controller_epoch", V::Int(epoch.into()))?;
    let id = commands::job_id(&api.call("vmctl", "power", &p, "job")?)?;
    api.follow_checked(id, Some(("vmctl", "power")), false)?;
    let now = definition(&mut api, name)?;
    if now.at("vm").at("uuid") != spec.at("uuid")
        || now.at("vm").field("state")? != if start { "running" } else { "off" }
    {
        return Err("desired state remains unconfirmed".into());
    }
    eprintln!("{name}: verified {state} on {host} at revision {rev}");
    Ok(())
}
