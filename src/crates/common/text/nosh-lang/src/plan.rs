//! Compile scripts before calling any handlers. Loops use a bounded stack
//! of source iterators. Conditions become forward jumps in a flat plan, so
//! both branches are checked even if the first command will exit.
use super::*;

use data::Collection;

#[derive(Clone, Copy)]
pub(crate) struct Test {
    pub negative: bool,
    pub shell: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Assignment { Literal, Ask, Capture, Extract(usize) }

#[derive(Clone, Copy)]
pub(crate) enum Op {
    Run,
    Print,
    Exec,
    Let(usize, Assignment),
    Return,
    Assert(Test),
    If { otherwise: usize, test: Test },
    Else { end: usize },
    End,
    Exit(Option<u8>),
    IfCode { otherwise: usize, equal: bool, code: u32 },
    SaveCode(usize),
    ExitSaved(usize),
}

impl Op {
    pub(crate) fn counted(self) -> bool {
        !matches!(self, Self::Else { .. } | Self::End | Self::Return)
    }
}

pub(crate) struct Step {
    pub file: usize,
    pub line: usize,
    pub command: String,
    // A following explicit status test can handle this instruction's failure.
    pub check: Option<usize>,
    pub input: Option<usize>,
    pub op: Op,
}

pub struct Plan<E> {
    pub(crate) env: E,
    pub(crate) quiet: bool,
    pub(crate) steps: Vec<Step>,
    pub(crate) slots: Vec<String>,
    pub(crate) paths: Vec<String>,
    required: Vec<String>,
}

impl<E: Environment> Plan<E> {
    pub fn environment(&self) -> &E { &self.env }
    pub fn into_environment(self) -> E { self.env }

    pub fn check_files(&self) -> Outcome<()> {
        for path in &self.required {
            self.env.check_file(path)?;
        }
        Ok(())
    }
}

const MAX_DEPTH: usize = 16;
const MAX_STEPS: usize = 1024;
const MAX_TEXT: usize = 65536;

type Lines<'a> = core::iter::Enumerate<core::str::Lines<'a>>;

/// Paths contain indices into the environment's ordered snapshot. The
/// compiler can request another field without retaining a borrow of a row.
struct Binding<'a> {
    var: &'a str,
    root: &'a str,
    path: Vec<(usize, &'a str)>,
    group: Option<String>,
    index: usize,
    limit: usize,
}

impl Binding<'_> {
    fn collection<'e>(&self, env: &'e dyn Environment) -> Outcome<&'e Collection> {
        let mut list = env.variable(self.root).and_then(Value::list)
            .ok_or_else(|| format!("unknown collection {}", self.root))?;
        for &(index, field) in &self.path {
            list = list.row(index)?.field(field).and_then(Value::list)
                .ok_or_else(|| format!("unknown collection {}", field))?;
        }
        Ok(list)
    }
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

