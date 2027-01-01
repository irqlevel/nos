//! NBS is authoritative for allocation, writer fencing and replica placement.
//! The journal holds the reviewed conditions, never a request to attach a disk.
use super::*;
use api::Api;

pub(super) fn validate(m: &Manifest) -> Result<()> {
    if !nbsmeta::valid_volume(&m.name) || m.id.is_none() {
        return Err("NBSVolume needs a valid name and reviewed volume number".into());
    }
    config::check_hex(m.group_id.as_deref().ok_or("missing group_id")?, 32)?;
    let old = m.expected_mib.ok_or("missing expected_mib")?;
    let size = m.size_mib.ok_or("missing size_mib")?;
    if old == 0 {
        let id = m.create_id.as_deref().ok_or("missing create_id")?;
        config::check_hex(id, 32)?;
        if id.bytes().all(|b| b == b'0') || m.preferred_host.is_none() || m.generation.is_some() {
            return Err(
                "creation needs a nonzero create_id and preferred_host, without generation".into(),
            );
        }
    } else if m.create_id.is_some() || m.preferred_host.is_some() || m.generation.is_none() {
        return Err("growth needs generation, without creation fields".into());
    }
    if size < old {
        return Err("cannot shrink an NBS volume".into());
    }
    Ok(())
}

fn read(ctx: &Context, view: &V, api: &mut Api, g: &V, name: &str, end: Instant) -> Result<V> {
    // Replica health also includes scrub findings local to the leader.
    // A follower's confirmed metadata alone cannot establish readiness.
    let leader = g
        .list("hosts")?
        .iter()
        .find(|h| h.at("leader") == &V::Bool(true))
        .map(|h| h.field("host"))
        .transpose()?;
    let mut remote = leader
        .filter(|h| *h != api.name)
        .and_then(|h| target(ctx, h, view, end).ok());
    let mut state = remote.as_mut().unwrap_or(api).call(
        "nbs",
        "volume_state",
        &obj!("name"=>string(name)),
        "read",
    )?;
    if state.at("confirmed") != &V::Bool(true)
        || state.field("name")? != name
        || state.field("group_id")? != g.field("group_id")?
        || uint(&state, "next_volume")? == 0
    {
        return Err("unconfirmed or different NBS group".into());
    }
    let disk = state.get("volume").ok_or("missing volume state")?;
    let (size, attached, healthy) = if disk == &V::Null {
        (0, false, false)
    } else {
        let bytes = uint(disk, "size")?;
        if disk.field("name")? != name
            || uint(disk, "volume")? == 0
            || bytes == 0
            || bytes % (1 << 20) != 0
        {
            return Err("incomplete or different NBS volume".into());
        }
        uint(disk, "generation")?;
        let active = disk.get("writer").ok_or("missing writer state")? != &V::Null
            || !disk.list("readers")?.is_empty();
        (
            bytes >> 20,
            active,
            disk.field("kind")? == "volume" && disk.field("health")? == "ok",
        )
    };
    state.put("committed_mib", V::Int(size.into()))?;
    state.put("attached", V::Bool(attached))?;
    state.put(
        "ready",
        V::Bool(healthy && state.at("leader") == &V::Bool(true)),
    )?;
    Ok(state)
}

fn preferred(view: &V, g: &V, host: &str) -> Result<u64> {
    let member = g
        .list("hosts")?
        .iter()
        .find(|h| h.text("host") == host)
        .ok_or("preferred host outside NBS group")?;
    identity(view, host)?;
    if inventory::member(view, host)?.at("maintenance") != &V::Bool(false)
        || !matches!(member.text("vote"), "voter" | "learner")
        || g.list("holds")?.iter().any(|d| d.text("host") == host)
    {
        return Err("preferred host unavailable or draining".into());
    }
    uint(member, "member")
}

// Never turn a create into a grow, even if an unrelated disk was given
// the very number we had reviewed. A lost create needs its own receipt.
fn change(state: &V, b: &V) -> Result<bool> {
    let disk = state.at("volume");
    let id = uint(b, "volume")?;
    let size = uint(b, "size_mib")?;
    let old = uint(b, "expected_mib")?;
    if disk == &V::Null {
        if old != 0 || id != uint(state, "next_volume")? || id >= u64::from(u32::MAX) {
            return Err("volume missing or allocation cursor changed, review status".into());
        }
        return Ok(true);
    }
    if disk.field("kind")? != "volume" || uint(disk, "volume")? != id {
        return Err("read-only or replaced volume".into());
    }
    let actual = uint(state, "committed_mib")?;
    if old == 0 {
        if state.text("create_id") != b.field("create_id")?
            || actual != size
            || disk.field("host")? != b.field("host")?
        {
            return Err("volume already exists with different creation or size".into());
        }
        return Ok(false);
    }
    if actual == size {
        return Ok(false);
    }
    if actual != old || actual > size || uint(disk, "generation")? != uint(b, "generation")? {
        return Err("size or writer generation changed, review status".into());
    }
    Ok(true)
}

