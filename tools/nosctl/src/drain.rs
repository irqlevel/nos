//! Temporary compute evacuation and permanent retirement. Only retirement
//! seals admission and removes members. Each retry uses confirmed membership.
use super::*;
use config::Context;
use groups::{identity, uint, verify};
use inventory::{member, parallel, registry, target};
use operations::Record;

const GROUPS: [&str; 2] = ["vnet", "nbs"];
fn pause(end: Instant, why: &str) -> Result<()> {
    if Instant::now() + Duration::from_millis(500) >= end {
        return Err(Error(4, why.into()));
    }
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}
fn stable(v: &V) -> Result<()> {
    if v.at("stable") != &V::Bool(true)
        || v.list("hosts")?.iter().any(|h| h.text("vote") == "joining")
    {
        return Err("Raft configuration still changing".into());
    }
    Ok(())
}
fn check_registry(ctx: &Context, view: &V, name: &str, end: Instant) -> Result<()> {
    stable(view)?;
    if !view
        .list("hosts")?
        .iter()
        .any(|h| h.text("vote") == "voter" && h.text("name") != name)
    {
        return Err("cannot remove the last voter".into());
    }
    for res in parallel(view.list("hosts")?, |h| {
        let mut api = target(ctx, h.field("name")?, view, end)?;
        commands::ready(&mut api, "cluster", "drain", "action")
    }) {
        res?
    }
    Ok(())
}
fn guard(plan: &V, group: &V, retire: bool) -> V {
    let pin = plan.at("owner");
    obj!("host"=>pin.at("name").clone(),"node"=>pin.at("node").clone(),"ticket"=>plan.at("ticket").clone(),
        "group_id"=>group.at("group_id").clone(),"member"=>group.at("member").clone(),"retire"=>V::Bool(retire))
}
fn receipt<'a>(g: &'a V, p: &V, spec: &V) -> Result<Option<&'a V>> {
    let expected = guard(p, spec, false);
    let hold = g
        .list("holds")?
        .iter()
        .find(|h| h.at("host") == expected.at("host"));
    if hold.is_some_and(|h| {
        ["ticket", "node", "member"]
            .iter()
            .any(|k| h.at(k).as_u64() != expected.at(k).as_u64())
    }) {
        return Err("different evacuation ticket or member incarnation".into());
    }
    Ok(hold)
}
fn discover(ctx: &Context, view: &V, p: &V, provider: &str, end: Instant) -> Result<V> {
    let name = p.at("owner").field("name")?;
    let node = uint(p.at("owner"), "node")?;
    let remove = p.text("kind") == "remove";
    let mut group = None;
    // Uninitialized groups are optional only if every node attests to absence.
    for res in parallel(view.list("hosts")?, |h| {
        let mut api = target(ctx, h.field("name")?, view, end)?;
        let s = api.call(provider, "status", &obj!(), "read")?;
        if s.get("stopped") != Some(&V::Null) {
            return Err(format!("{} {provider} stopped", api.name).into());
        }
        match s.at("member").as_bool() {
            Some(false) => Ok(None),
            Some(true) => Ok(Some(groups::read(&mut api, provider, None)?)),
            None => Err("unknown group membership".into()),
        }
    }) {
        if let Some(g) = res? {
            if group.as_ref().is_some_and(|prev: &V| {
                prev.at("group_id") != g.at("group_id") || prev.at("hosts") != g.at("hosts")
            }) {
                return Err(format!("inconsistent {provider} membership").into());
            }
            group = Some(g)
        }
    }
    let Some(g) = group else { return Ok(V::Null) };
    stable(&g)?;
    groups::compatible(ctx, view, &g, provider, "drain", end)?;
    let hosts = g.list("hosts")?;
    let via = hosts
        .iter()
        .find(|h| h.text("host") != name && h.text("vote") == "voter")
        .ok_or("no surviving group voter")?;
    let old = g.list("holds")?.iter().find(|h| h.text("host") == name);
    let member = hosts
        .iter()
        .find(|h| h.text("host") == name)
        .or(old)
        .map_or(Ok(0), |h| uint(h, "member"))?;
    let spec = obj!("group_id"=>g.at("group_id").clone(),"member"=>V::Int(member.into()),"via"=>identity(view,via.field("host")?)?);
    if remove && !receipt(&g, p, &spec)?.is_some_and(|h| h.at("evacuated") == &V::Bool(true)) {
        return Err(format!("{provider} evacuation is not confirmed").into());
    }
    if provider == "vnet" {
        if g.list("gateways")?.iter().any(|v| v.as_u64() == Some(node)) {
            return Err("move public gateways and verify upstream routing before draining".into());
        }
        for port in g
            .list("ports")?
            .iter()
            .filter(|v| v.at("node").as_u64() == Some(node))
        {
            if !p
                .list("moves")?
                .iter()
                .any(|m| m.at("port").at("id") == port.at("id"))
            {
                return Err("VNet port without a matching VM migration".into());
            }
        }
    } else {
        let storage = g.list("storage")?;
        if storage
            .iter()
            .any(|c| c.text("host") == name && c.at("reserved").as_u64() != Some(0))
            && storage
                .iter()
                .filter(|c| c.text("host") != name && c.at("available") == &V::Bool(true))
                .count()
                < 3
        {
            return Err("NBS needs three remaining storage hosts with space".into());
        }
    }
    Ok(spec)
}
/// Pin every local RDB incarnation and a surviving voter before sealing
/// the host. A stopped slot cannot prove absence and blocks retirement.
fn databases(ctx: &Context, view: &V, name: &str, end: Instant) -> Result<Vec<V>> {
    let mut api = target(ctx, name, view, end)?;
    let mut result = Vec::new();
    for slot in api
        .call("rdb", "list", &obj!(), "read")?
        .list("databases")?
    {
        if slot.at("stopped") != &V::Bool(false) {
            return Err("unavailable RDB slot".into());
        }
        if slot.at("member") == &V::Bool(false) {
            continue;
        }
        let alias = slot.field("name")?;
        let gid = slot.field("group_id")?;
        let g = database::status(&mut api, alias, Some(gid))?;
        stable(&g)?;
        let via = g
            .list("hosts")?
            .iter()
            .find(|h| h.text("host") != name && h.text("vote") == "voter")
            .ok_or_else(|| format!("add another voter to RDB {alias} before retirement"))?
            .field("host")?;
        let mut survivor = target(ctx, via, view, end)?;
        let other = database::status(&mut survivor, alias, Some(gid))?;
        stable(&other)?;
        if other.at("hosts") != g.at("hosts") {
            return Err("RDB membership is changing".into());
        }
        if gid == ctx.control
            && !g.list("hosts")?.iter().any(|h| {
                let host = h.text("host");
                host != name
                    && ctx
                        .host(host)
                        .is_ok_and(|e| e.seed || host == ctx.control_seed)
            })
        {
            return Err("enroll a surviving control voter as a seed before removal".into());
        }
        result.push(
            obj!("name"=>string(alias),"group_id"=>string(gid),"member"=>g.at("member").clone(),
            "via"=>identity(view,via)?),
        )
    }
    Ok(result)
}

