#![no_std]
//! Deployment commands and the short name for the installed setup script.
extern crate alloc;

mod commands;

use alloc::{boxed::Box, format, string::{String, ToString}, vec::Vec};
use core::net::Ipv4Addr;
use inventory::{config, endpoint, legacy, name, pin, split, Node, HOSTS};
use kcore::{cmd::Command, error::Error, fs, task::stdio};
use nosh_runtime::{data::{Collection, Object, Value as Input}, guard, plan, read, source, steps, Context, Failure, Outcome, Runner};

struct Admin<'a>(Runner<'a>);

impl<'a> core::ops::Deref for Admin<'a> {
    type Target = Runner<'a>;
    fn deref(&self) -> &Self::Target { &self.0 }
}

impl core::ops::DerefMut for Admin<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 }
}

struct Deploy { _commands: Vec<Command> }
impl kmod::Module for Deploy {}

fn init() -> kcore::error::Result<Box<dyn kmod::Module>> {
    let mut commands = Vec::new();
    for (name, help) in [
        ("setup", "setup [init|host|hosts|ip|check|plan|apply|status|cluster|vnet|nbs|disks|panel|help]"),
        ("inventory", "inventory init|host add|hosts|ip|status|nbs devices|nbs add"),
        ("recipes", "recipes [--dry-run] <service> [options] | file <path> | batch <services...> -- check|plan|apply"),
    ] {
        commands.push(Command::register(name, help, move |args, out| {
            let mut admin = Admin(Runner(out));
            let result = admin.dispatch(name, args);
            admin.finish(name, result);
        })?);
    }
    Ok(Box::new(Deploy { _commands: commands }))
}

kmod::module!(name: "deploy", init: init);
