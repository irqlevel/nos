//! Operator configuration. Files are independent of the installed recipes.
use super::*;
use conf::Value;

pub(super) const DIR: &str = "/etc/setup";

fn path(kind: &str) -> String { format!("{}/{}.toml", DIR, kind) }

pub(super) fn exists(kind: &str) -> Outcome<bool> {
    match fs::size(&path(kind)) {
        Ok(_) => Ok(true),
        Err(Error::NotFound) => Ok(false),
        Err(e) => Err(format!("{}: {}", path(kind), e).into()),
    }
}

struct Field {
    table: String,
    key: String,
    value: Value,
    span: (usize, usize),
    used: bool,
}

#[derive(Default)]
pub(super) struct File {
    text: String,
    original: Option<String>,
    tables: Vec<(String, usize)>,
    fields: Vec<Field>,
}

impl conf::Keys for File {
    fn table(&mut self, line: usize, name: &str, body: usize) -> Result<(), String> {
        if self.tables.len() >= 32 { return Err(conf::error(line, "too many sections")); }
        self.tables.push((name.into(), body));
        Ok(())
    }

    fn known(&mut self, line: usize, _: &str) -> Result<(), String> {
        if self.fields.len() >= 256 { return Err(conf::error(line, "too many keys")); }
        Ok(())
    }

    fn assign(&mut self, _: usize, key: &str, value: Value) -> Result<(), String> {
        let table = self.tables.last().map(|t| t.0.clone()).unwrap_or_default();
        self.fields.push(Field { table, key: key.into(), value, span: (0, 0), used: false });
        Ok(())
    }

    fn span(&mut self, _: &str, from: usize, to: usize) {
        if let Some(f) = self.fields.last_mut() { f.span = (from, to); }
    }
}

impl File {
    fn parse(text: String) -> Outcome<Self> {
        if text.len() > 32768 { return Err("setup file too large".into()); }
        let mut file = File::default();
        conf::parse_tables(&text, "setup file", &mut file)?;
        file.text = text;
        Ok(file)
    }

    pub fn load(kind: &str) -> Outcome<Self> {
        if !exists(kind)? { return Ok(Self::default()); }
        let path = path(kind);
        let mut file = Self::parse(read(&path)?).map_err(|e| e.at(path))?;
        file.original = Some(file.text.clone());
        Ok(file)
    }

    fn sections(&self) -> impl Iterator<Item = &str> {
        self.tables.iter().map(|t| t.0.as_str())
    }

    fn get(&mut self, table: &str, key: &str) -> Option<&Value> {
        let f = self.fields.iter_mut().find(|f| f.table == table && f.key == key)?;
        f.used = true;
        Some(&f.value)
    }

    pub fn string(&mut self, table: &str, key: &str) -> Outcome<Option<String>> {
        match self.get(table, key) {
            Some(Value::Str(s)) => Ok(Some(s.clone())),
            None => Ok(None),
            _ => Err(format!("{} {} must be a string", table, key).into()),
        }
    }

    fn boolean(&mut self, table: &str, key: &str, default: bool) -> Outcome<bool> {
        match self.get(table, key) {
            Some(Value::Bool(b)) => Ok(*b),
            None => Ok(default),
            _ => Err(format!("{} {} must be true or false", table, key).into()),
        }
    }

    fn mtu(&mut self, table: &str, default: u16) -> Outcome<u16> {
        match self.get(table, "mtu") {
            Some(Value::Int(n @ 576..=1440)) => Ok(*n as u16),
            None => Ok(default),
            _ => Err("mtu must be 576..1440".into()),
        }
    }

    fn finish(&self, kind: &str) -> Outcome<()> {
        if let Some(f) = self.fields.iter().find(|f| !f.used) {
            return Err(format!("{}: unknown [{}] {} (check host names)", path(kind), f.table, f.key).into());
        }
        Ok(())
    }

    /// Edit just one entry. Preserve the operator's other lines and comments.
    pub fn set(&mut self, table: &str, key: &str, value: Value) -> Outcome<()> {
        let mut line = format!("{} = ", key);
        match value {
            Value::Str(s) => conf::quoted(&mut line, &s),
            Value::List(items) => {
                line.push('[');
                for (i, s) in items.iter().enumerate() {
                    if i != 0 { line.push_str(", "); }
                    conf::quoted(&mut line, s);
                }
                line.push(']');
            }
            Value::Bool(v) => line.push_str(if v { "true" } else { "false" }),
            Value::Int(v) => line.push_str(&v.to_string()),
        }
        line.push('\n');
        let mut text = self.text.clone();
        if let Some(f) = self.fields.iter().find(|f| f.table == table && f.key == key) {
            text.replace_range(f.span.0..f.span.1, &line);
        } else if table.is_empty() {
            text.insert_str(0, &line);
        } else if let Some((_, body)) = self.tables.iter().find(|t| t.0 == table) {
            if !text[..*body].ends_with('\n') { line.insert(0, '\n'); }
            text.insert_str(*body, &line);
        } else {
            if !text.is_empty() { text.push('\n'); }
            let _ = writeln!(text, "[{}]", table);
            text.push_str(&line);
        }
        let mut changed = Self::parse(text)?;
        changed.original = self.original.take();
        *self = changed;
        Ok(())
    }