fn retire_databases(
    ctx: &Context,
    view: &V,
    p: &V,
    r: &mut Record,
    end: Instant,
    observe: bool,
) -> Result<()> {
    let owner = p.at("owner").field("name")?;
    for (i, db) in p.list("databases")?.iter().enumerate() {
        let field = format!("rdb-{i}");
        let via = db.at("via");
        verify(view, via)?;
        loop {
            let mut api = target(ctx, via.field("name")?, view, end)?;
            let g = database::status(&mut api, db.field("name")?, Some(db.field("group_id")?))?;
            if stable(&g).is_err() {
                pause(end, "waiting for RDB membership")?;
                continue;
            }
            let Some(current) = g.list("hosts")?.iter().find(|h| h.text("host") == owner) else {
                confirm(r, &field)?;
                break;
            };
            if observe || r.data.get(&field).is_some() {
                return Err(Error(
                    5,
                    format!("RDB {} still contains {owner}", db.text("name")),
                ));
            }
            if current.at("member") != db.at("member") {
                return Err("RDB member changed".into());
            }
            let params = obj!("name"=>db.at("name").clone(),"group_id"=>db.at("group_id").clone(),
                "member"=>db.at("member").clone(),"host"=>string(owner));
            commands::ready(&mut api, "rdb", "member_remove", "action")?;
            match api.call("rdb", "member_remove", &params, "action") {
                Err(e) if e.1.contains("leader transfer requested") => {
                    pause(end, "RDB leadership transfer")?
                }
                Err(e) => return Err(e),
                Ok(_) => {}
            }
        }
    }
    Ok(())
}