struct Compiler<'a, E> {
    plan: Plan<E>,
    vars: Vec<(&'a str, &'a str)>,
    rest: Option<(&'a str, &'a [&'a str])>,
    blocks: Vec<(usize, Block<'a>)>,
    size: usize,
    actions: usize,
    functions: Vec<Function<'a>>,
    // Start of the previous statement in this lexical block. In particular
    // the end of a loop cannot attach a test to its last iteration.
    previous: Option<usize>,
    codes: Vec<usize>,
    locals: Vec<(&'a str, usize, usize)>,
    literals: Vec<Option<String>>,
}

impl<'a, E: Environment> Compiler<'a, E> {
    fn bindings(&self) -> impl Iterator<Item = &Binding<'a>> {
        self.blocks.iter().filter_map(|(_, block)| match block {
            Block::For { binding, .. } => Some(binding),
            _ => None,
        })
    }

    fn binding_for(&self, var: &str) -> Option<&Binding<'a>> {
        self.scope().iter().find_map(|(_, block)| match block {
            Block::For { binding, .. } if binding.var == var => Some(binding),
            _ => None,
        })
    }

    fn used(&self, key: &str) -> bool {
        self.vars.iter().any(|(k, _)| *k == key)
            || self.rest.is_some_and(|(k, _)| k == key)
            || self.plan.env.variable(key).is_some_and(|v| v.list().is_none())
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
                "word" => val.len() <= 255 && val.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-:/".contains(&c)),
                _ => self.plan.env.valid_argument(ty, val),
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
        let (root, path) = if let Some((parent, field)) = source.split_once('.') {
            let outer = self.binding_for(parent).ok_or_else(|| format!("unknown collection {}", source))?;
            let mut path = outer.path.clone();
            path.push((outer.index, field));
            (outer.root, path)
        } else { (source, Vec::new()) };
        let mut binding = Binding { var, root, path, group: None, index: 0, limit: 0 };
        let field = binding.path.first().map_or("", |&(_, f)| f);
        self.plan.env.request(root, field)?;
        let list = binding.collection(&self.plan.env)?;
        binding.limit = list.rows.len();
        binding.group = list.group.clone();
        if self.bindings().any(|other|
            (other.root == binding.root && other.path == binding.path)
            || (binding.group.is_some() && binding.group == other.group))
        {
            return Err("collection already in use".into());
        }
        Ok(binding)
    }

    fn value(&mut self, key: &str) -> Outcome<String> {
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
        let (var, field) = key.split_once('.').unwrap_or((key, ""));
        let unknown = || format!("unknown variable {}", key);
        if let Some(binding) = self.binding_for(var) {
            if binding.path.is_empty() && !field.is_empty() {
                let root = binding.root;
                self.plan.env.request(root, field)?;
            }
            let binding = self.binding_for(var).ok_or_else(unknown)?;
            let list = binding.collection(&self.plan.env)?;
            return list.row(binding.index)?.field(field).ok_or_else(unknown)?.word();
        }
        self.plan.env.variable(var).and_then(|v| v.field(field)).ok_or_else(unknown)?.word()
    }

    fn expand(&mut self, mut rest: &str) -> Outcome<String> {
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
        self.plan.env.validate(steps::parse(step)?.0)
    }

    fn call(&mut self, line: usize, rest: &str, lines: &mut Lines<'a>) -> Outcome<()> {
        let (key, args) = split(rest);
        let index = self.functions.iter().position(|f| f.name == key)
            .ok_or_else(|| format!("unknown function {}", key))?;
        if self.blocks.iter().any(|(_, b)| matches!(b, Block::Call(c) if c.function == index)) {
            return Err(format!("recursive call to {}", key).into());
        }
        let function = self.functions[index].clone();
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
            caller: core::mem::replace(lines, function.body),
        };
        self.blocks.push((line, Block::Call(call)));
        Ok(())
    }

    fn emit(&mut self, line: usize, op: Op, command: String, input: Option<usize>) -> Outcome<()> {
        self.size += command.len();
        // A branch end or an inlined return is not a user-visible step.
        // Bound both the work and the memory occupied by control flow.
        self.actions += usize::from(op.counted());
        if self.size > MAX_TEXT || self.actions > MAX_STEPS || self.plan.steps.len() >= MAX_STEPS * 2 {
            return Err("script too large".into());
        }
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
        // Decide from the source expression. Arguments named "ask" or
        // "run" are data, even when the compiler can fold their values.
        let kind = match split(expr) {
            ("ask", prompt) if !prompt.is_empty() => Assignment::Ask,
            ("run", _) => { self.check(&value)?; Assignment::Capture }
            (kind @ ("row" | "after" | "hex" | "word"), data) => {
                let (_, arg) = split(data);
                let numbered = matches!(arg.parse::<usize>(), Ok(1..=1023));
                if arg.is_empty() || (kind == "word" && !numbered && arg != "last") || (kind == "hex" && !numbered) {
                    return Err(format!("invalid {} selector", kind).into());
                }
                Assignment::Extract(self.input(data)?)
            }
            _ if !value.is_empty() && !value.contains(char::is_whitespace) => Assignment::Literal,
            _ => return Err("expected run, a single word, row, after, word or hex".into()),
        };
        let slot = self.plan.slots.len();
        if slot >= MAX_STEPS { return Err("too many variables".into()); }
        let save = expr == "exit_code";
        let literal = !save && matches!(kind, Assignment::Literal);
        self.literals.push(literal.then(|| value.clone()));
        self.plan.slots.push(var.into());
        self.locals.push((var, slot, self.blocks.len()));
        if save {
            self.codes.push(slot);
            self.emit(line, Op::SaveCode(slot), value, None)
        } else {
            self.emit(line, Op::Let(slot, kind), value, None)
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
                        self.emit(line, Op::Return, String::new(), None)?;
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

pub fn compile<E: Environment>(files: &[source::File], args: &[&str], env: E, expected_header: Option<&str>) -> Outcome<Plan<E>> {
    let mut compiler = Compiler {
        plan: Plan {
            env, quiet: false, steps: Vec::new(), slots: Vec::new(),
            paths: files.iter().map(|f| f.path.clone()).collect(), required: Vec::new(),
        },
        vars: Vec::new(), rest: None,
        blocks: Vec::new(), size: 0, actions: 0, functions: Vec::new(), previous: None, codes: Vec::new(), locals: Vec::new(), literals: Vec::new(),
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
                if let Some(expected) = expected_header {
                    if text != expected { return Err(format!("expected {}", expected).into()); }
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
                        compiler.plan.required.push(path.into());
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
