//! Single command steps, their output and optional expectations.
use super::*;
use inventory::policy::Command;

pub fn split_undo(rest: &str) -> Option<(&str, &str)> {
    let mut quote = None;
    for (i, c) in rest.char_indices() {
        if let Some(q) = quote {
            if q == c { quote = None; }
        } else if matches!(c, '"' | '\'') && (i == 0 || rest.as_bytes()[i - 1].is_ascii_whitespace()) {
            quote = Some(c);
        } else if let Some(undo) = rest[i..].strip_prefix(" undo ") {
            return Some((&rest[..i], undo));
        }
    }
    None
}

fn parse(cmd: &str) -> Outcome<(&str, Option<&str>)> {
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

pub fn label<'a>(cmd: &'a str, hosts: &'a [Node]) -> &'a str {
    let body = match split(cmd) {
        ("if" | "assert", rest) => match split(rest) { ("not", s) => s, _ => rest },
        _ => cmd,
    };
    if let Ok((line, _)) = parse(body) {
        if let Some(host) = Command::parse(line).ok().and_then(|cmd| cmd.destination()) {
            return host;
        }
    }
    hosts.first().map_or("local", |n| n.name.as_str())
}

pub fn preflight(cmd: &str, hosts: &mut Vec<Node>, files: &[source::File]) -> Outcome<()> {
    let (line, _) = parse(cmd)?;
    let command = Command::parse(line)?;
    if command.needs_hosts() && hosts.is_empty() { *hosts = inventory(files)?; }
    command.bind(hosts)?;
    Ok(())
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    overflow: bool,
    failed: bool,
}

impl kcore::cmd::Session for Capture {
    fn write(&mut self, data: &[u8]) {
        if self.bytes.len() + data.len() > 65536 {
            self.overflow = true;
        } else {
            self.bytes.extend_from_slice(data);
        }
    }

    fn read(&mut self, _: &mut [u8], _: u64) -> Option<usize> { None }

    fn request(&mut self, data: &[u8], reply: &mut [u8]) -> Option<stdio::Reply> {
        let response = stdio::request(data, reply);
        self.failed |= !matches!(response, Some(Ok(_)));
        response
    }
}

pub fn shell(line: &str) -> Outcome<String> {
    let mut capture = Capture::default();
    let code = kcore::cmd::dispatch_session(line, &mut capture);
    if capture.overflow {
        return Err(Failure::new(code.max(1), "command output too long".into()));
    }
    let out = String::from_utf8_lossy(&capture.bytes).into_owned();
    if capture.failed || code == 125 {
        return Err(Failure::new(code.max(1), out.trim().into()));
    }
    if code != 0 {
        return Err(Failure::status(code, out.trim().into()));
    }
    Ok(out)
}

pub fn expect(out: String, text: &str) -> Outcome<String> {
    if out.contains(text) {
        Ok(out)
    } else {
        Err(Failure::status(1, format!("expected '{}', got {}", text, out.trim())))
    }
}

pub fn run(hosts: &[Node], cmd: &str) -> Outcome<String> {
    let (line, pattern) = parse(cmd)?;
    let output = shell(&Command::parse(line)?.bind(hosts)?)?;
    match pattern { Some(text) => expect(output, text), None => Ok(output) }
}
