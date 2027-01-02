//! One confirmed registry view, independently pinned endpoints, bounded fan-out.
use super::*;
use api::Api;
use config::Context;

pub fn member<'a>(view: &'a V, name: &str) -> Result<&'a V> {
    view.list("hosts")?
        .iter()
        .find(|h| h.text("name") == name)
        .ok_or_else(|| format!("{name} is outside this registry").into())
}
pub fn verify(api: &mut Api, view: &V) -> Result<()> {
    let h = member(view, &api.name)?;
    let status = api.call("cluster", "status", &obj!(), "read")?;
    let me = status.at("this_host");
    let key = me.field("key")?;
    if status.at("member") != &V::Bool(true)
        || status.at("stopped") != &V::Null
        || status.field("cluster_id")? != view.field("cluster_id")?
        || status.at("node").as_u64().is_none()
        || status.at("node").as_u64() != h.at("node").as_u64()
        || me.field("name")? != api.name
        || (key != h.field("key")? && key != h.text("moving_to"))
    {
        return Err("registry, member number or ipcnet identity mismatch".into());
    }
    Ok(())
}
pub fn registry(ctx: &Context, via: Option<&str>, end: Instant) -> Result<(Api, V)> {
    registry_except(ctx, via, end, None)
}

pub fn registry_except(
    ctx: &Context,
    via: Option<&str>,
    end: Instant,
    exclude: Option<&str>,
) -> Result<(Api, V)> {
    if ctx.cluster.is_empty() {
        return Err("no cluster ID, run config bind NODE on a trusted member".into());
    }
    let mut failures = Vec::new();
    // Keep a routing hint for long-lived controllers. Every connection
    // still checks the certificate, registry UUID and member identity.
    static LAST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let mut seeds: Vec<_> = ctx
        .hosts
        .values()
        .filter(|h| exclude != Some(h.name.as_str()) && via.map_or(h.seed, |s| s == h.name))
        .collect();
    if seeds.is_empty() {
        return Err("no seed, enroll with --seed or choose --via".into());
    }
    if let Ok(last) = LAST.lock() {
        seeds.sort_by_key(|h| last.as_ref() != Some(&h.name));
    }
    for (i, h) in seeds.iter().enumerate() {
        let until = Instant::now()
            + end.saturating_duration_since(Instant::now()) / (seeds.len() - i) as u32;
        let attempt = || -> Result<_> {
            let mut api = Api::connect_candidate(ctx, h, until, i + 1 < seeds.len())?;
            let view = api.call("cluster", "inventory", &obj!(), "read")?;
            if view.field("cluster_id")? != ctx.cluster
                || view.at("confirmed") != &V::Bool(true)
                || view.at("applied").as_u64().is_none()
            {
                return Err("foreign or unconfirmed registry".into());
            }
            let mut names = std::collections::BTreeSet::new();
            for entry in view.list("hosts")? {
                if !names.insert(label(entry.field("name")?)?) {
                    return Err("duplicate registry host".into());
                }
            }
            verify(&mut api, &view)?;
            api.io.get_mut().sock.until = end;
            Ok((api, view))
        };
        match attempt() {
            Ok(v) => {
                if via.is_none() {
                    if let Ok(mut last) = LAST.lock() {
                        *last = Some(h.name.clone());
                    }
                }
                return Ok(v);
            }
            Err(e) => failures.push(format!("{} ({})", h.name, e.1)),
        }
    }
    Err(format!("no confirmed seed: {}", failures.join(", ")).into())
}
pub fn target(ctx: &Context, name: &str, view: &V, end: Instant) -> Result<Api> {
    member(view, name)?;
    let mut api = ctx.one(Some(name), end)?;
    verify(&mut api, view)?;
    Ok(api)
}
pub fn method<'a>(providers: &'a V, provider: &str, name: &str) -> Result<&'a str> {
    providers
        .list("providers")?
        .iter()
        .find(|p| p.text("name") == provider)
        .ok_or_else(|| format!("{provider} is unavailable"))?
        .list("methods")?
        .iter()
        .find(|m| m.text("name") == name)
        .ok_or_else(|| format!("{provider}.{name} unavailable for this API or role"))?
        .field("kind")
}

