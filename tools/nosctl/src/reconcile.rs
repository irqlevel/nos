//! Typed single-resource and directory plans. Never prune or implicitly adopt resources.
use super::*;
use config::Context;
use groups::{identity, uint, verify};
use inventory::{parallel, registry, target};
use operations::Record;
use std::net::Ipv4Addr;

pub(crate) mod bundle;
pub(crate) mod forward;
pub(crate) mod local;
mod machine;
pub(crate) mod policy;
pub(crate) mod port;
pub(crate) mod saved;
pub(crate) mod settings;
pub(crate) mod volume;

#[derive(Clone, Default)]
struct Manifest {
    section: String,
    api: String,
    kind: String,
    name: String,
    manager: Option<String>,
    subnet: Option<String>,
    mtu: Option<u16>,
    out: Option<bool>,
    encrypt: Option<bool>,
    uuid: Option<String>,
    power: Option<String>,
    log_level: Option<u64>,
    group_id: Option<String>,
    id: Option<u64>,
    revision: Option<u64>,
    inbound: Option<String>,
    outbound: Option<String>,
    rules: Option<Vec<String>>,
    host: Option<String>,
    host_id: Option<String>,
    file_sha256: Option<String>,
    port: Option<u64>,
    guest_port: Option<u64>,
    generation: Option<u64>,
    firewall_id: Option<u64>,
    public_ip: Option<String>,
    gateway: Option<u64>,
    expected_mib: Option<u64>,
    size_mib: Option<u64>,
    create_id: Option<String>,
    preferred_host: Option<String>,
    config_sha256: Option<String>,
    cpus: Option<u64>,
    memory_mib: Option<u64>,
    machine: machine::Fields,
    fields: Vec<String>,
    canonical: String,
    depends_on: Option<Vec<String>>,
    earlier_allocations: u64,
}
impl conf::Keys for Manifest {
    fn table(&mut self, line: usize, name: &str, _: usize) -> std::result::Result<(), String> {
        if !matches!(name, "metadata" | "spec") {
            return Err(conf::error(line, "unknown table"));
        }
        self.section = name.into();
        self.canonical.push_str(&format!("[{name}]\n"));
        Ok(())
    }
    fn known(&mut self, line: usize, key: &str) -> std::result::Result<(), String> {
        match (self.section.as_str(), key) {
            ("", "apiVersion" | "kind")
            | (
                "metadata",
                "name" | "manager" | "uuid" | "group_id" | "id" | "revision" | "host" | "host_id"
                | "file_sha256" | "generation" | "expected_mib" | "create_id" | "config_sha256"
                | "depends_on",
            )
            | (
                "spec",
                "image" | "cpu_model" | "tsc_mhz" | "network" | "firewall" | "placement" | "memory"
                | "size" | "restart" | "subnet" | "mtu" | "out" | "encrypt" | "power" | "log_level"
                | "inbound" | "outbound" | "rules" | "port" | "guest_port" | "firewall_id"
                | "public_ip" | "gateway" | "preferred_host" | "size_mib" | "cpus" | "memory_mib",
            ) => Ok(()),
            _ => Err(conf::error(line, "unknown manifest field")),
        }
    }
    fn assign(
        &mut self,
        line: usize,
        key: &str,
        value: conf::Value,
    ) -> std::result::Result<(), String> {
        use conf::Value::*;
        self.canonical.push_str(&format!("{key} = "));
        match &value {
            Str(s) => conf::quoted(&mut self.canonical, s),
            Int(n) => self.canonical.push_str(&n.to_string()),
            Bool(b) => self.canonical.push_str(&b.to_string()),
            List(items) => {
                self.canonical.push('[');
                for (i, s) in items.iter().enumerate() {
                    if i != 0 {
                        self.canonical.push_str(", ");
                    }
                    conf::quoted(&mut self.canonical, s);
                }
                self.canonical.push(']');
            }
        }
        self.canonical.push('\n');
        self.fields.push(key.into());
        match (key, value) {
            ("apiVersion", Str(v)) => self.api = v,
            ("kind", Str(v)) => self.kind = v,
            ("name", Str(v)) => self.name = v,
            (
                "image" | "cpu_model" | "network" | "firewall" | "placement" | "memory" | "size"
                | "restart",
                Str(v),
            ) => {
                self.machine.0.insert(key.to_owned(), v);
            }
            ("tsc_mhz", Int(v)) => {
                self.machine.0.insert(key.to_owned(), v.to_string());
            }
            ("config_sha256", Str(v)) => self.config_sha256 = Some(v),
            ("cpus", Int(v)) if v > 0 => self.cpus = Some(v),
            ("memory_mib", Int(v)) if v >= 64 => self.memory_mib = Some(v),
            ("depends_on", List(v)) => self.depends_on = Some(v),
            ("manager", Str(v)) => self.manager = Some(v),
            ("host", Str(v)) => self.host = Some(v),
            ("host_id", Str(v)) => self.host_id = Some(v),
            ("port", Int(v @ 1..=65535)) => self.port = Some(v),
            ("guest_port", Int(v @ 1..=65535)) => self.guest_port = Some(v),
            ("generation", Int(v)) => self.generation = Some(v),
            ("expected_mib", Int(v)) if v <= nbsmeta::VOLUME_MIB_MAX => self.expected_mib = Some(v),
            ("size_mib", Int(v @ 1..=nbsmeta::VOLUME_MIB_MAX)) => self.size_mib = Some(v),
            ("create_id", Str(v)) => self.create_id = Some(v),
            ("preferred_host", Str(v)) if nbsmeta::valid_name(&v) => self.preferred_host = Some(v),
            ("firewall_id", Int(v @ 1..=4294967295)) => self.firewall_id = Some(v),
            ("gateway", Int(v)) if v > 0 => self.gateway = Some(v),
            ("public_ip", Str(v)) if v.parse::<Ipv4Addr>().is_ok_and(|a| !a.is_unspecified()) => {
                self.public_ip = Some(v)
            }
            ("file_sha256", Str(v)) => self.file_sha256 = Some(v),
            ("group_id", Str(v)) => self.group_id = Some(v),
            ("id", Int(v @ 1..=4294967295)) => self.id = Some(v),
            ("revision", Int(v)) if v > 0 && v < u64::MAX => self.revision = Some(v),
            ("inbound", Str(v)) if firewall::Action::parse(&v).is_some() => self.inbound = Some(v),
            ("outbound", Str(v)) if firewall::Action::parse(&v).is_some() => {
                self.outbound = Some(v)
            }
            ("rules", List(v)) if v.len() <= firewall::RULES_MAX => self.rules = Some(v),
            ("uuid", Str(v)) => self.uuid = Some(v),
            ("power", Str(v)) if matches!(v.as_str(), "running" | "stopped") => {
                self.power = Some(v)
            }
            ("log_level", Int(v @ 0..=5)) => self.log_level = Some(v),
            ("subnet", Str(v)) => self.subnet = Some(v),
            ("mtu", Int(v @ 576..=1440)) => self.mtu = Some(v as u16),
            ("out", Bool(v)) => self.out = Some(v),
            ("encrypt", Bool(true)) => self.encrypt = Some(true),
            _ => return Err(conf::error(line, "invalid manifest field value")),
        }
        Ok(())
    }
}
fn subnet(s: &str) -> Result<(u32, u8)> {
    let (a, b) = s.split_once('/').ok_or("expected IPv4 subnet")?;
    let net = u32::from(a.parse::<Ipv4Addr>().map_err(|_| "invalid subnet")?);
    let prefix = b.parse().map_err(|_| "invalid prefix")?;
    if !vnetmeta::valid_subnet(net, prefix) {
        return Err("invalid VNet subnet".into());
    }
    Ok((net, prefix))
}
fn manifest(text: &str) -> Result<Manifest> {
    if text.len() > 16384 {
        return Err("manifest too large".into());
    }
    let mut m = Manifest::default();
    conf::parse_tables(text, "resource manifest", &mut m)?;
    label(&m.name)?;
    if m.api != "nos/v1alpha1" {
        return Err("expected nos/v1alpha1".into());
    }
    if m.kind == "VirtualMachine" || !m.machine.0.is_empty() {
        machine::recipe(&m)?;
        return Ok(m);
    }
    if m.kind == "VMSettings"
        || m.cpus.is_some()
        || m.memory_mib.is_some()
        || m.config_sha256.is_some()
    {
        if m.kind != "VMSettings"
            || m.fields.iter().any(|k| {
                !matches!(
                    k.as_str(),
                    "name"
                        | "kind"
                        | "depends_on"
                        | "apiVersion"
                        | "uuid"
                        | "host"
                        | "host_id"
                        | "config_sha256"
                        | "cpus"
                        | "memory_mib"
                )
            })
            || m.uuid.is_none()
            || m.host.is_none()
            || m.host_id.is_none()
            || (m.cpus.is_none() && m.memory_mib.is_none())
        {
            return Err(
                "VMSettings needs a pinned host, VM UUID and CPU or memory settings".into(),
            );
        }
        config::check_hex(
            m.config_sha256.as_deref().ok_or("missing config_sha256")?,
            64,
        )?;
        return Ok(m);
    }
    let network = m.manager.is_some()
        || m.subnet.is_some()
        || m.out.is_some()
        || m.mtu.is_some()
        || m.encrypt.is_some();
    let cluster_fields = m.group_id.is_some() || m.id.is_some() || m.revision.is_some();
    let local_fields = m.host.is_some() || m.host_id.is_some() || m.file_sha256.is_some();
    if m.kind == "NBSVolume"
        || m.size_mib.is_some()
        || m.expected_mib.is_some()
        || m.create_id.is_some()
        || m.preferred_host.is_some()
    {
        if m.kind != "NBSVolume"
            || network
            || local_fields
            || m.log_level.is_some()
            || m.revision.is_some()
            || m.uuid.is_some()
            || m.power.is_some()
            || m.port.is_some()
            || m.guest_port.is_some()
            || m.inbound.is_some()
            || m.outbound.is_some()
            || m.rules.is_some()
            || m.firewall_id.is_some()
            || m.public_ip.is_some()
            || m.gateway.is_some()
        {
            return Err("unexpected NBSVolume fields".into());
        }
        volume::validate(&m)?;
        return Ok(m);
    }
    if m.kind == "VNetPort"
        || m.generation.is_some()
        || m.firewall_id.is_some()
        || m.public_ip.is_some()
        || m.gateway.is_some()
    {
        if m.kind != "VNetPort"
            || network
            || local_fields
            || m.log_level.is_some()
            || m.id.is_some()
            || m.power.is_some()
            || m.port.is_some()
            || m.guest_port.is_some()
            || m.inbound.is_some()
            || m.outbound.is_some()
            || m.rules.is_some()
            || m.group_id.is_none()
            || m.revision.is_none()
            || m.uuid.is_none()
            || m.generation.is_none_or(|v| v == 0)
            || (m.firewall_id.is_none() && m.public_ip.is_none())
            || m.public_ip.is_some() != m.gateway.is_some()
        {
            return Err(
                "VNetPort needs the binding identity and a firewall or an address with its gateway"
                    .into(),
            );
        }
        port::id(&m.name)?;
        return Ok(m);
    }
    if m.kind == "TCPForward" || m.port.is_some() || m.guest_port.is_some() {
        if m.kind != "TCPForward"
            || network
            || cluster_fields
            || m.log_level.is_some()
            || m.power.is_some()
            || m.file_sha256.is_some()
            || m.inbound.is_some()
            || m.outbound.is_some()
            || m.rules.is_some()
            || m.uuid.is_none()
            || m.host.is_none()
            || m.host_id.is_none()
            || m.port.is_none()
            || m.guest_port.is_none()
        {
            return Err("TCPForward needs the host and VM identities and both ports".into());
        }
        return Ok(m);
    }
    if cluster_fields
        || local_fields
        || m.inbound.is_some()
        || m.outbound.is_some()
        || m.rules.is_some()
    {
        if network
            || m.log_level.is_some()
            || m.uuid.is_some()
            || m.power.is_some()
            || !firewall::valid_name(&m.name)
            || m.inbound.is_none()
            || m.outbound.is_none()
            || m.rules.is_none()
        {
            return Err("firewall needs a name, both policies and a complete list of rules".into());
        }
        match m.kind.as_str() {
            "VNetFirewall"
                if !local_fields
                    && m.group_id.is_some()
                    && m.id.is_some()
                    && m.revision.is_some() => {}
            "HostFirewall"
                if !cluster_fields
                    && m.host.is_some()
                    && m.host_id.is_some()
                    && m.file_sha256.is_some() => {}
            _ => return Err("incorrect or incomplete firewall identity".into()),
        }
        return Ok(m);
    }
    match m.kind.as_str() {
        "VNet"
            if vnetmeta::valid_network_name(&m.name)
                && m.uuid.is_none()
                && m.power.is_none()
                && m.log_level.is_none() => {}
        "ManagedVM"
            if !network && m.uuid.is_some() && m.power.is_some() && m.log_level.is_none() => {}
        "NodeSettings"
            if !network && m.uuid.is_none() && m.power.is_none() && m.log_level.is_some() => {}
        _ => return Err("invalid resource kind or incomplete manifest".into()),
    }
    if let Some(s) = &m.subnet {
        subnet(s)?;
    }
    Ok(m)
}
fn network<'a>(g: &'a V, name: &str) -> Result<Option<&'a V>> {
    Ok(g.list("networks")?.iter().find(|n| n.text("name") == name))
}
fn plan(g: &V, m: Manifest, adopt: bool) -> Result<V> {
    let old = network(g, &m.name)?.unwrap_or(&V::Null);
    let manager = m.manager.unwrap_or_else(|| "nosctl".into());
    if manager.is_empty()
        || manager.len() > 63
        || !manager
            .bytes()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || c == b'-')
    {
        return Err("invalid manager".into());
    }
    let cidr = m.subnet.as_deref().unwrap_or(old.text("subnet"));
    let (net, prefix) = subnet(cidr)?;
    for n in g
        .list("networks")?
        .iter()
        .filter(|n| n.text("name") != m.name)
    {
        if vnetmeta::overlap((net, prefix), subnet(n.field("subnet")?)?) {
            return Err(format!("overlaps {}", n.text("name")).into());
        }
    }
    let create = *old == V::Null;
    let mtu = m.mtu.map(u64::from).unwrap_or(
        old.at("mtu")
            .as_u64()
            .unwrap_or(vnetmeta::MTU_DEFAULT.into()),
    );
    let out = m.out.unwrap_or(old.at("out").as_bool().unwrap_or(true));
    let vni = if create { 0 } else { uint(old, "vni")? };
    let own = old.text("manager");
    let action = if create {
        if adopt {
            return Err("nothing to adopt".into());
        }
        "create"
    } else if cidr != old.field("subnet")?
        || uint(old, "mtu")? != mtu
        || old.at("out") != &V::Bool(out)
    {
        "requiresReplacement"
    } else if !own.is_empty() && own != manager {
        "conflict"
    } else if own.is_empty() && !adopt {
        "unmanaged"
    } else if old.at("encrypt") != &V::Bool(true) && !(adopt && m.encrypt == Some(true)) {
        "conflict"
    } else if own.is_empty() || old.at("encrypt") != &V::Bool(true) {
        "adopt"
    } else {
        "unchanged"
    };
    let body = obj!("group_id"=>g.at("group_id").clone(),"revision"=>g.at("revision").clone(),
        "vni"=>V::Int(vni.into()),"manager"=>string(manager),"name"=>string(m.name),"subnet"=>string(cidr),
        "mtu"=>V::Int(mtu.into()),"out"=>V::Bool(out),"adopt"=>V::Bool(adopt));
    Ok(obj!("kind"=>string("apply"),"action"=>string(action),"current"=>old.clone(),"params"=>body))
}
fn matches_spec(n: &V, b: &V) -> bool {
    ["name", "manager", "subnet", "mtu", "out"]
        .iter()
        .all(|k| n.at(k) == b.at(k))
        && n.at("encrypt") == &V::Bool(true)
        && (b.at("vni").as_u64() == Some(0) || n.at("vni") == b.at("vni"))
}
fn installation(
    ctx: &Context,
    view: &V,
    g: &V,
    end: Instant,
    required: impl Fn(u64) -> bool + Sync,
) -> Result<V> {
    let mut ready = true;
    let mut rows = vec![];
    let hosts = g.list("hosts")?;
    let results = parallel(hosts, |h| {
        let name = h.field("host")?;
        let mut api = target(ctx, name, view, end)?;
        let local = groups::read(&mut api, "vnet", Some(g.field("group_id")?))?;
        let node = uint(inventory::member(view, name)?, "node")?;
        let required = required(node);
        let hv = api.call("vm", "host", &obj!(), "read")?;
        if uint(&local, "revision")? != uint(g, "revision")?
            || uint(&local, "hosts_digest")? != uint(g, "hosts_digest")?
            || uint(&local, "member")? != uint(h, "member")?
        {
            return Ok("pending");
        }
        if !required && hv.at("vnet_active") == &V::Bool(false) {
            return Ok("idle");
        }
        Ok(
            if ["instance", "revision", "hosts_digest"].iter().all(|k| {
                local.at(k).as_u64().is_some() && local.at(k).as_u64() == hv.at(k).as_u64()
            }) {
                "installed"
            } else {
                "pending"
            },
        )
    });
    for (h, observed) in hosts.iter().zip(results) {
        let s = observed.unwrap_or("unknown");
        ready &= matches!(s, "idle" | "installed");
        rows.push(obj!("host"=>h.at("host").clone(),"status"=>string(s)))
    }
    Ok(obj!("revision"=>g.at("revision").clone(),"ready"=>V::Bool(ready),"hosts"=>V::List(rows)))
}
fn status(ctx: &Context, view: &V, g: &V, net: &V, end: Instant) -> Result<V> {
    let ports = g.list("ports")?;
    let gateways = g.list("gateways")?;
    let mut result = installation(ctx, view, g, end, |node| {
        ports
            .iter()
            .any(|p| p.at("node").as_u64() == Some(node) && p.at("vni") == net.at("vni"))
            || gateways.iter().any(|v| v.as_u64() == Some(node))
    })?;
    result.put("network", net.clone())?;
    Ok(result)
}
fn observe(
    ctx: &Context,
    view: &V,
    via: &str,
    g: &V,
    name: &str,
    wait: bool,
    end: Instant,
) -> Result<V> {
    let old = network(g, name)?.ok_or("network not found")?;
    loop {
        let mut api = target(ctx, via, view, end)?;
        let now = groups::read(&mut api, "vnet", Some(g.field("group_id")?))?;
        let n = network(&now, name)?.ok_or("network disappeared")?;
        if n.at("vni") != old.at("vni") || n.at("version") != old.at("version") {
            return Err("network changed while waiting".into());
        }
        let result = status(ctx, view, &now, n, end)?;
        if !wait || result.at("ready") == &V::Bool(true) {
            return Ok(result);
        }
        if Instant::now() + Duration::from_millis(500) >= end {
            return Err(Error(4, result.json()));
        }
        std::thread::sleep(Duration::from_millis(500))
    }
}
pub fn run(ctx: &Context, o: &Options, r: &mut Record, p: &V) -> Result<V> {
    let end = o.deadline();
    let (mut api, view) = registry(ctx, Some(p.at("via").field("name")?), end)?;
    verify(&view, p.at("via"))?;
    let b = p.at("params");
    let name = b.field("name")?;
    let gid = b.field("group_id")?;
    let mut g = groups::read(&mut api, "vnet", Some(gid))?;
    if let Some(id) = r.data.get("accepted") {
        if network(&g, name)?.is_none_or(|n| n.at("vni") != id) {
            return Err("accepted VNI changed".into());
        }
    } else if !network(&g, name)?.is_some_and(|n| matches_spec(n, b)) {
        if g.at("revision") != b.at("revision") {
            return Err("concurrent VNet change, run diff again".into());
        }
        groups::compatible(ctx, &view, &g, "vnet", "reconcile", end)?;
        commands::ready(&mut api, "vnet", "reconcile", "action")?;
        let result = api.call("vnet", "reconcile", b, "action")?;
        r.mark("accepted", V::Int(uint(&result, "vni")?.into()))?;
        g = groups::read(&mut api, "vnet", Some(gid))?;
    }
    let n = network(&g, name)?.ok_or("network missing after apply")?;
    if !matches_spec(n, b) || r.data.get("accepted").is_some_and(|id| n.at("vni") != id) {
        return Err("applied object changed".into());
    }
    if r.data.get("accepted").is_none() {
        r.data.put("accepted", n.at("vni").clone())?;
    }
    if r.data.get("accepted_version").is_none() && r.data.get("complete").is_none() {
        r.mark("accepted_version", n.at("version").clone())?;
    }
    if r.data
        .get("accepted_version")
        .is_some_and(|version| version != n.at("version"))
    {
        return Err("accepted network version changed".into());
    }
    let require_ready = o.wait == Some(true) || p.at("wait_ready") == &V::Bool(true);
    let result = observe(
        ctx,
        &view,
        &api.name,
        &g,
        name,
        require_ready && !r.observing(),
        end,
    )?;
    if require_ready && result.at("ready") != &V::Bool(true) {
        return Err(Error(5, "waiting for VNet installation".into()));
    }
    if r.data.get("complete").is_none() {
        r.finish()?;
    }
    Ok(result)
}
pub fn resource(kind: &str) -> bool {
    matches!(
        kind,
        "vnet"
            | "vm"
            | "vmsettings"
            | "nbsvolume"
            | "vnetport"
            | "vnetfirewall"
            | "hostfirewall"
            | "tcpforward"
    )
}