fn observe(ctx: &Context, view: &V, api: &mut Api, b: &V, wait: bool, end: Instant) -> Result<V> {
    loop {
        let g = groups::read(api, "nbs", Some(b.field("group_id")?))?;
        let mut state = read(ctx, view, api, &g, b.field("name")?, end)?;
        if change(&state, b)? {
            return Err("committed volume size is not confirmed".into());
        }
        let old = uint(b, "expected_mib")?;
        let check = old > 0 && old < uint(b, "size_mib")? && state.at("attached") == &V::Bool(true);
        state.put("check_guest_size", V::Bool(check))?;
        if !wait || state.at("ready") == &V::Bool(true) {
            return Ok(state);
        }
        if Instant::now() + Duration::from_millis(500) >= end {
            return Err(Error(4, state.json()));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

pub(super) fn status(ctx: &Context, o: &Options, name: &str, wait: bool) -> Result<V> {
    if !nbsmeta::valid_volume(name) {
        return Err("invalid NBS volume name".into());
    }
    let end = o.deadline();
    let (mut api, view) = registry(ctx, o.via.as_deref(), end)?;
    let g = groups::read(&mut api, "nbs", None)?;
    let state = read(ctx, &view, &mut api, &g, name, end)?;
    if !wait {
        return Ok(state);
    }
    let disk = state.at("volume");
    if disk == &V::Null || disk.text("kind") != "volume" {
        return Err("no writable volume to wait for".into());
    }
    if state.at("ready") == &V::Bool(true) {
        return Ok(state);
    }
    let b = obj!("group_id"=>g.at("group_id").clone(),"name"=>string(name),"volume"=>disk.at("volume").clone(),
        "expected_mib"=>state.at("committed_mib").clone(),"size_mib"=>state.at("committed_mib").clone());
    observe(ctx, &view, &mut api, &b, true, end)
}

pub(super) fn command(
    ctx: &Context,
    o: &Options,
    cmd: &str,
    m: Manifest,
    exit: bool,
) -> Result<()> {
    let end = o.deadline();
    let (mut api, view) = registry(ctx, o.via.as_deref(), end)?;
    let g = groups::read(&mut api, "nbs", m.group_id.as_deref())?;
    let current = read(ctx, &view, &mut api, &g, &m.name, end)?;
    let mut b = obj!("group_id"=>g.at("group_id").clone(),"name"=>string(&m.name),
        "volume"=>V::Int(m.id.ok_or("missing id")?.into()),
        "expected_mib"=>V::Int(m.expected_mib.ok_or("missing expected_mib")?.into()),
        "size_mib"=>V::Int(m.size_mib.ok_or("missing size_mib")?.into()));
    if let Some(id) = m.create_id {
        b.put("create_id", string(id.to_ascii_lowercase()))?;
        b.put(
            "host",
            string(m.preferred_host.ok_or("missing preferred_host")?),
        )?;
    } else {
        b.put(
            "generation",
            V::Int(m.generation.ok_or("missing generation")?.into()),
        )?;
    }
    let pending = change(&current, &b)?;
    let create = b.get("create_id").is_some();
    if pending && create {
        let member = preferred(&view, &g, b.field("host")?)?;
        b.put("member", V::Int(member.into()))?;
    }
    if cmd == "diff" || o.dry {
        let action = if !pending {
            "unchanged"
        } else if create {
            "create"
        } else {
            "grow"
        };
        let check = pending && !create && current.at("attached") == &V::Bool(true);
        commands::show(
            obj!("kind"=>string("NBSVolume"),"action"=>string(action),"change"=>V::Bool(pending),
            "current"=>current,"desired"=>b,"check_guest_size"=>V::Bool(check)),
        )?;
        if exit && pending {
            return Err(Error(5, "changes pending".into()));
        }
        return Ok(());
    }
    if !pending {
        return commands::show(observe(
            ctx,
            &view,
            &mut api,
            &b,
            o.wait == Some(true),
            end,
        )?);
    }
    groups::compatible(ctx, &view, &g, "nbs", "volume_apply", end)?;
    let plan = obj!("kind"=>string("volume_apply"),"resource"=>string(&m.name),
        "via"=>identity(&view,&api.name)?,"params"=>b,"wait_ready"=>V::Bool(o.wait==Some(true)));
    let mut record = Record::new(ctx, plan.clone())?;
    commands::show(run(ctx, o, &mut record, &plan)?)
}

pub(crate) fn run(ctx: &Context, o: &Options, r: &mut Record, plan: &V) -> Result<V> {
    let end = o.deadline();
    let via = plan.at("via");
    let (mut api, view) = registry(ctx, Some(via.field("name")?), end)?;
    verify(&view, via)?;
    let b = plan.at("params");
    let g = groups::read(&mut api, "nbs", Some(b.field("group_id")?))?;
    let state = read(ctx, &view, &mut api, &g, b.field("name")?, end)?;
    let id = uint(b, "volume")?;
    if change(&state, b)? {
        if r.observing() || r.data.get("accepted").is_some() {
            return Err("volume drifted after acceptance".into());
        }
        if b.get("create_id").is_some()
            && preferred(&view, &g, b.field("host")?)? != uint(b, "member")?
        {
            return Err("preferred host incarnation changed".into());
        }
        groups::compatible(ctx, &view, &g, "nbs", "volume_apply", end)?;
        commands::ready(&mut api, "nbs", "volume_apply", "action")?;
        let receipt = api.call("nbs", "volume_apply", b, "action")?;
        if uint(&receipt, "volume")? != id {
            return Err(Error(4, "unconfirmed NBS response".into()));
        }
    }
    if let Some(accepted) = r.data.get("accepted") {
        if accepted.as_u64() != Some(id) {
            return Err("different NBS receipt".into());
        }
    } else {
        r.mark("accepted", V::Int(id.into()))?;
    }
    let wait = o.wait == Some(true) || plan.at("wait_ready") == &V::Bool(true);
    let result = observe(ctx, &view, &mut api, b, wait && !r.observing(), end)?;
    if wait && result.at("ready") != &V::Bool(true) {
        return Err(Error(5, "NBS replica health pending".into()));
    }
    if r.data.get("complete").is_none() {
        r.finish()?;
    }
    Ok(result)
}