struct Observation {
    rows: Vec<V>,
    metadata: V,
    network_error: Option<Error>,
}

// At most two extra reads per host in wide mode. A stopped VNet
// guest still owns its port even though there is no runtime IP.
pub fn network_details(api: &mut Api, rows: &mut [V]) -> Result<()> {
    let needs_port = |v: &V| {
        v.text("network").starts_with("vnet:")
            && !v.text("uuid").is_empty()
            && (v.text("ip").is_empty() || v.text("public").is_empty())
    };
    let mut failures = vec![];
    if rows.iter().any(needs_port) {
        match api.call("vnet", "ports", &obj!(), "read") {
            Ok(reply) => {
                for row in rows.iter_mut().filter(|v| needs_port(v)) {
                    let Some(port) = reply.list("ports")?.iter().find(|port| {
                        port.text("vm") == row.text("uuid")
                            && port.at("nic").as_u64() == Some(0)
                            && (api.name == "local" || port.text("host") == api.name)
                            && Some(port.text("network"))
                                == row.text("network").strip_prefix("vnet:")
                    }) else {
                        continue;
                    };
                    for (field, key) in [("ip", "address"), ("public", "public")] {
                        if row.text(field).is_empty() && !port.text(key).is_empty() {
                            row.put(&format!("vnet_{field}"), string(port.text(key)))?;
                        }
                    }
                }
            }
            Err(e) => failures.push(format!("VNet ports: {}", e.1)),
        }
    }
    // Runtime IDs can be reused between the two reads. Check the VM
    // name and guest address as well when the host supplies them.
    let live = if rows.iter().any(|v| v.at("id").as_u64().is_some()) {
        match api.call("vm", "forwards", &obj!(), "read") {
            Ok(reply) => reply,
            Err(e) => {
                failures.push(format!("forwards: {}", e.1));
                V::Null
            }
        }
    } else {
        V::Null
    };
    for v in rows {
        let id = v.at("id").as_u64();
        let rules = match id {
            Some(_) if live == V::Null => continue,
            Some(_) => live.list("forwards")?,
            None => v.at("configured_forwards").as_list().unwrap_or_default(),
        };
        let mut ports = Vec::new();
        for f in rules {
            if id.is_some()
                && (f.at("id").as_u64() != id
                    || f.at("vm").as_str().is_some_and(|s| s != v.text("name"))
                    || f.at("guest_ip")
                        .as_str()
                        .zip(v.at("ip").as_str())
                        .is_some_and(|(a, b)| a != b))
            {
                continue;
            }
            ports.push((groups::uint(f, "port")?, groups::uint(f, "guest_port")?));
        }
        ports.sort_unstable();
        let mut text = ports
            .into_iter()
            .map(|(port, guest)| format!("{port}->{guest}"))
            .collect::<Vec<_>>()
            .join(",");
        if !text.is_empty() && id.is_none() {
            text.push_str(" (off)");
        }
        v.put("port_mappings", string(text))?;
    }
    if !failures.is_empty() {
        return Err(failures.join(", ").into());
    }
    Ok(())
}

