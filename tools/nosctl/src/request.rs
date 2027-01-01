//! CLI spelling, wire types and units. Only this allowlist exposes typed verbs.
use super::*;
use std::io::Read;

pub const CPU_FEATURES: &[&str] = &["avx2", "avx512", "amx", "aes", "sha"];

pub struct Request {
    pub provider: &'static str,
    pub method: String,
    pub kind: String,
    pub body: V,
    pub node: Option<String>,
    pub console: bool,
}
fn descriptor(provider: &str) -> Result<V> {
    macro_rules! source {
        ($file:literal) => {
            include_bytes!(concat!("../../../src/crates/", $file, ".descriptor.json")).as_slice()
        };
    }
    let data = match provider {
        "vm" => source!("modules/hypervisor/hv/src/vm"),
        "fw" => source!("modules/hypervisor/hv/src/fw"),
        "vnet" => source!("modules/net/vnet/src/vnet"),
        "nbs" => source!("modules/storage/nbs-mds/src/nbs"),
        "cluster" => source!("modules/cluster/cluster/src/cluster"),
        "system" => source!("kernel/src/system"),
        _ => return Err("unknown provider".into()),
    };
    parse(data, &api::REPLY)
}
pub fn size(s: &str, mib: bool) -> Result<u64> {
    let i = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let mul = match &s[i..] {
        "" if mib => 1 << 20,
        "" | "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        _ => return Err("size suffix must be B, KiB, MiB, GiB or TiB".into()),
    };
    let bytes = number(&s[..i])?.checked_mul(mul).ok_or("size overflow")?;
    if bytes == 0 || mib && bytes % (1 << 20) != 0 {
        return Err("expected positive size in whole units".into());
    }
    Ok(if mib { bytes >> 20 } else { bytes })
}
fn file(path: &str) -> Result<V> {
    let mut input: Box<dyn Read> = if path == "-" {
        Box::new(std::io::stdin())
    } else {
        Box::new(std::fs::File::open(path)?)
    };
    let mut data = String::new();
    input
        .by_ref()
        .take(Limits::PARAMS.string as u64 + 1)
        .read_to_string(&mut data)?;
    if data.len() > Limits::PARAMS.string {
        return Err("input file too large".into());
    }
    Ok(V::Str(data))
}
// Six decimal places in MHz preserve the API's one-hertz resolution.
fn tsc_hz(mhz: &str) -> Result<u64> {
    let (whole, fraction) = mhz.split_once('.').unwrap_or((mhz, ""));
    if whole.is_empty()
        || mhz.ends_with('.')
        || fraction.len() > 6
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err("--tsc-mhz expects MHz with up to six decimal places".into());
    }
    format!("{whole}{fraction:0<6}")
        .parse()
        .map_err(|_| "--tsc-mhz out of range".into())
}

