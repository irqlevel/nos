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
        ($file, include_str!(concat!("../../../../../../../build/image/setup/", $file)))
    };
}
const BUNDLED: &[(&str, &str)] = &[
    recipe!("cluster.nos"), recipe!("vnet.nos"), recipe!("nbs.nos"), recipe!("disks.nos"), recipe!("panel.nos"),
    recipe!("cluster.example"), recipe!("vnet.example"), recipe!("nbs.example"), recipe!("panel.example"),
    recipe!("hosts.example"),
];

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

fn on(b: bool) -> &'static str { if b { "yes" } else { "no" } }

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
            ("vnet", [net, subnet]) if name(net) && script::subnet(subnet) => {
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

    fn recipes(&self, action: &str) -> Outcome<Vec<&'static str>> {
        let mut result = Vec::new();
        let all = matches!(action, "apply" | "check" | "plan");
        for (kind, present) in [
            ("cluster", self.cluster.is_some()), ("vnet", self.vnet.is_some()),
            ("nbs", self.nbs.is_some()), ("panel", self.panel),
        ] {
            if action == kind && !present { return Err(format!("missing name in {}/{}.toml", config::DIR, kind).into()); }
            if action == kind || (all && present) { result.push(kind); }
        }
        if action == "disks" {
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

    /// Compile configuration blocks to the same validated steps as a
    /// user script. Only validated identifiers and addresses are expanded.
    fn compile(&self, kind: &str, source: &str) -> Outcome<script::Plan> {
        let group = match kind {
            "cluster" => self.cluster.as_deref(),
            "vnet" => self.vnet.as_deref(),
            "nbs" => self.nbs.as_deref(),
            _ => None,
        };
        let mut text = String::new();
        let mut origins = Vec::new();
        let mut emit = |i: usize, cmd: &str| -> Outcome<()> {
            if text.len() + cmd.len() + 1 > 65536 { return Err("expanded recipe too large".into()); }
            origins.push(i);
            text.push_str(cmd);
            text.push('\n');
            Ok(())
        };
        let mut block = None;
        let mut header = false;
        for (i, line) in source.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            if line.len() > 1023 { return Err(format!("line {} too long", i + 1).into()); }
            if !header {
                let config = if kind == "disks" { "nbs" } else { kind };
                if line != format!("config {}.toml", config) { return Err(format!("expected config {}.toml", config).into()); }
                header = true;
                if kind != "panel" { emit(i, "hosts")?; }
                continue;
            }
            match line {
                "on all" | "on peers" | "for net in networks" if block.is_none() => {
                    block = Some(line);
                    continue;
                }
                "end" if block.take().is_some() => continue,
                "require cluster" if block.is_none() => {
                    emit(i, "on all expect -- node | cluster")?;
                    continue;
                }
                "end" | "on all" | "on peers" | "for net in networks" => {
                    return Err(format!("line {}: invalid block", i + 1).into());
                }
                _ => (),
            }
            let line = line.replace("${name}", group.unwrap_or("")).replace("${encryption}", on(self.encryption));
            match block {
                Some("for net in networks") => {
                    if kind != "vnet" || self.networks.is_empty() { return Err("no VNet networks configured".into()); }
                    for net in &self.networks {
                        let step = line.replace("${net.name}", &net.name).replace("${net.subnet}", &net.subnet)
                            .replace("${net.mtu}", &net.mtu.to_string()).replace("${net.encryption}", on(net.encrypted));
                        emit(i, &step)?;
                    }
                }
                Some(prefix) => emit(i, &format!("{} {}", prefix, line))?,
                None => emit(i, &line)?,
            }
        }
        if block.is_some() { return Err("missing end".into()); }
        script::plan(origins.into_iter().zip(text.lines()), &[], &self.nodes)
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
        (steps::device(id) && (name == device || id.eq_ignore_ascii_case(device))).then_some(id)
    });
    let id = matching.next().ok_or_else(|| format!("{}: no device with a stable ID", device))?;
    if matching.next().is_some() { return Err("ambiguous device".into()); }
    Ok(id.into())
}

