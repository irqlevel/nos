//! Standalone client for api.ko. Keep the kernel and workstation builds separate.
use mgmtwire::{Limits, Value as V, Writer};
use std::{
    env,
    process::ExitCode,
    time::{Duration, Instant},
};

macro_rules! obj {
    ($($k:expr => $v:expr),* $(,)?) => { V::Object(vec![$(($k.to_string(),$v)),*]) };
}

mod api;
mod backup;
mod balance;
mod commands;
mod config;
mod controller;
mod database;
mod drain;
mod groups;
mod image;
mod inventory;
mod join;
mod managed;
mod migration;
mod node;
mod operations;
mod placement;
mod reconcile;
mod request;
mod shard;
mod stream;

type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
struct Error(u8, String);
impl From<String> for Error {
    fn from(s: String) -> Self {
        Error(2, s)
    }
}
impl From<&str> for Error {
    fn from(s: &str) -> Self {
        s.to_string().into()
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        e.to_string().into()
    }
}

fn string(s: impl ToString) -> V {
    V::Str(s.to_string())
}
fn number(s: &str) -> Result<u64> {
    s.parse()
        .map_err(|_| format!("expected an unsigned integer, got {s}").into())
}
fn label(s: &str) -> Result<&str> {
    if s.is_empty()
        || s.len() > 128
        || !s
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
        || matches!(s, "." | "..")
    {
        return Err(format!("invalid name {s:?}").into());
    }
    Ok(s)
}
fn parse(bytes: &[u8], limits: &Limits) -> Result<V> {
    mgmtwire::json::parse(bytes, limits)
        .map_err(|e| format!("invalid JSON at {} ({})", e.at, e.what).into())
}
trait Json {
    fn at(&self, k: &str) -> &V;
    fn text(&self, k: &str) -> &str;
    fn field(&self, k: &str) -> Result<&str>;
    fn list(&self, k: &str) -> Result<&[V]>;
    fn put(&mut self, k: &str, v: V) -> Result<()>;
    fn json(&self) -> String;
}
impl Json for V {
    fn at(&self, k: &str) -> &V {
        self.get(k).unwrap_or(&V::Null)
    }
    fn text(&self, k: &str) -> &str {
        self.at(k).as_str().unwrap_or("")
    }
    fn field(&self, k: &str) -> Result<&str> {
        self.at(k)
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("missing {k}").into())
    }
    fn list(&self, k: &str) -> Result<&[V]> {
        self.at(k)
            .as_list()
            .ok_or_else(|| format!("missing list {k}").into())
    }
    fn put(&mut self, k: &str, v: V) -> Result<()> {
        if self.get(k).is_some() {
            return Err(format!("duplicate field {k}").into());
        }
        let V::Object(m) = self else {
            return Err("expected JSON object".into());
        };
        m.push((k.into(), v));
        Ok(())
    }
    fn json(&self) -> String {
        fn emit(v: &V, w: &mut Writer) {
            match v {
                V::Null => w.null(),
                V::Str(s) => w.str(s),
                V::Bool(b) => w.bool(*b),
                V::Int(n) if *n < -i128::from(mgmtwire::SAFE_INT) => w.str(&n.to_string()),
                V::Int(n) if *n < 0 => w.int(*n as i64),
                V::Int(n) => w.uint(*n as u64),
                V::List(l) => {
                    w.begin_list();
                    for item in l {
                        emit(item, w)
                    }
                    w.end_list()
                }
                V::Object(m) => {
                    w.begin_object();
                    for (k, v) in m {
                        w.key(k);
                        emit(v, w)
                    }
                    w.end_object()
                }
            }
        }
        let mut out = Vec::new();
        let mut sink = |b: &[u8]| {
            out.extend_from_slice(b);
            true
        };
        let mut w = Writer::new(&mut sink);
        emit(self, &mut w);
        assert!(w.ok());
        String::from_utf8(out).expect("JSON is UTF-8")
    }
}