pub fn wide_vms(rows: &[V]) {
    let mut table = vec![[
        "NODE",
        "NAME",
        "STATE",
        "CPUS",
        "MEM(MiB)",
        "NETWORK",
        "IP",
        "PUBLIC-IP",
        "FORWARDS",
        "UUID",
    ]
    .map(str::to_string)];
    for vm in rows {
        let text = |key| {
            vm.at(key)
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("-")
                .to_owned()
        };
        let number = |key| {
            vm.at(key)
                .as_u64()
                .map_or_else(|| "-".into(), |n| n.to_string())
        };
        let id = vm.at("id").as_u64();
        let name = vm.at("name").as_str().map_or_else(
            || id.map_or_else(|| "-".into(), |i| format!("vm{i}")),
            str::to_owned,
        );
        let ports = if id.is_some() && vm.get("port_mappings").is_none() {
            "?".into()
        } else {
            text("port_mappings")
        };
        table.push([
            text("owner"),
            name,
            text("state"),
            number("cpus"),
            number("memory_mib"),
            text("network"),
            if vm.text("ip").is_empty() {
                text("vnet_ip")
            } else {
                text("ip")
            },
            if vm.text("public").is_empty() {
                text("vnet_public")
            } else {
                text("public")
            },
            ports,
            text("uuid"),
        ]);
    }
    let mut widths = [0usize; 10];
    for row in &table {
        for (size, cell) in widths.iter_mut().zip(row) {
            *size = (*size).max(cell.chars().count());
        }
    }
    for row in table {
        for (i, (cell, width)) in row.iter().zip(widths).enumerate() {
            match i {
                3 | 4 => print!("{cell:>width$}  "),
                9 => println!("{cell}"),
                _ => print!("{cell:width$}  "),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Inventory {
    Nodes,
    Vms,
    WideVms,
}

fn observe(api: &mut Api, h: &V, kind: Inventory) -> Result<Observation> {
    let providers = api.get("/v1/providers")?;
    let info = api.call("system", "info", &obj!(), "read")?;
    let meta = obj!("node"=>string(&api.name),"hostId"=>api.host.at("id").clone(),"bootId"=>info.at("boot_id").clone(),"time"=>api.host.at("time_s").clone());
    let mut rows = Vec::new();
    if kind != Inventory::Nodes {
        if method(&providers, "vm", "list")? != "read" {
            return Err("vm.list unavailable".into());
        }
        let result = api.call("vm", "list", &obj!(), "read")?;
        for vm in result.list("vms")? {
            let mut row = vm.clone();
            row.put("owner", string(&api.name))?;
            rows.push(row);
        }
    } else {
        let mem = api.call("system", "memory", &obj!(), "read")?;
        let mut row = h.clone();
        row.put("status", string("ready"))?;
        for key in ["arch", "version", "id"] {
            row.put(key, api.host.at(key).clone())?
        }
        row.put("cpus", info.at("cpus").clone())?;
        row.put("memory", mem.at("total_bytes").clone())?;
        row.put(
            "services",
            V::List(
                providers
                    .list("providers")?
                    .iter()
                    .map(|p| p.at("name").clone())
                    .collect(),
            ),
        )?;
        rows.push(row);
    }
    let network_error = if kind == Inventory::WideVms {
        network_details(api, &mut rows).err()
    } else {
        None
    };
    Ok(Observation {
        rows,
        metadata: meta,
        network_error,
    })
}
pub struct Scan {
    pub rows: Vec<V>,
    errors: Vec<V>,
    observations: Vec<V>,
    pub view: V,
}
impl Scan {
    pub fn complete(&self) -> bool {
        self.errors.is_empty()
    }
    pub fn require_absent(&self, name: &str) -> Result<()> {
        if !self.errors.is_empty() {
            return Err(Error(
                3,
                "incomplete VM inventory, cannot establish absence".into(),
            ));
        }
        if self.rows.iter().any(|v| v.text("name") == name) {
            return Err("existing VM requires explicit adoption, refusing to create".into());
        }
        Ok(())
    }

    pub fn unique(&self, name: &str) -> Result<&V> {
        self.unique_for(name, "--node")
    }

    pub fn unique_for(&self, name: &str, flag: &str) -> Result<&V> {
        if !self.errors.is_empty() {
            return Err(Error(
                3,
                format!(
                    "incomplete VM inventory, specify {flag} ({})",
                    V::List(self.errors.clone()).json()
                ),
            ));
        }
        let matches: Vec<_> = self
            .rows
            .iter()
            .filter(|v| v.text("name") == name)
            .collect();
        match matches.as_slice() {
            [one] => Ok(one),
            [] => Err(Error(1, format!("no VM named {name}"))),
            _ => Err(format!(
                "ambiguous VM {name} on {}, choose {flag}",
                matches
                    .iter()
                    .map(|v| v.text("owner"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .into()),
        }
    }
    /// Only filter rows after collecting host errors. A selector must
    /// never make missing coverage look complete.
    pub fn select(&mut self, selector: &str, vms: bool) -> Result<()> {
        let mut keys = std::collections::BTreeSet::new();
        for condition in selector.split(',') {
            let (key, value) = condition.split_once('=').ok_or("expected key=value")?;
            if !keys.insert(key) || value.is_empty() {
                return Err("duplicate or empty selector".into());
            }
            let valid = match key {
                "name" => true,
                "owner" | "state" | "network" | "uuid" => vms,
                "arch" | "vote" | "status" | "maintenance" | "leader" | "service" => !vms,
                _ => false,
            };
            if !valid {
                return Err(format!("invalid selector {key}").into());
            }
            self.rows.retain(|row| match key {
                "service" => row
                    .at("services")
                    .as_list()
                    .is_some_and(|s| s.iter().any(|v| v.as_str() == Some(value))),
                _ => match row.at(key) {
                    V::Bool(b) => b.to_string() == value,
                    V::Str(s) => s == value,
                    _ => false,
                },
            });
        }
        Ok(())
    }

    pub fn display(self, opts: &Options, vms: bool) -> Result<()> {
        let complete = self.errors.is_empty();
        if opts.format == "json" {
            let output = obj!("apiVersion"=>string("nos/v1"),"kind"=>string(if vms{"VMList"}else{"NodeList"}),
                "items"=>V::List(self.rows),"errors"=>V::List(self.errors),"complete"=>V::Bool(complete),
                "revision"=>self.view.at("applied").clone(),"clusterId"=>self.view.at("cluster_id").clone(),"observations"=>V::List(self.observations));
            println!("{}", output.json());
        } else {
            if vms && opts.format == "wide" {
                wide_vms(&self.rows);
            } else {
                self.print_table(vms, opts.format == "wide");
            }
            for e in self.errors {
                eprintln!("{}: {}", e.text("node"), e.text("reason"))
            }
        }
        if !complete {
            return Err(Error(3, "partial inventory".into()));
        }
        Ok(())
    }

    fn print_table(&self, vms: bool, wide: bool) {
        if vms {
            println!(
                "{:16} {:24} {:12} {:>5} {:>10}  {:16}",
                "NODE", "NAME", "STATE", "CPUS", "MEM(MiB)", "NETWORK"
            )
        } else {
            println!(
                "{:16} {:20} {:10} {:12} {:10} {:5} {:10} {:10} {}",
                "NAME",
                "NODE",
                "VOTE",
                "STATUS",
                "ARCH",
                "CPUS",
                "MEM(MiB)",
                "VERSION",
                if wide { "SERVICES" } else { "" }
            )
        }
        for h in &self.rows {
            let n = |key| {
                h.at(key)
                    .as_u64()
                    .map_or_else(|| "-".into(), |x| x.to_string())
            };
            if vms {
                println!(
                    "{:16} {:24} {:12} {:>5} {:>10}  {:16}",
                    h.text("owner"),
                    h.at("name").as_str().unwrap_or("-"),
                    h.text("state"),
                    n("cpus"),
                    n("memory_mib"),
                    h.text("network")
                )
            } else {
                let flags = if h.at("maintenance") == &V::Bool(true) {
                    " maintenance"
                } else {
                    ""
                };
                let leader = if h.at("leader") == &V::Bool(true) {
                    "*"
                } else {
                    ""
                };
                println!(
                    "{:16} {:20} {:10} {:12} {:10} {:5} {:10} {:10} {}{}",
                    h.text("name"),
                    n("node"),
                    format!("{}{leader}", h.text("vote")),
                    h.text("status"),
                    h.text("arch"),
                    n("cpus"),
                    h.at("memory")
                        .as_u64()
                        .map_or_else(|| "-".into(), |b| (b >> 20).to_string()),
                    h.text("version"),
                    if wide {
                        h.at("services").json()
                    } else {
                        String::new()
                    },
                    flags
                )
            }
        }
    }
}

pub const WORKERS: usize = 4;

/// Keep the fan-out bounded and preserve input order even when a slow
/// endpoint finishes last. Each worker owns the connection it opens.
pub fn parallel<T: Sync, R: Send>(
    items: &[T],
    read: impl Fn(&T) -> Result<R> + Sync,
) -> Vec<Result<R>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let mut result: Vec<Result<R>> = items.iter().map(|_| Err("reader failed".into())).collect();
    std::thread::scope(|scope| {
        let worker = || {
            let mut rows = vec![];
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                rows.push((i, read(item)));
            }
            rows
        };
        let jobs: Vec<_> = (0..items.len().min(WORKERS))
            .map(|_| scope.spawn(worker))
            .collect();
        for job in jobs {
            for (i, row) in job.join().unwrap_or_default() {
                result[i] = row;
            }
        }
    });
    result
}

pub fn scan(ctx: &Context, opts: &Options, kind: Inventory, end: Instant) -> Result<Scan> {
    for attempt in 0..2 {
        let (seed, view) = registry(ctx, opts.via.as_deref(), end)?;
        let mut hosts = view.list("hosts")?.to_vec();
        if let Some(node) = opts.node.as_deref() {
            hosts = vec![member(&view, node)?.clone()]
        }
        hosts.sort_by(|a, b| a.text("name").cmp(b.text("name")));
        let mut rows = vec![];
        let mut errors = vec![];
        let mut observations = vec![];
        drop(seed);
        let results = parallel(&hosts, |h| {
            observe(&mut target(ctx, h.text("name"), &view, end)?, h, kind)
        });
        for (h, result) in hosts.iter().zip(results) {
            match result {
                Ok(o) => {
                    if let Some(e) = o.network_error {
                        errors.push(obj!("node"=>h.at("name").clone(),"code"=>string("unknown"),"field"=>string("network"),"reason"=>string(e.1)));
                    }
                    rows.extend(o.rows);
                    observations.push(o.metadata)
                }
                Err(e) => {
                    let name = h.text("name");
                    let code = if ctx.hosts.contains_key(name) {
                        "unknown"
                    } else {
                        "unconfigured"
                    };
                    errors.push(obj!("node"=>string(name),"code"=>string(code),"field"=>V::Null,"reason"=>string(e.1)));
                    if kind == Inventory::Nodes {
                        let mut row = h.clone();
                        row.put("status", string(code))?;
                        rows.push(row)
                    }
                }
            }
        }
        if !ctx.direct && opts.node.is_none() {
            match registry(ctx,opts.via.as_deref(),end){
                Ok((_,next)) if next.at("hosts")==view.at("hosts")=>{},
                Ok(_) if attempt==0=>continue,
                _=>errors.push(obj!("node"=>V::Null,"code"=>string("registry"),"field"=>V::Null,"reason"=>string("membership changed or could not be reconfirmed")))
            }
        }
        rows.sort_by(|a, b| {
            (a.text("owner"), a.text("name"), a.at("id").as_u64()).cmp(&(
                b.text("owner"),
                b.text("name"),
                b.at("id").as_u64(),
            ))
        });
        return Ok(Scan {
            rows,
            errors,
            observations,
            view,
        });
    }
    unreachable!()
}