    pub fn save(&self, kind: &str) -> Outcome<()> {
        let dest = path(kind);
        fs::create_dir(DIR).map_err(|e| format!("{}: {}", DIR, e))?;
        let result = if let Some(old) = &self.original {
            if read(&dest)? != *old { return Err(format!("{} changed, retry", dest).into()); }
            if old == &self.text { return Ok(()); }
            fs::write(&dest, self.text.as_bytes())
        } else {
            fs::create(&dest, self.text.as_bytes())
        };
        result.map_err(|e| format!("{}: {}", dest, e).into())
    }

    pub fn hosts(&mut self) -> Outcome<Vec<Node>> {
        let mut nodes: Vec<Node> = Vec::new();
        let mut local = None;
        for i in 0..self.tables.len() {
            let host = self.tables[i].0.clone();
            if !name(&host) || matches!(host.as_str(), "peers" | "all" | "local") || i >= 16 {
                return Err(format!("invalid host {} or more than 16 hosts", host).into());
            }
            let addr = self.string(&host, "address")?.ok_or_else(|| format!("{}: missing address", host))?;
            let mut n = Node { name: host.clone(), nic: String::new(), target: None, ip: Ipv4Addr::UNSPECIFIED,
                disks: Vec::new(), mode: "auto".into(), resolved: None, via: None };
            if addr == "local" {
                if local.replace(n).is_some() { return Err("multiple local hosts".into()); }
            } else {
                let addr = endpoint(&addr)?;
                let key = self.string(&host, "fingerprint")?.filter(|s| pin(s))
                    .ok_or_else(|| format!("{}: expected verified SSH fingerprint", host))?;
                if addr.port() == 0 || addr.ip().is_unspecified() || nodes.iter().any(|other|
                    other.target.as_ref().is_some_and(|(a, k)| *a == addr || *k == key)) {
                    return Err(format!("{}: invalid or duplicate endpoint or SSH key", host).into());
                }
                n.target = Some((addr, key));
                n.via = self.string(&host, "via")?;
                if n.via.as_ref().is_some_and(|s| !nic(s)) { return Err("via must name an ethN interface".into()); }
                nodes.push(n);
            }
        }
        self.finish("hosts")?;
        nodes.insert(0, local.ok_or("add the first node with setup host add <name> local")?);
        Ok(nodes)
    }
}

pub(super) fn nic(s: &str) -> bool {
    s.strip_prefix("eth").and_then(|n| n.parse::<u8>().ok()).is_some_and(|n| n < 16 && s == format!("eth{}", n))
}

pub(super) fn cidr(text: &str) -> Outcome<(Ipv4Addr, u8)> {
    let bad = || format!("expected private IPv4/prefix, got {}", text);
    let (a, bits) = text.split_once('/').ok_or_else(bad)?;
    let ip = a.parse::<Ipv4Addr>().map_err(|_| bad())?;
    let p = bits.parse::<u8>().ok().filter(|n| (1..=31).contains(n)).ok_or_else(bad)?;
    let net = u32::from(ip) & (u32::MAX << (32 - p));
    let end = net | (u32::MAX >> p);
    if !Ipv4Addr::from(net).is_private() || !Ipv4Addr::from(end).is_private()
        || (p < 31 && (u32::from(ip) == net || u32::from(ip) == end)) {
        return Err(bad().into());
    }
    Ok((ip, p))
}

pub(super) fn hosts() -> Outcome<Vec<Node>> { File::load("hosts")?.hosts() }

