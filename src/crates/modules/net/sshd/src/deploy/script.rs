//! A bounded, line-oriented script. Parse and expand the whole plan before
//! the first command. Values are single words, never parsed as directives.
use super::*;

struct Step {
    line: usize,
    node: usize,
    command: String,
}

struct Plan {
    hosts: Vec<Node>,
    steps: Vec<Step>,
}

fn expand(line: &str, vars: &[(&str, &str)], node: Option<&Node>) -> Outcome<String> {
    let mut rest = line;
    let mut out = String::new();
    while let Some((before, after)) = rest.split_once("${") {
        out.push_str(before);
        let (key, tail) = after.split_once('}').ok_or("unfinished variable")?;
        match (key, node) {
            ("host", Some(n)) => out.push_str(&n.name),
            ("nic", Some(n)) => out.push_str(&n.nic),
            ("ip", Some(n)) => out.push_str(&n.ip.to_string()),
            ("disk", Some(n)) => out.push_str(n.disk.as_deref().ok_or_else(|| format!("{}: missing disk ID", n.name))?),
            _ => {
                out.push_str(vars.iter().find(|(k, _)| *k == key).ok_or_else(|| format!("unknown variable {}", key))?.1)
            }
        }
        if out.len() > 1024 {
            return Err("line too long".into());
        }
        rest = tail;
    }
    out.push_str(rest);
    Ok(out)
}

pub(super) fn subnet(s: &str) -> bool {
    let Some((ip, prefix)) = s.split_once('/') else { return false };
    let (Ok(ip), Ok(p @ 1..=30)) = (ip.parse::<Ipv4Addr>(), prefix.parse::<u32>()) else { return false };
    u32::from(ip) & (u32::MAX >> p) == 0
}

fn plan(source: &str, args: &[&str]) -> Outcome<Plan> {
    let mut vars = Vec::new();
    let mut hosts = Vec::new();
    let mut steps = Vec::new();
    let mut size = 0;
    for (i, text) in source.lines().enumerate() {
        let line = i + 1;
        let text = text.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        if text.len() > 1024 || !text.bytes().all(|c| (32..127).contains(&c)) {
            return Err(format!("line {}: expected printable ASCII, at most 1024 bytes", line));
        }
        let (op, rest) = split(text);
        if op == "args" && vars.is_empty() && steps.is_empty() {
            for field in rest.split_whitespace() {
                let (key, ty) = field.split_once(':').unwrap_or((field, "word"));
                let &val = args.get(vars.len()).ok_or_else(|| format!("expected {}", rest))?;
                let valid = match ty {
                    "name" => name(val),
                    "subnet" => subnet(val),
                    "confirm" => val == "confirm",
                    "word" => {
                        val.len() <= 255 && val.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-:/".contains(&c))
                    }
                    _ => false,
                };
                if !valid
                    || !name(key)
                    || matches!(key, "host" | "nic" | "ip" | "disk")
                    || vars.iter().any(|(k, _)| *k == key)
                {
                    return Err(format!("line {}: invalid argument {}", line, field));
                }
                vars.push((key, val));
            }
            continue;
        }
        if args.len() != vars.len() {
            return Err("unexpected arguments".into());
        }
        if text == "hosts" && steps.is_empty() && hosts.is_empty() {
            hosts = inventory()?;
            continue;
        }
        let (selector, command) = if op == "on" { split(rest) } else { ("local", text) };
        if op == "on" && hosts.is_empty() {
            return Err(format!("line {}: use hosts first", line));
        }
        let mut matched = false;
        for index in 0..hosts.len().max(1) {
            let node = hosts.get(index);
            let take = match selector {
                "local" => index == 0,
                "all" => true,
                "peers" => index > 0,
                _ => node.is_some_and(|n| n.name == selector),
            };
            if !take {
                continue;
            }
            matched = true;
            let command = expand(command, &vars, node).map_err(|e| format!("line {}: {}", line, e))?;
            steps::validate(&command, index).map_err(|e| format!("line {}: {}", line, e))?;
            size += command.len();
            if command.len() > 1024 || steps.len() >= 256 || size > 65536 {
                return Err("script too large".into());
            }
            steps.push(Step { line, node: index, command });
        }
        if !matched && selector != "peers" {
            return Err(format!("line {}: unknown host {}", line, selector));
        }
    }
    if steps.is_empty() {
        return Err("empty script".into());
    }
    Ok(Plan { hosts, steps })
}