fn typed(s: &str, key: &str, spec: &V) -> Result<V> {
    match key {
        "cpu_model" => {
            let names = spec.at("values").as_object().ok_or("missing CPU models")?;
            let (name, _) = names
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(s))
                .ok_or("unknown CPU model, see nosctl vm cpu-models --node HOST")?;
            return Ok(string(name));
        }
        "size_bytes" => return Ok(V::Int(size(s, false)?.into())),
        "size_mib" | "memory_mib" => return Ok(V::Int(size(s, true)?.into())),
        _ => {}
    }
    match spec.text("type") {
        "int" | "port" | "bytes" => {
            let n = if key == "tsc_hz" {
                tsc_hz(s)?
            } else {
                number(s)?
            };
            if spec.at("min").as_u64().is_some_and(|min| n < min)
                || spec.at("max").as_u64().is_some_and(|max| n > max)
            {
                let label = if key == "tsc_hz" { "--tsc-mhz" } else { key };
                return Err(format!("{label} out of range").into());
            }
            Ok(V::Int(n.into()))
        }
        "bool" => Ok(V::Bool(match s {
            "true" | "on" => true,
            "false" | "off" => false,
            _ => return Err("expected on or off".into()),
        })),
        "list" => {
            let v = parse(s.as_bytes(), &Limits::PARAMS)?;
            v.as_list().ok_or("expected JSON list")?;
            Ok(v)
        }
        _ => Ok(string(s)),
    }
}
fn rule(a: &mut Args) -> Result<String> {
    let s = a.pop()?;
    if s == "rule" {
        a.pop()
    } else {
        Ok(s)
    }
}
fn vm(a: &mut Args) -> Result<(String, &'static str)> {
    let verb = a.pop()?;
    Ok(match verb.as_str() {
        "describe" => ("get".into(), "name"),
        "cpu-models" => ("cpu_models".into(), ""),
        "config" => ("config_get".into(), "name"),
        "console" => ("console_read".into(), "name"),
        "image" if a.pop()? == "import" => ("image".into(), "name"),
        "disk" => match a.pop()?.as_str() {
            "list" => ("disks".into(), "name"),
            "io" => ("disk_io".into(), "name"),
            v @ ("add" | "grow" | "attach" | "detach") => (format!("disk_{v}"), "name"),
            _ => return Err("unknown disk command".into()),
        },
        "pci" if a.pop()? == "list" => ("pci".into(), ""),
        "clone" => (verb, "name to"),
        "start" | "stop" | "restart" | "delete" | "create" | "snapshot" | "migrate" => {
            (verb, "name")
        }
        "host" | "networks" | "devices" | "local_images" => (verb, ""),
        _ => return Err("unknown vm command".into()),
    })
}
fn firewall(a: &mut Args, vnet: bool) -> Result<(String, &'static str)> {
    let verb = rule(a)?;
    let fields = match verb.as_str() {
        "list" | "rules" => "",
        "get" | "create" | "delete" | "policy" => "name",
        "add" => "name rule",
        "remove" => "name n",
        "move" => "name n to",
        "assign" if !vnet => "vm firewall",
        _ => return Err("unknown firewall command".into()),
    };
    let method = if vnet {
        match verb.as_str() {
            "list" => "firewalls".into(),
            "get" => "firewall".into(),
            "rules" => verb,
            _ => format!("firewall_{verb}"),
        }
    } else {
        verb
    };
    Ok((method, fields))
}
fn group(a: &mut Args, nbs: bool) -> Result<(String, &'static str)> {
    let verb = a.pop()?;
    Ok(match verb.as_str() {
        "status" | "hosts" | "alerts" => (verb, ""),
        "init" => (verb, "name"),
        "host" => match a.pop()?.as_str() {
            v @ ("add" | "replace" | "remove") => (format!("host_{v}"), "host"),
            _ => return Err("unknown host command".into()),
        },
        "cs" if nbs => (verb, ""),
        "encrypt" if nbs => ("set_encrypt".into(), "encrypt"),
        "device" if nbs => match a.pop()?.as_str() {
            "list" => ("devices".into(), ""),
            "drain" => ("device_drain".into(), "device"),
            _ => return Err("expected nbs device list, add or drain".into()),
        },
        "volume" if nbs => match a.pop()?.as_str() {
            "list" => ("volumes".into(), ""),
            "get" => ("volume".into(), "name"),
            "snapshot" => ("volume_snapshot".into(), "volume"),
            "clone" => ("volume_clone".into(), "from name"),
            v @ ("create" | "resize" | "delete" | "freeze") => (format!("volume_{v}"), "name"),
            _ => return Err("unknown volume command".into()),
        },
        _ if nbs => return Err("unknown nbs command".into()),
        "list" => ("networks".into(), ""),
        "create" | "delete" => (format!("network_{verb}"), "name"),
        "encrypt" => ("network_encrypt".into(), "name encrypt"),
        "firewall" => firewall(a, true)?,
        "public" => match a.pop()?.as_str() {
            "list" => ("public".into(), ""),
            v @ ("add" | "move") => (format!("public_{v}"), "address host"),
            v @ ("remove" | "set") => (format!("public_{v}"), "address"),
            _ => return Err("unknown public command".into()),
        },
        "port" => match a.pop()?.as_str() {
            "list" => ("ports".into(), ""),
            "firewall" => ("port_firewall".into(), "port firewall"),
            "move" => ("port_move".into(), "port host"),
            "delete" => ("port_delete".into(), "port"),
            _ => return Err("unknown port command".into()),
        },
        _ => return Err("unknown vnet command".into()),
    })
}
impl Request {
    pub fn parse(cmd: &str, mut a: Args, opts: &Options, direct: bool) -> Result<Self> {
        let mut node = opts.node.clone();
        let console = cmd == "vm" && a.0.first().is_some_and(|s| s == "console");
        let (provider, (method, fields)) = match cmd {
            "vm" => ("vm", vm(&mut a)?),
            "forward" => (
                "vm",
                match a.pop()?.as_str() {
                    "list" => ("forwards".into(), ""),
                    "add" => ("forward_add".into(), "name"),
                    "remove" => ("forward_del".into(), "name"),
                    _ => return Err("unknown forward command".into()),
                },
            ),
            "firewall" => ("fw", firewall(&mut a, false)?),
            "vnet" => ("vnet", group(&mut a, false)?),
            "nbs" => ("nbs", group(&mut a, true)?),
            "cluster" => (
                "cluster",
                match a.pop()?.as_str() {
                    "status" => ("status".into(), ""),
                    "init" => ("init".into(), "name"),
                    "hosts" => ("inventory".into(), ""),
                    "revoke" => ("revoke".into(), "host id"),
                    _ => return Err("unknown cluster command".into()),
                },
            ),
            "node" => match a.pop()?.as_str() {
                "maintenance" => ("cluster", ("maintenance".into(), "host on")),
                "address" => ("cluster", ("address".into(), "host role")),
                "module" => (
                    "system",
                    match a.pop()?.as_str() {
                        "list" => ("modules".into(), ""),
                        "load" => ("load_module".into(), "name"),
                        "unload" => ("unload_module".into(), "name"),
                        _ => return Err("unknown module command".into()),
                    },
                ),
                v @ ("describe" | "cpu" | "memory" | "numa" | "tasks" | "logs" | "poweroff"
                | "reboot" | "interrupts") => {
                    if node.is_none() && !direct {
                        node = Some(a.pop()?)
                    }
                    let m = match v {
                        "describe" => "info",
                        "cpu" => "cpus",
                        "logs" => "log",
                        "poweroff" => "power_off",
                        _ => v,
                    };
                    ("system", (m.into(), ""))
                }
                _ => return Err("unknown node command".into()),
            },
            _ => return Err("unknown command (see nosctl --help)".into()),
        };
        let desc = descriptor(provider)?;
        let spec = desc.at("methods").at(&method);
        let kind = spec.field("kind")?.to_owned();
        let params = spec.at("params");
        let mut body = obj!();
        for field in fields.split_ascii_whitespace() {
            body.put(field, typed(&a.pop()?, field, params.at(field))?)?
        }
        if method == "migrate" {
            if node.is_some() || direct {
                return Err(
                    "use vm migrate VM [--from SOURCE] --to DESTINATION in a cluster context"
                        .into(),
                );
            }
            node = a.opt("--from")?;
            let dest = a.need("--to")?;
            if node.as_ref() == Some(&dest) {
                return Err("source and destination must differ".into());
            }
            body.put("host", string(dest))?;
        }
        if provider == "vm" && method == "delete" && a.flag("--preserve-disks") {
            a.0.push("--keep-disks".into());
        }
        let positional = |a: &Args| a.0.first().is_some_and(|v| !v.starts_with("--"));
        if provider == "vm" && method == "create" && positional(&a) {
            body.put("url", string(a.pop()?))?
        }
        if provider == "vm"
            && matches!(
                method.as_str(),
                "start" | "stop" | "restart" | "create" | "delete"
            )
            && positional(&a)
        {
            let more = parse(a.pop()?.as_bytes(), &Limits::PARAMS)?;
            for (k, v) in more.as_object().ok_or("expected a JSON object")? {
                if params.get(k).is_none()
                    || matches!(k.as_str(), "expected_uuid" | "check_capacity")
                {
                    return Err(format!("unknown or reserved {k}").into());
                }
                let value = if k == "cpu_model" {
                    typed(
                        v.as_str().ok_or("expected CPU model name")?,
                        k,
                        params.at(k),
                    )?
                } else {
                    v.clone()
                };
                body.put(k, value)?;
            }
        }
        if provider == "vm" && method == "create" {
            if let Some(alias) = a.opt("--model")? {
                a.0.extend(["--cpu-model".into(), alias]);
            }
        }
        for (k, p) in params.as_object().unwrap_or_default() {
            if matches!(k.as_str(), "expected_uuid" | "check_capacity" | "move_id") {
                continue;
            }
            let flag = match k.as_str() {
                "node" => "--numa-node".into(),
                "size_mib" | "size_bytes" => "--size".into(),
                "memory_mib" => "--memory".into(),
                "tsc_hz" => "--tsc-mhz".into(),
                "host" => "--target-host".into(),
                "password" => "--password-file".into(),
                "user_data" => "--user-data-file".into(),
                _ => format!("--{}", k.replace('_', "-")),
            };
            let value = if provider == "vm"
                && method == "create"
                && CPU_FEATURES.contains(&k.as_str())
                && a.0
                    .iter()
                    .position(|v| v == &flag)
                    .and_then(|i| a.0.get(i + 1))
                    .is_some_and(|s| !s.starts_with("--"))
            {
                Some(typed(&a.need(&flag)?, k, p)?)
            } else if p.text("type") == "bool" {
                if a.flag(&flag) {
                    Some(V::Bool(true))
                } else if a.flag(&format!("--no-{}", &flag[2..])) {
                    Some(V::Bool(false))
                } else {
                    None
                }
            } else if let Some(s) = a.opt(&flag)? {
                Some(if matches!(k.as_str(), "password" | "user_data") {
                    file(&s)?
                } else {
                    typed(&s, k, p)?
                })
            } else {
                None
            };
            if let Some(v) = value {
                body.put(k, v)?
            }
            if p.at("required") == &V::Bool(true) && body.get(k).is_none() {
                return Err(format!("missing {flag}").into());
            }
        }
        if provider == "vm"
            && method == "create"
            && ["url", "file", "image"]
                .iter()
                .filter(|k| body.get(k).is_some())
                .count()
                != 1
        {
            return Err("choose one of --url, --file or --image".into());
        }
        let destructive = match method.as_str() {
            "power_off" | "reboot" => Some(node.as_deref().unwrap_or("local").to_string()),
            "network_delete" | "firewall_delete" => Some(body.text("name").into()),
            "public_remove" => Some(body.text("address").into()),
            "port_delete" => Some(body.at("port").json()),
            "host_remove" | "host_replace" => Some(body.text("host").into()),
            "device_drain" => Some(body.text("device").into()),
            "delete" if provider == "fw" => Some(body.text("name").into()),
            "delete" if direct => None,
            _ => spec
                .at("confirm_typed")
                .as_str()
                .map(|k| body.text(k).to_string()),
        };
        if let Some(confirm) = destructive {
            if node.is_none() && provider == "vm" && !direct {
                return Err("choose --node for deletion".into());
            }
            if !opts.dry && a.need("--confirm")? != confirm {
                return Err("confirmation mismatch".into());
            }
        }
        a.done()?;
        if opts.wait.is_some() && kind != "job" {
            return Err("wait options require a job".into());
        }
        if opts.dry && kind == "read" {
            return Err("--dry-run requires a write".into());
        }
        Ok(Self {
            provider,
            method,
            body,
            kind,
            node,
            console,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sizes() {
        assert_eq!(size("8GiB", true).unwrap(), 8192);
        assert_eq!(size("1KiB", false).unwrap(), 1024);
        for bad in ["12MB", "0", "3KiB", "18446744073709551615TiB", "-4"] {
            assert!(size(bad, true).is_err())
        }
    }
    #[test]
    fn guest_clock_mhz() {
        let vm = descriptor("vm").unwrap();
        let spec = vm.at("methods").at("create").at("params").at("tsc_hz");
        let hz = |s| typed(s, "tsc_hz", spec);
        for (mhz, expected) in [
            ("2600", 2_600_000_000),
            ("2600.04", 2_600_040_000),
            ("10.000001", 10_000_001),
            ("100000", 100_000_000_000),
        ] {
            assert_eq!(hz(mhz).unwrap().as_u64(), Some(expected));
        }
        for bad in [
            "",
            "-1",
            "10",
            "0",
            "1e3",
            "2600.",
            "2.5.0",
            "2600.0000001",
            "100000.000001",
            "18446744073709551615",
        ] {
            assert!(hz(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn descriptors() {
        for name in ["system", "vm", "cluster", "nbs", "vnet", "fw"] {
            assert_eq!(descriptor(name).unwrap().text("provider"), name)
        }
    }
}
