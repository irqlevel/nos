//! Build script inputs lazily. Planning and execution share one snapshot
//! of the endpoints, credentials and ordered deployment settings.
use super::*;
use alloc::{borrow::Cow, boxed::Box};
use inventory::{config, policy::Command};
use nosh_lang::{data::{Collection, Object, Value}, Environment};

enum Source {
    Unloaded,
    Files { network: bool, storage: bool },
    Fixed,
}

pub struct Context {
    vars: Object,
    source: Source,
    nodes: Vec<Node>,
    needs_address: bool,
    disks_confirmed: bool,
}

impl Context {
    pub fn plain() -> Self {
        Self { vars: Object::new(), source: Source::Unloaded, nodes: Vec::new(), needs_address: false, disks_confirmed: false }
    }

    pub fn recipe(nodes: &[Node], vars: Object, disks_confirmed: bool) -> Self {
        Self { vars, source: Source::Fixed, nodes: nodes.to_vec(), needs_address: false, disks_confirmed }
    }

    fn load(&mut self) -> Outcome<()> {
        if matches!(self.source, Source::Unloaded) {
            if config::exists("hosts")? {
                self.nodes = config::hosts()?;
                self.source = Source::Files { network: false, storage: false };
            } else {
                self.nodes = inventory::legacy()?;
                self.source = Source::Fixed;
            }
        }
        if self.nodes.is_empty() { return Err("no hosts in this recipe".into()); }
        Ok(())
    }

    fn invalidate_views(&mut self) {
        self.vars.remove("hosts");
        self.vars.remove("peers");
    }

    pub fn needs_address(&self) -> bool { self.needs_address }

    /// Resolve only a plain script's requested addresses. Recompilation
    /// uses these same nodes even if an operator has edited the files.
    pub fn resolve(&mut self, runner: &mut Runner<'_>) -> Outcome<()> {
        runner.addresses(&mut self.nodes, None, false)?;
        self.invalidate_views();
        Ok(())
    }

    fn row(node: &Node) -> Value {
        let ip = if node.ip.is_unspecified() { "<pending-ip>".into() } else { node.ip.to_string() };
        let disks = Collection {
            rows: node.disks.iter().cloned().map(Value::String).collect(),
            sample: Some(Box::new(Value::String("disk:pending".into()))),
            group: None,
        };
        Value::object([
            ("", Value::String(node.name.clone())),
            ("name", Value::String(node.name.clone())),
            ("nic", Value::String(node.nic.clone())),
            ("ip", Value::String(ip)),
            ("disks", Value::List(disks)),
        ])
    }
}

impl Environment for Context {
    fn variable(&self, name: &str) -> Option<&Value> { self.vars.get(name) }

    fn request(&mut self, collection: &str, field: &str) -> Outcome<()> {
        if !matches!(collection, "hosts" | "peers") {
            if collection == "networks" && self.vars.get(collection).is_some_and(|v|
                matches!(v, Value::List(table) if table.rows.is_empty()))
            {
                return Err("no networks configured".into());
            }
            return Ok(());
        }
        self.load()?;
        self.needs_address |= field == "ip" && (collection == "hosts" || self.nodes.len() > 1);
        if let Source::Files { network, storage } = &mut self.source {
            match field {
                "ip" | "nic" if !*network => {
                    config::cluster(&mut config::File::load("cluster")?, &mut self.nodes)?;
                    *network = true;
                    self.invalidate_views();
                }
                "disks" if !*storage => {
                    config::storage(&mut config::File::load("nbs")?, &mut self.nodes)?;
                    *storage = true;
                    self.invalidate_views();
                }
                _ => (),
            }
        }
        if !self.vars.contains_key(collection) {
            let start = usize::from(collection == "peers");
            let list = Collection {
                rows: self.nodes[start..].iter().map(Self::row).collect(),
                // A zero-iteration loop is type checked but never executed.
                sample: (start == self.nodes.len()).then(|| Box::new(Self::row(&self.nodes[0]))),
                group: Some("hosts".into()),
            };
            self.vars.insert(collection.into(), Value::List(list));
        }
        Ok(())
    }

    fn valid_argument(&self, kind: &str, value: &str) -> bool {
        match kind {
            "subnet" => config::valid_subnet(value),
            "confirm" => value == "confirm",
            _ => false,
        }
    }

    fn check_file(&self, path: &str) -> Outcome<()> {
        if kcore::fs::size(path).unwrap_or(0) == 0 { return Err(format!("missing or empty {}", path).into()); }
        Ok(())
    }

    fn validate(&mut self, template: &str) -> Outcome<()> {
        let cmd = Command::parse(template)?;
        if cmd.needs_hosts() { self.load()?; }
        cmd.bind(&self.nodes, self.disks_confirmed)?;
        Ok(())
    }

    fn label<'a>(&'a self, line: Option<&'a str>) -> &'a str {
        line.and_then(|s| Command::parse(s).ok()).and_then(|cmd| cmd.destination())
            .unwrap_or_else(|| self.nodes.first().map_or("local", |n| n.name.as_str()))
    }

    fn bind<'a>(&self, line: &'a str) -> Outcome<Cow<'a, str>> {
        Ok(Command::parse(line)?.bind(&self.nodes, self.disks_confirmed)?)
    }
}
