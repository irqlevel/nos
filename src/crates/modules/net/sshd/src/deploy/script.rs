//! A bounded, line-oriented script. Parse and expand the whole plan before
//! the first command. Values are single words, never parsed as directives.
use super::*;
use plan::{Op, Plan, Step};
use values::Values;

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
        let files = source::load(file, source)?;
        let compile = |hosts: &[Node]| plan::compile(&files, &params, hosts, None).map_err(|e| e.at(file.into()));
        let mut plan = compile(&[])?;
        if !dry { plan.check_files()?; }
        if !dry && !plan.hosts.is_empty() && source::uses(&files, ".ip}") {
            self.addresses(&mut plan.hosts, None, false).map_err(|e| e.at(format!("{} preflight", file)))?;
            // Resolve variables from the checked addresses without re-reading inventory.
            plan = compile(&plan.hosts)?;
        }
        self.execute_plan("script", &files, plan, dry)
    }

    fn evaluate(&mut self, hosts: &[Node], step: &Step, values: &mut Values, status: u32) -> Outcome<String> {
        let cmd = values.render(&step.command, None)?;
        match step.op {
            Op::Let(slot) => {
                let value = if let Some(input) = step.input {
                    values::extract(values.get(input)?, &cmd)?
                } else if step.command.starts_with("run ") {
                    self.step(hosts, step.node, &cmd)?
                } else { cmd };
                values.put(slot, value)?;
                Ok(String::new())
            }
            Op::If { test: mode, .. } | Op::Assert(mode) => {
                // Use the parsed test kind even when an operand expands
                // to the literal word "run" or "not".
                let rest = split(&cmd).1;
                let test = if mode.negative { split(rest).1 } else { rest };
                let result = if let Some(input) = step.input {
                    if values::predicate(values.get(input)?, test) { Ok(String::new()) }
                    else { Err(Failure::status(1, "output did not match".into())) }
                } else if mode.shell {
                    self.step(hosts, step.node, test)
                } else {
                    compare(test, status)
                };
                match result {
                    Ok(_) if mode.negative => Err(Failure::status(1, "negated test matched".into())),
                    Err(e) if mode.negative && e.test_result => Ok(String::new()),
                    other => other,
                }
            }
            Op::Run => self.step(hosts, step.node, &cmd),
            _ => Err("unexpected control instruction".into()),
        }
    }

    /// One recipe is one rollback scope. Only steps whose task returned
    /// success can own an undo. A function's on_error handlers expire on
    /// normal return. A failed cleanup never hides the original exit code.
    pub(super) fn execute_plan(&mut self, name: &str, files: &[source::File], plan: Plan, dry: bool) -> Outcome<String> {
        let hosts = &plan.hosts;
        let mut values = Values::new(plan.slots.len());
        let mut completed: Vec<(&Step, &str)> = Vec::new();
        let mut retained = Vec::new();
        let mut last: Option<Failure> = None;
        let location = |s: &Step| {
            let host = hosts.get(s.node).map_or("local", |n| n.name.as_str());
            format!("{}:{} [{}]", files[s.file].path, s.line, host)
        };
        let mut pc = 0;
        while let Some(step) = plan.steps.get(pc) {
            let i = pc;
            pc += 1;
            if let Op::Leave(id) = step.op {
                completed.retain(|(s, _)| !matches!(s.op, Op::OnError(n) if n == id));
                continue;
            }
            let at = location(step);
            let show = |s: &str| values.render(s, Some(&plan.slots)).unwrap_or_else(|_| "<expression>".into());
            let text = show(&step.command);
            let shown = match step.op {
                Op::Let(slot) => format!("let {} = {}", plan.slots[slot], text),
                Op::OnError(_) => format!("on_error {}", text),
                _ => text,
            };
            if dry || !matches!(step.op, Op::Else { .. } | Op::End) {
                self.write(format!("{} {}\n", at, shown).as_bytes());
            }
            if dry {
                if let Some(undo) = &step.undo {
                    self.write(format!("{} undo on failure: {}\n", at, show(undo)).as_bytes());
                }
                continue;
            }

            let hidden = step.command.contains('\x01') || matches!(step.op, Op::Let(_));
            let result = if self.closed() {
                Err(Failure::from("session closed"))
            } else {
                match step.op {
                    Op::Run | Op::Let(_) | Op::Assert(_) | Op::If { .. } => {
                        let outcome = self.evaluate(hosts, step, &mut values, last.as_ref().map_or(0, |e| e.code))
                            .map_err(|mut e| {
                                if hidden && e.test_result { e.message = "captured output hidden".into(); }
                                e
                            });
                        if let Op::If { otherwise, .. } = step.op {
                            match outcome {
                                Ok(_) => { last = None; continue; }
                                Err(e) if e.test_result => {
                                    last = Some(e.at(format!("{} ({})", at, shown)));
                                    pc = otherwise;
                                    continue;
                                }
                                Err(e) => Err(e),
                            }
                        } else { outcome }
                    }
                    Op::OnError(_) => {
                        completed.push((step, &step.command));
                        continue;
                    }
                    Op::Else { end } => { pc = end; continue; }
                    Op::End | Op::Leave(_) => continue,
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
                    if !hidden { self.write(out.as_bytes()); }
                    if let Some(undo) = &step.undo {
                        completed.push((step, undo));
                    } else if matches!(step.op, Op::Run) {
                        retained.push(step);
                    }
                }
                Err(error) => {
                    let number = |list: &[Step]| list.iter().filter(|s| !matches!(s.op, Op::Else { .. } | Op::End | Op::Leave(_))).count();
                    let mut failure = error.at(format!("{} step {}/{} ({})", at, number(&plan.steps[..=i]),
                        number(&plan.steps), shown));
                    failure.report(self, name);
                    for (done, undo) in completed.into_iter().rev() {
                        let label = format!("rollback {} {}", location(done),
                            values.render(undo, Some(&plan.slots)).unwrap_or_else(|_| "<expression>".into()));
                        let result = values.render(undo, None).and_then(|cmd| self.step(hosts, done.node, &cmd));
                        match result {
                            Ok(_) => self.write(format!("{}: OK\n", label).as_bytes()),
                            Err(e) => {
                                let why = if undo.contains('\x01') { "captured output hidden" } else { &e.message };
                                self.write_error(&format!("{}: failed (exit {}): {}\n", label, e.code, why));
                            }
                        }
                    }
                    for done in retained {
                        let cmd = values.render(&done.command, Some(&plan.slots)).unwrap_or_else(|_| "<expression>".into());
                        self.write_error(&format!("review {} {} (no automatic undo)\n", location(done), cmd));
                    }
                    return Err(failure);
                }
            }
        }
        Ok(if dry { "preview only\n" } else { "done\n" }.into())
    }

    pub(super) fn step(&mut self, hosts: &[Node], index: usize, cmd: &str) -> Outcome<String> {
        if index == 0 { return steps::local(cmd); }
        steps::validate(cmd)?;
        let n = hosts.get(index).ok_or("no such host")?;
        let (addr, key) = n.target.as_ref().ok_or("not a peer")?;
        let nic = n.via.as_deref().unwrap_or(if *addr.ip() == n.ip { hosts[0].nic.as_str() } else { "" });
        self.remote(nic, *addr, key, &format!("setup step {}", cmd))
    }
}
