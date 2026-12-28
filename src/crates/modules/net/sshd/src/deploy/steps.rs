//! Only a single validated shell command crosses the SSH boundary.
use super::*;

/// Validate both the template and its final single-word substitutions.
/// Never let a captured value select the command itself.
pub(super) fn validate(cmd: &str) -> Outcome<()> {
    let line = match split(cmd) {
        ("run", rest) => rest,
        ("expect", rest) => rest.split_once(" | ").filter(|(s, _)| !s.trim().is_empty())
            .ok_or("expect <text> | <command>")?.1,
        (op, _) => return Err(format!("invalid step '{}'", op).into()),
    };
    let (mut command, mut args) = split(line);
    if command == "rc" {
        let ("add", boot) = split(args) else { return Err("only rc add is allowed".into()) };
        (command, args) = split(boot);
    }
    if command.is_empty() || command.contains('\x01')
        || (command == "sshd" && split(args).0 == "stop")
        || matches!(command, "script" | "setup" | "ssh" | "rc" | "rmmod" | "reboot" | "shutdown" | "poweroff")
    {
        return Err("missing or recursive command".into());
    }
    Ok(())
}

pub(super) fn shell(line: &str) -> Outcome<String> {
    let mut bytes = Vec::new();
    let mut overflow = false;
    let code = kcore::cmd::dispatch(line, &mut |data| {
        if bytes.len() + data.len() > 65536 {
            overflow = true;
        } else {
            bytes.extend_from_slice(data);
        }
    });
    if overflow {
        return Err(Failure::new(code.max(1), "command output too long".into()));
    }
    let out = String::from_utf8_lossy(&bytes).into_owned();
    if code != 0 {
        return Err(Failure::status(code, out.trim().into()));
    }
    Ok(out)
}

pub(super) fn expect(out: String, text: &str) -> Outcome<String> {
    if out.contains(text) {
        Ok(out)
    } else {
        Err(Failure::status(1, format!("expected '{}', got {}", text, out.trim())))
    }
}

pub(super) fn local(cmd: &str) -> Outcome<String> {
    validate(cmd)?;
    let (op, rest) = split(cmd);
    if op == "expect" {
        let (text, line) = rest.split_once(" | ").ok_or("missing command")?;
        expect(shell(line)?, text)
    } else {
        shell(rest)
    }
}
