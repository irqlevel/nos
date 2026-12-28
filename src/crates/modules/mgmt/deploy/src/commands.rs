//! Declarative deployment. Only the coordinator has the TOML inventory.
use super::*;
use config::{File, Network};
use conf::Value;

const HELP: &str = "\
setup init                                      prepare /etc/setup
setup host add <name> local
setup host add <name> <ip>[:port] [SHA256:...] [via=eth0]
setup hosts                                     test SSH logins
setup ip <host> <IP/prefix|dhcp|auto> [ethN]    save private address policy
setup check | plan | apply | status
setup [--dry-run] cluster [name [--nic ethN]]
setup [--dry-run] vnet [name subnet]
setup [--dry-run] nbs [name]
setup nbs devices | nbs add <host> <device>     list or select disks
setup [--dry-run] disks confirm                 initialize selected devices
setup [--dry-run] panel
";

// The module is versioned by bootctl. Keep the matching recipes in it
// as well as readable copies in installer and VM filesystems. In particular
// a bootctl upgrade from an image without /lib/setup can still run setup.
macro_rules! recipe {
    ($file:literal) => {
        ($file, include_str!(concat!("../../../../../../build/image/setup/", $file)))
    };
}
const BUNDLED: &[(&str, &str)] = &[
    recipe!("setup.nosh"), recipe!("common.nosh"), recipe!("cluster.nosh"), recipe!("vnet.nosh"), recipe!("nbs.nosh"), recipe!("disks.nosh"), recipe!("panel.nosh"),
    recipe!("cluster.example"), recipe!("vnet.example"), recipe!("nbs.example"), recipe!("panel.example"),
    recipe!("hosts.example"),
];

/// Administrator overrides take priority over installed recipes. Only
/// a missing file can fall back to the copy in the running module.
pub(super) fn resolve(path: &str) -> Outcome<String> {
    let Some(file) = path.strip_prefix("/lib/setup/").or_else(|| path.strip_prefix("/etc/setup/"))
        else { return Ok(path.into()) };
    let custom = format!("/etc/setup/{}", file);
    match fs::size(&custom) {
        Ok(_) => Ok(custom),
        Err(Error::NotFound) => Ok(format!("/lib/setup/{}", file)),
        Err(e) => Err(format!("{}: {}", custom, e).into()),
    }
}

pub(super) fn contents(path: &str) -> Outcome<String> {
    if let Some(file) = path.strip_prefix("/lib/setup/") {
        if matches!(fs::size(path), Err(Error::NotFound)) {
            if let Some((_, body)) = BUNDLED.iter().find(|(name, _)| *name == file) { return Ok((*body).into()); }
        }
    }
    read(path)
}

fn install_missing() -> Outcome<()> {
    for dir in ["/etc", config::DIR, "/lib", "/lib/setup"] {
        fs::create_dir(dir).map_err(|e| format!("{}: {}", dir, e))?;
    }
    for (name, data) in BUNDLED {
        let path = format!("/lib/setup/{}", name);
        if matches!(fs::size(&path), Err(Error::NotFound)) {
            fs::create(&path, data.as_bytes()).map_err(|e| format!("{}: {}", path, e))?;
        }
    }
    Ok(())
}

// Both named and copied recipes use the same mapping. A service recipe
// cannot claim disk initialization just by sharing its settings file.
const HEADERS: &[(&str, &str)] = &[
    ("cluster", "config cluster.toml"),
    ("vnet", "config vnet.toml"),
    ("nbs", "config nbs.toml"),
    ("panel", "config panel.toml"),
    ("disks", "config disks nbs.toml"),
];

