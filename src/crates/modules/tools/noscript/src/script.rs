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

static RUNNING: AtomicBool = AtomicBool::new(false);
pub struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

pub fn guard() -> Outcome<Guard> {
    if RUNNING.swap(true, Ordering::Acquire) { return Err("another script is running".into()); }
    Ok(Guard)
}

impl Runner<'_> {
    fn evaluate(&mut self, hosts: &[Node], step: &Step, values: &mut Values, status: u32) -> Outcome<String> {
        let cmd = values.render(&step.command, None)?;
        match step.op {
            Op::Let(slot) => {
                let value = if let Some(input) = step.input {
                    values::extract(values.get(input)?, &cmd)?
                } else if split(&step.command).0 == "ask" {
                    let answer = self.ask(&format!("{} ", split(&cmd).1))?;
                    if answer.is_empty() { "-".into() } else { answer }
                } else if split(&step.command).0 == "run" {
                    steps::run(hosts, &cmd)?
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
                    steps::run(hosts, test)
                } else {
                    compare(test, status)
                };
                match result {
                    Ok(_) if mode.negative => Err(Failure::status(1, "negated test matched".into())),
                    Err(e) if mode.negative && e.test_result => Ok(String::new()),
                    other => other,
                }
            }
            Op::Run => steps::run(hosts, &cmd),
            _ => Err("unexpected control instruction".into()),
        }
    }

    /// Commands fail fast unless the statement has an explicit status
    /// check. An inlined call can pass a failure to its caller's check.
    pub fn execute_plan(&mut self, name: &str, files: &[source::File], plan: Plan, dry: bool) -> Outcome<String> {
        let hosts = &plan.hosts;
        let mut values = Values::new(plan.slots.len());
        let mut caught = None;
        let mut last: Option<Failure> = None;
        let number = |list: &[Step]| list.iter().filter(|s| !matches!(s.op, Op::Else { .. } | Op::End)).count();
        let mut pc = 0;
        while let Some(step) = plan.steps.get(pc) {
            let i = pc;
            pc += 1;
            let host = steps::label(&step.command, hosts);
            let at = format!("{}:{} [{}]", files[step.file].path, step.line, host);
            let text = values.render(&step.command, Some(&plan.slots)).unwrap_or_else(|_| "<expression>".into());
            let shown = match step.op {
                Op::Print => format!("print {}", text),
                Op::Exec => format!("exec {}", text),
                Op::Let(slot) | Op::SaveCode(slot) => format!("let {} = {}", plan.slots[slot], text),
                _ => text,
            };
            if dry || (!plan.quiet && !matches!(step.op, Op::Else { .. } | Op::End | Op::Print)) {
                self.write(format!("{} {}\n", at, shown).as_bytes());
            }
            if dry { continue; }

            let hidden = step.command.contains('\x01') || matches!(step.op, Op::Let(_));
            let result = if self.closed() {
                Err(Failure::from("session closed"))
            } else {
                match step.op {
                    Op::Print => values.render(&step.command, None).map(|text| {
                        self.write(format!("{}\n", text).as_bytes());
                        String::new()
                    }),
                    Op::Exec => {
                        let outcome = values.render(&step.command, None).and_then(|line| {
                            let command = inventory::policy::Command::parse(&line)?;
                            self.forward(&command.bind(hosts)?)
                        });
                        if outcome.is_ok() { return outcome; }
                        outcome
                    }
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
                    Op::IfCode { otherwise, equal, code } => {
                        // Normal fall-through is success, even if a function
                        // ended with a false predicate or an empty loop.
                        last = caught.take();
                        let status = last.as_ref().map_or(0, |e| e.code);
                        if (status == code) != equal { pc = otherwise; }
                        continue;
                    }
                    Op::SaveCode(slot) => {
                        let status = last.as_ref().map_or(0, |e| e.code);
                        values.put(slot, status.to_string()).map(|_| String::new())
                    }
                    Op::Else { end } => { pc = end; continue; }
                    Op::End => continue,
                    Op::Exit(None) => match last.take() {
                        Some(error) => Err(error),
                        None => break,
                    },
                    Op::Exit(Some(0)) => break,
                    Op::Exit(Some(n)) => Err(Failure::new(u32::from(n), "explicit exit".into())),
                    Op::ExitSaved(slot) => match values.get(slot)?.parse::<u32>() {
                        Ok(0) => break,
                        Ok(n) => Err(Failure::new(n, "saved exit code".into())),
                        Err(_) => Err("invalid saved exit code".into()),
                    },
                }
            };
            match result {
                Ok(out) => {
                    if !matches!(step.op, Op::Print | Op::SaveCode(_)) { last = None; }
                    if !hidden { self.write(out.as_bytes()); }
                }
                Err(error) => {
                    let mut failure = error.at(format!("{} step {}/{} ({})", at, number(&plan.steps[..=i]),
                        number(&plan.steps), shown));
                    if let Some(check) = step.check.filter(|_| !self.closed()) {
                        // The script may recover. Report the failed step now,
                        // before a cleanup command can overwrite its status.
                        self.write_error(&format!("{}: step failed (exit {}): {}\n", name, failure.code, failure.message));
                        failure.reported = true;
                        caught = Some(failure);
                        pc = check;
                        continue;
                    }
                    failure.report(self, name);
                    return Err(failure);
                }
            }
        }
        Ok(if dry { "preview only\n" } else if plan.quiet { "" } else { "done\n" }.into())
    }
}