fn unreserved(ctx: &Context, name: &str) -> Result<()> {
    if !ctx.control.is_empty() {
        let mut db = database::control(ctx)?;
        let base = database::params(ctx);
        for prefix in ["capacity/", "reservations/node/"] {
            if database::current(&mut db, &base, &format!("{prefix}{name}"))?.is_some() {
                return Err("release managed placements and finish pending creates first".into());
            }
        }
        if !database::scan(&mut db, &base, &format!("unbinding/{name}/"))?.is_empty() {
            return Err("complete the pending managed release first".into());
        }
    }
    Ok(())
}

fn confirm(r: &mut Record, field: &str) -> Result<()> {
    match r.data.get(field) {
        Some(V::Bool(true)) => Ok(()),
        Some(_) => Err("invalid drain checkpoint".into()),
        None => r.mark(field, V::Bool(true)),
    }
}

// Membership can change between the original review and a resume. Even
// after a lost removal reply, a local slot may still have the old log.
// Use the pinned survivor to confirm departure, and reject any new slot.
fn check_slots(ctx: &Context, view: &V, p: &V, end: Instant) -> Result<()> {
    let name = p.at("owner").field("name")?;
    let mut api = target(ctx, name, view, end)?;
    let reviewed = p.list("databases")?;
    for slot in api
        .call("rdb", "list", &obj!(), "read")?
        .list("databases")?
    {
        if slot.at("member") == &V::Bool(false) && slot.at("stopped") == &V::Bool(false) {
            continue;
        }
        let alias = slot.field("name")?;
        let gid = slot.field("group_id")?;
        if slot.at("joining") != &V::Bool(false)
            || !reviewed
                .iter()
                .any(|db| db.text("name") == alias && db.text("group_id") == gid)
        {
            return Err(format!("unreviewed or joining RDB slot {alias}").into());
        }
    }
    Ok(())
}

fn ticket_matches(view: &V, p: &V) -> Result<()> {
    let pin = p.at("owner");
    verify(view, pin)?;
    let host = member(view, pin.field("name")?)?;
    let ticket = uint(p, "ticket")?;
    if ticket == 0
        || uint(host, "drain_ticket")? != ticket
        || host.at("maintenance") != &V::Bool(true)
    {
        return Err("registry maintenance or drain ticket changed".into());
    }
    Ok(())
}

