//! Runtime configuration on a verified node.
use super::*;
use config::Context;
use inventory::{registry, target};

#[derive(Default)]
struct Settings {
    log_level: Option<u64>,
}
impl conf::Keys for Settings {
    fn known(&mut self, line: usize, key: &str) -> std::result::Result<(), String> {
        if key != "log_level" {
            return Err(conf::error(line, "expected log_level"));
        }
        Ok(())
    }
    fn assign(
        &mut self,
        line: usize,
        _: &str,
        value: conf::Value,
    ) -> std::result::Result<(), String> {
        match value {
            conf::Value::Int(level @ 0..=5) => self.log_level = Some(level),
            _ => {
                return Err(conf::error(
                    line,
                    "log_level must be an integer from 0 to 5",
                ))
            }
        }
        Ok(())
    }
}
pub fn settings(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    if o.wait.is_some() || ctx.direct || o.node.is_some() {
        return Err("use node config get|diff|apply NODE in a context".into());
    }
    let verb = a.pop()?;
    let name = a.pop()?;
    let desired = match verb.as_str() {
        "get" => None,
        "diff" | "apply" => {
            let mut s = Settings::default();
            let text = std::fs::read_to_string(a.need("-f")?)?;
            conf::parse(&text, "node settings", &mut s)?;
            Some(s.log_level.ok_or("missing log_level")?)
        }
        _ => return Err("expected get, diff or apply".into()),
    };
    a.done()?;
    let result = runtime(ctx, o, &verb, &name, desired, None)?;
    if desired.is_none() && o.format != "json" {
        println!("log_level = {}", groups::uint(&result, "log_level")?);
        return Ok(());
    }
    commands::show(result)
}

pub fn runtime(
    ctx: &Context,
    o: &Options,
    verb: &str,
    name: &str,
    desired: Option<u64>,
    reviewed: Option<&V>,
) -> Result<V> {
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let mut api = target(ctx, name, &view, end)?;
    let read = |api: &mut api::Api| api.call("system", "info", &obj!(), "read");
    let info = read(&mut api)?;
    let current = groups::uint(&info, "log_level")?;
    let Some(next) = desired else {
        return Ok(obj!("log_level"=>V::Int(current.into())));
    };
    let change = next != current;
    let apply = change && verb == "apply" && !o.dry;
    if apply {
        let boot = info.field("boot_id")?;
        if let Some(old) = reviewed {
            if old.at("change") != &V::Bool(true) {
                return Err("resource changed since preflight".into());
            }
            if old.text("boot_id") != boot
                || old.at("current").as_u64() != Some(current)
                || old.at("host_id") != api.host.at("id")
            {
                return Err("node or runtime setting changed since preflight".into());
            }
        }
        commands::ready(&mut api, "system", "set_log_level", "action")?;
        api.call(
            "system",
            "set_log_level",
            &obj!("level"=>V::Int(next.into()),"expected"=>V::Int(current.into()),"boot_id"=>string(boot)),
            "action",
        )?;
        if !read(&mut api)
            .is_ok_and(|v| v.text("boot_id") == boot && v.at("log_level").as_u64() == Some(next))
        {
            return Err(Error(
                4,
                "log level update unconfirmed, read it again".into(),
            ));
        }
    }
    Ok(
        obj!("node"=>string(name),"field"=>string("log_level"),"scope"=>string("runtime"),
        "host_id"=>api.host.at("id").clone(),"boot_id"=>info.at("boot_id").clone(),
        "current"=>V::Int(current.into()),"desired"=>V::Int(next.into()),"change"=>V::Bool(change),"applied"=>V::Bool(apply)),
    )
}
