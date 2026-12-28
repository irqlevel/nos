//! A bounded, line-oriented script. Parse and expand the whole plan before
//! the first command. Values are single words, never parsed as directives.
use super::*;
use plan::{Assignment, Op, Plan, Step};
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

impl<E: Environment> Plan<E> {
    fn evaluate(&self, io: &mut dyn Io, step: &Step, values: &mut Values, status: u32) -> Outcome<String> {
        let cmd = values.render(&step.command, None)?;
        match step.op {
            Op::Let(slot, kind) => {
                let value = match kind {
                    Assignment::Literal => cmd,
                    Assignment::Extract(input) => values::extract(values.get(input)?, &cmd)?,
                    Assignment::Capture => steps::run(io, &self.env, &cmd)?,
                    Assignment::Ask => {
                        let answer = io.ask(&format!("{} ", split(&cmd).1))?;
                        if answer.is_empty() { "-".into() } else { answer }
                    }
                };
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
                    steps::run(io, &self.env, test)
                } else {
                    compare(test, status)
                };
                match result {
                    Ok(_) if mode.negative => Err(Failure::status(1, "negated test matched".into())),
                    Err(e) if mode.negative && e.test_result => Ok(String::new()),
                    other => other,
                }
            }
            Op::Run => steps::run(io, &self.env, &cmd),
            _ => Err("unexpected control instruction".into()),
        }
    }

    /// Commands fail fast unless the statement has an explicit status
    /// check. An inlined call can pass a failure to its caller's check.
    pub fn execute(self, io: &mut dyn Io, name: &str, dry: bool) -> Outcome<String> {
        if !dry { self.check_files()?; }
        let mut values = Values::new(self.slots.len());
        let mut caught = None;
        let mut last: Option<Failure> = None;
        let number = |list: &[Step]| list.iter().filter(|s| s.op.counted()).count();
        let mut pc = 0;
        while let Some(step) = self.steps.get(pc) {
            let i = pc;
            pc += 1;
            // A normal function return always succeeds. Unhandled failures
            // jump directly to their handler, skipping this boundary.
            if matches!(step.op, Op::Return) { last = None; continue; }
            let host = steps::label(step, &self.env);
            let at = format!("{}:{} [{}]", self.paths[step.file], step.line, host);
            let text = values.render(&step.command, Some(&self.slots)).unwrap_or_else(|_| "<expression>".into());
            let shown = match step.op {
                Op::Print => format!("print {}", text),
                Op::Exec => format!("exec {}", text),
                Op::Let(slot, _) | Op::SaveCode(slot) => format!("let {} = {}", self.slots[slot], text),
                _ => text,
            };
            if dry || (!self.quiet && !matches!(step.op, Op::Else { .. } | Op::End | Op::Print)) {
                io.write(format!("{} {}\n", at, shown).as_bytes());
            }
            if dry { continue; }

            let hidden = step.command.contains('\x01') || matches!(step.op, Op::Let(..));
            let result = if io.closed() {
                Err(Failure::from("session closed"))
            } else {
                match step.op {
                    Op::Print => values.render(&step.command, None).map(|text| {
                        io.write(format!("{}\n", text).as_bytes());
                        String::new()
                    }),
                    Op::Exec => {
                        let outcome = values.render(&step.command, None).and_then(|line| {
                            io.execute(&self.env.bind(&line)?, Mode::Forward)
                        });
                        if outcome.is_ok() { return outcome; }
                        outcome
                    }
                    Op::Run | Op::Let(..) | Op::Assert(_) | Op::If { .. } => {
                        let outcome = self.evaluate(io, step, &mut values, last.as_ref().map_or(0, |e| e.code))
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
                    Op::End | Op::Return => continue,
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
                    if !hidden { io.write(out.as_bytes()); }
                }
                Err(error) => {
                    let mut failure = error.at(format!("{} step {}/{} ({})", at, number(&self.steps[..=i]),
                        number(&self.steps), shown));
                    if let Some(check) = step.check.filter(|_| !io.closed()) {
                        // The script may recover. Report the failed step now,
                        // before a cleanup command can overwrite its status.
                        io.write_error(&format!("{}: step failed (exit {}): {}\n", name, failure.code, failure.message));
                        failure.reported = true;
                        caught = Some(failure);
                        pc = check;
                        continue;
                    }
                    failure.report(io, name);
                    return Err(failure);
                }
            }
        }
        Ok(if dry { "preview only\n" } else if self.quiet { "" } else { "done\n" }.into())
    }
}
