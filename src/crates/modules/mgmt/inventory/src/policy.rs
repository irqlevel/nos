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

    pub fn bind(&self, hosts: &[Node]) -> Outcome<Cow<'a, str>> {
        match self {
            Self::Local(line) => Ok(Cow::Borrowed(line)),
            Self::Client(cmd) => match cmd.target(hosts)? {
                Some((nic, addr, key)) => Ok(Cow::Owned(client::pinned(nic, addr, key, cmd.command))),
                None => Ok(Cow::Borrowed(cmd.command)),
            },
        }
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
        || matches!(command, "script" | "setup" | "ssh" | "rc" | "rmmod" | "reboot" | "shutdown" | "poweroff")
    {
        return Err("missing or recursive command".into());
    }
    Ok(())
}
