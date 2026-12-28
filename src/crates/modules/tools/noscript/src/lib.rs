#![no_std]
//! Execute local scripts and deployment recipes through the shell.

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use inventory::{config, legacy, name, split, Node};
use kcore::cmd::Output;
use kcore::{fs, task::stdio};

pub mod plan;
mod script;
pub use script::guard;
pub mod source;
pub mod steps;
mod values;

pub type Outcome<T> = Result<T, Failure>;

pub struct Failure {
    pub code: u32,
    pub message: String,
    reported: bool,
    // Only a completed command or expectation can select an "if run"
    // branch. An explicit exit_code check can also handle transport errors.
    test_result: bool,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::new(1, message)
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        String::from(message).into()
    }
}

impl Failure {
    pub fn new(code: u32, message: String) -> Self {
        Self { code, message, reported: false, test_result: false }
    }

    fn status(code: u32, message: String) -> Self {
        Self { test_result: true, ..Self::new(code, message) }
    }

    pub fn at(self, context: String) -> Self {
        Self { message: format!("{}: {}", context, self.message), ..self }
    }

    pub fn report(&mut self, runner: &mut Runner<'_>, name: &str) {
        if !self.reported {
            runner.write_error(&format!("{}: failed (exit {}): {}\n", name, self.code, self.message));
            self.reported = true;
        }
    }
}

pub struct Runner<'a>(pub &'a mut Output);

impl Runner<'_> {
    pub fn write(&mut self, data: &[u8]) { self.0.write_bytes(data); }

    pub fn write_error(&mut self, message: &str) { self.0.write_error(message.as_bytes()); }

    pub fn closed(&self) -> bool { stdio::disconnected() }

    /// Hand all three streams and the parent's request channel to one
    /// waited command. Keep diagnostics on stderr and forward the full status.
    pub fn forward(&mut self, line: &str) -> Outcome<String> {
        let code = kcore::cmd::dispatch_session(line, self);
        if code == 0 { return Ok(String::new()); }
        Err(Failure::new(code, format!("{} failed", split(line).0)))
    }

    pub fn finish(&mut self, name: &str, result: Outcome<String>) {
        match result {
            Ok(text) => self.write(text.as_bytes()),
            Err(mut problem) => {
                problem.report(self, name);
                self.0.set_status(problem.code);
            }
        }
    }
}

impl kcore::cmd::Session for Runner<'_> {
    fn write(&mut self, bytes: &[u8]) { let _ = stdio::stdout(bytes); }
    fn write_error(&mut self, bytes: &[u8]) { let _ = stdio::stderr(bytes); }
    fn read(&mut self, buf: &mut [u8], ns: u64) -> Option<usize> { stdio::stdin(buf, ns) }
    fn terminal(&mut self) -> Option<stdio::Terminal> { stdio::terminal() }
    fn idle(&mut self, _: u64) -> bool { !self.closed() }
    fn request(&mut self, data: &[u8], reply: &mut [u8]) -> Option<stdio::Reply> { stdio::request(data, reply) }
}

pub fn read(path: &str) -> Outcome<String> { Ok(inventory::read(path)?) }

fn inventory(files: &[source::File]) -> Outcome<Vec<Node>> {
    if !config::exists("hosts")? { return Ok(legacy()?); }
    let mut list = config::hosts()?;
    if source::uses(files, ".ip}") || source::uses(files, ".nic}") {
        config::cluster(&mut config::File::load("cluster")?, &mut list)?;
    }
    if source::uses(files, ".disks") {
        config::storage(&mut config::File::load("nbs")?, &mut list)?;
    }
    Ok(list)
}

impl Runner<'_> {
    pub fn ask(&mut self, prompt: &str) -> Outcome<String> {
        use kcore::task::stdio;
        if !stdio::stdout(prompt.as_bytes()) { return Err("terminal closed".into()); }
        let mut line = String::new();
        loop {
            let mut b = [0];
            match stdio::stdin(&mut b, 1_000_000_000) {
                None => return Err("terminal closed".into()),
                Some(0) => continue,
                _ => (),
            }
            match b[0] {
                3 | 4 => return Err("cancelled".into()),
                b'\n' | b'\r' => { self.write(b"\n"); return Ok(line.trim().into()); }
                8 | 127 if line.pop().is_some() => self.write(b"\x08 \x08"),
                32..=126 if line.len() < 512 => { line.push(char::from(b[0])); self.write(&b); }
                _ => (),
            }
        }
    }

    pub fn addresses(&mut self, nodes: &mut [Node], changes: Option<&mut Vec<(usize, u64)>>,
                     preview: bool) -> Outcome<()> {
        inventory::addresses(nodes, changes, preview, |node, command| {
            if stdio::disconnected() { return Err("session closed".into()); }
            steps::shell(&node.command(command)).map_err(|e| e.at(format!("[{}] {}", node.name, command)))
        }, |text| self.write(text))
    }
}
