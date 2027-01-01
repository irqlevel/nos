//! A join token is delivered at most once and is never journaled. A lost
//! response is recovered from two members of the registry, even after a reboot.
use super::*;
use commands::{boot, candidate, ready, show};
use config::Context;
use inventory::{member, registry};
use operations::Record;

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    let name = a.pop()?;
    a.done()?;
    if ctx.direct || o.node.is_some() || o.wait == Some(false) {
        return Err("use node join NAME [--via MEMBER] in a context".into());
    }
    if o.via.as_deref() == Some(&name) {
        return Err("select an inviter other than the candidate".into());
    }
    let end = o.deadline();
    let (mut source, view) = inventory::registry_except(ctx, o.via.as_deref(), end, Some(&name))?;
    let mut dest = ctx.one(Some(&name), end)?;
    if member(&view, &name).is_ok() {
        let host = groups::identity(&view, &name)?;
        return show(until(end, !o.dry, || {
            let (_, current) = inventory::registry_except(ctx, o.via.as_deref(), end, Some(&name))?;
            groups::verify(&current, &host)?;
            confirmed(
                ctx,
                &current,
                &name,
                dest.host.field("id")?,
                host.field("key")?,
                end,
            )
        })?);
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
    let epoch = boot(&mut dest)?;
    if o.dry {
        return show(params);
    }
    let plan = obj!("kind"=>string("join"), "resource"=>string(&name),
        "via"=>groups::identity(&view, &source.name)?, "host_id"=>dest.host.at("id").clone(),
        "boot"=>string(&epoch), "key"=>me.at("key").clone());
    let mut record = Record::new(ctx, plan.clone())?;
    let invitation = source
        .call("cluster", "invite", &params, "action")
        .map_err(|e| {
            Error(
                e.0,
                "invitation refused or interrupted, inspect cluster hosts before retrying".into(),
            )
        })?;
    let id =
        groups::uint(&invitation, "id").map_err(|_| Error(4, "missing invitation ID".into()))?;
    eprintln!("invitation {id} for {name}");
    record.mark("invitation", invitation.at("id").clone())?;
    let token = invitation
        .field("token")
        .map_err(|_| Error(4, "check the pending invitation".into()))?;
    let body = obj!("token"=>string(token));
    // The local job handle can disappear before the client sees it. Only
    // membership observed through both APIs establishes success.
    let job = dest
        .call("cluster", "join", &body, "job")
        .ok()
        .and_then(|v| commands::job_id(&v).ok());
    drop(body);
    drop(invitation);
    // Let observers finish only after this checkpoint. Otherwise an
    // observer can win the compare while the caller is saving the job.
    record.mark("job-join", job.map_or(V::Null, |id| V::Int(id.into())))?;
    let mut finished = false;
    if let Some(job) = job {
        while Instant::now() < end {
            match dest.follow_checked(job, Some(("cluster", "join")), true) {
                Err(Error(5, _)) => std::thread::sleep(Duration::from_millis(300)),
                result => {
                    finished = result.is_ok();
                    break;
                }
            }
        }
    }
    show(
        until(end, finished, || check(ctx, o, &mut record, &plan, end))
            .map_err(|e| Error(4, e.1))?,
    )
}

// Job completion can precede both the membership change and local
// catch-up. Only poll the two reads. Never repeat admission or delivery.
fn until(end: Instant, wait: bool, mut read: impl FnMut() -> Result<V>) -> Result<V> {
    let interval = Duration::from_millis(400);
    loop {
        match read() {
            Err(Error(5, reason)) if wait => {
                if Instant::now() + interval >= end {
                    return Err(Error(4, reason));
                }
                std::thread::sleep(interval);
            }
            result => return result,
        }
    }
}

// Confirm the assigned number and IPC identity on the candidate as well
// as the inviter. A newer snapshot can be served after an unrelated edit.
fn confirmed(
    ctx: &Context,
    view: &V,
    name: &str,
    host_id: &str,
    key: &str,
    end: Instant,
) -> Result<V> {
    let identity = groups::identity(view, name)?;
    if identity.field("key")? != key {
        return Err("registry member has a different IPC key".into());
    }
    let (api, local) = registry(ctx, Some(name), end).map_err(|_| {
        Error(5, format!("registry admitted {name}, local membership unconfirmed, check cluster status and the candidate log"))
    })?;
    if api.host.field("id")? != host_id || groups::identity(&local, name)? != identity {
        return Err("candidate API host or membership changed".into());
    }
    let host = member(&local, name)?;
    let vote = host.field("vote")?;
    if !matches!(vote, "voter" | "learner")
        || vote != member(view, name)?.field("vote")?
        || groups::uint(&local, "applied")? < groups::uint(view, "applied")?
    {
        return Err(Error(
            5,
            format!("{name} is joining, wait for the local registry to catch up"),
        ));
    }
    Ok(host.clone())
}

pub fn resume(ctx: &Context, o: &Options, r: &mut Record, plan: &V) -> Result<V> {
    let end = o.deadline();
    let observing = r.observing();
    match until(end, o.wait == Some(true) && !observing, || {
        check(ctx, o, r, plan, end)
    }) {
        Err(Error(5, why)) if !observing => Err(Error(4, why)),
        result => result,
    }
}

fn check(ctx: &Context, o: &Options, r: &mut Record, plan: &V, end: Instant) -> Result<V> {
    let name = plan.field("resource")?;
    let via = o.via.as_deref().unwrap_or(plan.at("via").field("name")?);
    if via == name {
        return Err("verify admission through a different registry member".into());
    }
    if r.data.at("invitation").as_u64().is_none() {
        return Err(Error(
            4,
            "invitation ID unknown, inspect cluster hosts before starting a new join".into(),
        ));
    }
    let (_, view) = registry(ctx, Some(via), end)?;
    if member(&view, name).is_err() {
        let pending = view
            .list("invitations")?
            .iter()
            .find(|i| i.text("host") == name);
        if let Some(i) = pending {
            let id = groups::uint(i, "id")?;
            if r.data.at("invitation").as_u64() != Some(id) {
                return Err(Error(
                    4,
                    "unconfirmed or replaced invitation, inspect cluster hosts".into(),
                ));
            }
            return Err(Error(
                5,
                format!("invitation {id} still pending, inspect jobs on {name} before any revoke"),
            ));
        }
        return Err(Error(
            4,
            format!("no active membership or invitation for {name}, inspect both hosts"),
        ));
    }
    let host = confirmed(
        ctx,
        &view,
        name,
        plan.field("host_id")?,
        plan.field("key")?,
        end,
    )?;
    let node = groups::uint(&host, "node")?;
    if let Some(previous) = r.data.get("admitted") {
        if previous.as_u64() != Some(node) {
            return Err("member number changed after admission".into());
        }
    } else {
        r.data.put("admitted", V::Int(node.into()))?;
    }
    if r.data.get("complete").is_none() {
        r.finish()?;
    }
    Ok(host)
}