static RUNNING: AtomicBool = AtomicBool::new(false);
struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

impl Runner<'_> {
    pub(super) fn script(&mut self, kind: &str, args: &str) -> Outcome<String> {
        let (first, rest) = split(args);
        let dry = first == "--dry-run";
        let (file, args) = if dry { split(rest) } else { (first, rest) };
        let path = match kind {
            "setup" if matches!(file, "cluster" | "vnet" | "nbs" | "panel" | "disks") => {
                format!("/etc/setup/{}.nos", file)
            }
            "setup" if file.is_empty() => return Ok(format!("{}\n{}\n{}\nInventory: {}\n", SETUP, SCRIPT, SSH, HOSTS)),
            "setup" => return Err(SETUP.into()),
            _ if file.starts_with('/') => file.into(),
            _ => return Err(SCRIPT.into()),
        };
        if RUNNING.swap(true, Ordering::Acquire) {
            return Err("another script is running".into());
        }
        let _guard = Guard;
        let plan = plan(&read(&path)?, &args.split_whitespace().collect::<Vec<_>>())
            .map_err(|e| format!("{}: {}", path, e))?;
        let hosts = &plan.hosts;
        if !dry {
            // Check every SSH login, host pin and underlay address before
            // changing anything, even when a later step uses the last host.
            for (i, n) in hosts.iter().enumerate() {
                let cmd = format!("check {} {}", n.nic, n.ip);
                self.step(hosts, i, &cmd)
                    .and_then(|s| steps::expect(s, "address verified"))
                    .map_err(|e| format!("{}: {}", n.name, e))?;
            }
        }
        for step in plan.steps {
            let label = hosts.get(step.node).map_or("local", |n| n.name.as_str());
            self.io.write(format!("{}:{} [{}] {}\n", path, step.line, label, step.command).as_bytes());
            if dry {
                continue;
            }
            if !self.io.idle(1) {
                return Err("session closed".into());
            }
            let out = self
                .step(hosts, step.node, &step.command)
                .map_err(|e| format!("{}:{} [{}] {}", path, step.line, label, e))?;
            self.io.write(out.as_bytes());
        }
        Ok(if dry { "preview only\n" } else { "done\n" }.into())
    }

    fn step(&mut self, hosts: &[Node], index: usize, cmd: &str) -> Outcome<String> {
        if index == 0 {
            return steps::local(cmd);
        }
        let n = &hosts[index];
        let (addr, key) = n.target.as_ref().ok_or("not a peer")?;
        let nic = if *addr.ip() == n.ip { hosts[0].nic.as_str() } else { "eth0" };
        if cmd.starts_with("add ") {
            return steps::local(cmd);
        }
        if cmd == "join" {
            let members = steps::shell("cluster hosts")?;
            if steps::member(&members, "node", &n.name) {
                let status = self.remote(nic, *addr, key, "cluster")?;
                let local = steps::shell("cluster")?;
                let cluster = local.split_once(" -- node ").ok_or("local cluster not ready")?.0;
                return steps::expect(status, &format!("{} -- node ", cluster));
            }
            let id = self.remote(nic, *addr, key, "ipcnet id")?;
            let fingerprint = id
                .lines()
                .find(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or("no ipcnet identity")?;
            let invite = steps::shell(&format!("cluster invite {} {} {}", n.name, n.ip, fingerprint))?;
            let token = invite
                .split_once("cluster join nos1-")
                .map(|(_, v)| v.trim())
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or("cluster invitation failed, check cluster hosts")?;
            let joined = self
                .remote(nic, *addr, key, &format!("cluster join nos1-{}", token))
                .map_err(|_| String::from("join failed, check cluster hosts"))?;
            return steps::expect(joined, &format!("{} joined as node ", n.name));
        }
        self.remote(nic, *addr, key, &format!("setup step {}", cmd))
    }
}