pub fn command(ctx: &Context, o: &Options, cmd: &str, mut a: Args) -> Result<()> {
    let local_read = matches!(cmd, "status" | "wait")
        && a.0
            .first()
            .is_some_and(|s| matches!(s.as_str(), "hostfirewall" | "tcpforward" | "vmsettings"));
    if ctx.direct || (o.node.is_some() && !local_read) {
        return Err("choose a bound context and optionally --via MEMBER".into());
    }
    let end = o.deadline();
    if matches!(cmd, "status" | "wait") {
        let kind = a.pop()?;
        if !resource(&kind) || o.dry {
            return Err("expected a resource kind followed by NAME".into());
        }
        let name = a.pop()?;
        if cmd == "wait" && a.need("--for")? != "ready" {
            return Err("expected --for ready".into());
        }
        if kind == "tcpforward" {
            let port = number(&a.need("--port")?)?;
            a.done()?;
            return forward::status(ctx, o, &name, port, cmd == "wait");
        }
        a.done()?;
        if kind == "vmsettings" {
            return commands::show(settings::status(ctx, o, &name, cmd == "wait")?);
        }
        if local_read {
            return local::status(ctx, o, &name, cmd == "wait");
        }
        if kind == "nbsvolume" {
            return commands::show(volume::status(ctx, o, &name, cmd == "wait")?);
        }
        if kind == "vm" {
            return commands::show(managed::power_manifest(ctx, o, cmd, &name, None, None)?);
        }
        let (mut api, view, g) = groups::route::locate(ctx, o.via.as_deref(), "vnet", None, end)?;
        if kind == "vnetport" {
            return commands::show(port::status(
                ctx,
                &view,
                &mut api,
                &g,
                &name,
                cmd == "wait",
                end,
            )?);
        }
        if kind == "vnetfirewall" {
            return commands::show(policy::status(
                ctx,
                &view,
                &mut api,
                &g,
                &name,
                cmd == "wait",
                end,
            )?);
        }
        return commands::show(observe(
            ctx,
            &view,
            &api.name,
            &g,
            &name,
            cmd == "wait",
            end,
        )?);
    }
    let file = a.need("-f")?;
    let adopt = a.flag("--adopt");
    let exit = cmd == "diff" && a.flag("--exit-code");
    a.done()?;
    let path = std::path::Path::new(&file);
    if path.is_dir() {
        if adopt {
            return Err("--adopt requires one explicit VNet".into());
        }
        return bundle::command(ctx, o, cmd, path, exit, None);
    }
    let m = manifest(&std::fs::read_to_string(path)?)?;
    if m.depends_on.is_some() {
        return Err("depends_on requires a manifest directory".into());
    }
    let result = execute(ctx, o, cmd, m, adopt, None)?;
    let changed = result.at("change") == &V::Bool(true);
    commands::show(result)?;
    if exit && changed {
        return Err(Error(5, "changes pending".into()));
    }
    Ok(())
}

