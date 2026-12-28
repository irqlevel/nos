//! A bounded, line-oriented script. Parse and expand the whole plan before
//! the first command. Values are single words, never parsed as directives.
use super::*;
use plan::{Op, Plan, Step};

/// Only operands can read the previous status. Never substitute command
/// output into a script or parse an expanded value as a directive.
fn compare(test: &str, status: u32) -> Outcome<String> {
    let (left, tail) = split(test);
    let (op, right) = split(tail);
    let code = status.to_string();
    let left = if left == "$?" { &code } else { left };
    let right = if right == "$?" { &code } else { right };
    if (left == right) == (op == "==") {
        Ok(String::new())
    } else {
        Err(Failure::status(1, "comparison was false".into()))
    }
}

pub(super) fn subnet(s: &str) -> bool {
    let Some((ip, prefix)) = s.split_once('/') else { return false };
    let (Ok(ip), Ok(p @ 1..=30)) = (ip.parse::<Ipv4Addr>(), prefix.parse::<u32>()) else { return false };
    u32::from(ip) & (u32::MAX >> p) == 0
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
        let compile = |hosts: &[Node]| plan::compile(&source, &params, hosts, None).map_err(|e| e.at(file.into()));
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
        let mut last: Option<Failure> = None;
        let mut pc = 0;
        while let Some(step) = plan.steps.get(pc) {
            let i = pc;
            pc += 1;
            let label = hosts.get(step.node).map_or("local", |n| n.name.as_str());
            let location = format!("{}:{} [{}]", path, step.line, label);
            if dry || !matches!(step.op, Op::Else { .. } | Op::End) {
                self.write(format!("{} {}\n", location, step.command).as_bytes());
            }
            if dry {
                if let Some(undo) = &step.undo {
                    self.write(format!("{} undo on failure: {}\n", location, undo).as_bytes());
                }
                continue;
            }

            let result = if self.closed() {
                Err(Failure::from("session closed"))
            } else {
                match step.op {
                    Op::Run => self.step(hosts, step.node, &step.command),
                    Op::If { otherwise, comparison } => {
                        let (_, test) = split(&step.command);
                        let outcome = if comparison {
                            compare(test, last.as_ref().map_or(0, |error| error.code))
                        } else {
                            self.step(hosts, step.node, test)
                        };
                        match outcome {
                            Ok(_) => { last = None; continue; }
                            Err(e) if e.test_result => {
                                last = Some(e.at(format!("{} ({})", location, step.command)));
                                pc = otherwise;
                                continue;
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Op::Else { end } => { pc = end; continue; }
                    Op::End => continue,
                    Op::Exit(code) => match code {
                        Some(0) => break,
                        Some(n) => Err(Failure::new(u32::from(n), "explicit exit".into())),
                        None => match last.take() {
                            Some(error) => Err(error),
                            None => break,
                        },
                    },
                }
            };
            match result {
                Ok(out) => {
                    last = None;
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
                    let number = |list: &[Step]| list.iter().filter(|s| !matches!(s.op, Op::Else { .. } | Op::End)).count();
                    let mut failure = error.at(format!("{} step {}/{} ({})", location, number(&plan.steps[..=i]),
                        number(&plan.steps), step.command));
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
