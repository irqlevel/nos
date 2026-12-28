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

    /// One recipe is one rollback scope. Only steps whose task returned
    /// success can own an undo. A function's on_error handlers expire on
    /// normal return. A failed cleanup never hides the original exit code.
    pub fn execute_plan(&mut self, name: &str, files: &[source::File], plan: Plan, dry: bool) -> Outcome<String> {
        let hosts = &plan.hosts;
        let mut values = Values::new(plan.slots.len());
        let mut completed: Vec<(&Step, &str)> = Vec::new();
        let mut retained = Vec::new();
        let mut last: Option<Failure> = None;
        let location = |s: &Step, cmd: &str| {
            let host = steps::label(cmd, hosts);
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
            let at = location(step, &step.command);
            let show = |s: &str| values.render(s, Some(&plan.slots)).unwrap_or_else(|_| "<expression>".into());
            let text = show(&step.command);
            let shown = match step.op {
                Op::Print => format!("print {}", text),
                Op::Exec => format!("exec {}", text),
                Op::Let(slot) => format!("let {} = {}", plan.slots[slot], text),
                Op::OnError(_) => format!("on_error {}", text),
                _ => text,
            };
            if dry || (!plan.quiet && !matches!(step.op, Op::Else { .. } | Op::End | Op::Print)) {
                self.write(format!("{} {}\n", at, shown).as_bytes());
            }
            if dry {
                if let Some(undo) = &step.undo {
                    self.write(format!("{} undo on failure: {}\n", location(step, undo), show(undo)).as_bytes());
                }
                continue;
            }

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
                        let label = format!("rollback {} {}", location(done, undo),
                            values.render(undo, Some(&plan.slots)).unwrap_or_else(|_| "<expression>".into()));
                        let result = values.render(undo, None).and_then(|cmd| steps::run(hosts, &cmd));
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
                        self.write_error(&format!("review {} {} (no automatic undo)\n", location(done, &done.command), cmd));
                    }
                    return Err(failure);
                }
            }
        }
        Ok(if dry { "preview only\n" } else if plan.quiet { "" } else { "done\n" }.into())
    }
}