pub(super) fn cluster(file: &mut File, nodes: &mut [Node]) -> Outcome<Option<String>> {
    if file.sections().any(|t| !matches!(t, "nodes" | "interfaces")) {
        return Err("cluster.toml: expected [nodes] or [interfaces]".into());
    }
    let group = file.string("", "name")?;
    if group.as_ref().is_some_and(|v| !name(v)) { return Err("invalid cluster name".into()); }
    let interface = file.string("", "interface")?.unwrap_or_else(|| "eth1".into());
    let mode = file.string("", "mode")?.unwrap_or_else(|| "auto".into());
    if !nic(&interface) || !matches!(mode.as_str(), "auto" | "dhcp") {
        return Err("cluster.toml: expected interface = \"ethN\" and mode = \"auto\" or \"dhcp\"".into());
    }
    for node in nodes.iter_mut() {
        node.nic = file.string("interfaces", &node.name)?.unwrap_or_else(|| interface.clone());
        if !nic(&node.nic) { return Err(format!("{}: invalid interface", node.name).into()); }
        node.mode = file.string("nodes", &node.name)?.unwrap_or_else(|| mode.clone());
        if !matches!(node.mode.as_str(), "auto" | "dhcp") {
            node.ip = cidr(&node.mode)?.0;
        }
    }
    file.finish("cluster")?;
    unique(nodes)?;
    Ok(group)
}

pub(super) fn unique(nodes: &[Node]) -> Outcome<()> {
    for (i, node) in nodes.iter().enumerate() {
        if !node.ip.is_unspecified() && nodes[..i].iter().any(|n| n.ip == node.ip) {
            return Err(format!("{}: duplicate private IP {}", node.name, node.ip).into());
        }
    }
    Ok(())
}

/// Ordinary remote commands only need the SSH inventory. Read service
/// settings only for scripts referencing the associated host attributes.
pub(super) fn nodes(files: &[source::File]) -> Outcome<Vec<Node>> {
    let mut list = hosts()?;
    if source::uses(files, ".ip}") || source::uses(files, ".nic}") {
        cluster(&mut File::load("cluster")?, &mut list)?;
    }
    if source::uses(files, ".disks") {
        storage(&mut File::load("nbs")?, &mut list)?;
    }
    Ok(list)
}

pub(super) struct Network {
    pub name: String,
    pub subnet: String,
    pub mtu: u16,
    pub encrypted: bool,
}

pub(super) fn networks(file: &mut File) -> Outcome<(Option<String>, Vec<Network>)> {
    let group = file.string("", "name")?;
    let encrypted = file.boolean("", "encryption", true)?;
    let mtu = file.mtu("", 1400)?;
    let mut networks = Vec::new();
    for i in 0..file.tables.len() {
        let t = file.tables[i].0.clone();
        let net = t.strip_prefix("networks.").filter(|s| name(s)).ok_or("expected [networks.<name>]")?;
        let subnet = file.string(&t, "subnet")?.filter(|s| script::subnet(s))
            .ok_or_else(|| format!("{}: expected an aligned IPv4 subnet", t))?;
        networks.push(Network { name: net.into(), subnet, mtu: file.mtu(&t, mtu)?,
            encrypted: file.boolean(&t, "encryption", encrypted)? });
    }
    file.finish("vnet")?;
    let group = group.or_else(|| networks.first().map(|n| n.name.clone()));
    if group.as_ref().is_some_and(|g| !name(g)) { return Err("invalid VNet group name".into()); }
    Ok((group, networks))
}

pub(super) fn storage(file: &mut File, nodes: &mut [Node]) -> Outcome<(Option<String>, bool)> {
    if file.sections().any(|s| s != "devices") { return Err("nbs.toml: expected [devices]".into()); }
    let group = file.string("", "name")?;
    if group.as_ref().is_some_and(|g| !name(g)) { return Err("invalid NBS name".into()); }
    let encrypted = file.boolean("", "encryption", true)?;
    for n in nodes {
        if let Some(v) = file.get("devices", &n.name) {
            let Value::List(ids) = v else { return Err("devices must be an array of stable IDs".into()) };
            if ids.len() > 32 { return Err("at most 32 devices per node".into()); }
            for (i, id) in ids.iter().enumerate() {
                if !device(id) || ids[..i].iter().any(|s| s.eq_ignore_ascii_case(id)) {
                    return Err(format!("{}: invalid or duplicate device ID", n.name).into());
                }
            }
            n.disks = ids.clone();
        }
    }
    file.finish("nbs")?;
    Ok((group, encrypted))
}

pub(super) fn panel(file: &mut File) -> Outcome<bool> {
    if !file.tables.is_empty() { return Err("panel.toml: unexpected table".into()); }
    let enabled = file.boolean("", "enabled", false)?;
    file.finish("panel")?;
    Ok(enabled)
}

pub(super) fn device(id: &str) -> bool {
    id.len() > 5
        && id.len() < 200
        && (id.starts_with("part:") || id.starts_with("disk:"))
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
}