struct Settings {
    nodes: Vec<Node>,
    cluster: Option<String>,
    vnet: Option<String>,
    networks: Vec<Network>,
    nbs: Option<String>,
    encryption: bool,
    panel: bool,
    save: Option<(&'static str, File)>,
}

impl Settings {
    fn load(action: &str, args: &[&str]) -> Outcome<Self> {
        let local = action == "panel";
        let old = !config::exists("hosts")? && fs::size(HOSTS).is_ok();
        let mut nodes = if local { Vec::new() } else if old { legacy()? } else { config::hosts()? };
        let mut c = File::load("cluster")?;
        let mut v = File::load("vnet")?;
        let mut n = File::load("nbs")?;
        let mut p = File::load("panel")?;
        match (action, args) {
            ("cluster", [group] | [group, "--nic", _]) if name(group) => {
                c.set("", "name", Value::Str((*group).into()))?;
                if let Some(iface) = args.get(2) {
                    if !config::nic(iface) || old { return Err("--nic needs ethN and hosts.toml".into()); }
                    c.set("", "interface", Value::Str((*iface).into()))?;
                }
            }
            ("vnet", [net, subnet]) if name(net) && config::valid_subnet(subnet) => {
                v.set(&format!("networks.{}", net), "subnet", Value::Str((*subnet).into()))?;
            }
            ("nbs", [store]) if name(store) => n.set("", "name", Value::Str((*store).into()))?,
            ("disks", ["confirm"]) => (),
            ("disks", _) => return Err("review setup --dry-run disks confirm first, then setup disks confirm".into()),
            ("panel", []) => p.set("", "enabled", Value::Bool(true))?,
            ("cluster" | "vnet" | "nbs" | "plan" | "check" | "apply", []) => (),
            _ => return Err(HELP.into()),
        }
        let cluster = if old || local { c.string("", "name")? } else { config::cluster(&mut c, &mut nodes)? };
        let (vnet, networks) = config::networks(&mut v)?;
        let (nbs, encryption) = if local { (None, true) } else { config::storage(&mut n, &mut nodes)? };
        let panel = config::panel(&mut p)?;
        let save = match action {
            "cluster" if !args.is_empty() => Some(("cluster", c)),
            "vnet" if !args.is_empty() => Some(("vnet", v)),
            "nbs" if !args.is_empty() => Some(("nbs", n)),
            "panel" => Some(("panel", p)),
            _ => None,
        };
        Ok(Self { nodes, cluster, vnet, networks, nbs, encryption, panel, save })
    }

    fn recipes(&self, action: &str, order: &[&str]) -> Outcome<Vec<&'static str>> {
        let mut result = Vec::new();
        let all = matches!(action, "apply" | "check" | "plan");
        if all && order.is_empty() { return Err("expected batch <services...> -- check|plan|apply".into()); }
        let selected = [action];
        let mut seen = Vec::new();
        for &service in if all { order } else { &selected } {
            let (kind, present) = match service {
                "cluster" => ("cluster", self.cluster.is_some()),
                "vnet" => ("vnet", self.vnet.is_some()),
                "nbs" => ("nbs", self.nbs.is_some()),
                "panel" => ("panel", self.panel),
                "disks" if !all => continue,
                _ => return Err(format!("invalid batch service {}", service).into()),
            };
            if seen.contains(&kind) { return Err(format!("duplicate service {}", kind).into()); }
            seen.push(kind);
            if !all && !present { return Err(format!("missing name in {}/{}.toml", config::DIR, kind).into()); }
            if present { result.push(kind); }
        }
        if action == "disks" {
            if self.nbs.is_none() { return Err("missing name in nbs.toml".into()); }
            if self.nodes.iter().all(|n| n.disks.is_empty()) { return Err("missing disk ID, use setup nbs add <host> <device>".into()); }
            result.push("disks");
        }
        if all && self.cluster.is_none() && (self.vnet.is_some() || self.nbs.is_some()) {
            return Err("configure cluster.toml before VNet or NBS".into());
        }
        if action == "apply" && result.is_empty() && !config::exists("cluster")? {
            return Err("no services configured, see setup help".into());
        }
        Ok(result)
    }

