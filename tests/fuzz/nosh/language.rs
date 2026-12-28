//! Exercise the public interface with a small non-network data set.
//! Nothing here needs a kernel, a filesystem or a terminal.
use nosh_lang::{
    data::{Collection, Object, Value},
    plan::{compile, Plan},
    source::{self, File},
    Environment, Failure, Io, Mode, Outcome,
};
use std::borrow::Cow;

#[derive(Default)]
struct Fixture {
    vars: Object,
    requested: Vec<(String, String)>,
    checked: Vec<String>,
}

fn word(s: &str) -> Value { Value::String(s.into()) }

fn file(name: &str, size: i64) -> Value {
    Value::object([("", word(name)), ("size", Value::Integer(size))])
}

fn project(name: &str, files: Vec<Value>) -> Value {
    Value::object([
        ("name", word(name)),
        ("ip", word("abstract")),
        ("files", Value::List(Collection {
            rows: files, sample: Some(Box::new(file("placeholder", 0))), group: None,
        })),
    ])
}

impl Fixture {
    fn new() -> Self {
        let mut env = Self::default();
        env.vars.insert("projects".into(), Value::List(Collection::new(vec![
            project("core", vec![file("one", 10), file("two", 20)]),
            project("empty", vec![]),
            project("ui", vec![file("three", 30)]),
        ])));
        env.vars.insert("ready".into(), Value::Boolean(true));
        env
    }
}

impl Environment for Fixture {
    fn variable(&self, name: &str) -> Option<&Value> { self.vars.get(name) }
    fn request(&mut self, root: &str, field: &str) -> Outcome<()> {
        self.requested.push((root.into(), field.into()));
        Ok(())
    }
    fn valid_argument(&self, kind: &str, value: &str) -> bool {
        kind == "color" && matches!(value, "red" | "green")
    }
    fn validate(&mut self, line: &str) -> Outcome<()> {
        if line == "forbidden" { return Err("denied in preview".into()); }
        self.checked.push(line.into());
        Ok(())
    }
    fn bind<'a>(&self, line: &'a str) -> Outcome<Cow<'a, str>> {
        if line == "show denied" { return Err("denied at execution".into()); }
        Ok(Cow::Borrowed(line))
    }
    fn label<'a>(&'a self, line: Option<&'a str>) -> &'a str {
        line.and_then(|s| s.split_whitespace().next()).unwrap_or("local")
    }
    fn check_file(&self, path: &str) -> Outcome<()> {
        if path == "/present" { Ok(()) } else { Err("file absent".into()) }
    }
}

#[derive(Default)]
struct Console {
    output: String,
    errors: String,
    captures: Vec<String>,
    forwards: Vec<String>,
}

impl Io for Console {
    fn write(&mut self, bytes: &[u8]) { self.output.push_str(std::str::from_utf8(bytes).unwrap()); }
    fn write_error(&mut self, text: &str) { self.errors.push_str(text); }
    fn execute(&mut self, line: &str, mode: Mode) -> Outcome<String> {
        match mode {
            Mode::Capture => self.captures.push(line.into()),
            Mode::Forward => self.forwards.push(line.into()),
        }
        match line {
            "token" => Ok("denied\n".into()),
            "fail" => Err(Failure::status(57, "failure".into())),
            "disconnected" => Err(Failure::new(72, "disconnected".into())),
            _ => Ok("ok\n".into()),
        }
    }
}

fn program(text: &str) -> Outcome<Plan<Fixture>> {
    compile(&[File { path: "/demo.nosh".into(), text: text.into() }], &[], Fixture::new(), None)
}

fn reject(text: &str, expected: &str) {
    let e = program(text).err().expect("invalid program accepted");
    assert!(e.message.contains(expected), "{e:?}");
}