fn execute(
    ctx: &Context,
    o: &Options,
    cmd: &str,
    m: Manifest,
    adopt: bool,
    reviewed: Option<&V>,
) -> Result<V> {
    let end = o.deadline();
    if adopt && !matches!(m.kind.as_str(), "VNet" | "VirtualMachine") {
        return Err("--adopt is only for VNet or a pinned VirtualMachine".into());
    }
    if m.kind == "VirtualMachine" {
        return machine::command(ctx, o, cmd, &m, reviewed, adopt);
    }
    if m.kind == "VMSettings" {
        return settings::command(ctx, o, cmd, m);
    }
    if m.kind == "NBSVolume" {
        return volume::command(ctx, o, cmd, m);
    }
    if m.kind == "VNetPort" {
        return port::command(ctx, o, cmd, m);
    }
    if m.kind == "TCPForward" {
        return forward::command(ctx, o, cmd, m);
    }
    if m.kind == "HostFirewall" {
        return local::command(ctx, o, cmd, m);
    }
    if m.kind == "VNetFirewall" {
        return policy::command(ctx, o, cmd, m);
    }
    if m.kind == "ManagedVM" {
        return managed::power_manifest(
            ctx,
            o,
            cmd,
            &m.name,
            m.uuid.as_deref().zip(m.power.as_deref()),
            reviewed,
        );
    }
    if m.kind == "NodeSettings" {
        return node::runtime(ctx, o, cmd, &m.name, m.log_level, reviewed);
    }
    let (api, view, g) = groups::route::locate(ctx, o.via.as_deref(), "vnet", None, end)?;
    let mut p = plan(&g, m, adopt)?;
    if let Some(old) = reviewed {
        let prior = old.at("params");
        if prior.at("group_id") != p.at("params").at("group_id")
            || (uint(prior, "vni")? != 0 && prior.at("vni") != p.at("params").at("vni"))
        {
            return Err("network changed since bundle preflight".into());
        }
    }
    p.put("via", identity(&view, &api.name)?)?;
    let action = p.field("action")?.to_owned();
    let mut record_existing = false;
    if !ctx.control.is_empty() {
        let mut store = database::control(ctx)?;
        let params = p.at("params");
        let key = format!(
            "resources/vnet/{}/{}",
            params.field("group_id")?,
            params.field("name")?
        );
        let prior = database::current(&mut store, &database::params(ctx), &key)?;
        if let Some(row) = &prior {
            let record = parse(row.field("value")?.as_bytes(), &Limits::PARAMS)?;
            if record.text("cluster") != ctx.cluster
                || record.at("accepted") != p.at("current").at("vni")
            {
                return Err(Error(
                    1,
                    "managed VNI missing or replaced, review its control record".into(),
                ));
            }
            p.put("control_version", row.at("modified").clone())?;
        } else {
            record_existing = action == "unchanged";
            p.put("control_version", V::Int(0))?;
        }
        p.put("record_existing", V::Bool(record_existing))?;
    }
    let changed = action != "unchanged" || record_existing;
    if !matches!(action.as_str(), "create" | "unchanged" | "adopt") {
        if reviewed.is_none() && cmd != "preflight" {
            commands::show(p)?;
        }
        return Err(Error(1, format!("apply blocked ({action})")));
    }
    if cmd == "diff" || o.dry {
        if p.at("current") != &V::Null {
            let s = status(ctx, &view, &g, p.at("current"), end)?;
            p.put("observed", s)?
        }
        p.put("change", V::Bool(changed))?;
        return Ok(p);
    }
    if !changed {
        return observe(
            ctx,
            &view,
            &api.name,
            &g,
            p.at("params").field("name")?,
            o.wait.unwrap_or(false),
            end,
        );
    }
    p.put("wait_ready", V::Bool(o.wait == Some(true)))?;
    let mut r = Record::resource(ctx, o, p.clone())?;
    run(ctx, o, &mut r, &p)
}