    /// The registry stores the addresses used for IPC. Reapplying setup
    /// after a DHCP change must not silently reuse the old membership.
    fn check_registry(&self) -> Outcome<()> {
        if self.nodes.is_empty() { return Ok(()); }
        let status = match steps::shell("cluster") {
            Err(e) if e.code == 127 => return Ok(()),
            other => other?,
        };
        let Some((group, _)) = status.split_once(" -- node ") else { return Ok(()) };
        if self.cluster.as_ref().is_some_and(|name| group != format!("cluster: {}", name)) {
            return Err(format!("already a member of {}", group).into());
        }
        let members = steps::shell("cluster hosts")?;
        for line in members.lines() {
            let mut fields = line.split_whitespace();
            let (Some(host), Some("node")) = (fields.next(), fields.next()) else { continue };
            let Some(n) = self.nodes.iter().find(|n| n.name == host) else { continue };
            let address = fields.nth(2).ok_or("missing address in cluster hosts")?;
            if !n.ip.is_unspecified() && *endpoint(address)?.ip() != n.ip {
                return Err(format!("{}: cluster hosts has {}, got {} on {}. Check the DHCP reservation and interface",
                    host, address, n.ip, n.nic).into());
            }
        }
        Ok(())
    }

    fn check_subnets(&self) -> Outcome<()> {
        for (i, net) in self.networks.iter().enumerate() {
            let (base, bits) = range(&net.subnet)?;
            for other in &self.networks[..i] {
                let (ip, p) = range(&other.subnet)?;
                if overlaps(base, bits, ip, p) { return Err(format!("{} overlaps {}", net.name, other.name).into()); }
            }
            for n in &self.nodes {
                let addr = n.resolved.as_deref().unwrap_or(&n.mode);
                if !matches!(addr, "dhcp" | "auto") {
                    let (ip, p) = range(addr)?;
                    if overlaps(base, bits, ip, p) { return Err(format!("{} overlaps {} private network", net.name, n.name).into()); }
                }
            }
        }
        Ok(())
    }

    fn compile(&self, kind: &str, source: &[source::File]) -> Outcome<plan::Plan<Context>> {
        let group = match kind {
            "cluster" => self.cluster.as_deref(),
            "vnet" => self.vnet.as_deref(),
            "nbs" | "disks" => self.nbs.as_deref(),
            _ => None,
        };
        let mut inputs = Object::new();
        if let Some(value) = group { inputs.insert("name".into(), Input::String(value.into())); }
        if kind == "nbs" {
            inputs.insert("encryption".into(), Input::String(if self.encryption { "yes" } else { "no" }.into()));
        }
        let nodes = if kind == "panel" { &[][..] } else { self.nodes.as_slice() };
        if kind == "vnet" {
            let rows = self.networks.iter().map(|n| Input::object([
                ("", Input::String(n.name.clone())), ("name", Input::String(n.name.clone())),
                ("subnet", Input::String(n.subnet.clone())), ("mtu", Input::Integer(i64::from(n.mtu))),
                ("encryption", Input::String(if n.encrypted { "yes" } else { "no" }.into())),
            ])).collect();
            inputs.insert("networks".into(), Input::List(Collection::new(rows)));
        }
        let &(_, header) = HEADERS.iter().find(|(service, _)| *service == kind).ok_or("unknown configuration")?;
        plan::compile(source, &[], Context::recipe(nodes, inputs, kind == "disks"), Some(header))
    }
}

fn range(text: &str) -> Outcome<(u32, u8)> {
    let (a, bits) = text.split_once('/').ok_or("expected CIDR")?;
    let ip = a.parse::<Ipv4Addr>().map_err(|_| "invalid address")?;
    let p = bits.parse::<u8>().ok().filter(|n| (1..=32).contains(n)).ok_or("invalid prefix")?;
    Ok((u32::from(ip), p))
}

fn overlaps(a: u32, p: u8, b: u32, q: u8) -> bool {
    (a ^ b) >> (32 - p.min(q)) == 0
}

fn find_id(disks: &str, device: &str) -> Outcome<String> {
    let mut matching = disks.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        let name = words.next()?;
        let id = words.last()?;
        (config::device(id) && (name == device || id.eq_ignore_ascii_case(device))).then_some(id)
    });
    let id = matching.next().ok_or_else(|| format!("{}: no device with a stable ID", device))?;
    if matching.next().is_some() { return Err("ambiguous device".into()); }
    Ok(id.into())
}

