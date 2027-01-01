//! A placement handover is subordinate to the existing NBS writer CAS.
//! Hold both budgets while power transitions are frozen. Only the running
//! owner's hypervisor can acknowledge the transfer under its VM slot lock.
use super::*;

fn entry(db: &mut Api, ctx: &Context, prefix: &str, name: &str) -> Result<V> {
    database::current(db, &database::params(ctx), &format!("{prefix}/{name}"))?
        .ok_or_else(|| Error(4, format!("missing {prefix} for {name}")))
}
fn decode(row: &V) -> Result<V> {
    parse(row.field("value")?.as_bytes(), &Limits::PARAMS)
}

pub(super) fn check(
    ctx: &Context,
    view: &V,
    src: &mut Api,
    dst: &mut Api,
    row: &V,
    end: Instant,
) -> Result<V> {
    if ctx.control.is_empty() || row.field("control_group")? != ctx.control {
        return Err("select the VM's control group".into());
    }
    let mut db = database::control(ctx)?;
    let name = row.at("vm").field("name")?;
    let placement = entry(&mut db, ctx, "resources/vm", name)?;
    let doc = managed::document(ctx, &placement)?;
    if doc.text("host") != src.name
        || doc.text("uuid") != row.at("vm").text("uuid")
        || doc.text("config_sha256") != row.field("config_sha256")?
        || !matches!(doc.field("restart")?, "never" | "here")
    {
        return Err(
            "managed migration requires the original owner and a local restart policy".into(),
        );
    }
    let state = entry(&mut db, ctx, "desired", name)?;
    if state.at("created") != placement.at("created")
        || !matches!(state.text("value"), "running" | "moving")
    {
        return Err("managed VM is not scheduled to run".into());
    }
    let status = database::status(&mut db, "control", Some(&ctx.control))?;
    for result in inventory::parallel(status.list("hosts")?, |h| {
        let mut replica = target(ctx, h.field("host")?, view, end)?;
        if replica
            .get("/v1/providers/rdb")?
            .at("methods")
            .at("placement")
            .at("params")
            .get("move_id")
            .is_none()
        {
            return Err(Error(
                2,
                "upgrade every control replica before live migration".into(),
            ));
        }
        Ok(())
    }) {
        result?;
    }
    commands::ready(src, "vmctl", "settle", "action")?;
    commands::ready(dst, "vmctl", "settle", "action")?;
    managed::route(ctx, dst, view)?;
    managed::limit(ctx, dst, &doc)?;
    let prior = if state.text("value") == "moving" {
        let moving = decode(&entry(&mut db, ctx, "moving", name)?)?;
        if moving.text("host") != dst.name {
            return Err("another move is in progress".into());
        }
        uint(&moving, "previous_decision")?
    } else {
        uint(&state, "modified")?
    };
    Ok(
        obj!("group"=>string(&ctx.control),"placement"=>placement.at("modified").clone(),"expected"=>V::Int(prior.into())),
    )
}

pub(super) fn reserve(
    ctx: &Context,
    p: &V,
    dst: &mut Api,
    token: u64,
    epoch: Option<&V>,
) -> Result<()> {
    let name = p.at("params").field("name")?;
    let guard = p.at("managed");
    let mut db = database::control(ctx)?;
    let row = entry(&mut db, ctx, "resources/vm", name)?;
    let mut spec = managed::document(ctx, &row)?;
    if row.at("modified") != guard.at("placement")
        || guard.text("group") != ctx.control
        || spec.at("uuid") != p.at("params").at("expected_uuid")
        || spec.at("host") != p.at("source").at("name")
    {
        return Err("managed placement changed".into());
    }
    let state = entry(&mut db, ctx, "desired", name)?;
    if state.text("value") == "moving" {
        let moving = decode(&entry(&mut db, ctx, "moving", name)?)?;
        if uint(&moving, "last_move")? == token
            && moving.text("host") == dst.name
            && moving.at("previous_decision") == guard.at("expected")
        {
            return Ok(());
        }
        return Err("another operation owns this migration".into());
    }
    if state.text("value") != "running" || state.at("modified") != guard.at("expected") {
        return Err("power intent changed before migration".into());
    }
    let cap = managed::limit(ctx, dst, &spec)?;
    let V::Object(fields) = &mut spec else {
        return Err("invalid VM spec".into());
    };
    fields.retain(|(k, _)| {
        !matches!(
            k.as_str(),
            "host" | "node" | "limit" | "last_move" | "previous_decision"
        )
    });
    spec.put("host", string(&dst.name))?;
    spec.put("node", p.at("destination").at("node").clone())?;
    spec.put("limit", cap)?;
    spec.put("last_move", V::Int(token.into()))?;
    spec.put("previous_decision", guard.at("expected").clone())?;
    let mut req = database::params(ctx);
    req.put("action", string("move"))?;
    if let Some(e) = epoch {
        req.put("controller_epoch", e.clone())?;
    }
    req.put("vm", string(name))?;
    req.put("move_id", V::Int(token.into()))?;
    req.put("expected", guard.at("expected").clone())?;
    req.put("value", string(spec.json()))?;
    let reply = db.call("rdb", "placement", &req, "action")?;
    if reply.at("matched") != &V::Bool(true) {
        return Err("move claim failed".into());
    }
    Ok(())
}

pub(super) fn settle(
    ctx: &Context,
    r: &Record,
    p: &V,
    owner: &mut Api,
    arrived: bool,
) -> Result<()> {
    let name = p.at("params").field("name")?;
    let uuid = p.at("params").field("expected_uuid")?;
    let token = uint(&r.data, "id")?;
    let mut db = database::control(ctx)?;
    if r.observing() || ctx.control != p.at("managed").field("group")? {
        return Err("wrong transfer context".into());
    }
    let state = entry(&mut db, ctx, "desired", name)?;
    if state.text("value") == "moving" {
        let body = obj!("group_id"=>string(&ctx.control),"uuid"=>string(uuid),"name"=>string(name),
            "expected"=>state.at("modified").clone(),"move_id"=>V::Int(token.into()));
        owner.call("vmctl", "settle", &body, "action")?;
    }
    let row = entry(&mut db, ctx, "resources/vm", name)?;
    let doc = managed::document(ctx, &row)?;
    if doc.text("uuid") != uuid
        || doc.text("host") != owner.name
        || (arrived && doc.at("last_move").as_u64() != Some(token))
        || (!arrived && row.at("modified") != p.at("managed").at("placement"))
        || entry(&mut db, ctx, "desired", name)?.text("value") == "moving"
    {
        return Err(Error(4, "managed handover still pending".into()));
    }
    Ok(())
}
