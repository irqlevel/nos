//! Values captured by a script never become new source lines. A command
//! argument may use only a single printable word. The plan and diagnostics
//! keep the original variable names, including on the rollback path.
use super::*;

pub(super) struct Values {
    slots: Vec<Option<String>>,
    bytes: usize,
}

fn row<'a>(table: &'a str, prefix: &str) -> Option<&'a str> {
    table.lines().find(|line| {
        let mut words = line.split_whitespace();
        prefix.split_whitespace().all(|word| words.next() == Some(word))
    })
}

pub(super) fn predicate(data: &str, test: &str) -> bool {
    let (kind, operands) = split(test);
    let (_, pattern) = split(operands);
    match kind {
        "contains" => data.contains(pattern),
        "starts" => data.starts_with(pattern),
        "row" => row(data, pattern).is_some(),
        "line" => data.lines().any(|line| line.trim() == pattern),
        _ => false,
    }
}

pub(super) fn extract(data: &str, expr: &str) -> Outcome<String> {
    let (kind, operands) = split(expr);
    let (_, arg) = split(operands);
    let n = arg.parse::<usize>().unwrap_or(0);
    let result = match kind {
        "row" => row(data, arg),
        "after" => data.split_once(arg).and_then(|(_, tail)| tail.split_whitespace().next()),
        "word" if arg == "last" => data.split_whitespace().next_back(),
        "word" => n.checked_sub(1).and_then(|i| data.split_whitespace().nth(i)),
        "hex" => data.lines().map(str::trim).find(|s| s.len() == n && s.bytes().all(|c| c.is_ascii_hexdigit())),
        _ => None,
    };
    result.map(String::from).ok_or_else(|| "no matching field in captured output".into())
}

impl Values {
    pub fn new(count: usize) -> Self {
        Self { slots: alloc::vec![None; count], bytes: 0 }
    }

    pub fn get(&self, slot: usize) -> Outcome<&str> {
        self.slots.get(slot).and_then(Option::as_deref).ok_or_else(|| "unset local variable".into())
    }

    pub fn put(&mut self, slot: usize, mut value: String) -> Outcome<()> {
        while value.ends_with(['\r', '\n']) { value.pop(); }
        if self.bytes + value.capacity() > 256 * 1024 { return Err("captured data exceeds 256 KiB".into()); }
        self.bytes += value.capacity();
        self.slots[slot] = Some(value);
        Ok(())
    }

    /// The compiler emits internal slot references with delimiters which
    /// cannot appear in source, arguments, or inventory fields.
    pub fn render(&self, mut text: &str, display: Option<&[String]>) -> Outcome<String> {
        let mut result = String::new();
        while let Some((head, rest)) = text.split_once('\x01') {
            let (index, tail) = rest.split_once('\x02').ok_or("invalid slot")?;
            let slot = index.parse::<usize>().map_err(|_| "invalid slot")?;
            result.push_str(head);
            if let Some(names) = display {
                result.push_str("${");
                result.push_str(names.get(slot).ok_or("invalid slot")?);
                result.push('}');
            } else {
                let word = self.get(slot)?;
                if word.is_empty() || !word.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-:/+=@".contains(&b)) {
                    return Err("expected a single word, select a field from the output".into());
                }
                if word.len() > 1023 { return Err("captured word too long".into()); }
                result.push_str(word);
            }
            if result.len() > 1023 { return Err("expanded line too long".into()); }
            text = tail;
        }
        result.push_str(text);
        if result.len() > 1023 { return Err("expanded line too long".into()); }
        Ok(result)
    }
}