impl Admin<'_> {
    fn host_cmd(&mut self, node: &Node, line: &str) -> Outcome<String> {
        steps::shell(&node.command(line))
    }

    /// Commit addresses before services bind them. Until then a failure
    /// on any host restores every earlier change in reverse order.
    fn provision(&mut self, settings: &mut Settings, resolve: impl FnOnce(&Settings) -> Outcome<()>) -> Outcome<()> {
        let mut changes = Vec::new();
        let result = self.addresses(&mut settings.nodes, Some(&mut changes), false)
            .and_then(|_| settings.check_subnets())
            .and_then(|_| settings.check_registry())
            .and_then(|_| resolve(settings))
            .and_then(|_| match settings.save.take() {
                Some((kind, file)) => file.save(kind).map_err(Failure::from),
                None => Ok(()),
            });
        let finish = if result.is_ok() { "commit" } else { "undo" };
        let mut failure = result.err().map(|e| e.at("network provisioning".into()));
        if let Some(error) = &mut failure { error.report(&mut self.0, "setup"); }
        for (i, ticket) in changes.into_iter().rev() {
            let n = &settings.nodes[i];
            let line = format!("net private {} {} {}", n.nic, ticket, finish);
            let task = format!("{} [{}] private network {}", finish, n.name, n.nic);
            match self.host_cmd(n, &line).and_then(|text| steps::expect(text, "OK")) {
                Ok(_) => self.write(format!("{}: OK\n", task).as_bytes()),
                Err(e) => {
                    self.write_error(&format!("{}: failed (exit {}): {}\n", task, e.code, e.message));
                    failure.get_or_insert_with(|| e.at(task));
                }
            }
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn validate_disks(&mut self, nodes: &[Node]) -> Outcome<()> {
        for n in nodes.iter().filter(|n| !n.disks.is_empty()) {
            let disks = self.host_cmd(n, "disks").map_err(|e| e.at(format!("[{}] disks", n.name)))?;
            for id in &n.disks {
                find_id(&disks, id).map_err(|e| e.at(n.name.clone()))?;
                self.write(format!("[{}] NBS device {}\n", n.name, id).as_bytes());
            }
        }
        Ok(())
    }

    fn deploy(&mut self, action: &str, args: &[&str], dry: bool, order: &[&str], custom: Option<(&str, &str)>) -> Outcome<String> {
        let preview = dry || matches!(action, "plan" | "check");
        let mut settings = Settings::load(action, args)?;
        let recipes = settings.recipes(action, order)?;
        let mut jobs = Vec::new();
        for kind in recipes {
            let (path, source) = if let Some((path, src)) = custom {
                (String::from(path), String::from(src))
            } else {
                let path = resolve(&format!("/lib/setup/{}.nosh", kind))?;
                let text = contents(&path)?;
                (path, text)
            };
            let source = source::load(&path, source, resolve, contents)?;
            let plan = settings.compile(kind, &source).map_err(|e| e.at(path.clone()))?;
            jobs.push((path, kind, source, plan));
        }
        settings.check_subnets().map_err(|e| e.at("subnet check".into()))?;
        if !dry {
            self.addresses(&mut settings.nodes, None, true).map_err(|e| e.at("network check".into()))?;
            settings.check_subnets().map_err(|e| e.at("subnet check".into()))?;
            settings.check_registry().map_err(|e| e.at("registry check".into()))?;
            if matches!(action, "disks" | "apply" | "check" | "plan") { self.validate_disks(&settings.nodes).map_err(|e| e.at("disk check".into()))?; }
            for (_, _, _, plan) in &jobs { plan.check_files()?; }
            // Leases can change both substitutions and the interface used
            // by pinned SSH. Validate those final lines while every staged
            // network change can still be rolled back.
            let mut resolve = |settings: &Settings| -> Outcome<()> {
                for (path, kind, source, plan) in &mut jobs {
                    *plan = settings.compile(kind, source).map_err(|e| e.at(path.clone()))?;
                }
                Ok(())
            };
            if preview {
                resolve(&settings)?;
            } else {
                if custom.is_some() { settings.save = None; }
                self.provision(&mut settings, resolve)?;
            }
        }
        if action == "check" { return Ok("configuration checked\n".into()); }
        for (_, _, _, plan) in jobs {
            let command = if custom.is_some() { "nosh" } else { "setup" };
            plan.execute(&mut self.0, command, preview)?;
        }
        if settings.nodes.iter().any(|n| !n.disks.is_empty()) && action != "disks" {
            self.write(b"NBS device initialization is separate: setup disks confirm\n");
        }
        Ok(if preview { "preview only\n" } else { "done\n" }.into())
    }

    fn display_hosts(&mut self, status: bool, devices: bool) -> Outcome<String> {
        let hosts = if config::exists("hosts")? { config::hosts()? } else { legacy()? };
        let mut failed = None;
        for n in &hosts {
            let addr = n.target.as_ref().map_or_else(|| "local".into(), |(addr, _)| addr.to_string());
            let command = if devices { "lsblk" } else { "version" };
            match self.host_cmd(n, command) {
                Ok(msg) => self.write(format!("[{}] {}  {}\n", n.name, addr, msg.trim_end()).as_bytes()),
                Err(e) => {
                    failed.get_or_insert(e.code);
                    self.write_error(&format!("[{}] {} {} failed (exit {}): {}\n", n.name, addr, command, e.code, e.message));
                    continue;
                }
            }
            if status {
                for cmd in ["net", "cluster", "vnet", "nbs", "api panel"] {
                    match self.host_cmd(n, cmd) {
                        Ok(msg) => self.write(msg.as_bytes()),
                        Err(e) if e.code == 127 => self.write(format!("{}: not loaded\n", cmd).as_bytes()),
                        Err(e) => {
                            failed.get_or_insert(e.code);
                            self.write_error(&format!("[{}] {} failed (exit {}): {}\n", n.name, cmd, e.code, e.message));
                        }
                    }
                }
            }
        }
        if let Some(code) = failed { return Err(Failure::new(code, "one or more checks failed".into())); }
        Ok(String::new())
    }

    fn host_add(&mut self, host: &str, address: &str, options: &[&str]) -> Outcome<String> {
        if !name(host) || matches!(host, "peers" | "all" | "local") { return Err("invalid or reserved host name".into()); }
        let mut file = File::load("hosts")?;
        if !config::exists("hosts")? && fs::size(HOSTS).is_ok() { return Err("migrate /etc/setup/hosts before adding a host".into()); }
        if file.string(host, "address")?.is_some() { return Err(format!("{} is already in hosts.toml", host).into()); }
        file.set(host, "address", Value::Str(address.into()))?;
        if address == "local" {
            if !options.is_empty() { return Err(HELP.into()); }
        } else {
            let addr = endpoint(address)?;
            if addr.port() == 0 || addr.ip().is_unspecified() { return Err("invalid SSH address".into()); }
            let mut via = None;
            let mut expected = None;
            for opt in options {
                if let Some(nic) = opt.strip_prefix("via=").filter(|s| config::nic(s)) {
                    if via.replace(nic).is_some() { return Err("duplicate via".into()); }
                    file.set(host, "via", Value::Str(nic.into()))?;
                } else if pin(opt) && expected.is_none() {
                    expected = Some(*opt);
                } else { return Err(HELP.into()); }
            }
            let nic = via.unwrap_or("");
            let key = if let Some(k) = expected {
                String::from(k)
            } else {
                let mut reply = [0; 512];
                let candidate = match stdio::request(format!("ssh-probe {} {}", addr, nic).as_bytes(), &mut reply) {
                    Some(Ok((0, len))) => String::from_utf8_lossy(&reply[..len]).into_owned(),
                    Some(Err(len)) => return Err(String::from_utf8_lossy(&reply[..len]).into_owned().into()),
                    _ => return Err("connect with ssh -A first".into()),
                };
                if !pin(&candidate) { return Err("missing host key".into()); }
                let note = format!("{} offered {}. Verify this fingerprint on its console.", addr, candidate);
                if kcore::task::stdio::terminal().is_none() {
                    return Err(format!("{} Then repeat host add with the fingerprint.", note).into());
                }
                if self.ask(&format!("{}\nAccept this key [yes/no]? ", note))? != "yes" {
                    return Err("host not added".into());
                }
                candidate
            };
            file.set(host, "fingerprint", Value::Str(key.clone()))?;
            file.hosts()?;
            steps::shell(&inventory::client::pinned(nic, addr, &key, "version"))?;
        }
        file.hosts()?;
        file.save("hosts")?;
        Ok(format!("{} added to hosts.toml\n", host))
    }

    fn set_ip(&mut self, host: &str, mode: &str, nic: Option<&str>) -> Outcome<String> {
        let mut nodes = config::hosts()?;
        if !nodes.iter().any(|n| n.name == host) { return Err("unknown host".into()); }
        if !matches!(mode, "auto" | "dhcp") { config::cidr(mode)?; }
        let mut file = File::load("cluster")?;
        file.set("nodes", host, Value::Str(mode.into()))?;
        if let Some(nic) = nic { file.set("interfaces", host, Value::Str(nic.into()))?; }
        config::cluster(&mut file, &mut nodes)?;
        file.save("cluster")?;
        Ok(format!("{}: {} saved. Review setup plan before setup apply.\n", host, mode))
    }

    fn select_disk(&mut self, host: &str, device: &str) -> Outcome<String> {
        let mut nodes = config::hosts()?;
        let mut file = File::load("nbs")?;
        config::storage(&mut file, &mut nodes)?;
        let n = nodes.iter_mut().find(|n| n.name == host).ok_or("unknown host")?;
        let id = find_id(&self.host_cmd(n, "disks")?, device)?;
        if !n.disks.contains(&id) { n.disks.push(id.clone()); }
        file.set("devices", host, Value::List(n.disks.clone()))?;
        config::storage(&mut file, &mut nodes)?;
        file.save("nbs")?;
        Ok(format!("{}: {} selected. Review setup --dry-run disks confirm before initializing.\n", host, id))
    }

    pub(super) fn dispatch(&mut self, name: &str, args: &str) -> Outcome<String> {
        if name == "setup" {
            let path = resolve("/lib/setup/setup.nosh")?;
            if matches!(fs::size(&path), Err(Error::NotFound)) {
                install_missing()?;
            }
            let args = if args.is_empty() && stdio::terminal().is_none() { "help" } else { args };
            return self.forward(&format!("nosh run setup.nosh {}", args));
        }
        let _guard = guard()?;
        if name == "recipes" {
            let (order, args) = if let ("batch", batch) = split(args) {
                let (order, tail) = batch.split_once(" -- ").ok_or("missing -- before action")?;
                (order.split_whitespace().collect::<Vec<_>>(), tail)
            } else { (Vec::new(), args) };
            let (flag, tail) = split(args);
            let dry = flag == "--dry-run";
            let (action, params) = if dry { split(tail) } else { (flag, tail) };
            if action == "file" && order.is_empty() {
                let (file, args) = split(params);
                if !file.starts_with('/') { return Err("expected an absolute recipe path".into()); }
                let source = read(file)?;
                let header = source.lines().map(str::trim).find(|s| !s.is_empty() && !s.starts_with('#'))
                    .ok_or("missing config header")?;
                let &(kind, _) = HEADERS.iter().find(|(_, value)| *value == header).ok_or("unknown configuration")?;
                return self.deploy(kind, &args.split_whitespace().collect::<Vec<_>>(), dry, &[], Some((file, &source)));
            }
            return self.deploy(action, &params.split_whitespace().collect::<Vec<_>>(), dry, &order, None);
        }
        let words: Vec<_> = args.split_whitespace().collect();
        match words.as_slice() {
            [] | ["help"] => return Ok(HELP.into()),
            ["hosts"] => return self.display_hosts(false, false),
            ["status"] => return self.display_hosts(true, false),
            ["nbs", "devices"] => return self.display_hosts(false, true),
            ["init"] => {
                install_missing()?;
                if !config::exists("hosts")? && fs::size(HOSTS).is_err() {
                    fs::create("/etc/setup/hosts.toml", b"# Add the coordinator first: setup host add nos1 local\n")
                        .map_err(|e| e.to_string())?;
                }
                Ok("/etc/setup ready. Use setup host add <name> local or edit hosts.toml.\n".into())
            }
            ["host", "add", host, addr, options @ ..] => self.host_add(host, addr, options),
            ["ip", host, mode] | ["ip", host, mode, "-"] => self.set_ip(host, mode, None),
            ["ip", host, mode, nic] => self.set_ip(host, mode, Some(nic)),
            ["nbs", "add", host, device] => self.select_disk(host, device),
            _ => Err(HELP.into()),
        }
    }
}
