//! A bounded, line-oriented script. Parse and expand the whole plan before
//! the first command. Values are single words, never parsed as directives.
use super::*;

struct Step {
    line: usize,
    node: usize,
    command: String,
    undo: Option<String>,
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

/// Keep source positions through config expansion, including repeated
/// networks and hosts. Check the forward and undo commands before running.
pub(super) fn plan<'a>(lines: impl Iterator<Item = (usize, &'a str)>, args: &[&str], supplied: &[Node]) -> Outcome<Plan> {
    let mut has_disk = false;
    let mut vars = Vec::new();
    let mut hosts = Vec::new();
    let mut steps = Vec::new();
    let mut size = 0;
    for (i, text) in lines {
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
        let (command, undo) = if let Some(pair) = command.strip_prefix("do ") {
            let (action, undo) = pair.split_once(" undo ").ok_or_else(|| format!("line {}: expected do run ... undo run ...", line))?;
            if !action.starts_with("run ") || !undo.starts_with("run ") {
                return Err(format!("line {}: expected do run ... undo run ...", line).into());
            }
            (action, Some(undo))
        } else {
            (command, None)
        };
        has_disk |= command == "disk ${disk} confirm";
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
                let mut checked = |text: &str| -> Outcome<String> {
                    let cmd = expand(text, &vars, node, slot)?;
                    steps::validate(&cmd, index)?;
                    size += cmd.len();
                    if cmd.len() > 1023 || steps.len() >= 256 || size > 65536 {
                        return Err("script too large".into());
                    }
                    Ok(cmd)
                };
                let command = checked(command).map_err(|e| e.at(format!("line {}", line)))?;
                let undo = undo.map(checked).transpose().map_err(|e| e.at(format!("line {} undo", line)))?;
                steps.push(Step { line, node: index, command, undo });
            }
        }
        if !matched && selector != "peers" {
            return Err(format!("line {}: unknown host {}", line, selector).into());
        }
    }
    if steps.is_empty() {
        if has_disk { return Err("missing disk ID".into()); }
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
        let params = args.split_whitespace().collect::<Vec<_>>();
        let compile = |hosts: &[Node]| plan(source.lines().enumerate(), &params, hosts).map_err(|e| e.at(file.into()));
        let mut plan = compile(&[])?;
        if !dry && !plan.hosts.is_empty() {
            self.addresses(&mut plan.hosts, None, false).map_err(|e| e.at(format!("{} preflight", file)))?;
            // Resolve variables from the checked addresses without re-reading inventory.
            plan = compile(&plan.hosts)?;
        }
        self.execute_plan("script", file, plan, dry)
    }

    /// One recipe is one rollback scope. Only steps whose task returned
    /// success can own an undo. Never substitute an undo's status for the
    /// original failure, even if a remote node becomes unreachable.
    pub(super) fn execute_plan(&mut self, name: &str, path: &str, plan: Plan, dry: bool) -> Outcome<String> {
        let hosts = &plan.hosts;
        let mut completed: Vec<(&Step, String)> = Vec::new();
        let mut retained = Vec::new();
        for (i, step) in plan.steps.iter().enumerate() {
            let label = hosts.get(step.node).map_or("local", |n| n.name.as_str());
            let location = format!("{}:{} [{}]", path, step.line, label);
            self.write(format!("{} {}\n", location, step.command).as_bytes());
            if dry {
                if let Some(undo) = &step.undo {
                    self.write(format!("{} undo on failure: {}\n", location, undo).as_bytes());
                }
                continue;
            }

            let result = if self.closed() {
                Err(Failure::from("session closed"))
            } else {
                self.step(hosts, step.node, &step.command)
            };
            match result {
                Ok(out) => {
                    self.write(out.as_bytes());
                    if let Some(undo) = &step.undo {
                        completed.push((step, undo.clone()));
                    } else if let Some(undo) = steps::compensation(&step.command, &out) {
                        completed.push((step, undo));
                    } else if steps::needs_review(&step.command, &out) {
                        retained.push(step);
                    }
                }
                Err(error) => {
                    let mut failure = error.at(format!("{} step {}/{} ({})", location, i + 1, plan.steps.len(), step.command));
                    failure.report(self, name);
                    if let Some(id) = failure.invitation {
                        let revoke = format!("cluster revoke {} {}", label, id);
                        match steps::shell(&revoke) {
                            Ok(_) => self.write(format!("rollback [{}] {}: OK\n", hosts[0].name, revoke).as_bytes()),
                            Err(e) => self.write_error(&format!("rollback {}: failed (exit {}): {}\n", revoke, e.code, e.message)),
                        }
                    }
                    for (done, undo) in completed.into_iter().rev() {
                        let host = hosts.get(done.node).map_or("local", |n| n.name.as_str());
                        let label = format!("rollback {}:{} [{}] {}", path, done.line, host, undo);
                        match self.step(hosts, done.node, &undo) {
                            Ok(_) => self.write(format!("{}: OK\n", label).as_bytes()),
                            Err(e) => self.write_error(&format!("{}: failed (exit {}): {}\n", label, e.code, e.message)),
                        }
                    }
                    for done in retained {
                        let host = hosts.get(done.node).map_or("local", |n| n.name.as_str());
                        self.write_error(&format!("review {}:{} [{}] {} (no automatic undo)\n", path, done.line, host, done.command));
                    }
                    return Err(failure);
                }
            }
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
            let id = invite.split_once(", invitation ").and_then(|(_, tail)| split(tail).0.parse::<u64>().ok())
                .ok_or("cannot identify invitation, check cluster hosts")?;
            let join = invite.split_once("cluster join nos1-")
                .map(|(_, v)| v.trim())
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(|| Failure::from("missing token"))
                .and_then(|token| self.remote(nic, *addr, key, &format!("cluster join nos1-{}", token)));
            // A peer could echo the secret. Never copy a failed response
            // into a diagnostic, even for an unexpected successful reply.
            let code = match join {
                Ok(out) if out.contains(&format!("{} joined as node ", n.name)) => return Ok(out),
                Ok(_) => 1,
                Err(error) => error.code,
            };
            let mut error = Failure::new(code, format!("join failed from {} to {}, check ipcnet and cluster hosts",
                n.ip, hosts[0].ip));
            error.invitation = Some(id);
            return Err(error);
        }
        self.remote(nic, *addr, key, &format!("setup step {}", cmd))
    }
}
