//! Compile scripts before calling any handlers. Loops use a bounded stack
//! of source iterators. Conditions become forward jumps in a flat plan, so
//! both branches are checked even if the first command will exit.
use super::*;

pub(super) struct Recipe<'a> {
    pub kind: &'a str,
    pub group: Option<&'a str>,
    pub encryption: bool,
    pub networks: &'a [config::Network],
}

#[derive(Clone, Copy)]
pub(super) enum Op {
    Run,
    If { otherwise: usize, comparison: bool },
    Else { end: usize },
    End,
    Exit(Option<u8>),
}

pub(super) struct Step {
    pub line: usize,
    pub node: usize,
    pub command: String,
    pub undo: Option<String>,
    pub op: Op,
}

pub(super) struct Plan {
    pub hosts: Vec<Node>,
    pub steps: Vec<Step>,
}

const MAX_DEPTH: usize = 16;
const MAX_STEPS: usize = 256;
const MAX_TEXT: usize = 65536;

type Lines<'a> = core::iter::Enumerate<core::str::Lines<'a>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Items {
    Hosts,
    Networks,
    Disks,
}

struct Binding<'a> {
    var: &'a str,
    items: Items,
    index: usize,
    limit: usize,
}

enum Block<'a> {
    For { binding: Binding<'a>, body: Lines<'a>, start: usize },
    If { branch: usize },
}

struct Compiler<'a> {
    plan: Plan,
    vars: Vec<(&'a str, &'a str)>,
    recipe: Option<Recipe<'a>>,
    blocks: Vec<(usize, Block<'a>)>,
    size: usize,
}

