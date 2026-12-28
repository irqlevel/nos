//! Single command steps, their output and optional expectations.
use super::*;

pub(crate) fn parse(cmd: &str) -> Outcome<(&str, Option<&str>)> {
    match split(cmd) {
        ("exec" | "run", rest) => Ok((rest, None)),
        ("expect", rest) => {
            let (text, line) = rest.split_once(" | ").filter(|(s, _)| !s.trim().is_empty())
                .ok_or("expect <text> | <command>")?;
            Ok((line, Some(text)))
        }
        (op, _) => Err(format!("invalid step '{}'", op).into()),
    }
}

/// Keep the destination of an exec (whose AST stores the raw command)
/// and ignore command-like text in print and literal expressions.
pub(crate) fn label<'a>(step: &'a plan::Step, env: &'a dyn Environment) -> &'a str {
    use plan::{Assignment, Op};
    let cmd = step.command.as_str();
    let line = match step.op {
        Op::Exec => Some(cmd),
        Op::Run | Op::Let(_, Assignment::Capture) => parse(cmd).ok().map(|(line, _)| line),
        Op::If { test, .. } | Op::Assert(test) if test.shell => {
            let body = split(cmd).1;
            parse(if test.negative { split(body).1 } else { body }).ok().map(|(line, _)| line)
        }
        _ => None,
    };
    env.label(line)
}

pub fn expect(out: String, text: &str) -> Outcome<String> {
    if out.contains(text) {
        Ok(out)
    } else {
        Err(Failure::status(1, format!("expected '{}', got {}", text, out.trim())))
    }
}

pub(crate) fn run(io: &mut dyn Io, env: &dyn Environment, cmd: &str) -> Outcome<String> {
    let (line, pattern) = parse(cmd)?;
    let output = io.execute(&env.bind(line)?, Mode::Capture)?;
    match pattern { Some(text) => expect(output, text), None => Ok(output) }
}
