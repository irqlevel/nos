//! Compile scripts before calling any handlers. Loops use a bounded stack
//! of source iterators. Conditions become forward jumps in a flat plan, so
//! both branches are checked even if the first command will exit.
use super::*;

pub struct Table {
    pub name: &'static str,
    pub rows: Vec<Vec<(&'static str, String)>>,
}

pub struct Recipe<'a> {
    pub file: &'a str,
    pub globals: Vec<(&'a str, &'a str)>,
    pub tables: Vec<Table>,
}

#[derive(Clone, Copy)]
pub struct Test {
    pub negative: bool,
    pub shell: bool,
}

#[derive(Clone, Copy)]
pub enum Op {
    Run,
    Print,
    Exec,
    Let(usize),
    Assert(Test),
    If { otherwise: usize, test: Test },
    Else { end: usize },
    End,
    Exit(Option<u8>),
    IfCode { otherwise: usize, equal: bool, code: u32 },
    SaveCode(usize),
    ExitSaved(usize),
}

pub struct Step {
    pub file: usize,
    pub line: usize,
    pub command: String,
    // A following explicit status test can handle this instruction's failure.
    pub check: Option<usize>,
    pub input: Option<usize>,
    pub op: Op,
}

#[derive(Default)]
pub struct Plan {
    pub quiet: bool,
    pub hosts: Vec<Node>,
    pub steps: Vec<Step>,
    pub slots: Vec<String>,
    files: Vec<String>,
}

impl Plan {
    pub fn check_files(&self) -> Outcome<()> {
        for path in &self.files {
            if fs::size(path).unwrap_or(0) == 0 { return Err(format!("missing or empty {}", path).into()); }
        }
        Ok(())
    }
}

const MAX_DEPTH: usize = 16;
const MAX_STEPS: usize = 1024;
const MAX_TEXT: usize = 65536;

type Lines<'a> = core::iter::Enumerate<core::str::Lines<'a>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Items {
    Hosts,
    Table(usize),
    Disks,
}

struct Binding<'a> {
    var: &'a str,
    items: Items,
    index: usize,
    limit: usize,
}

#[derive(Clone)]
struct Function<'a> {
    name: &'a str,
    params: &'a str,
    file: usize,
    body: Lines<'a>,
}

struct Call<'a> {
    start: usize,
    function: usize,
    args: Vec<(&'a str, String)>,
    caller: Lines<'a>,
}

enum Block<'a> {
    Call(Call<'a>),
    For { binding: Binding<'a>, body: Lines<'a>, start: usize },
    If { branch: usize },
}