#[test]
fn nested_collections_and_scalars() {
    let plan = program("assert ${ready} == true
for project in projects
    for f in project.files
        run show ${project.name} ${f} ${f.size}
    end
end").unwrap();
    // An empty collection gets one validation pass and no command.
    assert!(plan.environment().checked.contains(&"show empty placeholder 0".into()));
    let mut io = Console::default();
    plan.execute(&mut io, "test", false).unwrap();
    assert_eq!(io.captures, ["show core one 10", "show core two 20", "show ui three 30"]);
}

#[test]
fn only_real_references_request_data() {
    let plan = program("for p in projects\nprint text.ip} example.files\nprint ${p.name}\nend").unwrap();
    assert!(plan.environment().requested.iter().all(|(root, field)|
        root == "projects" && matches!(field.as_str(), "" | "name")));
    let mut io = Console::default();
    program("for p in projects\nrun show ${p.ip}\nend").unwrap().execute(&mut io, "test", false).unwrap();
    assert_eq!(io.captures, ["show abstract"; 3]);
}

#[test]
fn unknown_fields_empty_schema_and_scopes() {
    reject("for p in projects\nprint ${p.unknown}\nend", "unknown variable");
    reject("for p in projects\nfor x in p.missing\nprint bad\nend\nend", "unknown collection");
    reject("for p in projects\nprint ${p.name}\nend\nprint ${p.name}", "unknown variable");
    reject("for p in projects\nfor q in projects\nprint bad\nend\nend", "already in use");
    let mut env = Fixture::new();
    env.vars.insert("empty".into(), Value::List(Collection {
        sample: Some(Box::new(file("sample", 1))), ..Collection::default()
    }));
    let files = [File { path: "/x".into(), text: "for x in empty\nrun show ${x.missing}\nend".into() }];
    assert!(compile(&files, &[], env, None).err().unwrap().message.contains("unknown variable"));
}

#[test]
fn offline_and_live_policy() {
    reject("run show ok\nif ok == ok\nexit 0\nelse\nrun forbidden\nend", "denied in preview");
    let text = "let result = run token\nexec show ${result}";
    let mut io = Console::default();
    program(text).unwrap().execute(&mut io, "test", true).unwrap();
    assert!(io.forwards.is_empty() && io.captures.is_empty());
    assert!(io.output.contains("[show] exec show ${result}"));
    let e = program(text).unwrap().execute(&mut io, "test", false).unwrap_err();
    assert_eq!(io.captures, ["token"]);
    assert!(io.forwards.is_empty() && e.message.contains("denied at execution"));
}

#[test]
fn saved_status_and_transport_failure() {
    let text = "fn job\nrun fail\nrun skipped\nend\ncall job\nif exit_code != 0
let code = exit_code\nrun cleanup\nexit ${code}\nend";
    let mut io = Console::default();
    assert_eq!(program(text).unwrap().execute(&mut io, "test", false).unwrap_err().code, 57);
    assert_eq!(io.captures, ["fail", "cleanup"]);
    let p = program("if run disconnected\nexit 0\nelse\nexit 3\nend").unwrap();
    assert_eq!(p.execute(&mut io, "test", false).unwrap_err().code, 72);
}

#[test]
fn imports_and_typed_arguments() {
    let files = source::load("/demo.nosh", "args tag:color\ninclude lib.nosh\ncall emit ${tag}".into(),
        |path| Ok(path.into()), |path| {
            assert_eq!(path, "/lib.nosh");
            Ok("fn emit x\nexec show ${x}\nend".into())
        }).unwrap();
    assert!(compile(&files, &["purple"], Fixture::new(), None).is_err());
    let mut io = Console::default();
    let plan = compile(&files, &["red"], Fixture::new(), None).unwrap();
    plan.execute(&mut io, "test", false).unwrap();
    assert_eq!(io.forwards, ["show red"]);
    assert!(io.output.contains("/lib.nosh:2 [show]"));
}

#[test]
fn file_requirements_and_limits() {
    assert!(program("require file /present\nrun hello").unwrap().check_files().is_ok());
    let mut io = Console::default();
    let required = "require file /gone\nrun hello";
    assert!(program(required).unwrap().execute(&mut io, "test", true).is_ok());
    assert!(program(required).unwrap().execute(&mut io, "test", false).is_err());
    assert!(io.captures.is_empty());
    assert!(source::load("/large.nosh", "x".repeat(32769), |path| Ok(path.into()), |_| unreachable!()).is_err());
    reject(&"run check\n".repeat(1025), "too large");
    let files = [File { path: "/test".into(), text: "run show ${bad}".into() }];
    for bad in ["many words", "\x010\x02", "text\nrun other"] {
        let mut env = Fixture::default();
        env.vars.insert("bad".into(), word(bad));
        assert!(compile(&files, &[], env, None).is_err());
    }
}
