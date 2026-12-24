//! Fixed GRUB environment blocks. All fields fit in their first sector.
//! A trial changes only once.env on the ESP that booted the running kernel.
use core::fmt::{self, Write};
use super::{File, Result, SLOT_BYTES, ENV_BYTES};

const HEADER: &str = "# GRUB Environment Block\n";
const BAD: &str = "invalid boot environment";
const NONE: char = '-';
pub const BASE: char = 'x';

struct Env<'a>(&'a mut [u8], usize);
impl Write for Env<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.1 + s.len();
        self.0.get_mut(self.1..end).ok_or(fmt::Error)?.copy_from_slice(s.as_bytes());
        self.1 = end;
        Ok(())
    }
}

fn fields(bytes: &[u8]) -> Result<impl Iterator<Item = &str>> {
    let text = core::str::from_utf8(bytes).map_err(|_| BAD)?;
    Ok(text.strip_prefix(HEADER).ok_or(BAD)?.trim_end_matches('#').lines())
}

fn slot(word: Option<&str>, key: &str) -> Result<char> {
    match word.and_then(|s| s.strip_prefix(key)) {
        Some("a") => Ok('a'), Some("b") => Ok('b'), Some("x") => Ok(BASE),
        Some("-") => Ok(NONE), _ => Err(BAD),
    }
}

pub fn once(bytes: &[u8; ENV_BYTES]) -> Result<char> {
    let mut lines = fields(bytes)?;
    let value = slot(lines.next(), "nos_once=")?;
    if value == NONE || lines.next().is_some() { return Err(BAD); }
    let mut canonical = [0; ENV_BYTES];
    set_once(&mut canonical, value)?;
    if bytes != &canonical { return Err(BAD); }
    Ok(value)
}

pub fn set_once(bytes: &mut [u8; ENV_BYTES], value: char) -> Result<()> {
    bytes.fill(b'#');
    write!(Env(bytes, 0), "{HEADER}nos_once={value}\n").map_err(|_| BAD)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct State {
    pub active: char,
    pub previous: char,
    pub staged: char,
    a: usize,
    b: usize,
}

impl State {
    pub const EMPTY: Self = Self { active: BASE, previous: NONE, staged: NONE, a: 0, b: 0 };
    pub fn parse(bytes: &[u8; ENV_BYTES], array: &str, generation: &str) -> Result<Self> {
        let mut lines = fields(bytes)?;
        if lines.next().and_then(|s| s.strip_prefix("nos_array=")) != Some(array)
            || lines.next().and_then(|s| s.strip_prefix("nos_gen=")) != Some(generation) {
            return Err("wrong boot array or generation");
        }
        let active = slot(lines.next(), "nos_active=")?;
        let previous = slot(lines.next(), "nos_previous=")?;
        let staged = slot(lines.next(), "nos_staged=")?;
        let mut size = |key: &str| lines.next().and_then(|s| s.strip_prefix(key))
            .and_then(|s| s.parse::<usize>().ok()).filter(|&n| n <= SLOT_BYTES).ok_or(BAD);
        let state = Self { active, previous, staged, a: size("nos_a=")?, b: size("nos_b=")? };
        if lines.next().is_some() || active == NONE || active == previous || active == staged
            || staged == BASE || (staged != NONE && previous == staged) { return Err(BAD); }
        for which in [active, previous, staged] {
            if which != BASE && which != NONE { state.image(which)?; }
        }
        let mut canonical = [0; ENV_BYTES];
        state.encode(&mut canonical, array, generation)?;
        if bytes != &canonical { return Err(BAD); }
        Ok(state)
    }

    pub fn encode(self, bytes: &mut [u8; ENV_BYTES], array: &str, generation: &str) -> Result<()> {
        bytes.fill(b'#');
        write!(Env(&mut bytes[..512], 0),
            "{HEADER}nos_array={array}\nnos_gen={generation}\nnos_active={}\nnos_previous={}\nnos_staged={}\nnos_a={}\nnos_b={}\n",
            self.active, self.previous, self.staged, self.a, self.b).map_err(|_| BAD)
    }

    pub fn image(self, which: char) -> Result<(File, usize)> {
        match which {
            'a' if self.a > 0 => Ok((File::A, self.a)),
            'b' if self.b > 0 => Ok((File::B, self.b)),
            _ => Err("no such kernel slot"),
        }
    }

    /// Withdraw any reference to the target before its first sector changes.
    pub fn prepare(mut self) -> (Self, char) {
        let target = if self.active == 'a' || (self.active == BASE && self.previous == 'a') {
            'b'
        } else {
            'a'
        };
        if target == 'a' { self.a = 0; } else { self.b = 0; }
        self.staged = NONE;
        if self.previous == target { self.previous = NONE; }
        (self, target)
    }

    pub fn stage(self, bytes: usize) -> Result<Self> {
        if bytes == 0 || bytes > SLOT_BYTES { return Err("kernel exceeds slot"); }
        let (mut ready, target) = self.prepare();
        if target == 'a' { ready.a = bytes; } else { ready.b = bytes; }
        ready.staged = target;
        Ok(ready)
    }

    pub fn commit(mut self, running: char, trial: bool) -> Result<Self> {
        if !trial || running != self.staged || self.staged == NONE {
            return Err("commit requires the running trial kernel");
        }
        self.previous = self.active;
        self.active = self.staged;
        self.staged = NONE;
        Ok(self)
    }

    pub fn rollback(mut self) -> Result<Self> {
        if self.previous == NONE { return Err("no previous kernel, use bootctl factory for the installer kernel"); }
        core::mem::swap(&mut self.active, &mut self.previous);
        self.staged = NONE;
        Ok(self)
    }

    pub fn cancel(mut self) -> Self {
        self.staged = NONE;
        self
    }
}

/// Publish on the standby ESP first, the boot ESP last. An I/O error can
/// mean a completed write with a failed flush. Restore even that copy.
/// A power cut can still leave different selectors, detected at next use.
pub fn publish_pair(
    before: [State; 2], after: State, mut write: impl FnMut(usize, State) -> Result<()>,
) -> Result<()> {
    for i in [1, 0] {
        if let Err(why) = write(i, after) {
            let mut failed = false;
            for j in i..2 {
                failed |= write(j, before[j]).is_err();
            }
            return Err(if failed { "cannot restore selectors, check both ESPs" } else { why });
        }
    }
    Ok(())
}
