//! Deployment operations with exit codes and explicit postconditions.
use super::*;
use kcore::system;

pub(super) fn device(id: &str) -> bool {
    id.len() > 5
        && id.len() < 200
        && (id.starts_with("part:") || id.starts_with("disk:"))
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
}

pub(super) fn validate(cmd: &str, index: usize) -> Outcome<()> {
    let (op, rest) = split(cmd);
    let args: Vec<_> = rest.split_whitespace().collect();
    match (op, args.as_slice()) {
        ("run", _) | ("expect", _) => {
            let line = if op == "expect" {
                rest.split_once(" | ").filter(|(s, _)| !s.trim().is_empty()).ok_or("expect <text> | <command>")?.1
            } else {
                rest
            };
            let (command, args) = split(line);
            if command.is_empty()
                || (command == "sshd" && split(args).0 == "stop")
                || matches!(command, "script" | "setup" | "ssh" | "rc" | "rmmod" | "reboot" | "shutdown" | "poweroff")
            {
                return Err("missing or recursive command".into());
            }
        }
        ("module", [m]) if name(m) => (),
        ("ipc", [host, nic]) if name(host) && name(nic) => (),
        ("check", [nic, ip]) if name(nic) && ip.parse::<Ipv4Addr>().is_ok() => (),
        ("join", []) if index != 0 => (),
        ("group", ["cluster" | "vnet" | "nbs", group]) if name(group) => (),
        ("add", ["vnet" | "nbs", host]) if name(host) => (),
        ("group", ["nbs", group, "yes" | "no"]) if name(group) => (),
        ("network", [net, ip]) if name(net) && script::subnet(ip) => (),
        ("network", [net, ip, mtu, "yes" | "no"]) if name(net) && script::subnet(ip)
            && matches!(mtu.parse::<u16>(), Ok(576..=1440)) => (),
        ("disk", [id, "confirm"]) if device(id) => (),
        ("panel" | "panel-files", []) => (),
        _ => return Err(format!("invalid step '{}'", op).into()),
    }
    Ok(())
}

pub(super) fn shell(line: &str) -> Outcome<String> {
    let mut bytes = Vec::new();
    let mut overflow = false;
    let code = kcore::cmd::dispatch(line, &mut |data| {
        if bytes.len() + data.len() > 65536 {
            overflow = true;
        } else {
            bytes.extend_from_slice(data);
        }
    });
    if overflow {
        return Err(Failure::new(code.max(1), "command output too long".into()));
    }
    let out = String::from_utf8_lossy(&bytes).into_owned();
    if code != 0 {
        return Err(Failure::status(code, out.trim().into()));
    }
    Ok(out)
}

pub(super) fn expect(out: String, text: &str) -> Outcome<String> {
    if out.contains(text) {
        Ok(out)
    } else {
        Err(Failure::status(1, format!("expected '{}', got {}", text, out.trim())))
    }
}

/// Only arm a restore when the operation actually changed a setting.
/// In particular, reapplying a matching configuration returns the group's
/// status or the existing network row. Neither response arms an undo.
pub(super) fn compensation(cmd: &str, out: &str) -> Option<String> {
    let (op, args) = split(cmd);
    let (name, _) = split(args);
    match op {
        "group" if name == "nbs" && out.starts_with("nbs: traffic encryption off") =>
            Some("run nbs encrypt yes".into()),
        "network" if out.starts_with(&format!("vnet: network {} (", name)) && out.contains(") encryption off") =>
            Some(format!("run vnet encrypt {} yes", name)),
        _ => None,
    }
}

/// A script may leave persistent state, including successful work that
/// cannot safely be reversed (member removal permanently retires a key).
pub(super) fn needs_review(cmd: &str, out: &str) -> bool {
    match split(cmd).0 {
        "module" | "ipc" | "panel" | "disk" | "run" => true,
        "group" => out.contains(" made") || out.starts_with("nbs: traffic encryption "),
        "network" => out.starts_with("vnet: network "),
        "join" => out.contains(" joined as node "),
        "add" => !out.contains("already joined"),
        _ => false,
    }
}

fn persist(line: &str) -> Outcome<()> {
    if fs::size("/etc/rc").is_ok() && read("/etc/rc")?.lines().any(|s| s.trim() == line) {
        return Ok(());
    }
    expect(shell(&format!("rc add {}", line))?, "rc: added to /etc/rc:")?;
    Ok(())
}

fn module(m: &str) -> Outcome<String> {
    let path = format!("/lib/modules/{}.ko", m);
    if !system::modules(128).ok_or("cannot list modules")?.iter().any(|info| system::name_of(&info.name) == m) {
        let mut reply = Vec::new();
        let result = system::load_module(&path, "", &mut |data| {
            if reply.len() + data.len() <= 4096 {
                reply.extend_from_slice(data);
            }
        });
        if !matches!(result, system::ModuleOutcome::Done) {
            return Err(format!("cannot load {}: {}", path, String::from_utf8_lossy(&reply)).into());
        }
    }
    persist(&format!("insmod {}", path))?;
    Ok(format!("{} loaded\n", m))
}

