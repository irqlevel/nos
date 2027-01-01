//! Local trust is enrolled explicitly. A registry address never becomes an HTTPS endpoint.
use super::*;
use api::Api;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

#[derive(Default, Clone)]
pub struct Host {
    pub name: String,
    pub endpoint: String,
    pub pin: String,
    pub id: String,
    pub seed: bool,
}
impl Host {
    pub fn address(&self) -> Result<(&str, u16)> {
        check_hex(&self.pin, 64)?;
        let addr = self
            .endpoint
            .strip_prefix("https://")
            .ok_or("expected https://host[:port]")?;
        let (name, port) = if let Some(s) = addr.strip_prefix('[') {
            let (name, p) = s.split_once(']').ok_or("invalid IPv6 endpoint")?;
            name.parse::<std::net::Ipv6Addr>()
                .map_err(|_| "invalid IPv6 endpoint")?;
            (
                name,
                if p.is_empty() {
                    None
                } else {
                    Some(p.strip_prefix(':').ok_or("invalid port")?)
                },
            )
        } else {
            let (host, port) = addr
                .split_once(':')
                .map_or((addr, None), |(a, b)| (a, Some(b)));
            (label(host)?, port)
        };
        Ok((
            name,
            port.unwrap_or("39234")
                .parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or("invalid API port")?,
        ))
    }
}
pub fn check_hex(s: &str, n: usize) -> Result<()> {
    if s.len() != n || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("expected {n} hex digits").into());
    }
    Ok(())
}
#[derive(Default, Clone)]
pub struct Context {
    pub operations: PathBuf,
    pub control: String,
    pub control_seed: String,
    pub timeout: Duration,
    pub direct: bool,
    pub cert: String,
    pub key: String,
    pub cluster: String,
    pub hosts: BTreeMap<String, Host>,
}
impl Context {
    pub fn host(&self, name: &str) -> Result<&Host> {
        self.hosts
            .get(name)
            .ok_or_else(|| format!("{name} has no enrolled endpoint").into())
    }
    pub fn one(&self, name: Option<&str>, end: Instant) -> Result<Api> {
        Api::connect(
            self,
            self.host(if self.direct {
                "local"
            } else {
                name.ok_or("choose --node")?
            })?,
            end,
        )
    }
    fn add(&mut self, host: Host) -> Result<()> {
        host.address()?;
        if host.id.is_empty()
            || self.hosts.values().any(|other| {
                other.id == host.id
                    || other.name == host.name
                    || other.pin == host.pin
                    || other.endpoint == host.endpoint
            })
        {
            return Err("missing or duplicate host identity, key, name or address".into());
        }
        self.hosts.insert(host.name.clone(), host);
        Ok(())
    }
    fn bind(&mut self, id: &str) -> Result<()> {
        check_hex(id, 32)?;
        if !self.cluster.is_empty() && self.cluster != id {
            return Err("foreign cluster ID".into());
        }
        self.cluster = id.into();
        Ok(())
    }
}