#[derive(Default)]
struct Args(Vec<String>);
impl Args {
    fn flag(&mut self, key: &str) -> bool {
        if let Some(i) = self.0.iter().position(|v| v == key) {
            self.0.remove(i);
            true
        } else {
            false
        }
    }
    fn opt(&mut self, key: &str) -> Result<Option<String>> {
        let Some(i) = self.0.iter().position(|v| v == key) else {
            return Ok(None);
        };
        self.0.remove(i);
        if self
            .0
            .get(i)
            .is_none_or(|v| v.starts_with("--") || v.is_empty())
        {
            return Err(format!("{key} needs a value").into());
        }
        Ok(Some(self.0.remove(i)))
    }
    fn need(&mut self, key: &str) -> Result<String> {
        self.opt(key)?
            .ok_or_else(|| format!("{key} is required").into())
    }
    fn pop(&mut self) -> Result<String> {
        if self.0.first().is_none_or(|v| v.starts_with("--")) {
            return Err("missing command or argument (see nosctl --help)".into());
        }
        Ok(self.0.remove(0))
    }
    fn done(&self) -> Result<()> {
        if let Some(v) = self.0.first() {
            Err(format!("unexpected or repeated argument {v}").into())
        } else {
            Ok(())
        }
    }
}
#[derive(Clone)]
struct Options {
    resource: operations::Resource,
    node: Option<String>,
    via: Option<String>,
    timeout: Duration,
    format: String,
    dry: bool,
    wait: Option<bool>,
}
impl Options {
    fn deadline(&self) -> Instant {
        Instant::now() + self.timeout
    }
}
fn run() -> Result<()> {
    let mut args = Args(env::args().skip(1).collect());
    if args.flag("--help") || args.flag("-h") || args.0.first().is_some_and(|s| s == "help") {
        print!("{}", include_str!("../usage.txt"));
        return Ok(());
    }
    let cmd = args.pop_global_command()?;
    match cmd.as_str() {
        "version" | "--version" => {
            args.flag("--client");
            args.done()?;
            println!(
                "nosctl {} {} {}-{}",
                option_env!("NOSCTL_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
                option_env!("NOSCTL_REVISION").unwrap_or("dev"),
                env::consts::OS,
                env::consts::ARCH
            );
            return Ok(());
        }
        "keygen" => {
            let name = args.pop()?;
            let dir = args.pop()?;
            args.done()?;
            return api::keygen(label(&name)?, &dir);
        }
        "fingerprint" => {
            let path = args.pop()?;
            args.done()?;
            println!("{}", api::fingerprint(&api::cert(&path)?)?);
            return Ok(());
        }
        _ => {}
    }
    let timeout = args.opt("--timeout")?.unwrap_or_else(|| "30".into());
    let seconds = number(timeout.strip_suffix('s').unwrap_or(&timeout))?;
    if !(1..=86400).contains(&seconds) {
        return Err("timeout must be 1..86400 seconds".into());
    }
    let timeout = Duration::from_secs(seconds);
    let config = config::Location::parse(&mut args)?;
    if cmd == "cluster" && args.0.first().is_some_and(|a| a == "bootstrap") {
        return config.bootstrap(args, timeout);
    }
    if cmd == "config" {
        return config.edit(args, timeout);
    }
    let resource_port = matches!(cmd.as_str(), "forward" | "vnet")
        || matches!(
            args.0.first().map(String::as_str),
            Some("create" | "clone" | "address" | "tcpforward")
        );
    let mut context = config.select(&mut args, resource_port)?;
    context.timeout = timeout;
    let output = args.opt("-o")?;
    let format = if args.flag("--wide") {
        if output.is_some() {
            return Err("choose --wide or -o FORMAT".into());
        }
        "wide".into()
    } else {
        output.unwrap_or_else(|| "table".into())
    };
    let opts = Options {
        resource: operations::Resource::Standalone,
        node: args.opt("--node")?,
        via: args.opt("--via")?,
        timeout,
        format,
        dry: args.flag("--dry-run"),
        wait: if args.flag("--wait") {
            Some(true)
        } else if args.flag("--no-wait") {
            Some(false)
        } else {
            None
        },
    };
    if !matches!(opts.format.as_str(), "json" | "table" | "wide") {
        return Err("expected -o table|wide|json".into());
    }
    if context.direct && (opts.node.is_some() || opts.via.is_some()) {
        return Err("--node and --via require a context".into());
    }
    commands::execute(&context, &opts, &cmd, args)
}
impl Args {
    fn pop_global_command(&mut self) -> Result<String> {
        let mut i = 0;
        while let Some(arg) = self.0.get(i) {
            match arg.as_str() {
                "--config" | "--context" | "--host" | "--port" | "--cert" | "--key" | "--pin"
                | "--timeout" | "--via" | "--node" | "-o" | "--selector" | "--placement" => i += 2,
                "--wait" | "--no-wait" | "--dry-run" | "--watch" | "--wide" => i += 1,
                _ => {
                    // A leading --port is always the API port. After the
                    // command it may describe a forward, NIC or IPC endpoint.
                    for arg in &mut self.0[..i] {
                        if arg == "--port" {
                            *arg = "--api-port".into();
                        }
                    }
                    let cmd = self.0.remove(i);
                    self.0.rotate_left(i);
                    return Ok(cmd);
                }
            }
        }
        Err("missing command (see nosctl --help)".into())
    }
}
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error(code, message)) => {
            if !message.is_empty() {
                eprintln!("nosctl: {message}")
            }
            ExitCode::from(code)
        }
    }
}
