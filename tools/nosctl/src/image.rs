//! Frozen NBS images. Local source files have a separate, read-only listing.
use super::*;
use api::Api;
use config::Context;
use groups::{uint, volume};
use inventory::{registry, target};
use operations::Record;

fn images(api: &mut Api) -> Result<Vec<V>> {
    let mut from = 0;
    let mut rows = Vec::new();
    loop {
        let page = api.call(
            "nbs",
            "volumes",
            &obj!("from"=>V::Int(from.into()),"limit"=>V::Int(128),"confirmed"=>V::Bool(true)),
            "read",
        )?;
        for v in page.list("volumes")? {
            if v.field("kind")? == "image" {
                rows.push(v.clone())
            }
        }
        if page.get("next") == Some(&V::Null) {
            break;
        }
        let next = uint(&page, "next")?;
        if next <= from {
            return Err("invalid NBS pagination".into());
        }
        from = next;
    }
    Ok(rows)
}
fn image(api: &mut Api, name: &str) -> Result<V> {
    let row = volume(api, name)?;
    if row.field("kind")? != "image" {
        return Err(Error(1, format!("{name} is not a frozen NBS image")));
    }
    Ok(row)
}
fn valid(name: &str) -> Result<&str> {
    let n = name.strip_prefix("nbs:").unwrap_or(name);
    if n.len() > 63
        || !n.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || n.bytes().any(|b| b.is_ascii_uppercase())
    {
        return Err("invalid NBS image name".into());
    }
    label(n)
}
pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    let verb = a.pop()?;
    let create = matches!(verb.as_str(), "create" | "import");
    if !create && (o.wait.is_some() || o.dry && verb != "delete") {
        return Err("invalid wait or dry run option".into());
    }
    let end = o.deadline();
    let (mut api, view, confirmed) = if !ctx.direct && o.node.is_none() && verb != "local" {
        let (api, view, group) = groups::route::locate(ctx, o.via.as_deref(), "nbs", None, end)?;
        (api, view, Some(group))
    } else if ctx.direct {
        (ctx.one(None, end)?, V::Null, None)
    } else {
        let (seed, view) = registry(ctx, o.via.as_deref(), end)?;
        (
            if let Some(name) = &o.node {
                target(ctx, name, &view, end)?
            } else {
                seed
            },
            view,
            None,
        )
    };
    if verb == "local" {
        a.done()?;
        return commands::show(api.call("vm", "local_images", &obj!(), "read")?);
    }
    let group = match confirmed {
        Some(g) => g,
        None => groups::read(&mut api, "nbs", None)?,
    };
    if verb == "list" {
        a.done()?;
        let rows = images(&mut api)?;
        if o.format == "json" {
            return commands::show(obj!("images"=>V::List(rows)));
        }
        println!("{:<28} {:>10} {:>14}  HEALTH", "NAME", "VOLUME", "BYTES");
        for row in rows {
            println!(
                "{:<28} {:>10} {:>14}  {}",
                row.field("name")?,
                uint(&row, "volume")?,
                uint(&row, "size")?,
                row.field("health")?
            )
        }
        return Ok(());
    }
    let name = a.pop()?;
    let name = valid(&name)?;
    if matches!(verb.as_str(), "get" | "describe") {
        a.done()?;
        return commands::show(image(&mut api, name)?);
    }
    if ctx.direct {
        return Err("image writes require a cluster context".into());
    }
    let pin = groups::identity(&view, &api.name)?;
    let gid = group.field("group_id")?;
    if create {
        let from = match (a.opt("--from")?, a.opt("--file")?, a.opt("--url")?) {
            (Some(s), None, None) | (None, Some(s), None) | (None, None, Some(s)) => s,
            _ => return Err("choose --from URL or --from /path/on/node".into()),
        };
        a.done()?;
        if !(from.starts_with('/') || from.starts_with("https://") || from.starts_with("http://"))
            || from.len() > 2047
        {
            return Err("expected HTTP(S) URL or absolute path on node".into());
        }
        if inventory::member(&view, &api.name)?.at("maintenance") != &V::Bool(false) {
            return Err("node in maintenance".into());
        }
        groups::compatible(ctx, &view, &group, "nbs", "image_import", end)?;
        commands::ready(&mut api, "vm", "image", "job")?;
        let plan =
            obj!("kind"=>string("image"),"owner"=>pin,"name"=>string(name),"group"=>string(gid));
        if o.dry {
            return commands::show(plan);
        }
        let mut r = Record::new(ctx, plan.clone())?;
        let body = obj!("name"=>string(name),"from"=>string(from),"group_id"=>string(gid));
        let result = import(&mut api, &mut r, &plan, &body, o.wait.unwrap_or(true))?;
        return commands::show(result);
    }
    if verb != "delete" {
        return Err("expected image list|get|local|create|import|delete".into());
    }
    let confirmation = a.opt("--confirm")?;
    a.done()?;
    if confirmation.as_deref().map_or(!o.dry, |v| v != name) {
        return Err(format!("confirm with --confirm {name}").into());
    }
    let row = image(&mut api, name)?;
    if !row.list("readers")?.is_empty() || row.at("writer") != &V::Null {
        return Err("image is attached".into());
    }
    let plan = obj!("kind"=>string("image_delete"),"owner"=>pin,"name"=>string(name),"group"=>string(gid),"volume"=>row.at("volume").clone());
    groups::compatible(ctx, &view, &group, "nbs", "image_delete", end)?;
    if o.dry {
        return commands::show(plan);
    }
    let mut r = Record::new(ctx, plan.clone())?;
    commands::show(delete(&mut api, &mut r, &plan)?)
}
fn import(api: &mut Api, r: &mut Record, plan: &V, body: &V, wait: bool) -> Result<V> {
    let reply = r.job(api, "import", "image", body, wait)?;
    if !wait {
        return Ok(reply);
    }
    groups::read(api, "nbs", Some(plan.field("group")?))?;
    let v = image(api, plan.field("name")?)?;
    if reply.at("result").at("volume") != v.at("volume") {
        return Err(Error(4, "image ID does not match the import job".into()));
    }
    r.data.put("volume", v.at("volume").clone())?;
    r.finish()?;
    Ok(v)
}
fn delete(api: &mut Api, r: &mut Record, plan: &V) -> Result<V> {
    let body = obj!("name"=>plan.at("name").clone(),"group_id"=>plan.at("group").clone(),"volume"=>plan.at("volume").clone());
    commands::ready(api, "nbs", "image_delete", "action")?;
    api.call("nbs", "image_delete", &body, "action")?;
    r.finish()?;
    Ok(body)
}
pub fn resume(ctx: &Context, o: &Options, r: &mut Record, plan: &V) -> Result<V> {
    let end = o.deadline();
    let view = registry(ctx, o.via.as_deref(), end)?.1;
    let pin = plan.at("owner");
    groups::verify(&view, pin)?;
    let mut api = target(ctx, pin.field("name")?, &view, end)?;
    let group = groups::read(&mut api, "nbs", Some(plan.field("group")?))?;
    if plan.text("kind") == "image" {
        if r.data.get("sent-import").is_none() {
            return Err("import was never submitted, rerun with the original source".into());
        }
        if r.data.get("volume").is_some() {
            r.finish()?;
            return Ok(r.data.clone());
        }
        return import(&mut api, r, plan, &obj!(), true);
    }
    // Never delete a replacement, even after an acknowledgement was lost.
    if !images(&mut api)?
        .iter()
        .any(|v| v.at("volume") == plan.at("volume"))
    {
        r.finish()?;
        return Ok(r.data.clone());
    }
    if r.observing() {
        return Err(Error(5, "image deletion is not confirmed".into()));
    }
    groups::compatible(ctx, &view, &group, "nbs", "image_delete", end)?;
    delete(&mut api, r, plan)
}