fn inspect(
    ctx: &Context,
    o: &Options,
    name: &str,
    kind: &str,
    to: Option<&str>,
    auto: bool,
) -> Result<V> {
    let end = o.deadline();
    let (mut seed, view) = registry(ctx, o.via.as_deref(), end)?;
    let temporary = kind == "evacuate";
    if temporary {
        stable(&view)?;
        commands::ready(&mut seed, "cluster", "maintenance", "action")?;
    } else {
        check_registry(ctx, &view, name, end)?;
    }
    let via = if temporary || seed.name != name {
        seed.name
    } else {
        view.list("hosts")?
            .iter()
            .find(|h| h.text("name") != name && h.text("vote") == "voter")
            .ok_or("no surviving voter")?
            .field("name")?
            .into()
    };
    unreserved(ctx, name)?;
    let owner = identity(&view, name)?;
    let mut api = target(ctx, name, &view, end)?;
    if !temporary {
        commands::ready(&mut api, "vm", "drain", "action")?;
    }
    let status = api.call("vm", "host", &obj!(), "read")?;
    let previous = uint(member(&view, name)?, "drain_ticket")?;
    let ticket = if previous == 0 {
        operations::ticket()?
    } else {
        previous
    };
    let local = uint(&status, "drain_ticket")?;
    let remove = kind == "remove";
    if remove && (previous == 0 || local != ticket) {
        return Err("run node drain first".into());
    }
    if temporary && (previous != 0 || local != 0) {
        return Err("cannot evacuate a host undergoing permanent retirement".into());
    }
    if (local != 0 && local != ticket) || uint(&status, "pending")? != 0 {
        return Err("conflicting seal or pending VM operation".into());
    }
    if !api
        .call("vm", "forwards", &obj!(), "read")?
        .list("forwards")?
        .is_empty()
    {
        return Err("host forwards still present".into());
    }
    let mut moves = Vec::new();
    let mut allocation = placement::Evacuation::default();
    let source = api.call("vm", "list", &obj!(), "read")?;
    let mut guests: Vec<_> = source.list("vms")?.iter().collect();
    if auto {
        guests.sort_by_key(|vm| {
            std::cmp::Reverse((vm.at("memory_mib").as_u64(), vm.at("cpus").as_u64()))
        });
    }
    for vm in guests {
        if temporary && vm.text("state") == "off" {
            continue;
        }
        if remove
            || vm.at("folder") != &V::Bool(true)
            || vm.text("state") != "running"
            || vm.at("protected") != &V::Bool(false)
        {
            return Err(
                format!("resolve VM or folder {} before evacuation", vm.text("name")).into(),
            );
        }
        if auto {
            moves.push(allocation.choose(ctx, &view, name, vm, to, end)?);
            continue;
        }
        let params = obj!("name"=>string(vm.field("name")?),"expected_uuid"=>string(vm.field("uuid")?),
            "host"=>string(to.ok_or("choose --to or --auto for VM evacuation")?));
        moves.push(migration::plan(ctx, &view, name, params, end)?)
    }
    if temporary {
        return Ok(
            obj!("kind"=>string(kind),"owner"=>owner,"automatic"=>V::Bool(true),
            "moves"=>V::List(moves),"maintenance"=>member(&view,name)?.at("maintenance").clone()),
        );
    }
    let mut p = obj!("kind"=>string(kind),"owner"=>owner,"seed"=>identity(&view,&via)?,
        "ticket"=>V::Int(ticket.into()),"moves"=>V::List(moves),"safeToRemove"=>V::Bool(remove),"blockers"=>V::List(vec![]));
    if auto {
        p.put("automatic", V::Bool(true))?;
    }
    p.put("databases", V::List(databases(ctx, &view, name, end)?))?;
    for provider in GROUPS {
        let group = discover(ctx, &view, &p, provider, end)?;
        p.put(provider, group)?
    }
    Ok(p)
}
fn empty(ctx: &Context, view: &V, p: &V, end: Instant) -> Result<()> {
    let name = p.at("owner").field("name")?;
    let mut api = target(ctx, name, view, end)?;
    let h = api.call("vm", "host", &obj!(), "read")?;
    if uint(&h, "drain_ticket")? != uint(p, "ticket")?
        || uint(&h, "pending")? != 0
        || !api
            .call("vm", "list", &obj!(), "read")?
            .list("vms")?
            .is_empty()
        || !api
            .call("vm", "forwards", &obj!(), "read")?
            .list("forwards")?
            .is_empty()
    {
        return Err("VM admission or evacuation not confirmed".into());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupMode {
    Observe,
    Submit,
    Wait,
}

fn group_step(
    ctx: &Context,
    view: &V,
    p: &V,
    provider: &str,
    end: Instant,
    mode: GroupMode,
) -> Result<bool> {
    let spec = p.at(provider);
    if spec == &V::Null {
        if discover(ctx, view, p, provider, end)? != V::Null {
            return Err("group appeared during drain".into());
        }
        return Ok(true);
    }
    verify(view, spec.at("via"))?;
    let via = spec.at("via").field("name")?;
    let name = p.at("owner").field("name")?;
    let retire = p.text("kind") == "remove";
    loop {
        let mut api = target(ctx, via, view, end)?;
        let g = groups::read(&mut api, provider, Some(spec.field("group_id")?))?;
        if stable(&g).is_err() {
            pause(end, "waiting for membership change")?;
            continue;
        }
        let current = g.list("hosts")?.iter().find(|h| h.text("host") == name);
        if current.is_some_and(|h| h.at("member").as_u64() != spec.at("member").as_u64()) {
            return Err("member was replaced".into());
        }
        match receipt(&g, p, spec)? {
            None if retire => return Err("evacuation ticket missing".into()),
            Some(h) if h.at("evacuated") != &V::Bool(true) => {
                if mode != GroupMode::Wait {
                    return Ok(false);
                }
                pause(end, &format!("waiting for {provider} evacuation"))?;
                continue;
            }
            Some(_) if !retire || current.is_none() => return Ok(true),
            _ => {}
        }
        if mode == GroupMode::Observe {
            return Ok(false);
        }
        commands::ready(&mut api, provider, "drain", "action")?;
        match api.call(provider, "drain", &guard(p, spec, retire), "action") {
            Err(e) if e.1.contains("leader transfer requested") => {
                pause(end, "leadership transfer")?
            }
            Err(e) => return Err(e),
            Ok(_) => {}
        }
    }
}

fn verify_groups(ctx: &Context, view: &V, p: &V, r: &mut Record, end: Instant) -> Result<()> {
    for provider in GROUPS {
        if !group_step(ctx, view, p, provider, end, GroupMode::Observe)? {
            return Err(Error(5, format!("{provider} evacuation not confirmed")));
        }
        confirm(r, provider)?;
    }
    if p.text("kind") == "remove" {
        retire_databases(ctx, view, p, r, end, true)?;
    }
    Ok(())
}

fn retired(view: &V, pin: &V) -> Result<bool> {
    let name = pin.field("name")?;
    let node = uint(pin, "node")?;
    Ok(view
        .list("retired")?
        .iter()
        .any(|h| h.text("host") == name && h.at("node").as_u64() == Some(node)))
}

/// Lost final replies can be recovered from confirmed retirement or
/// evacuation receipts. Never manufacture a ticket or remove a member.
pub fn observe(ctx: &Context, o: &Options, r: &mut Record, p: &V) -> Result<V> {
    let end = o.deadline();
    let seed = p.at("seed");
    let view = registry(ctx, Some(seed.field("name")?), end)?.1;
    verify(&view, seed)?;
    stable(&view)?;
    let pin = p.at("owner");
    if p.text("kind") == "remove" {
        if !retired(&view, pin)? {
            return Err(Error(5, "retirement pending".into()));
        }
    } else {
        ticket_matches(&view, p).map_err(|_| Error(5, "drain not confirmed".into()))?;
        unreserved(ctx, pin.field("name")?)?;
        empty(ctx, &view, p, end)?;
        confirm(r, "admission_closed")?;
        for (i, m) in p.list("moves")?.iter().enumerate() {
            if r.data.get(&format!("sent-move{i}")).is_none() {
                return Err(Error(5, "migration receipt missing".into()));
            }
            migration::step(ctx, &view, r, m, &format!("move{i}"), end, true)?;
        }
        confirm(r, "compute_empty")?;
    }
    verify_groups(ctx, &view, p, r, end)?;
    r.finish()?;
    Ok(r.data.clone())
}

pub fn run(ctx: &Context, o: &Options, r: &mut Record, p: &V) -> Result<V> {
    let end = o.deadline();
    let seed = p.at("seed").field("name")?;
    let pin = p.at("owner");
    let name = pin.field("name")?;
    let retire = p.text("kind") == "remove";
    let body = obj!("cluster_id"=>string(&ctx.cluster),"host"=>string(name),"key"=>pin.at("key").clone(),
        "node"=>pin.at("node").clone(),"ticket"=>p.at("ticket").clone(),"retire"=>V::Bool(retire));
    loop {
        let (mut api, view) = registry(ctx, Some(seed), end)?;
        verify(&view, p.at("seed"))?;
        if retire && retired(&view, pin)? {
            if stable(&view).is_err() {
                pause(end, "waiting for registry membership change")?;
                continue;
            }
            verify_groups(ctx, &view, p, r, end)?;
            break;
        }
        verify(&view, pin)?;
        check_registry(ctx, &view, name, end)?;
        let ticket = uint(member(&view, name)?, "drain_ticket")?;
        unreserved(ctx, name)?;
        if ticket == 0 && !retire && r.data.get("admission_closed").is_none() {
            api.call("cluster", "drain", &body, "action")?;
            continue;
        }
        ticket_matches(&view, p)?;
        if !retire {
            let mut owner = target(ctx, name, &view, end)?;
            let mut host = owner.call("vm", "host", &obj!(), "read")?;
            if uint(&host, "drain_ticket")? == 0 && r.data.get("admission_closed").is_none() {
                owner.call(
                    "vm",
                    "drain",
                    &obj!("ticket"=>p.at("ticket").clone()),
                    "action",
                )?;
                host = owner.call("vm", "host", &obj!(), "read")?;
            }
            if uint(&host, "drain_ticket")? != ticket || uint(&host, "pending")? != 0 {
                return Err("VM admission seal not confirmed".into());
            }
            confirm(r, "admission_closed")?;
            for (i, m) in p.list("moves")?.iter().enumerate() {
                let (_, fresh) = registry(ctx, Some(seed), end)?;
                verify(&fresh, p.at("seed"))?;
                ticket_matches(&fresh, p)?;
                migration::step(ctx, &fresh, r, m, &format!("move{i}"), end, true)?;
            }
        }
        empty(ctx, &view, p, end)?;
        check_slots(ctx, &view, p, end)?;
        confirm(r, "admission_closed")?;
        confirm(r, "compute_empty")?;
        for provider in GROUPS {
            let mode = if o.wait.unwrap_or(true) {
                GroupMode::Wait
            } else {
                GroupMode::Submit
            };
            if !group_step(ctx, &view, p, provider, end, mode)? {
                return Ok(r.data.clone());
            }
            confirm(r, provider)?;
        }
        if !retire {
            break;
        }
        retire_databases(ctx, &view, p, r, end, false)?;
        // A group change can take minutes. Re-read all preconditions
        // before asking the registry to make the host unreachable.
        let (mut api, fresh) = registry(ctx, Some(seed), end)?;
        verify(&fresh, p.at("seed"))?;
        stable(&fresh)?;
        ticket_matches(&fresh, p)?;
        unreserved(ctx, name)?;
        empty(ctx, &fresh, p, end)?;
        check_slots(ctx, &fresh, p, end)?;
        verify_groups(ctx, &fresh, p, r, end)?;
        confirm(r, "registry_ready")?;
        match api.call("cluster", "drain", &body, "action") {
            Err(e) if e.1.contains("lead is handed") || e.1.contains("lead could not") => {
                pause(end, "leadership transfer")?
            }
            Err(e) => return Err(e),
            Ok(_) => {}
        }
    }
    r.finish()?;
    Ok(r.data.clone())
}
/// Maintenance excludes automatic placements. It does not seal a host, stop
/// VMs, retire storage or authorize a power cut. A new guest blocks completion.
pub fn evacuate(ctx: &Context, o: &Options, r: &mut Record, p: &V) -> Result<V> {
    let end = o.deadline();
    let name = p.at("owner").field("name")?;
    let checked = || -> Result<_> {
        let (api, view) = registry(ctx, o.via.as_deref(), end)?;
        stable(&view)?;
        verify(&view, p.at("owner"))?;
        let h = member(&view, name)?;
        if uint(h, "drain_ticket")? != 0 {
            return Err("node is retiring".into());
        }
        unreserved(ctx, name)?;
        Ok((api, view))
    };
    let (mut api, view) = checked()?;
    if member(&view, name)?.at("maintenance") != &V::Bool(true) {
        if p.at("maintenance") != &V::Bool(false) || r.data.get("requested").is_some() {
            return Err("maintenance not confirmed, inspect the node before resuming".into());
        }
        confirm(r, "requested")?;
        api.call(
            "cluster",
            "maintenance",
            &obj!("host"=>string(name),"on"=>V::Bool(true)),
            "action",
        )?;
    }
    let current = || -> Result<V> {
        let (_, view) = checked()?;
        if member(&view, name)?.at("maintenance") != &V::Bool(true) {
            return Err("maintenance ended during evacuation".into());
        }
        Ok(view)
    };
    // Never re-enable maintenance on resume after an operator cleared it.
    confirm(r, "requested")?;
    for (i, m) in p.list("moves")?.iter().enumerate() {
        let fresh = current()?;
        if m.at("source") != p.at("owner") {
            return Err("unexpected evacuation source".into());
        }
        migration::step(ctx, &fresh, r, m, &format!("move{i}"), end, true)?;
    }
    let mut owner = target(ctx, name, &current()?, end)?;
    let host = owner.call("vm", "host", &obj!(), "read")?;
    if uint(&host, "pending")? != 0
        || uint(&host, "drain_ticket")? != 0
        || owner
            .call("vm", "list", &obj!(), "read")?
            .list("vms")?
            .iter()
            .any(|v| v.text("state") != "off")
    {
        return Err("new or pending work on host, recheck evacuation".into());
    }
    current()?;
    confirm(r, "compute_empty")?;
    r.finish()?;
    Ok(r.data.clone())
}

pub fn maintenance(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    a.pop()?;
    let name = a.pop()?;
    if ctx.direct
        || o.node.is_some()
        || a.pop()? != "on"
        || !a.flag("--evacuate")
        || o.wait == Some(false)
    {
        return Err("use node maintenance NAME on --evacuate [--to HOST] [--wait]".into());
    }
    let to = a.opt("--to")?;
    a.done()?;
    if to.as_ref() == Some(&name) {
        return Err("choose a different destination".into());
    }
    let p = inspect(ctx, o, &name, "evacuate", to.as_deref(), true)?;
    if o.dry {
        return commands::show(p);
    }
    let mut r = Record::new(ctx, p.clone())?;
    commands::show(evacuate(ctx, o, &mut r, &p)?)
}

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    let kind = a.pop()?;
    let name = a.pop()?;
    if ctx.direct || o.node.is_some() {
        return Err("use a bound context and node name".into());
    }
    let auto = kind == "drain" && a.flag("--auto");
    let to = if kind == "drain" {
        a.opt("--to")?
    } else {
        if !o.dry && a.need("--confirm")? != name {
            return Err("confirmation must match the node".into());
        }
        None
    };
    a.done()?;
    if auto && to.is_some() {
        return Err("choose either --auto or --to".into());
    }
    let p = match inspect(ctx, o, &name, &kind, to.as_deref(), auto) {
        Ok(v) => v,
        Err(e) if o.dry => {
            commands::show(
                obj!("node"=>string(name),"safeToRemove"=>V::Bool(false),"blockers"=>V::List(vec![string(&e.1)])),
            )?;
            return Err(Error(1, e.1));
        }
        Err(e) => return Err(e),
    };
    if o.dry {
        return commands::show(p);
    }
    let mut r = Record::new(ctx, p.clone())?;
    commands::show(run(ctx, o, &mut r, &p)?)
}