fn yes(b: bool) -> &'static str { if b { "yes" } else { "no" } }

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
        self.vars.iter().any(|(k, _)| *k == key) || self.bindings().any(|b| b.var == key)
            || (self.recipe.is_some() && matches!(key, "name" | "encryption"))
    }

    fn arguments(&mut self, rest: &'a str, args: &[&'a str]) -> Outcome<()> {
        for field in rest.split_whitespace() {
            let (key, ty) = field.split_once(':').unwrap_or((field, "word"));
            let &val = args.get(self.vars.len()).ok_or_else(|| format!("expected {}", rest))?;
            let valid = match ty {
                "name" => name(val),
                "subnet" => script::subnet(val),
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
                    self.plan.hosts = inventory()?;
                }
                (Items::Hosts, usize::from(source == "peers"), self.plan.hosts.len())
            }
            "networks" => {
                let cfg = self.recipe.as_ref().filter(|r| r.kind == "vnet" && !r.networks.is_empty())
                    .ok_or("no VNet networks configured")?;
                (Items::Networks, 0, cfg.networks.len())
            }
            _ => {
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
        if let Some((_, value)) = self.vars.iter().find(|(k, _)| *k == key) { return Ok(String::from(*value)); }
        if let Some(cfg) = &self.recipe {
            if key == "name" { return cfg.group.map(String::from).ok_or_else(|| "missing group name".into()); }
            if key == "encryption" && cfg.kind == "nbs" { return Ok(yes(cfg.encryption).into()); }
        }
        let (var, field) = key.split_once('.').unwrap_or((key, ""));
        let unknown = || format!("unknown variable {}", key);
        let b = self.bindings().find(|b| b.var == var).ok_or_else(unknown)?;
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
            Items::Networks => {
                let net = self.recipe.as_ref().and_then(|r| r.networks.get(b.index)).ok_or_else(unknown)?;
                match field {
                    "" | "name" => Ok(net.name.clone()),
                    "subnet" => Ok(net.subnet.clone()),
                    "mtu" => Ok(net.mtu.to_string()),
                    "encryption" => Ok(yes(net.encrypted).into()),
                    _ => Err(unknown().into()),
                }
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

    fn emit(&mut self, line: usize, op: Op, command: String, undo: Option<String>) -> Outcome<()> {
        self.size += command.len() + undo.as_ref().map_or(0, String::len);
        if self.size > MAX_TEXT || self.plan.steps.len() >= MAX_STEPS { return Err("script too large".into()); }
        let node = self.host().map_or(0, |h| h.index);
        self.plan.steps.push(Step { line, node, command, undo, op });
        Ok(())
    }

    fn instruction(&mut self, line: usize, text: &'a str, lines: &mut Lines<'a>) -> Outcome<()> {
        let (op, rest) = split(text);
        if matches!(op, "for" | "if") && self.blocks.len() >= MAX_DEPTH {
            return Err("script nesting too deep".into());
        }
        let node = self.host().map_or(0, |h| h.index);
        let here = self.plan.steps.len();
        match op {
            "for" => {
                let binding = self.binding(rest)?;
                self.blocks.push((line, Block::For { binding, body: lines.clone(), start: here }));
            }
            "if" => {
                let comparison = !matches!(split(rest).0, "run" | "expect");
                let test = self.expand(rest)?;
                if comparison {
                    let (left, tail) = split(&test);
                    let (operator, right) = split(tail);
                    if left.is_empty() || !matches!(operator, "==" | "!=") || right.is_empty()
                        || right.contains(char::is_whitespace)
                    {
                        return Err("expected if run ..., if expect ..., or if <word> ==|!= <word>".into());
                    }
                } else {
                    steps::validate(&test, node)?;
                }
                self.emit(line, Op::If { otherwise: 0, comparison }, format!("if {}", test), None)?;
                self.blocks.push((line, Block::If { branch: here }));
            }
            "else" if rest.is_empty() => {
                let Some((_, Block::If { branch })) = self.blocks.last_mut() else { return Err("unexpected else".into()) };
                let Op::If { otherwise, .. } = &mut self.plan.steps[*branch].op else { return Err("duplicate else".into()) };
                *otherwise = here + 1;
                *branch = here;
                self.emit(line, Op::Else { end: 0 }, "else".into(), None)?;
            }
            "end" if rest.is_empty() => {
                match self.blocks.pop().ok_or("unexpected end")? {
                    (_, Block::If { branch }) => {
                        match &mut self.plan.steps[branch].op {
                            Op::If { otherwise, .. } => *otherwise = here + 1,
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
                let code = match value.as_str() {
                    "" | "$?" => None,
                    _ if value.bytes().all(|b| b.is_ascii_digit()) => Some(value.parse::<u8>().map_err(|_| "exit code must be 0..255")?),
                    _ => return Err("expected exit [0..255|$?]".into()),
                };
                self.emit(line, Op::Exit(code), format!("exit {}", code.map_or_else(|| "$?".into(), |n| n.to_string())), None)?;
            }
            _ => {
                let (action, undo) = if op == "do" {
                    let (action, undo) = rest.split_once(" undo ").ok_or("expected do run ... undo run ...")?;
                    if !action.starts_with("run ") || !undo.starts_with("run ") {
                        return Err("expected do run ... undo run ...".into());
                    }
                    let undo = self.expand(undo)?;
                    steps::validate(&undo, node).map_err(|e| e.at("undo".into()))?;
                    (action, Some(undo))
                } else {
                    (text, None)
                };
                // Substitutions can supply operands, never the directive.
                if split(action).0.contains('$') { return Err("expected a literal step".into()); }
                let cmd = self.expand(action)?;
                steps::validate(&cmd, node)?;
                self.emit(line, Op::Run, cmd, undo)?;
            }
        }
        Ok(())
    }
}

pub(super) fn compile(source: &str, args: &[&str], supplied: &[Node], recipe: Option<Recipe<'_>>) -> Outcome<Plan> {
    let hosts = if recipe.as_ref().is_some_and(|r| r.kind == "panel") { Vec::new() } else { supplied.to_vec() };
    let mut compiler = Compiler {
        plan: Plan { hosts, steps: Vec::new() }, vars: Vec::new(), recipe, blocks: Vec::new(), size: 0,
    };
    let mut header = true;
    let mut body = false;
    let mut lines = source.lines().enumerate();
    // Bound repeated work even for empty loops with large comment blocks.
    let mut budget = MAX_TEXT;
    while let Some((i, text)) = lines.next() {
        let line = i + 1;
        if budget == 0 { return Err("too many expanded lines".into()); }
        budget -= 1;
        let text = text.trim();
        if text.is_empty() || text.starts_with('#') { continue; }
        if text.len() > 1023 || !text.bytes().all(|c| (32..127).contains(&c)) {
            return Err(format!("line {}: expected printable ASCII, at most 1023 bytes", line).into());
        }
        if header {
            header = false;
            if let Some(cfg) = &compiler.recipe {
                let file = if cfg.kind == "disks" { "nbs" } else { cfg.kind };
                if text != format!("config {}.toml", file) { return Err(format!("expected config {}.toml", file).into()); }
                continue;
            }
            if let ("args", rest) = split(text) {
                compiler.arguments(rest, args).map_err(|e| e.at(format!("line {}", line)))?;
                continue;
            }
        }
        if args.len() != compiler.vars.len() { return Err("unexpected arguments".into()); }
        compiler.instruction(line, text, &mut lines).map_err(|e| e.at(format!("line {}", line)))?;
        body = true;
    }
    if let Some((line, _)) = compiler.blocks.last() {
        return Err(format!("line {}: missing end", line).into());
    }
    if !body { return Err("empty script".into()); }
    Ok(compiler.plan)
}
