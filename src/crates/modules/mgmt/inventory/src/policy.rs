//! Command policy for unattended execution. A named destination is
//! bound to the verified inventory even if a command later edits it.
use super::*;
use alloc::borrow::Cow;

pub enum Command<'a> {
    Local(&'a str),
    Client(client::Invocation<'a>),
}

impl<'a> Command<'a> {
    pub fn parse(line: &'a str) -> Outcome<Self> {
        if let ("ssh", args) = split(line) {
            let cmd = client::parse(args)?;
            validate(cmd.command)?;
            Ok(Self::Client(cmd))
        } else {
            validate(line)?;
            Ok(Self::Local(line))
        }
    }

    pub fn destination(&self) -> Option<&'a str> {
        match self { Self::Local(_) => None, Self::Client(cmd) => Some(cmd.dest) }
    }

    pub fn needs_hosts(&self) -> bool {
        matches!(self, Self::Client(cmd) if cmd.named())
    }

    pub fn bind(&self, hosts: &[Node], disks_confirmed: bool) -> Outcome<Cow<'a, str>> {
        let body = match self { Self::Local(line) => *line, Self::Client(cmd) => cmd.command };
        let mut words = body.split_whitespace();
        let startup = split(body).0 == "rc";
        if startup { words.next(); words.next(); }
        if words.take(3).eq(["nbs", "devices", "add"]) && (startup || !disks_confirmed) {
            return Err("NBS device initialization requires setup disks confirm".into());
        }
        let bound = match self {
            Self::Local(line) => Cow::Borrowed(*line),
            Self::Client(cmd) => match cmd.target(hosts)? {
                Some((nic, addr, key)) => Cow::Owned(client::pinned(nic, addr, key, cmd.command)),
                None => Cow::Borrowed(cmd.command),
            },
        };
        // Cmd::execute sees the entire pinned command, including the
        // endpoint, interface and fingerprint added by the inventory.
        if bound.len() > 1023 {
            return Err(format!("command too long after binding ({} bytes, maximum 1023)", bound.len()));
        }
        Ok(bound)
    }
}

/// Validate the template and its final single-word substitutions. Never
/// let captured output select the executable, including in an rc entry.
fn validate(line: &str) -> Outcome<()> {
    let (mut command, mut args) = split(line);
    if command == "rc" {
        let ("add", boot) = split(args) else { return Err("only rc add is allowed".into()) };
        (command, args) = split(boot);
    }
    if command.is_empty() || command.contains('\x01')
        || (command == "sshd" && split(args).0 == "stop")
        || matches!(command, "nosh" | "setup" | "ssh" | "rc" | "rmmod" | "reboot" | "shutdown" | "poweroff")
    {
        return Err("missing or recursive command".into());
    }
    Ok(())
}
