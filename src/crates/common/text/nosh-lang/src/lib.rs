#![no_std]
#![forbid(unsafe_code)]
//! A bounded script compiler and interpreter. The embedding application
//! provides data and command policy for the plan, and I/O for each run.

extern crate alloc;

use alloc::borrow::Cow;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub mod data;
pub mod plan;
mod script;
pub mod source;
pub mod steps;
mod values;

use data::Value;

pub type Outcome<T> = Result<T, Failure>;

#[derive(Debug)]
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

    pub fn status(code: u32, message: String) -> Self {
        Self { test_result: true, ..Self::new(code, message) }
    }

    pub fn at(self, context: String) -> Self {
        Self { message: format!("{}: {}", context, self.message), ..self }
    }

    pub fn report(&mut self, runner: &mut dyn Io, name: &str) {
        if !self.reported {
            runner.write_error(&format!("{}: failed (exit {}): {}\n", name, self.code, self.message));
            self.reported = true;
        }
    }
}

/// Captured commands return text. Forwarding hands the terminal to a
/// final command which ends the script with its own status.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode { Capture, Forward }

pub trait Io {
    fn write(&mut self, data: &[u8]);
    fn write_error(&mut self, message: &str) { self.write(message.as_bytes()); }
    fn closed(&self) -> bool { false }
    fn ask(&mut self, _prompt: &str) -> Outcome<String> { Err("terminal unavailable".into()) }
    fn execute(&mut self, command: &str, mode: Mode) -> Outcome<String>;
}

/// One environment belongs to one plan. Only compilation can populate
/// lazy data. Execution revalidates substitutions against the same snapshot.
pub trait Environment {
    fn variable(&self, _name: &str) -> Option<&Value> { None }

    /// The compiler requests a root collection and its direct fields as
    /// references are encountered. Already visible rows must stay in order.
    fn request(&mut self, _collection: &str, _field: &str) -> Outcome<()> { Ok(()) }
    fn valid_argument(&self, _kind: &str, _value: &str) -> bool { false }
    fn check_file(&self, path: &str) -> Outcome<()> { Err(format!("cannot check {}", path).into()) }

    /// Check every template, including inactive branches. A captured
    /// word is represented by an internal slot until the command runs.
    fn validate(&mut self, template: &str) -> Outcome<()>;
    fn label<'a>(&'a self, _command: Option<&'a str>) -> &'a str { "local" }
    fn bind<'a>(&self, command: &'a str) -> Outcome<Cow<'a, str>>;
}

fn split(text: &str) -> (&str, &str) {
    let line = text.trim();
    let (word, rest) = line.split_at(line.find(char::is_whitespace).unwrap_or(line.len()));
    (word, rest.trim_start())
}

fn name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 63 && s.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}