impl Runner<'_> {
    fn host_cmd(&mut self, n: &Node, line: &str) -> Outcome<String> {
        match &n.target {
            None => steps::shell(line),
            Some((addr, key)) => self.remote(n.via.as_deref().unwrap_or(""), *addr, key, line),
        }
    }

    /// Check all addresses first. Once every host accepts the plan, apply
    /// pending assignments and collect the actual leases for invitations.
    pub(super) fn addresses(&mut self, nodes: &mut [Node], mut changes: Option<&mut Vec<(usize, u64)>>,
                            preview: bool) -> Outcome<()> {
        let apply = changes.is_some();
        for i in 0..nodes.len() {
            if self.closed() { return Err("session closed".into()); }
            let n = &nodes[i];
            let command = format!("run net private {} {}{}", n.nic, n.mode, if apply { " stage" } else { "" });
            let result = self.step(nodes, i, &command).map_err(|e| e.at(format!("[{}] {}", n.name, command)))?;
            let (addr, status) = split(result.trim());
            let (state, ticket) = split(status);
            if !ticket.is_empty() {
                let ticket = ticket.parse::<u64>().map_err(|_| format!("{}: invalid network ticket", n.name))?;
                changes.as_mut().ok_or("unexpected network change")?.push((i, ticket));
            }
            if !matches!(state, "pending" | "ready") { return Err(format!("{}: {}", n.name, result).into()); }
            if preview || apply {
                self.write(format!("[{}] {} {} -> {} {}\n", n.name, n.nic, n.mode, addr, state).as_bytes());
            }
            if state == "pending" && !preview { return Err(format!("{}: address pending, run setup apply", n.name).into()); }
            if addr != "dhcp" {
                let ip = config::cidr(addr)?.0;
                if !n.ip.is_unspecified() && ip != n.ip { return Err(format!("{}: expected {}, got {}", n.name, n.ip, addr).into()); }
                nodes[i].ip = ip;
                nodes[i].resolved = Some(addr.into());
            }
        }
        config::unique(nodes)
    }

    /// Commit addresses before services bind them. Until then a failure
    /// on any host restores every earlier change in reverse order.
    fn provision(&mut self, settings: &mut Settings) -> Outcome<()> {
        let mut changes = Vec::new();
        let result = self.addresses(&mut settings.nodes, Some(&mut changes), false)
            .and_then(|_| settings.check_subnets())
            .and_then(|_| settings.check_registry())
            .and_then(|_| match settings.save.take() {
                Some((kind, file)) => file.save(kind),
                None => Ok(()),
            });
        let finish = if result.is_ok() { "commit" } else { "undo" };
        let mut failure = result.err().map(|e| e.at("network provisioning".into()));
        if let Some(error) = &mut failure { error.report(self, "setup"); }
        for (i, ticket) in changes.into_iter().rev() {
            let n = &settings.nodes[i];
            let line = format!("run net private {} {} {}", n.nic, ticket, finish);
            let task = format!("{} [{}] private network {}", finish, n.name, n.nic);
            match self.step(&settings.nodes, i, &line).and_then(|text| steps::expect(text, "OK")) {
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

    fn deploy(&mut self, action: &str, args: &[&str], dry: bool, custom: Option<(&str, &str)>) -> Outcome<String> {
        let preview = dry || matches!(action, "plan" | "check");
        let mut settings = Settings::load(action, args)?;
        let recipes = settings.recipes(action)?;
        let mut jobs = Vec::new();
        for kind in recipes {
            let (path, source) = if let Some((path, src)) = custom {
                (String::from(path), String::from(src))
            } else {
                let file = format!("{}.nos", kind);
                let (_, source) = BUNDLED.iter().find(|(name, _)| *name == file).ok_or("missing recipe")?;
                (format!("/lib/setup/{}", file), String::from(*source))
            };
            let plan = settings.compile(kind, &source).map_err(|e| e.at(path.clone()))?;
            jobs.push((path, kind, source, plan));
        }
        settings.check_subnets().map_err(|e| e.at("subnet check".into()))?;
        if !dry {
            self.addresses(&mut settings.nodes, None, true).map_err(|e| e.at("network check".into()))?;
            settings.check_subnets().map_err(|e| e.at("subnet check".into()))?;
            settings.check_registry().map_err(|e| e.at("registry check".into()))?;
            if matches!(action, "disks" | "apply" | "check" | "plan") { self.validate_disks(&settings.nodes).map_err(|e| e.at("disk check".into()))?; }
            if settings.panel && matches!(action, "plan" | "apply" | "check" | "panel") {
                steps::local("panel-files").map_err(|e| e.at("panel check [local] panel-files".into()))?;
            }
            if !preview {
                if custom.is_some() { settings.save = None; }
                self.provision(&mut settings)?;
            }
        }
        if action == "check" { return Ok("configuration checked\n".into()); }
        for (path, kind, source, mut plan) in jobs {
            if !dry && source.contains("${ip}") {
                plan = settings.compile(kind, &source).map_err(|e| e.at(path.clone()))?;
            } else if !plan.hosts.is_empty() {
                plan.hosts.clone_from(&settings.nodes);
            }
            let command = if custom.is_some() { "script" } else { "setup" };
            self.execute_plan(command, &path, plan, preview)?;
        }
        if settings.nodes.iter().any(|n| !n.disks.is_empty()) && action != "disks" {
            self.write(b"NBS device initialization is separate: setup disks confirm\n");
        }
        Ok(if preview { "preview only\n" } else { "done\n" }.into())
    }

    pub(super) fn config_script(&mut self, kind: &str, path: &str, source: &str, args: &str, dry: bool) -> Outcome<String> {
        let kind = if path == "/lib/setup/disks.nos" { "disks" } else { kind };
        if !matches!(kind, "cluster" | "vnet" | "nbs" | "panel" | "disks") { return Err("unknown configuration".into()); }
        self.deploy(kind, &args.split_whitespace().collect::<Vec<_>>(), dry, Some((path, source)))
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
                let candidate = self.remote(nic, addr, "", "")?;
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
            self.remote(nic, addr, &key, "version")?;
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

    fn ask(&mut self, prompt: &str) -> Outcome<String> {
        use kcore::task::stdio;
        if !stdio::stdout(prompt.as_bytes()) { return Err("terminal closed".into()); }
        let mut line = String::new();
        loop {
            let mut b = [0];
            match stdio::stdin(&mut b, 1_000_000_000) {
                None => return Err("terminal closed".into()),
                Some(0) => continue,
                _ => (),
            }
            match b[0] {
                3 | 4 => return Err("cancelled".into()),
                b'\n' | b'\r' => { self.write(b"\n"); return Ok(line.trim().into()); }
                8 | 127 if line.pop().is_some() => self.write(b"\x08 \x08"),
                32..=126 if line.len() < 512 => { line.push(char::from(b[0])); self.write(&b); }
                _ => (),
            }
        }
    }

    fn field(&mut self, prompt: &str) -> Outcome<String> {
        let value = self.ask(prompt)?;
        if value.is_empty() || value.contains(char::is_whitespace) { return Err("expected one word".into()); }
        Ok(value)
    }

    fn wizard(&mut self) -> Outcome<String> {
        self.write(b"nos setup\n1  Add SSH host\n2  Private network\n3  Cluster\n4  VNet\n5  NBS\n6  Panel\n7  Check\n8  Plan\n9  Apply\n0  Exit\n");
        let line = match self.ask("Select: ")?.as_str() {
            "0" | "" => return Ok(String::new()),
            "1" => format!("host add {} {}", self.field("Host name: ")?, self.field("SSH address or local: ")?),
            "2" => format!("ip {} {} {}", self.field("Host name: ")?, self.field("IP/prefix, dhcp or auto: ")?,
                           self.ask("Private interface (empty for cluster default): ")?),
            "3" => format!("cluster {} --nic {}", self.field("Cluster name: ")?, self.field("Private interface: ")?),
            "4" => format!("vnet {} {}", self.field("Network name: ")?, self.field("VM subnet: ")?),
            "5" => format!("nbs {}", self.field("Store name: ")?),
            "6" => "panel".into(),
            "7" => "check".into(),
            "8" => "plan".into(),
            "9" => "apply".into(),
            _ => return Err("unknown selection".into()),
        };
        if matches!(split(&line).0, "cluster" | "vnet" | "nbs" | "panel" | "apply") &&
            self.ask(&format!("Run setup {} [yes/no]? ", line))? != "yes" {
            return Ok("cancelled\n".into());
        }
        self.dispatch_setup(&line)
    }

    pub(super) fn setup(&mut self, args: &str) -> Outcome<String> {
        if args.is_empty() && kcore::task::stdio::terminal().is_some() { return self.wizard(); }
        self.dispatch_setup(args)
    }

    fn dispatch_setup(&mut self, args: &str) -> Outcome<String> {
        let words: Vec<_> = args.split_whitespace().collect();
        match words.as_slice() {
            [] | ["help"] => return Ok(HELP.into()),
            ["hosts"] => return self.display_hosts(false, false),
            ["status"] => return self.display_hosts(true, false),
            ["nbs", "devices"] => return self.display_hosts(false, true),
            _ => (),
        }
        let _guard = script::guard()?;
        match words.as_slice() {
            ["init"] => {
                install_missing()?;
                if !config::exists("hosts")? && fs::size(HOSTS).is_err() {
                    fs::create("/etc/setup/hosts.toml", b"# Add the coordinator first: setup host add nos1 local\n")
                        .map_err(|e| e.to_string())?;
                }
                Ok("/etc/setup ready. Use setup host add <name> local or edit hosts.toml.\n".into())
            }
            ["host", "add", host, addr, options @ ..] => self.host_add(host, addr, options),
            ["ip", host, mode] => self.set_ip(host, mode, None),
            ["ip", host, mode, nic] => self.set_ip(host, mode, Some(nic)),
            ["nbs", "add", host, device] => self.select_disk(host, device),
            ["--dry-run", action, args @ ..] => self.deploy(action, args, true, None),
            [action, args @ ..] => self.deploy(action, args, false, None),
            _ => Err(HELP.into()),
        }
    }
}
