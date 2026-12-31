//! Runtime configuration and retirement inspection share the same verified node lookup.
use super::*;
use config::Context;
use inventory::{member, registry, target};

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
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let mut api = target(ctx, &name, &view, end)?;
    let read = |api: &mut api::Api| -> Result<u64> {
        api.call("system", "info", &obj!(), "read")?
            .at("log_level")
            .as_u64()
            .ok_or_else(|| "missing log level".into())
    };
    let current = read(&mut api)?;
    let Some(next) = desired else {
        if o.format == "json" {
            println!("{}", obj!("log_level"=>V::Int(current.into())).json())
        } else {
            println!("log_level = {current}")
        }
        return Ok(());
    };
    let change = next != current;
    let apply = change && verb == "apply" && !o.dry;
    if apply {
        commands::ready(&mut api, "system", "set_log_level", "action")?;
        api.call(
            "system",
            "set_log_level",
            &obj!("level"=>V::Int(next.into())),
            "action",
        )?;
        if read(&mut api).ok() != Some(next) {
            return Err(Error(
                4,
                "log level update unconfirmed, read it again".into(),
            ));
        }
    }
    println!("{}",obj!("node"=>string(name),"field"=>string("log_level"),"scope"=>string("runtime"),
        "current"=>V::Int(current.into()),"desired"=>V::Int(next.into()),"change"=>V::Bool(change),"applied"=>V::Bool(apply)).json());
    Ok(())
}

pub fn inspect(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    let verb = a.pop()?;
    let name = a.pop()?;
    a.done()?;
    if ctx.direct || o.node.is_some() || !o.dry || o.wait.is_some() {
        return Err(format!("only node {verb} NAME --dry-run is supported until the server can hold admissions and prove evacuation").into());
    }
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let row = member(&view, &name)?;
    let mut api = target(ctx, &name, &view, end)?;
    let voters = view
        .list("hosts")?
        .iter()
        .filter(|h| h.text("vote") == "voter")
        .count();
    let mut blockers = vec![];
    if row.text("vote") == "voter" && voters <= 1 {
        blockers.push(string("last voter"))
    }
    if row.at("maintenance") != &V::Bool(true) {
        blockers.push(string("not in maintenance"))
    }
    let mut evidence = obj!();
    for (provider, method) in [
        ("vm", "list"),
        ("vm", "forwards"),
        ("vnet", "status"),
        ("nbs", "status"),
    ] {
        let key = format!("{provider}.{method}");
        match api.call(provider, method, &obj!(), "read") {
            Ok(data) => {
                if provider == "vm" && method == "list" && !data.list("vms")?.is_empty() {
                    blockers.push(string("VMs or folders still present"))
                }
                if data.at("member") == &V::Bool(true) {
                    blockers.push(string(format!("still a {provider} member")))
                }
                evidence.put(&key, data)?;
            }
            Err(e) => blockers.push(string(format!("{key} unknown ({})", e.1))),
        }
    }
    blockers.push(string(
        "no durable admission hold or group evacuation receipts",
    ));
    let report = obj!("operation"=>string(verb),"member"=>row.clone(),"hostId"=>api.host.at("id").clone(),
        "revision"=>view.at("applied").clone(),"evidence"=>evidence,"blockers"=>V::List(blockers),"safeToRemove"=>V::Bool(false));
    println!("{}", report.json());
    Err(Error(1, "retirement blocked".into()))
}
