#![no_std]
//! Standalone file runner. A configuration header requests the recipes command.
extern crate alloc;

use alloc::{boxed::Box, format, string::String, vec::Vec};
use inventory::{split, Node};
use kcore::{cmd::Command, error::Error, fs};
use noscript::{guard, plan, read, source, Failure, Outcome, Runner};

const SCRIPT: &str = "script run|check <file.nos> [args...]";

struct Script { _cmd: Command }
impl kmod::Module for Script {}

fn init() -> kcore::error::Result<Box<dyn kmod::Module>> {
    let cmd = Command::register("script", SCRIPT, |args, out| {
        let mut runner = Runner(out);
        let result = script(&mut runner, args);
        runner.finish("script", result);
    })?;
    Ok(Box::new(Script { _cmd: cmd }))
}

kmod::module!(name: "script", init: init);

fn locate(file: &str) -> Outcome<String> {
    if file.starts_with('/') { return Ok(file.into()); }
    if !file.ends_with(".nos") || file.len() > 255 || file.starts_with('.')
        || !file.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)) {
        return Err(Failure::new(2, SCRIPT.into()));
    }
    for dir in ["/etc/setup", "/lib/setup", ""] {
        let path = format!("{}/{}", dir, file);
        match fs::size(&path) {
            Ok(_) => return Ok(path),
            Err(Error::NotFound) => (),
            Err(e) => return Err(format!("{}: {}", path, e).into()),
        }
    }
    Err(format!("{}: script not found", file).into())
}

fn script(runner: &mut Runner<'_>, args: &str) -> Outcome<String> {
    let (verb, rest) = split(args);
    let dry = match verb {
        "run" => false,
        "check" => true,
        _ => return Err(Failure::new(2, SCRIPT.into())),
    };
    let (file, args) = split(rest);
    let _guard = guard()?;
    let path = locate(file)?;
    let file = path.as_str();
    let source = read(file)?;
    if source.lines().map(str::trim).find(|s| !s.is_empty() && !s.starts_with('#'))
        .and_then(|s| s.strip_prefix("config ")).and_then(|s| s.strip_suffix(".toml")).is_some()
    {
        let flag = if dry { "--dry-run " } else { "" };
        return runner.forward(&format!("recipes {}file {} {}", flag, file, args));
    }
    let params = args.split_whitespace().collect::<Vec<_>>();
    let files = source::load(file, source, |path| Ok(path.into()), read)?;
    let compile = |hosts: &[Node]| plan::compile(&files, &params, hosts, None).map_err(|e| e.at(file.into()));
    let mut plan = compile(&[])?;
    if !dry { plan.check_files()?; }
    if !dry && !plan.hosts.is_empty() && source::uses(&files, ".ip}") {
        runner.addresses(&mut plan.hosts, None, false).map_err(|e| e.at(format!("{} preflight", file)))?;
        // Resolve variables from the checked addresses without re-reading inventory.
        plan = compile(&plan.hosts)?;
    }
    runner.execute_plan("script", &files, plan, dry)
}