#[derive(Default)]
struct Config {
    current: String,
    contexts: BTreeMap<String, Context>,
}
#[derive(Default)]
struct Tables(Vec<(String, BTreeMap<String, String>)>);
impl conf::Keys for Tables {
    fn table(&mut self, _: usize, name: &str, _: usize) -> std::result::Result<(), String> {
        self.0.push((name.into(), BTreeMap::new()));
        Ok(())
    }
    fn known(&mut self, line: usize, key: &str) -> std::result::Result<(), String> {
        let fields: &[&str] = match self.0.last().map(|t| t.0.as_str()) {
            None | Some("") => &["current"],
            Some(s) if s.starts_with("context.") => {
                &["cert", "key", "cluster_id", "control_id", "control_seed"]
            }
            _ => &["endpoint", "pin", "id", "seed"],
        };
        if !fields.contains(&key) {
            return Err(conf::error(line, "unknown config field"));
        }
        Ok(())
    }
    fn assign(
        &mut self,
        line: usize,
        key: &str,
        v: conf::Value,
    ) -> std::result::Result<(), String> {
        let s = match v {
            conf::Value::Str(s) if key != "seed" => s,
            conf::Value::Bool(b) if key == "seed" => b.to_string(),
            _ => return Err(conf::error(line, "wrong field type")),
        };
        if self.0.is_empty() {
            self.0.push(Default::default())
        }
        self.0.last_mut().unwrap().1.insert(key.into(), s);
        Ok(())
    }
}
fn bare(s: &str) -> Result<&str> {
    if label(s)?.contains('.') || s == "context" {
        return Err("use a bare name without dots or reserved word context".into());
    }
    Ok(s)
}
impl Config {
    fn decode(text: &str) -> Result<Self> {
        let mut t = Tables::default();
        conf::parse_tables(text, "nosctl config", &mut t)?;
        let mut cfg = Config::default();
        for (table, mut values) in t.0 {
            let mut field = |k: &str| values.remove(k).unwrap_or_default();
            if table.is_empty() {
                cfg.current = field("current");
                continue;
            }
            let (group, name) = table
                .split_once('.')
                .ok_or("expected [context.NAME] or [NAME.HOST]")?;
            bare(name)?;
            if group == "context" {
                let mut ctx = Context {
                    cert: field("cert"),
                    key: field("key"),
                    ..Context::default()
                };
                if !std::path::Path::new(&ctx.cert).is_absolute()
                    || !std::path::Path::new(&ctx.key).is_absolute()
                {
                    return Err("absolute cert and key paths required".into());
                }
                let id = field("cluster_id");
                ctx.control = field("control_id");
                ctx.control_seed = field("control_seed");
                if !ctx.control.is_empty() {
                    check_hex(&ctx.control, 32)?;
                    bare(&ctx.control_seed)?;
                    check_hex(&id, 32)?;
                }
                if !id.is_empty() {
                    ctx.bind(&id)?
                }
                cfg.contexts.insert(name.into(), ctx);
            } else {
                cfg.contexts
                    .get_mut(group)
                    .ok_or("define context before host")?
                    .add(Host {
                        name: name.into(),
                        endpoint: field("endpoint"),
                        pin: field("pin").to_ascii_lowercase(),
                        id: field("id"),
                        seed: field("seed") == "true",
                    })?;
            }
        }
        if !cfg.current.is_empty() && !cfg.contexts.contains_key(&cfg.current) {
            return Err("invalid current context".into());
        }
        Ok(cfg)
    }
    fn encode(&self) -> String {
        let mut s = String::new();
        conf::put(&mut s, "current", &self.current);
        for (name, ctx) in &self.contexts {
            s.push_str(&format!("\n[context.{name}]\n"));
            conf::put(&mut s, "cert", &ctx.cert);
            conf::put(&mut s, "key", &ctx.key);
            conf::put(&mut s, "cluster_id", &ctx.cluster);
            if !ctx.control.is_empty() {
                conf::put(&mut s, "control_id", &ctx.control);
                conf::put(&mut s, "control_seed", &ctx.control_seed);
            }
            for (host, h) in &ctx.hosts {
                s.push_str(&format!("\n[{name}.{host}]\n"));
                conf::put(&mut s, "endpoint", &h.endpoint);
                conf::put(&mut s, "pin", &h.pin);
                conf::put(&mut s, "id", &h.id);
                s.push_str(&format!("seed = {}\n", h.seed));
            }
        }
        s
    }
}
pub struct Location {
    path: PathBuf,
    selected: Option<String>,
}
fn option(args: &mut Args, key: &str) -> Result<Option<String>> {
    Ok(args
        .opt(&format!("--{key}"))?
        .or_else(|| env::var(format!("NOSCTL_{}", key.to_ascii_uppercase())).ok()))
}
impl Location {
    pub fn parse(args: &mut Args) -> Result<Self> {
        let path = match option(args, "config")? {
            Some(file) => PathBuf::from(file),
            None => env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".config")
                })
                .join("nos/config.toml"),
        };
        Ok(Self {
            path,
            selected: option(args, "context")?,
        })
    }
    fn read(&self) -> Result<Config> {
        match fs::symlink_metadata(&self.path) {
            Ok(m)
                if !m.is_file() || m.permissions().mode() & 0o077 != 0 || m.len() > 1024 * 1024 =>
            {
                Err("config must be a private regular file (chmod 600), up to 1 MiB".into())
            }
            Ok(_) => Config::decode(&fs::read_to_string(&self.path)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub fn select(&self, args: &mut Args, resource_port: bool) -> Result<Context> {
        let host = option(args, "host")?;
        let port = if let Some(port) = args.opt("--api-port")? {
            Some(port)
        } else if resource_port {
            env::var("NOSCTL_PORT").ok()
        } else {
            option(args, "port")?
        };
        let pin = option(args, "pin")?;
        let cert = option(args, "cert")?;
        let key = option(args, "key")?;
        if host.is_some() || port.is_some() || pin.is_some() || cert.is_some() || key.is_some() {
            if self.selected.is_some() {
                return Err("do not mix a context with direct connection settings".into());
            }
            let host = Host {
                name: "local".into(),
                endpoint: format!(
                    "https://{}:{}",
                    host.as_deref().unwrap_or("127.0.0.1"),
                    port.as_deref().unwrap_or("39234")
                ),
                pin: pin.ok_or("--pin required")?.to_ascii_lowercase(),
                ..Host::default()
            };
            host.address()?;
            return Ok(Context {
                direct: true,
                cert: cert.ok_or("--cert required")?,
                key: key.ok_or("--key required")?,
                hosts: BTreeMap::from([(host.name.clone(), host)]),
                ..Context::default()
            });
        }
        let mut cfg = self.read()?;
        cfg.contexts
            .remove(self.selected.as_ref().unwrap_or(&cfg.current))
            .map(|mut ctx| {
                ctx.operations = self.path.with_extension("operations");
                ctx
            })
            .ok_or_else(|| "select a context or provide --cert --key --pin".into())
    }
    pub fn bootstrap(&self, mut args: Args, timeout: Duration) -> Result<()> {
        args.pop()?;
        let host = args.need("--node")?;
        let dry = args.flag("--dry-run");
        let name = args.pop()?;
        if !nbsmeta::valid_name(&name) {
            return Err("invalid cluster name".into());
        }
        if args.opt("-o")?.is_some_and(|f| f != "json") {
            return Err("expected -o json".into());
        }
        args.done()?;
        let _lock = if dry { None } else { Some(self.lock()?) };
        let mut cfg = self.read()?;
        let selected = self.selected.as_ref().unwrap_or(&cfg.current);
        let ctx = cfg.contexts.get_mut(selected).ok_or("select a context")?;
        let mut api = ctx.one(Some(&host), Instant::now() + timeout)?;
        let result = bootstrap(ctx, &mut api, &name, dry)?;
        if !dry {
            ctx.hosts.get_mut(&host).ok_or("missing endpoint")?.seed = true;
            self.save(&cfg)?;
        }
        commands::show(result)
    }

    pub fn edit(&self, mut args: Args, timeout: Duration) -> Result<()> {
        let cmd = args.pop()?;
        if cmd == "view" {
            args.done()?;
            print!("{}", self.read()?.encode());
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut cfg = self.read()?;
        let selected = self.selected.as_ref().unwrap_or(&cfg.current).clone();

        match cmd.as_str() {
            "create-context" => {
                let name = args.pop()?;
                bare(&name)?;
                if cfg.contexts.contains_key(&name) {
                    return Err("context already exists".into());
                }
                let full = |s: String| -> Result<String> {
                    fs::canonicalize(s)?
                        .into_os_string()
                        .into_string()
                        .map_err(|_| "non-UTF8 path".into())
                };
                let c = Context {
                    cert: full(args.need("--cert")?)?,
                    key: full(args.need("--key")?)?,
                    ..Context::default()
                };
                api::credentials(&c, "")?;
                if cfg.current.is_empty() {
                    cfg.current = name.clone()
                }
                cfg.contexts.insert(name, c);
            }
            "use-context" => {
                let name = args.pop()?;
                if !cfg.contexts.contains_key(&name) {
                    return Err("unknown context".into());
                }
                cfg.current = name
            }
            "add-host" => {
                let name = args.pop()?;
                bare(&name)?;
                let mut host = Host {
                    name: name.clone(),
                    endpoint: args.need("--endpoint")?,
                    pin: args.need("--pin")?.to_ascii_lowercase(),
                    seed: args.flag("--seed"),
                    ..Host::default()
                };
                args.done()?;
                let c = cfg.contexts.get_mut(&selected).ok_or("select a context")?;
                let mut api = Api::connect(c, &host, Instant::now() + timeout)?;
                host.id = api.host.field("id")?.into();
                let status = api.call("cluster", "status", &obj!(), "read")?;
                if status.at("this_host").field("name")? != name {
                    return Err("ipcnet host name mismatch".into());
                }
                if status.at("member").as_bool() == Some(true) {
                    let view = api.call("cluster", "inventory", &obj!(), "read")?;
                    if view.at("confirmed") != &V::Bool(true) {
                        return Err("unconfirmed registry".into());
                    }
                    c.bind(view.field("cluster_id")?)?;
                    inventory::verify(&mut api, &view)?;
                }
                eprintln!(
                    "{} {} as {} ({})",
                    name,
                    host.id,
                    api.host.at("client").text("name"),
                    api.host.at("client").text("role")
                );
                c.add(host)?;
            }
            "bind" => {
                let node = args.pop()?;
                let c = cfg.contexts.get_mut(&selected).ok_or("select a context")?;
                let mut api = c.one(Some(&node), Instant::now() + timeout)?;
                let view = api.call("cluster", "inventory", &obj!(), "read")?;
                if view.at("confirmed") != &V::Bool(true) {
                    return Err("unconfirmed registry".into());
                }
                c.bind(view.field("cluster_id")?)?;
                inventory::verify(&mut api, &view)?;
            }
            "bind-db" => {
                let node = args.pop()?;
                let c = cfg.contexts.get_mut(&selected).ok_or("select a context")?;
                let (mut api, _) = inventory::registry(c, Some(&node), Instant::now() + timeout)?;
                let status = database::status(
                    &mut api,
                    "control",
                    (!c.control.is_empty()).then_some(c.control.as_str()),
                )?;
                c.control = status.field("group_id")?.into();
                c.control_seed = node;
                eprintln!("using control database {}", c.control);
            }
            "remove-host" => {
                let name = args.pop()?;
                cfg.contexts
                    .get_mut(&selected)
                    .ok_or("select a context")?
                    .hosts
                    .remove(&name)
                    .ok_or("no such local mapping")?;
            }
            _ => return Err("unknown config command".into()),
        }
        args.done()?;
        self.save(&cfg)
    }

    fn private_file() -> OpenOptions {
        let mut o = OpenOptions::new();
        o.write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW);
        o
    }

    fn lock(&self) -> Result<File> {
        api::private_dir(self.path.parent().ok_or("missing config directory")?)?;
        let lock = Self::private_file()
            .create(true)
            .truncate(false)
            .open(self.path.with_extension("toml.lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    fn save(&self, cfg: &Config) -> Result<()> {
        let dir = self.path.parent().ok_or("missing config directory")?;
        let text = cfg.encode();
        Config::decode(&text)?;
        if text.len() > 1024 * 1024 {
            return Err("config too large".into());
        }
        let tmp = dir.join(format!(
            ".nosctl-{:016x}.tmp",
            u64::from_ne_bytes(api::random()?)
        ));
        let mut file = Self::private_file().create_new(true).open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(tmp, &self.path)?;
        Ok(())
    }
}

// Only the enrolled first member may initialize control. A retry reads
// both services again, including after a lost response at either init.
fn bootstrap(ctx: &mut Context, api: &mut Api, name: &str, dry: bool) -> Result<V> {
    let host = api.name.clone();
    let mut status = api.call("cluster", "status", &obj!(), "read")?;
    let create_registry = status.at("member") == &V::Bool(false);
    let slot = database::check_slot(api, "control", true)?;
    let create_db = !slot
        .at("member")
        .as_bool()
        .ok_or("unknown control membership")?;
    if create_db {
        if !ctx.control.is_empty() {
            return Err("bound control database is missing from this node".into());
        }
        commands::ready(api, "rdb", "init", "action")?;
    } else if !ctx.control.is_empty() && slot.field("group_id")? != ctx.control {
        return Err("different control database".into());
    }
    if create_registry {
        if !ctx.cluster.is_empty() || !create_db {
            return Err("cannot initialize a registry over an existing binding or database".into());
        }
        commands::candidate(api)?;
        commands::ready(api, "cluster", "init", "action")?;
        if !dry {
            api.call("cluster", "init", &obj!("name"=>string(name)), "action")?;
            status = api.call("cluster", "status", &obj!(), "read")?;
        }
    }
    if !create_registry || !dry {
        let view = api.call("cluster", "inventory", &obj!(), "read")?;
        inventory::verify(api, &view)?;
        let owner = inventory::member(&view, &host)?;
        if status.text("cluster") != name
            || status.at("cluster_id") != view.at("cluster_id")
            || view.at("stable") != &V::Bool(true)
            || view.at("confirmed") != &V::Bool(true)
            || view.list("hosts")?.len() != 1
            || groups::uint(owner, "node")? != 1
            || owner.text("vote") != "voter"
            || owner.at("maintenance") != &V::Bool(false)
            || !view.list("retired")?.is_empty()
            || !view.list("invitations")?.is_empty()
        {
            return Err("bootstrap requires the original sole voter of the named registry".into());
        }
        ctx.bind(view.field("cluster_id")?)?;
    }
    if !create_db || !dry {
        let id = if create_db {
            api.call("rdb", "init", &obj!("name"=>string("control")), "action")?
                .field("group_id")?
                .to_owned()
        } else {
            slot.field("group_id")?.to_owned()
        };
        let group = database::status(api, "control", Some(&id))?;
        let voters = group.list("hosts")?;
        if group.at("stable") != &V::Bool(true)
            || voters.len() != 1
            || voters[0].text("vote") != "voter"
        {
            return Err("bootstrap requires a stable single-member control database".into());
        }
        ctx.control = id;
        ctx.control_seed = host.clone();
    }
    Ok(
        obj!("node"=>string(host),"cluster"=>string(name),"dry_run"=>V::Bool(dry),
        "create_registry"=>V::Bool(create_registry),"create_control"=>V::Bool(create_db),
        "cluster_id"=>string(&ctx.cluster),"control_id"=>string(&ctx.control)),
    )
}
