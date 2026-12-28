//! Capture output and relay requests to the invoking session.
use super::*;
pub use nosh_lang::steps::expect;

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
