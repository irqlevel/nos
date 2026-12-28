//! A second hop from an authenticated session. There is deliberately
//! no agent socket or general signing operation exposed to the shell.
use super::*;
use crate::transport::Role;
use alloc::vec;

const AGENT: u32 = 1;
const AGENT_WINDOW: u32 = 8192;
const REFUSED: Error = Error::Protocol("SSH agent refused the login key");
const OUTPUT_LIMIT: usize = 128 * 1024;

fn channel(kind: u8, id: u32) -> Vec<u8> {
    let mut msg = vec![kind];
    put_u32(&mut msg, id);
    msg
}

fn open(kind: &[u8], id: u32, window: u32, max: u32) -> Vec<u8> {
    let mut msg = vec![MSG_CHANNEL_OPEN];
    put_string(&mut msg, kind);
    put_u32(&mut msg, id);
    put_u32(&mut msg, window);
    put_u32(&mut msg, max);
    msg
}

impl Session<'_, '_> {
    // While waiting on the side channel, still service the terminal,
    // keepalives and flow control. Never feed an agent response to it.
    fn agent_packet(&mut self, deadline: u64) -> Result<u8> {
        loop {
            if !self.t.next(&mut self.payload, deadline)? {
                return Err(Error::Timeout("the forwarded agent"));
            }
            self.heard();
            let kind = self.payload[0];
            if (MSG_CHANNEL_OPEN_CONFIRMATION..=MSG_CHANNEL_FAILURE).contains(&kind)
                && Reader::new(&self.payload[1..]).u32() == Some(AGENT)
            {
                return Ok(kind);
            }
            self.on_message(true)?;
            if self.channel.as_ref().map_or(true, |c| c.close_in) {
                return Err(Error::Closed);
            }
        }
    }

    fn agent_call(&mut self, remote: u32, request: &[u8], deadline: u64) -> Result<Vec<u8>> {
        let mut frame = Vec::new();
        put_string(&mut frame, request);
        let mut msg = channel(MSG_CHANNEL_DATA, remote);
        put_string(&mut msg, &frame);
        self.t.send(&msg)?;
        let mut answer = Vec::new();
        loop {
            match self.agent_packet(deadline)? {
                MSG_CHANNEL_WINDOW_ADJUST => continue,
                MSG_CHANNEL_DATA => {
                    let part = Reader::new(&self.payload[5..]).string().ok_or(BAD_MESSAGE)?;
                    if part.is_empty() || answer.len() + part.len() > AGENT_WINDOW as usize / 2 {
                        return Err(BAD_MESSAGE);
                    }
                    answer.extend_from_slice(part);
                    if let Some(size) = Reader::new(&answer).u32() {
                        if answer.len() - 4 >= size as usize {
                            let mut r = Reader::new(&answer);
                            let data = r.string().filter(|s| !s.is_empty()).ok_or(BAD_MESSAGE)?;
                            if !r.done() {
                                return Err(BAD_MESSAGE);
                            }
                            return Ok(data.to_vec());
                        }
                    }
                }
                _ => return Err(REFUSED),
            }
        }
    }