pub(super) fn member(list: &str, kind: &str, host: &str) -> bool {
    list.lines().any(|line| {
        let mut words = line.split_whitespace();
        words.next() == Some(host) && words.next() == Some(kind)
    })
}

fn group(service: &str, group: &str, encryption: Option<&str>) -> Outcome<String> {
    let state = shell(service)?;
    let prefix = format!("{}: {} ", service, group);
    if state.starts_with(&prefix) && state.contains(" -- ") {
        if let Some(value) = encryption {
            let mode = if value == "yes" { "on" } else { "off" };
            if !state.contains(&format!("traffic encryption {}", mode)) {
                return shell(&format!("nbs encrypt {}", value));
            }
        }
        return Ok(state);
    }
    if state.contains(" -- member ") || state.contains(" -- node ") {
        return Err(format!("{} already belongs to another group", service).into());
    }
    let option = encryption.map(|v| format!(" encrypt={}", v)).unwrap_or_default();
    let out = shell(&format!("{} init {}{}", service, group, option))?;
    expect(
        out,
        &match service {
            "cluster" => format!("cluster: {} made,", group),
            "nbs" => format!("NBS cluster {} made", group),
            _ => format!("vnet: {} made", group),
        },
    )
}

fn panel() -> Outcome<String> {
    expect(shell("hv on")?, "turned on for cpu")?;
    persist("hv on")?;
    module("api")?;
    if !shell("api")?.contains("api: serving port ") {
        expect(shell("api start")?, "api: serving port ")?;
    }
    persist("api start")?;
    let out = shell("api panel create")?;
    if !out.contains("api: the panel's VM is being made: job ") && !out.contains("api: the panel's VM is there") {
        return Err(out.into());
    }
    persist("api panel create")?;
    Ok(out)
}

pub(super) fn local(cmd: &str) -> Outcome<String> {
    validate(cmd, 0)?;
    let (op, rest) = split(cmd);
    let (a, b) = split(rest);
    match op {
        "run" => shell(rest),
        "expect" => {
            let (text, line) = rest.split_once(" | ").ok_or("missing command")?;
            expect(shell(line)?, text)
        }
        "check" => {
            let nic = Nic::find(a).ok_or("no such interface")?;
            if nic.ip() == 0 || Ipv4Addr::from(nic.ip()).to_string() != b {
                return Err(format!("{} does not have {}", a, b).into());
            }
            Ok("address verified\n".into())
        }
        "module" => module(a),
        "ipc" => {
            if fs::size("/etc/ipc/hosts.toml").is_err() {
                expect(shell(&format!("ipcnet init {} nic={}", a, b))?, " in cluster ")?;
            }
            if !shell("ipcnet")?.contains(" -- serving ") {
                expect(shell("ipcnet start")?, "ipcnet: serving")?;
            }
            let state = expect(shell("ipcnet")?, &format!("ipcnet: {} in cluster ", a))?;
            expect(state, &format!(", on {} port ", b))?;
            persist("ipcnet start")?;
            Ok(format!("{} serving on {}\n", a, b))
        }
        "group" => {
            let (group_name, mode) = split(b);
            group(a, group_name, (!mode.is_empty()).then_some(mode))
        }
        "add" => {
            let members = shell(&format!("{} hosts", a))?;
            if member(&members, "member", b) {
                return Ok(format!("{} already joined\n", b));
            }
            expect(shell(&format!("{} host add {}", a, b))?, &format!("{} is member ", b))
        }
        "network" => {
            let (subnet, options) = split(b);
            let (mtu, encryption) = if options.is_empty() { ("1400", "yes") } else { split(options) };
            for line in shell("vnet list")?.lines() {
                let mut words = line.split_whitespace();
                if words.next() == Some(a) && words.next().is_some_and(|s| s.parse::<u32>().is_ok()) {
                    if words.next() != Some(subnet) || words.next() != Some("mtu") || words.next() != Some(mtu) {
                        return Err(format!("{}: network already exists with different subnet or MTU", a).into());
                    }
                    let desired = if encryption == "yes" { "sealed" } else { "plain" };
                    if !options.is_empty() && words.last() != Some(desired) {
                        return shell(&format!("vnet encrypt {} {}", a, encryption));
                    }
                    return Ok(format!("{}\n", line));
                }
            }
            expect(shell(&format!("vnet create {} {} mtu={} encrypt={}", a, subnet, mtu, encryption))?,
                   &format!("network {} (", a))
        }
        "disk" => expect(shell(&format!("nbs devices add {}", a))?, " in the metadata"),
        "panel-files" => {
            for path in ["/etc/api/panel.pass", "/lib/panel/bundle"] {
                if fs::size(path).unwrap_or(0) == 0 {
                    return Err(format!("missing {}, see docs/deploy.md", path).into());
                }
            }
            Ok("panel files ready\n".into())
        }
        "panel" => panel(),
        _ => Err("invalid step".into()),
    }
}
