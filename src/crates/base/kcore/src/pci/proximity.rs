//! Static ACPI PCI root bridge proximity hints. Never execute AML or
//! read an operation region. Accept only integer names and zero-argument
//! methods returning a constant or a local name. Unknowns stay unknown.
//! ACPI 6.5 chapters 6 and 20 (Device, Scope, Name, Method, PkgLength).
type Name = [u8; 4];

fn take<'a>(s: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (a, b) = s.split_at_checked(n)?;
    *s = b;
    Some(a)
}

fn byte(s: &mut &[u8]) -> Option<u8> { Some(take(s, 1)?[0]) }

fn name(s: &mut &[u8]) -> Option<Name> {
    let a: Name = take(s, 4)?.try_into().ok()?;
    a.iter().enumerate().all(|(i, b)| b.is_ascii_uppercase() || *b == b'_'
        || (i != 0 && b.is_ascii_digit())).then_some(a)
}

// The encoded length includes the length field and excludes the opcode.
fn package<'a>(s: &mut &'a [u8]) -> Option<&'a [u8]> {
    let first = byte(s)?;
    let n = usize::from(first >> 6);
    if n != 0 && first & 0x30 != 0 { return None; }
    let mut len = usize::from(first & if n == 0 { 0x3f } else { 0xf });
    for i in 0..n { len |= usize::from(byte(s)?) << (4 + 8 * i); }
    take(s, len.checked_sub(n + 1)?)
}

fn integer(s: &mut &[u8]) -> Option<u64> {
    match byte(s)? {
        0 => Some(0),
        1 => Some(1),
        n @ 0x0a..=0x0c | n @ 0x0e => {
            let count = if n == 0x0e { 8 } else { 1 << (n - 0x0a) };
            let mut bytes = [0; 8];
            bytes[..count].copy_from_slice(take(s, count)?);
            Some(u64::from_le_bytes(bytes))
        }
        _ => None,
    }
}

enum Term<'a> {
    Value(Name, &'a [u8]),
    Child(&'a [u8]),
    Skip,
}

// Walk immediate declarations. In particular never attribute the _PXM
// of another child, or a byte string in a method body, to this bridge.
fn term<'a>(s: &mut &'a [u8]) -> Option<Term<'a>> {
    match byte(s)? {
        0x08 => {
            let id = name(s)?;
            let value = *s;
            if matches!(s.first(), Some(0x11..=0x13)) {
                byte(s)?;
                package(s)?;
                return Some(Term::Skip);
            }
            integer(s)?;
            Some(Term::Value(id, &value[..value.len() - s.len()]))
        }
        0x14 => {
            let mut body = package(s)?;
            // A method in the parent scope is outside this namespace.
            if body.first() == Some(&0x5e) { return Some(Term::Skip); }
            let id = name(&mut body)?;
            if byte(&mut body)? & 7 != 0 || byte(&mut body) != Some(0xa4) {
                body = &[];
            }
            Some(Term::Value(id, body))
        }
        0x5b => {
            match byte(s)? {
                0x82 => {
                    let mut child = package(s)?;
                    name(&mut child)?;
                    return Some(Term::Child(child));
                }
                0x80 => { name(s)?; byte(s)?; integer(s)?; integer(s)?; }
                0x81 => { package(s)?; }
                0x01 => { name(s)?; byte(s)?; }
                _ => return None,
            }
            Some(Term::Skip)
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct Scope<'a>(&'a [u8], &'a [u8]);

impl Scope<'_> {
    fn lookup(&self, id: Name) -> Option<&[u8]> {
        let mut found = None;
        for mut src in [self.0, self.1] {
            while let Some(t) = term(&mut src) {
                if let Term::Value(key, value) = t {
                    if key == id && found.replace(value).is_some() { return Some(&[]); }
                }
            }
        }
        found
    }

    fn read(&self, mut id: Name) -> Option<u32> {
        // Bound indirection, including cycles. A trailing operation or a
        // dynamic method disqualifies this value.
        for _ in 0..4 {
            let mut v = self.lookup(id)?;
            let mut number = v;
            if let Some(n) = integer(&mut number) {
                return number.is_empty().then_some(n.try_into().ok()?);
            }
            id = name(&mut v)?;
            if !v.is_empty() { return None; }
        }
        None
    }

    fn domain(&self, adr: u32) -> Option<u32> {
        let mut found = None;
        let mut s = self.0;
        while let Some(t) = term(&mut s) {
            if let Term::Child(child) = t {
                let child = Scope(child, &[]);
                if child.read(*b"_ADR") == Some(adr) && child.lookup(*b"_PXM").is_some() {
                    if found.is_some() { return None; }
                    found = Some(child.read(*b"_PXM")?);
                }
            }
        }
        found.or_else(|| self.read(*b"_PXM"))
    }
}

// Firmware can reopen a PCI root under the system bus, e.g. to define
// the local method called by _BBN and to supply _PXM in that same scope.
fn extension<'a>(outside: [&'a [u8]; 2], root: Name) -> Option<&'a [u8]> {
    let mut found = None;
    for aml in outside {
        for (i, &op) in aml.iter().enumerate() {
            if op != 0x10 { continue; }
            let Some(body) = package(&mut &aml[i + 1..]) else { continue };
            let body = body.strip_prefix(b"\\").unwrap_or(body);
            let Some(mut vars) = body.strip_prefix(b"._SB_") else { continue };
            if name(&mut vars) != Some(root) { continue; }
            if Scope(vars, &[]).lookup(*b"_PXM").is_some() && found.replace(vars).is_some() {
                return None;
            }
        }
    }
    Some(found.unwrap_or(&[]))
}

/// The PCI scan handles segment zero. Require a checked DSDT, an
/// unambiguous PCI host bridge and its actual base bus. _UID and the
/// spelling of device names have no relation to a proximity domain.
pub fn domain(dsdt: &[u8], bus: u8, adr: u32) -> Option<u32> {
    if !dsdt.starts_with(b"DSDT") || dsdt.len() > 4 * 1024 * 1024
        || u32::from_le_bytes(dsdt.get(4..8)?.try_into().ok()?) as usize != dsdt.len()
        || dsdt.iter().fold(0u8, |a, v| a.wrapping_add(*v)) != 0 { return None; }
    let aml = dsdt.get(36..)?;
    let mut left = aml;
    let mut found = None;
    let mut roots = 0;
    while let Some(i) = left.windows(2).position(|w| w == [0x5b, 0x82]) {
        let before = &aml[..aml.len() - left.len() + i];
        left = &left[i + 2..];
        let mut next = left;
        let Some(mut body) = package(&mut next) else { continue };
        let Some(id) = name(&mut body) else { continue };
        // Compressed EISA IDs PNP0A03 and PNP0A08.
        if !matches!(body.get(..10), Some(b"\x08_HID\x0cA\xd0\x0a\x03" | b"\x08_HID\x0cA\xd0\x0a\x08")) { continue; }
        left = next;
        roots += 1;
        if roots > 64 { return None; }
        let scope = Scope(body, extension([before, next], id)?);
        if scope.lookup(*b"_SEG").is_some() && scope.read(*b"_SEG") != Some(0) { continue; }
        if scope.read(*b"_BBN") != Some(u32::from(bus)) { continue; }
        if found.is_some() { return None; }
        found = Some(scope.domain(adr)?);
    }
    found
}