    fn login_signature(&mut self, proof: &(Vec<u8>, Vec<u8>), id: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        // Each destination gets its own agent connection. Bind the verified
        // host key and the initial session id before asking for a signature.
        let kind = self.agent.take().ok_or(REFUSED)?;
        let deadline = self.t.now_ms().saturating_add(30_000);
        self.t.send(&open(kind, AGENT, AGENT_WINDOW, AGENT_WINDOW))?;
        match self.agent_packet(deadline)? {
            MSG_CHANNEL_OPEN_CONFIRMATION => (),
            MSG_CHANNEL_OPEN_FAILURE => return Err(REFUSED),
            _ => return Err(BAD_MESSAGE),
        }
        let mut r = Reader::new(&self.payload[5..]);
        let remote = r.u32().ok_or(BAD_MESSAGE)?;
        if Some(remote) == self.channel.as_ref().map(|c| c.remote)
            || r.u32().unwrap_or(0) < 2048
            || r.u32().unwrap_or(0) < 1024
        {
            return Err(BAD_MESSAGE);
        }

        let mut bind = vec![27]; // SSH_AGENTC_EXTENSION
        put_string(&mut bind, b"session-bind@openssh.com");
        put_string(&mut bind, &proof.0);
        put_string(&mut bind, id);
        put_string(&mut bind, &proof.1);
        put_bool(&mut bind, false);
        let mut sign = vec![13]; // SSH_AGENTC_SIGN_REQUEST
        put_string(&mut sign, &self.key.blob());
        put_string(&mut sign, data);
        put_u32(&mut sign, 0);
        let result = (|| {
            // FAILURE means an agent without extension support. Explicit
            // EXTENSION_FAILURE from an agent that knows it is fatal.
            match self.agent_call(remote, &bind, deadline)?.as_slice() {
                [6] | [5] => (),
                _ => return Err(REFUSED),
            }
            let response = self.agent_call(remote, &sign, deadline)?;
            let mut r = Reader::new(&response);
            if r.u8() != Some(14) {
                return Err(REFUSED);
            }
            let signature = r.string().ok_or(BAD_MESSAGE)?;
            if !r.done() || !self.key.verify(data, signature) {
                return Err(REFUSED);
            }
            Ok(signature.to_vec())
        })();
        self.channel_message(MSG_CHANNEL_CLOSE, remote)?;
        // Do not reuse the number until the peer has retired it too.
        loop {
            match self.agent_packet(deadline)? {
                MSG_CHANNEL_CLOSE => break,
                MSG_CHANNEL_WINDOW_ADJUST | MSG_CHANNEL_EOF => (),
                _ => return Err(BAD_MESSAGE),
            }
        }
        self.agent = Some(kind);
        result
    }
}

/// Learn a candidate key without requesting any agent operation or
/// sending a user name. Only a separate, pinned connection may log in.
pub(super) fn probe(cfg: &Config, link: &mut dyn Link) -> Result<String> {
    let mut seed = [0; 32];
    if !link.random(&mut seed) { return Err(Error::NoRandom); }
    let mut t = Transport::new(link, Role::Client(None), cfg.primitives, &seed, cfg.software);
    seed.fill(0);
    let deadline = t.now_ms().saturating_add(30_000);
    t.set_limit(deadline, "remote SSH host key");
    t.handshake(deadline)?;
    let (blob, _) = t.proof.as_ref().ok_or(BAD_MESSAGE)?;
    Ok(PublicKey::from_blob(blob).ok_or(BAD_MESSAGE)?.fingerprint())
}

