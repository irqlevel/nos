//! A bounded, line-oriented script. Parse and expand the whole plan before
//! the first command. Values are single words, never parsed as directives.
use super::*;

struct Step {
    line: usize,
    node: usize,
    command: String,
}

pub(super) struct Plan {
    pub hosts: Vec<Node>,
    steps: Vec<Step>,
}

fn expand(line: &str, vars: &[(&str, &str)], node: Option<&Node>, slot: usize) -> Outcome<String> {
    let mut rest = line;
    let mut out = String::new();
    while let Some((before, after)) = rest.split_once("${") {
        out.push_str(before);
        let (key, tail) = after.split_once('}').ok_or("unfinished variable")?;
        match (key, node) {
            ("host", Some(n)) => out.push_str(&n.name),
            ("nic", Some(n)) => out.push_str(&n.nic),
            ("ip", Some(n)) if n.ip.is_unspecified() => out.push_str("<pending-ip>"),
            ("ip", Some(n)) => out.push_str(&n.ip.to_string()),
            ("disk", Some(n)) => out.push_str(n.disks.get(slot).map(String::as_str).ok_or_else(|| format!("{}: missing disk ID", n.name))?),
            _ => {
                out.push_str(vars.iter().find(|(k, _)| *k == key).ok_or_else(|| format!("unknown variable {}", key))?.1)
            }
        }
        if out.len() > 1023 {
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

pub(super) fn plan(source: &str, args: &[&str], supplied: &[Node]) -> Outcome<Plan> {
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
        if text.len() > 1023 || !text.bytes().all(|c| (32..127).contains(&c)) {
            return Err(format!("line {}: expected printable ASCII, at most 1023 bytes", line).into());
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
                    return Err(format!("line {}: invalid argument {}", line, field).into());
                }
                vars.push((key, val));
            }
            continue;
        }
        if args.len() != vars.len() {
            return Err("unexpected arguments".into());
        }
        if text == "hosts" && steps.is_empty() && hosts.is_empty() {
            hosts = if supplied.is_empty() { inventory()? } else { supplied.to_vec() };
            continue;
        }
        let (selector, command) = if op == "on" { split(rest) } else { ("local", text) };
        if op == "on" && hosts.is_empty() {
            return Err(format!("line {}: use hosts first", line).into());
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
            let copies = if command == "disk ${disk} confirm" {
                node.map_or(0, |n| n.disks.len())
            } else { 1 };
            for slot in 0..copies {
                let command = expand(command, &vars, node, slot).map_err(|e| e.at(format!("line {}", line)))?;
                steps::validate(&command, index).map_err(|e| e.at(format!("line {}", line)))?;
                size += command.len();
                if command.len() > 1023 || steps.len() >= 256 || size > 65536 {
                    return Err("script too large".into());
                }
                steps.push(Step { line, node: index, command });
            }
        }
        if !matched && selector != "peers" {
            return Err(format!("line {}: unknown host {}", line, selector).into());
        }
    }
    if steps.is_empty() {
        if source.contains("disk ${disk}") { return Err("missing disk ID".into()); }
        return Err("empty script".into());
    }
    Ok(Plan { hosts, steps })
}

static RUNNING: AtomicBool = AtomicBool::new(false);
pub(super) struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

pub(super) fn guard() -> Outcome<Guard> {
    if RUNNING.swap(true, Ordering::Acquire) { return Err("another script is running".into()); }
    Ok(Guard)
}

impl Runner<'_> {
    pub(super) fn script(&mut self, _kind: &str, args: &str) -> Outcome<String> {
        let (first, rest) = split(args);
        let dry = first == "--dry-run";
        let (file, args) = if dry { split(rest) } else { (first, rest) };
        if !file.starts_with('/') { return Err(SCRIPT.into()); }
        let _guard = guard()?;
        let source = read(file)?;
        if let Some(kind) = source.lines().map(str::trim).find(|s| !s.is_empty() && !s.starts_with('#'))
            .and_then(|s| s.strip_prefix("config ")).and_then(|s| s.strip_suffix(".toml"))
        {
            return self.config_script(kind, file, &source, args, dry);
        }
        let mut plan = plan(&source, &args.split_whitespace().collect::<Vec<_>>(), &[]).map_err(|e| e.at(file.into()))?;
        if !dry && !plan.hosts.is_empty() {
            self.addresses(&mut plan.hosts, false, false)?;
            // Resolve variables from the checked addresses without re-reading inventory.
            plan = script::plan(&source, &args.split_whitespace().collect::<Vec<_>>(), &plan.hosts)?;
        }
        self.execute_plan(file, plan, dry)
    }

    pub(super) fn execute_plan(&mut self, path: &str, plan: Plan, dry: bool) -> Outcome<String> {
        let hosts = &plan.hosts;
        for step in plan.steps {
            let label = hosts.get(step.node).map_or("local", |n| n.name.as_str());
            self.write(format!("{}:{} [{}] {}\n", path, step.line, label, step.command).as_bytes());
            if dry {
                continue;
            }
            if self.closed() {
                return Err("session closed".into());
            }
            let out = self
                .step(hosts, step.node, &step.command)
                .map_err(|e| e.at(format!("{}:{} [{}]", path, step.line, label)))?;
            self.write(out.as_bytes());
        }
        Ok(if dry { "preview only\n" } else { "done\n" }.into())
    }

    pub(super) fn step(&mut self, hosts: &[Node], index: usize, cmd: &str) -> Outcome<String> {
        if index == 0 {
            return steps::local(cmd);
        }
        let n = &hosts[index];
        let (addr, key) = n.target.as_ref().ok_or("not a peer")?;
        let nic = n.via.as_deref().unwrap_or(if *addr.ip() == n.ip { hosts[0].nic.as_str() } else { "" });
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
