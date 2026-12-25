//! Operations with explicit success checks. The native shell only has
//! an output stream. Use expect for ordinary commands with postconditions.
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
        ("network", [net, ip]) if name(net) && script::subnet(ip) => (),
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
        return Err("command output too long".into());
    }
    let out = String::from_utf8_lossy(&bytes).into_owned();
    if code != 0 {
        return Err(Failure { code, message: format!("exit {}: {}", code, out.trim()) });
    }
    Ok(out)
}

pub(super) fn expect(out: String, text: &str) -> Outcome<String> {
    if out.contains(text) {
        Ok(out)
    } else {
        Err(format!("expected '{}', got {}", text, out.trim()).into())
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

fn group(service: &str, group: &str) -> Outcome<String> {
    let state = shell(service)?;
    let prefix = format!("{}: {} ", service, group);
    if state.starts_with(&prefix) && state.contains(" -- ") {
        return Ok(state);
    }
    let out = shell(&format!("{} init {}", service, group))?;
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
        "group" => group(a, b),
        "add" => {
            let members = shell(&format!("{} hosts", a))?;
            if member(&members, "member", b) {
                return Ok(format!("{} already joined\n", b));
            }
            expect(shell(&format!("{} host add {}", a, b))?, &format!("{} is member ", b))
        }
        "network" => {
            for line in shell("vnet list")?.lines() {
                let mut words = line.split_whitespace();
                if words.next() == Some(a) && words.next().is_some_and(|s| s.parse::<u32>().is_ok()) {
                    if words.next() != Some(b) {
                        return Err("network has a different subnet".into());
                    }
                    return Ok(format!("{}\n", line));
                }
            }
            expect(shell(&format!("vnet create {} {} mtu=1400", a, b))?, &format!("network {} (", a))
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