pub(super) fn exec(
    session: &mut Session,
    link: &mut dyn Link,
    pin: &str,
    user: &str,
    command: &str,
) -> Result<(u32, Vec<u8>)> {
    if user.is_empty() || user.len() > 64 || command.is_empty() || command.len() > 4096 {
        return Err(BAD_MESSAGE);
    }
    let mut seed = [0; 32];
    if !link.random(&mut seed) {
        return Err(Error::NoRandom);
    }
    let cfg = session.cfg;
    let mut t = Transport::new(link, Role::Client(Some(pin)), cfg.primitives, &seed, cfg.software);
    seed.fill(0);
    let deadline = t.now_ms().saturating_add(45_000);
    t.set_limit(deadline, "remote SSH login");
    t.handshake(deadline)?;
    let mut msg = vec![MSG_SERVICE_REQUEST];
    put_string(&mut msg, SERVICE_USERAUTH);
    t.send(&msg)?;
    let mut p = Vec::new();
    wait(&mut t, &mut p, deadline)?;
    msg[0] = MSG_SERVICE_ACCEPT;
    if msg != p {
        return Err(BAD_MESSAGE);
    }

    let id = t.session_id();
    let data = signed_data(id, user, SERVICE_CONNECTION, ED25519.as_bytes(), &session.key.blob());
    let sig = session.login_signature(t.proof.as_ref().ok_or(BAD_MESSAGE)?, id, &data)?;
    let mut login = data[4 + id.len()..].to_vec();
    put_string(&mut login, &sig);
    t.send(&login)?;
    loop {
        wait(&mut t, &mut p, deadline)?;
        match p[0] {
            MSG_USERAUTH_SUCCESS => break,
            53 => continue, // banner
            _ => return Err(Error::Protocol("remote login refused")),
        }
    }
    t.send(&open(b"session", CHANNEL_ID, WINDOW, MAX_DATA))?;
    let mut peer = None;
    let mut accepted = false;
    let mut status = None;
    let mut output = Vec::new();
    let end = t.now_ms().saturating_add(180_000);
    t.set_limit(end, "remote command");
    loop {
        let now = t.now_ms();
        if now >= end {
            return Err(Error::Timeout("remote command"));
        }
        if !t.next(&mut p, core::cmp::min(end, now.saturating_add(500)))? {
            if !session.tend(1)? {
                return Err(Error::Closed);
            }
            continue;
        }
        let mut r = Reader::new(&p[1..]);
        if p[0] == MSG_GLOBAL_REQUEST {
            r.string().ok_or(BAD_MESSAGE)?;
            if r.bool().ok_or(BAD_MESSAGE)? {
                t.send(&[MSG_REQUEST_FAILURE])?;
            }
            continue;
        }
        if r.u32() != Some(CHANNEL_ID) {
            return Err(BAD_MESSAGE);
        }
        if peer.is_none() {
            if p[0] != MSG_CHANNEL_OPEN_CONFIRMATION {
                return Err(Error::Protocol("remote session refused"));
            }
            let remote = r.u32().ok_or(BAD_MESSAGE)?;
            peer = Some(remote);
            let mut exec = channel(MSG_CHANNEL_REQUEST, remote);
            put_string(&mut exec, b"exec");
            put_bool(&mut exec, true);
            put_string(&mut exec, command.as_bytes());
            t.send(&exec)?;
            continue;
        }
        let remote = peer.ok_or(BAD_MESSAGE)?;
        match p[0] {
            MSG_CHANNEL_SUCCESS if !accepted => {
                accepted = true;
                t.send(&channel(MSG_CHANNEL_EOF, remote))?;
            }
            MSG_CHANNEL_REQUEST => {
                let name = r.string().ok_or(BAD_MESSAGE)?;
                let want = r.bool().ok_or(BAD_MESSAGE)?;
                if name == b"exit-status" && status.is_none() {
                    status = Some(r.u32().ok_or(BAD_MESSAGE)?);
                } else if want {
                    t.send(&channel(MSG_CHANNEL_FAILURE, remote))?;
                }
            }
            MSG_CHANNEL_DATA | MSG_CHANNEL_EXTENDED_DATA if accepted => {
                if p[0] == MSG_CHANNEL_EXTENDED_DATA {
                    r.u32().ok_or(BAD_MESSAGE)?;
                }
                let bytes = r.string().ok_or(BAD_MESSAGE)?;
                if bytes.len() > MAX_DATA as usize || output.len() + bytes.len() > OUTPUT_LIMIT {
                    return Err(Error::Protocol("remote output too large"));
                }
                output.extend_from_slice(bytes);
                let mut adjust = channel(MSG_CHANNEL_WINDOW_ADJUST, remote);
                put_u32(&mut adjust, bytes.len() as u32);
                t.send(&adjust)?;
            }
            MSG_CHANNEL_CLOSE if accepted => {
                t.send(&channel(MSG_CHANNEL_CLOSE, remote))?;
                return Ok((status.ok_or(Error::Protocol("missing remote exit status"))?, output));
            }
            MSG_CHANNEL_EOF | MSG_CHANNEL_WINDOW_ADJUST => (),
            _ => return Err(Error::Protocol("remote command refused")),
        }
    }
}