struct Compiler<'a> {
    files: &'a [source::File],
    plan: Plan,
    vars: Vec<(&'a str, &'a str)>,
    rest: Option<(&'a str, &'a [&'a str])>,
    recipe: Option<Recipe<'a>>,
    blocks: Vec<(usize, Block<'a>)>,
    size: usize,
    functions: Vec<Function<'a>>,
    // Start of the previous statement in this lexical block. In particular
    // the end of a loop cannot attach a test to its last iteration.
    previous: Option<usize>,
    codes: Vec<usize>,
    locals: Vec<(&'a str, usize, usize)>,
    literals: Vec<Option<String>>,
}

impl<'a> Compiler<'a> {
    fn bindings(&self) -> impl Iterator<Item = &Binding<'a>> {
        self.blocks.iter().filter_map(|(_, block)| match block {
            Block::For { binding, .. } => Some(binding),
            _ => None,
        })
    }

    fn host(&self) -> Option<&Binding<'a>> {
        self.bindings().find(|b| b.items == Items::Hosts)
    }

    fn used(&self, key: &str) -> bool {
        self.vars.iter().any(|(k, _)| *k == key)
            || self.rest.is_some_and(|(k, _)| k == key)
            || self.recipe.as_ref().is_some_and(|r| r.globals.iter().any(|(k, _)| *k == key))
            || self.scope().iter().any(|(_, block)| matches!(block, Block::For {binding, ..} if binding.var == key))
            || self.parameter(key).is_some() || self.slot(key).is_some()
    }

    fn arguments(&mut self, rest: &'a str, args: &'a [&'a str]) -> Outcome<()> {
        for field in rest.split_whitespace() {
            if self.rest.is_some() { return Err("variadic argument must be last".into()); }
            if let Some(key) = field.strip_prefix("...") {
                let tail = &args[self.vars.len()..];
                if !name(key) || self.used(key) || tail.len() > 32 || tail.iter().any(|word|
                    word.len() > 255 || !word.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-:/+=@".contains(&b)))
                {
                    return Err("invalid argument list".into());
                }
                self.rest = Some((key, tail));
                continue;
            }
            let (key, ty) = field.split_once(':').unwrap_or((field, "word"));
            let &val = args.get(self.vars.len()).ok_or_else(|| format!("expected {}", rest))?;
            let valid = match ty {
                "name" => name(val),
                "subnet" => config::valid_subnet(val),
                "confirm" => val == "confirm",
                "word" => val.len() <= 255 && val.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-:/".contains(&c)),
                _ => false,
            };
            if !valid || !name(key) || self.used(key) {
                return Err(format!("invalid argument {}", field).into());
            }
            self.vars.push((key, val));
        }
        Ok(())
    }

    fn binding(&mut self, rest: &'a str) -> Outcome<Binding<'a>> {
        let (var, clause) = split(rest);
        let ("in", source) = split(clause) else { return Err("expected for <variable> in <collection>".into()) };
        if !name(var) || self.used(var) { return Err(format!("invalid or duplicate variable {}", var).into()); }
        let (items, index, limit) = match source {
            "hosts" | "peers" => {
                if self.plan.hosts.is_empty() {
                    if self.recipe.is_some() { return Err("no hosts in this recipe".into()); }
                    self.plan.hosts = inventory(self.files)?;
                }
                (Items::Hosts, usize::from(source == "peers"), self.plan.hosts.len())
            }
            _ => {
                if let Some((index, table)) = self.recipe.as_ref().and_then(|r|
                    r.tables.iter().enumerate().find(|(_, table)| table.name == source))
                {
                    if table.rows.is_empty() { return Err(format!("no {} configured", source).into()); }
                    let items = Items::Table(index);
                    if self.bindings().any(|b| b.items == items) { return Err("collection already in use".into()); }
                    return Ok(Binding { var, items, index: 0, limit: table.rows.len() });
                }
                let host = self.host().filter(|h| source.strip_suffix(".disks") == Some(h.var))
                    .ok_or_else(|| format!("unknown collection {}", source))?;
                let count = self.plan.hosts.get(host.index).map_or(0, |node| node.disks.len());
                (Items::Disks, 0, count)
            }
        };
        if self.bindings().any(|b| b.items == items) { return Err("collection already in use".into()); }
        Ok(Binding { var, items, index, limit })
    }

    fn value(&self, key: &str) -> Outcome<String> {
        if let Some(value) = self.parameter(key) { return Ok(value.into()); }
        if let Some((_, value)) = self.vars.iter().find(|(k, _)| *k == key) { return Ok(String::from(*value)); }
        if let Some((var, args)) = self.rest {
            if key == var { return Ok(args.join(" ")); }
            if let Some((prefix, index)) = key.split_once('.') {
                if prefix == var {
                    if index == "count" { return Ok(args.len().to_string()); }
                    let n = index.parse::<usize>().ok().and_then(|i| i.checked_sub(1)).ok_or("expected argument index")?;
                    return Ok(String::from(args.get(n).copied().unwrap_or("-")));
                }
            }
        }
        if let Some(slot) = self.slot(key) {
            return Ok(self.literals[slot].clone().unwrap_or_else(|| format!("\x01{}\x02", slot)));
        }
        if let Some(cfg) = &self.recipe {
            if let Some((_, value)) = cfg.globals.iter().find(|(k, _)| *k == key) { return Ok((*value).into()); }
        }
        let (var, field) = key.split_once('.').unwrap_or((key, ""));
        let unknown = || format!("unknown variable {}", key);
        let b = self.scope().iter().find_map(|(_, block)| match block {
            Block::For { binding, .. } if binding.var == var => Some(binding),
            _ => None,
        }).ok_or_else(unknown)?;
        match b.items {
            Items::Hosts => {
                // An empty peer loop is checked once and its code discarded.
                let node = self.plan.hosts.get(b.index).or_else(|| self.plan.hosts.first()).ok_or("missing host")?;
                match field {
                    "" | "name" => Ok(node.name.clone()),
                    "nic" => Ok(node.nic.clone()),
                    "ip" if node.ip.is_unspecified() => Ok("<pending-ip>".into()),
                    "ip" => Ok(node.ip.to_string()),
                    _ => Err(unknown().into()),
                }
            }
            Items::Table(index) => {
                let field = if field.is_empty() { "name" } else { field };
                let row = self.recipe.as_ref().and_then(|r| r.tables.get(index))
                    .and_then(|table| table.rows.get(b.index)).ok_or_else(unknown)?;
                row.iter().find(|(k, _)| *k == field).map(|(_, v)| v.clone()).ok_or_else(|| unknown().into())
            }
            Items::Disks if field.is_empty() => {
                if b.limit == 0 { return Ok("disk:pending".into()); }
                self.host().and_then(|h| self.plan.hosts.get(h.index)).and_then(|n| n.disks.get(b.index))
                    .cloned().ok_or_else(|| unknown().into())
            }
            Items::Disks => Err(unknown().into()),
        }
    }

    fn expand(&self, mut rest: &str) -> Outcome<String> {
        let mut out = String::new();
        while let Some((before, after)) = rest.split_once("${") {
            out.push_str(before);
            let (key, tail) = after.split_once('}').ok_or("unfinished variable")?;
            out.push_str(&self.value(key)?);
            if out.len() > 1023 { return Err("line too long".into()); }
            rest = tail;
        }
        out.push_str(rest);
        if out.len() > 1023 { return Err("line too long".into()); }
        Ok(out)
    }

    fn current(&self) -> Option<&Call<'a>> {
        self.blocks.iter().rev().find_map(|(_, block)| match block { Block::Call(c) => Some(c), _ => None })
    }

    fn file(&self) -> usize {
        self.current().map_or(0, |c| self.functions[c.function].file)
    }

    fn depth(&self) -> usize {
        self.blocks.iter().rposition(|(_, block)| matches!(block, Block::Call(_))).map_or(0, |i| i + 1)
    }

    fn scope(&self) -> &[(usize, Block<'a>)] { &self.blocks[self.depth()..] }

    fn parameter(&self, key: &str) -> Option<&str> {
        self.current()?.args.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str())
    }

    fn slot(&self, key: &str) -> Option<usize> {
        let start = self.depth();
        self.locals.iter().rev().find(|(k, _, depth)| *depth >= start && *k == key).map(|(_, slot, _)| *slot)
    }

    fn check(&mut self, step: &str) -> Outcome<()> {
        steps::preflight(step, &mut self.plan.hosts, self.files)
    }

    fn call(&mut self, line: usize, rest: &str, lines: &mut Lines<'a>) -> Outcome<()> {
        let (key, args) = split(rest);
        let index = self.functions.iter().position(|f| f.name == key)
            .ok_or_else(|| format!("unknown function {}", key))?;
        if self.blocks.iter().any(|(_, b)| matches!(b, Block::Call(c) if c.function == index)) {
            return Err(format!("recursive call to {}", key).into());
        }
        let function = &self.functions[index];
        let mut actual = Vec::new();
        let mut tail = args;
        for param in function.params.split_whitespace() {
            if tail.is_empty() { return Err(format!("missing argument {}", param).into()); }
            let (value, more) = if param.starts_with("...") { (tail, "") } else { split(tail) };
            actual.push((param.trim_start_matches("..."), self.expand(value)?));
            tail = more;
        }
        if !tail.is_empty() { return Err(format!("too many arguments for {}", key).into()); }
        let call = Call {
            start: self.plan.steps.len(), function: index, args: actual,
            caller: core::mem::replace(lines, function.body.clone()),
        };
        self.blocks.push((line, Block::Call(call)));
        Ok(())
    }

    fn emit(&mut self, line: usize, op: Op, command: String, input: Option<usize>) -> Outcome<()> {
        self.size += command.len();
        if self.size > MAX_TEXT || self.plan.steps.len() >= MAX_STEPS { return Err("script too large".into()); }
        self.plan.steps.push(Step { file: self.file(), line, command, check: None, input, op });
        Ok(())
    }

    fn input(&self, expr: &str) -> Outcome<usize> {
        let (var, _) = split(expr);
        self.slot(var).ok_or_else(|| format!("unknown local {}", var).into())
    }

    fn test(&mut self, line: usize, prefix: &str, rest: &str) -> Outcome<()> {
        let (negative, expr) = match split(rest) { ("not", s) => (true, s), _ => (false, rest) };
        let test = self.expand(expr)?;
        let input = match split(expr) {
            ("run" | "expect", _) => { self.check(&test)?; None }
            ("line" | "row" | "starts" | "contains", data) => {
                if split(data).1.is_empty() { return Err("missing pattern".into()); }
                Some(self.input(data)?)
            }
            _ => {
                let (left, tail) = split(&test);
                let (operator, right) = split(tail);
                if left.is_empty() || !matches!(operator, "==" | "!=") || right.is_empty()
                    || right.contains(char::is_whitespace)
                {
                    return Err("expected command, predicate or <word> ==|!= <word>".into());
                }
                None
            }
        };
        let mode = Test { negative, shell: matches!(split(expr).0, "run" | "expect") };
        let op = if prefix == "if" { Op::If { otherwise: 0, test: mode } } else { Op::Assert(mode) };
        self.emit(line, op, format!("{} {}{}", prefix, if negative { "not " } else { "" }, test), input)
    }

    fn assign(&mut self, line: usize, rest: &'a str) -> Outcome<()> {
        let (var, rhs) = split(rest);
        let ("=", rhs) = split(rhs) else { return Err("expected let <name> = <expression>".into()) };
        if !name(var) || self.used(var) { return Err(format!("invalid or duplicate local {}", var).into()); }
        let expr = rhs;
        let value = self.expand(expr)?;
        let input = match split(expr) {
            ("ask", prompt) if !prompt.is_empty() => None,
            ("run", _) => { self.check(&value)?; None }
            (kind @ ("row" | "after" | "hex" | "word"), data) => {
                let (_, arg) = split(data);
                let numbered = matches!(arg.parse::<usize>(), Ok(1..=1023));
                if arg.is_empty() || (kind == "word" && !numbered && arg != "last") || (kind == "hex" && !numbered) {
                    return Err(format!("invalid {} selector", kind).into());
                }
                Some(self.input(data)?)
            }
            _ if !value.is_empty() && !value.contains(char::is_whitespace) => None,
            _ => return Err("expected run, a single word, row, after, word or hex".into()),
        };
        let slot = self.plan.slots.len();
        if slot >= MAX_STEPS { return Err("too many variables".into()); }
        let save = expr == "exit_code";
        let literal = !save && input.is_none() && !matches!(split(&value).0, "run" | "ask");
        self.literals.push(literal.then(|| value.clone()));
        self.plan.slots.push(var.into());
        self.locals.push((var, slot, self.blocks.len()));
        if save {
            self.codes.push(slot);
            self.emit(line, Op::SaveCode(slot), value, None)
        } else {
            self.emit(line, Op::Let(slot), value, input)
        }
    }

    fn instruction(&mut self, line: usize, text: &'a str, lines: &mut Lines<'a>) -> Outcome<()> {
        let (op, rest) = split(text);
        if matches!(op, "for" | "if" | "call") && self.blocks.len() >= MAX_DEPTH {
            return Err("script nesting too deep".into());
        }
        let here = self.plan.steps.len();
        let previous = self.previous.take();
        match op {
            "print" => {
                let msg = self.expand(rest)?;
                self.emit(line, Op::Print, msg, None)?;
            }
            "exec" => {
                let cmd = self.expand(rest)?;
                self.check(&format!("exec {}", cmd))?;
                self.emit(line, Op::Exec, cmd, None)?;
            }
            "call" => self.call(line, rest, lines)?,
            "let" => self.assign(line, rest)?,
            "assert" => self.test(line, op, rest)?,
            "for" => {
                let binding = self.binding(rest)?;
                self.blocks.push((line, Block::For { binding, body: lines.clone(), start: here }));
            }
            "if" => {
                if let ("exit_code", comparison) = split(rest) {
                    let start = previous.ok_or("if exit_code must immediately follow run, expect, let, assert or call")?;
                    let (operator, number) = split(comparison);
                    let equal = match operator {
                        "==" => true,
                        "!=" => false,
                        _ => return Err("expected if exit_code ==|!= <number>".into()),
                    };
                    let code = number.parse::<u32>().map_err(|_| "expected unsigned exit code")?;
                    // A call expands inline. Preserve checks in the callee
                    // and skip the rest of the call on an unhandled failure.
                    for step in &mut self.plan.steps[start..] {
                        if !matches!(step.op, Op::Exit(_) | Op::ExitSaved(_) | Op::Exec) {
                            step.check.get_or_insert(here);
                        }
                    }
                    self.emit(line, Op::IfCode { otherwise: 0, equal, code }, text.into(), None)?;
                } else {
                    self.test(line, op, rest)?;
                }
                self.blocks.push((line, Block::If { branch: here }));
            }
            "else" if rest.is_empty() => {
                let Some((_, Block::If { branch })) = self.blocks.last_mut() else { return Err("unexpected else".into()) };
                match &mut self.plan.steps[*branch].op {
                    Op::If { otherwise, .. } | Op::IfCode { otherwise, .. } => *otherwise = here + 1,
                    _ => return Err("duplicate else".into()),
                }
                *branch = here;
                self.locals.retain(|(_, _, depth)| *depth < self.blocks.len());
                self.emit(line, Op::Else { end: 0 }, "else".into(), None)?;
            }
            "end" if rest.is_empty() => {
                self.locals.retain(|(_, _, depth)| *depth < self.blocks.len());
                match self.blocks.pop().ok_or("unexpected end")? {
                    (_, Block::Call(call)) => {
                        *lines = call.caller;
                        self.previous = Some(call.start);
                    }
                    (_, Block::If { branch }) => {
                        match &mut self.plan.steps[branch].op {
                            Op::If { otherwise, .. } | Op::IfCode { otherwise, .. } => *otherwise = here + 1,
                            Op::Else { end } => *end = here + 1,
                            _ => return Err("invalid if block".into()),
                        }
                        self.emit(line, Op::End, "end".into(), None)?;
                    }
                    (start_line, Block::For { mut binding, body, start }) => {
                        if binding.index >= binding.limit {
                            self.plan.steps.truncate(start);
                        } else if binding.index + 1 < binding.limit {
                            binding.index += 1;
                            *lines = body.clone();
                            self.blocks.push((start_line, Block::For { binding, body, start }));
                        }
                    }
                }
            }
            "else" | "end" => return Err(format!("{} takes no arguments", op).into()),
            "exit" => {
                let value = self.expand(rest)?;
                let action = match value.as_str() {
                    "" | "$?" | "exit_code" => Op::Exit(None),
                    s if s.bytes().all(|b| b.is_ascii_digit()) => {
                        Op::Exit(Some(s.parse::<u8>().map_err(|_| "exit code must be 0..255")?))
                    }
                    s => {
                        let slot = s.strip_prefix('\x01').and_then(|s| s.strip_suffix('\x02'))
                            .and_then(|s| s.parse::<usize>().ok()).filter(|n| self.codes.contains(n))
                            .ok_or("expected exit [0..255|exit_code|$?|saved code]")?;
                        Op::ExitSaved(slot)
                    }
                };
                self.emit(line, action, format!("exit {}", if value.is_empty() { "$?" } else { &value }), None)?;
            }
            "run" | "expect" => {
                let cmd = self.expand(text)?;
                self.check(&cmd)?;
                self.emit(line, Op::Run, cmd, None)?;
            }
            _ => return Err(format!("invalid step '{}'", op).into()),
        }
        if matches!(op, "run" | "expect" | "let" | "assert") {
            self.previous = Some(here);
        }
        Ok(())
    }

    fn definition(&mut self, file: usize, signature: &'a str, lines: &mut Lines<'a>) -> Outcome<()> {
        let (key, params) = split(signature);
        if !name(key) || self.functions.iter().any(|f| f.name == key) {
            return Err(format!("invalid or duplicate function {}", key).into());
        }
        if self.functions.len() >= 128 { return Err("too many functions".into()); }
        let mut seen = Vec::new();
        let mut words = params.split_whitespace().peekable();
        while let Some(p) = words.next() {
            let var = p.strip_prefix("...").unwrap_or(p);
            if !name(var) || seen.contains(&var) || (p != var && words.peek().is_some()) {
                return Err(format!("invalid parameter {}", p).into());
            }
            seen.push(var);
        }
        self.functions.push(Function { name: key, params, file, body: lines.clone() });
        let mut depth = 1;
        for (_, line) in lines {
            match split(line).0 {
                "fn" => return Err("nested function declaration".into()),
                "for" | "if" => depth += 1,
                "end" => { depth -= 1; if depth == 0 { return Ok(()); } }
                _ => (),
            }
        }
        Err(format!("function {} missing end", key).into())
    }
}

pub fn compile(files: &[source::File], args: &[&str], supplied: &[Node], recipe: Option<Recipe<'_>>) -> Outcome<Plan> {
    let mut compiler = Compiler {
        files,
        plan: Plan { hosts: supplied.to_vec(), ..Plan::default() }, vars: Vec::new(), rest: None, recipe,
        blocks: Vec::new(), size: 0, functions: Vec::new(), previous: None, codes: Vec::new(), locals: Vec::new(), literals: Vec::new(),
    };
    let mut header = true;
    let mut body = false;
    let mut budget = MAX_TEXT;
    // Libraries contain declarations only. All calls expand before dispatch.
    for file in (0..files.len()).rev() {
        let mut lines = files[file].text.lines().enumerate();
        while let Some((i, text)) = lines.next() {
            let line = i + 1;
            if budget == 0 { return Err("too many expanded lines".into()); }
            budget -= 1;
            let text = text.trim();
            if text.is_empty() || text.starts_with('#') { continue; }
            if text.len() > 1023 || !text.bytes().all(|c| (32..127).contains(&c)) {
                return Err(format!("line {}: expected printable ASCII, at most 1023 bytes", line).into());
            }
            if file == 0 && header {
                header = false;
                if let Some(cfg) = &compiler.recipe {
                    if text != format!("config {}.toml", cfg.file) { return Err(format!("expected config {}.toml", cfg.file).into()); }
                    continue;
                }
                if let ("args", rest) = split(text) {
                    compiler.arguments(rest, args).map_err(|e| e.at(format!("line {}", line)))?;
                    continue;
                }
            }
            if !body {
                match split(text) {
                    ("quiet", "") if file == 0 => { compiler.plan.quiet = true; continue; }
                    ("include", _) => continue,
                    ("fn", params) => {
                        compiler.definition(file, params, &mut lines).map_err(|e| e.at(format!("{}:{}", files[file].path, line)))?;
                        continue;
                    }
                    ("require", rest) if file == 0 => {
                        let ("file", path) = split(rest) else { return Err("expected require file /path".into()) };
                        if !path.starts_with('/') || path.contains(char::is_whitespace) { return Err("invalid required file".into()); }
                        compiler.plan.files.push(path.into());
                        continue;
                    }
                    _ if file != 0 => return Err(format!("{}:{}: expected include or fn", files[file].path, line).into()),
                    _ => (),
                }
            }
            if compiler.rest.is_none() && args.len() != compiler.vars.len() { return Err("unexpected arguments".into()); }
            body = true;
            let origin = compiler.file();
            compiler.instruction(line, text, &mut lines).map_err(|e| e.at(if origin == 0 {
                format!("line {}", line)
            } else { format!("{}:{}", files[origin].path, line) }))?;
        }
    }
    if let Some((line, _)) = compiler.blocks.last() {
        return Err(format!("line {}: missing end", line).into());
    }
    if !body { return Err("empty script".into()); }
    Ok(compiler.plan)
}
