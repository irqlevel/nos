//! List a directory or copy a single regular file from a release image.
use core::fmt::Write;
pub use diskimage::archive::Image;
use diskimage::{archive::Result, Source};
use kcore::cmd::Output;
use crate::vfs::{Open, OPEN_EXCLUSIVE, OPEN_READ, OPEN_WRITE};

pub const USAGE: &str = "image ls <image> [dir] | image extract <image> <file> <new-path>";

pub struct Input<'a>(pub Open<'a>);

impl Source for Input<'_> {
    type Error = &'static str;
    fn len(&self) -> u64 { self.0.size() as u64 }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if !self.0.seek(offset as usize) || self.0.read(buf) != Some(buf.len()) {
            return Err("image read failed");
        }
        Ok(())
    }
}

fn run(args: &str, out: &mut Output) -> Result<()> {
    let mut args = args.split_whitespace();
    let action = args.next().ok_or(USAGE)?;
    let path = args.next().ok_or(USAGE)?;
    let entry = args.next();
    let dest = args.next();
    if args.next().is_some() { return Err(USAGE); }
    let vfs = crate::vfs_instance().ok_or("no filesystem")?;
    let mut input = Input(Open::new(vfs, path.as_bytes(), OPEN_READ).ok_or("cannot open image")?);
    let mut image = Image::open(&mut input)?;
    match (action, entry, dest) {
        ("ls", dir, None) => image.list(dir.unwrap_or("/"), |name, is_dir| {
            writeln!(out, "{} {}", if is_dir { "d" } else { "f" }, name).map_err(|_| "output failed")
        }),
        ("extract", Some(file), Some(to)) => {
            // Create only on the first write, or after a successful lookup
            // of an empty file. Never follow a name from inside the image.
            let mut output = None;
            let mut write = |bytes: &[u8]| {
                if output.is_none() {
                    output = Some(Open::new(vfs, to.as_bytes(), OPEN_WRITE | OPEN_EXCLUSIVE)
                        .ok_or("cannot create destination, use a fresh path")?);
                }
                if !output.as_ref().is_some_and(|f| f.write(bytes)) { return Err("write failed"); }
                Ok(())
            };
            let result = image.extract(file, &mut write).and_then(|n| { write(&[])?; Ok(n) });
            let len = match result {
                Ok(n) => n,
                Err(why) => {
                    if output.is_some() { let _ = writeln!(out, "image: incomplete output at {to}"); }
                    return Err(why);
                }
            };
            if !output.is_some_and(|f| f.size() as u64 == len && f.sync()) {
                return Err("incomplete output or sync failed");
            }
            let _ = writeln!(out, "image: wrote {len} bytes to {to}");
            Ok(())
        }
        _ => Err(USAGE),
    }
}

pub fn command(args: &str, out: &mut Output) {
    if let Err(why) = run(args, out) {
        out.set_status(1);
        let _ = writeln!(out, "image: {why}");
    }
}
