//! `wget`: an HTTP or HTTPS GET, to the console or straight to a file.
//!
//! The body never has to exist in memory when it is going to a file: it
//! arrives in TCP-sized pieces and leaves in blocks, so a download of
//! gigabytes -- a VM's disk image -- costs one buffer, as a small one does.
//! That is the whole reason the client takes a sink, and why a file has no
//! cap but the filesystem's: a disk that fills ends the download as a write
//! that failed.

use core::fmt::Write;

use kcore::cmd::Output;
use kcore::consts::NS_PER_SEC;
use fs::vfs::{Open, MAX_PATH, OPEN_CREATE, OPEN_TRUNCATE, OPEN_WRITE};

use crate::device::DEVICES;
use crate::http::{self, Response, MAX_URL_LEN};

const MAX_ARG_URL: usize = MAX_URL_LEN;

/// What the body is written to the file in.
const WRITE_BUF: usize = 64 * 1024;

/// How far apart the progress lines are: a tenth of the time the download
/// has taken so far, from two seconds to thirty -- often at first, when
/// someone is watching whether it goes at all, and seldom an hour in. A line
/// a megabyte, what there was, is thousands of them for an image of
/// gigabytes, and the UDP shell, which sends a command's output once it is
/// over, keeps 32 KiB of it: past that the line saying how it ended was lost.
const REPORT_MIN_NS: u64 = 2 * NS_PER_SEC;
const REPORT_MAX_NS: u64 = 30 * NS_PER_SEC;
const REPORT_SHARE: u64 = 10;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// How much of an in-memory body the console is given.
const MAX_DISPLAY: usize = 4096;

/// What a redirect that was not followed is reported as.
const MAX_LOCATION: usize = 256;

/* ---- a body that goes to a file ---- */

/// Who a download into a file reports to as it goes, and asks whether to go
/// on: the wget command, which prints its progress lines; or a module
/// (`fetch`), which is handed the counts and may stop it.
trait Watch {
    /// `done` bytes of the body taken so far, of `length` (0: not said),
    /// `now` and when it `started`, in nanoseconds since boot: false stops
    /// the download, the body cut short there.
    fn progress(&mut self, done: usize, length: usize, started: u64, now: u64) -> bool;

    /// A write of the file failed, `written` bytes into it.
    fn write_failed(&mut self, written: usize);
}

/// The sink's state between calls.
struct FileSink<'a> {
    file: &'a Open<'static>,
    watch: &'a mut dyn Watch,
    buf: alloc::boxed::Box<[u8]>,
    used: usize,
    written: usize,
    /// The body's length, when the server said it; 0 when it did not
    length: usize,
    /// When the download began, in nanoseconds since boot
    started: u64,
    /// The watcher said to stop: nothing more is taken.
    stopped: bool,
}

impl http::Sink for FileSink<'_> {
    fn length(&mut self, len: usize) {
        self.length = len;
    }

    fn take(&mut self, data: &[u8]) -> usize {
        if self.stopped {
            return 0;
        }
        let before = self.written;
        let mut taken = 0;

        while taken < data.len() {
            let room = WRITE_BUF - self.used;
            let take = (data.len() - taken).min(room);
            self.buf[self.used..self.used + take].copy_from_slice(&data[taken..taken + take]);
            self.used += take;
            taken += take;

            /* A failed block never reached the disk, and neither did
             * anything still buffered: only what flush committed counts. */
            if self.used == WRITE_BUF && !self.flush() {
                return self.written - before;
            }
        }

        /* A short take is what ends a body early: the client reads no
         * more of it. */
        let now = kcore::time::boot_time_ns();
        if !self.watch.progress(self.written + self.used, self.length, self.started, now) {
            self.stopped = true;
            return 0;
        }
        taken
    }
}

impl FileSink<'_> {
    /// Pushes what the buffer still holds; called once the body is over.
    fn flush(&mut self) -> bool {
        if self.used == 0 {
            return true;
        }
        let len = self.used;
        self.used = 0;

        if !self.file.write(&self.buf[..len]) {
            self.watch.write_failed(self.written);
            return false;
        }

        self.written += len;
        true
    }
}

/// The wget command's watcher: a progress line now and then -- how much, of
/// how much when the server said, and how fast since the start.
struct Printed<'a> {
    out: &'a mut Output,
    /// What its lines begin with: the command's name.
    who: &'static str,
    /// When progress was last told, in nanoseconds since boot; None before
    /// the first line.
    reported: Option<u64>,
}

impl Watch for Printed<'_> {
    fn progress(&mut self, done: usize, length: usize, started: u64, now: u64) -> bool {
        let every = (now.saturating_sub(started) / REPORT_SHARE).clamp(REPORT_MIN_NS, REPORT_MAX_NS);
        if now.saturating_sub(self.reported.unwrap_or(started)) < every {
            return true;
        }
        self.reported = Some(now);
        let _ = write!(self.out, "{}: {} MiB", self.who, done as u64 / MIB);
        if length != 0 {
            let percent = (done as u128 * 100 / length as u128).min(100);
            let _ = write!(self.out, " of {} MiB, {}%", length as u64 / MIB, percent);
        }
        let _ = writeln!(self.out, ", {}", Rate::of(done, now.saturating_sub(started)));
        true
    }

    fn write_failed(&mut self, written: usize) {
        let _ = writeln!(self.out, "{}: write failed after {} bytes", self.who, written);
    }
}

/// A module's watcher (`fetch`): the counts handed to it, and its answer
/// whether to go on taken.
struct Handed<'a> {
    progress: &'a mut dyn FnMut(u64, u64) -> bool,
}

impl Watch for Handed<'_> {
    fn progress(&mut self, done: usize, length: usize, _started: u64, _now: u64) -> bool {
        (self.progress)(done as u64, length as u64)
    }

    /* What the module is told of it is the fetch's own answer. */
    fn write_failed(&mut self, _written: usize) {}
}

/// Bytes over a time, as a rate: MiB/s to a tenth from one up, KiB/s below.
struct Rate(u64);

impl Rate {
    fn of(bytes: usize, ns: u64) -> Rate {
        if ns == 0 {
            return Rate(0);
        }
        let per_sec = bytes as u128 * NS_PER_SEC as u128 / ns as u128;
        Rate(u64::try_from(per_sec).unwrap_or(u64::MAX))
    }
}

impl core::fmt::Display for Rate {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0 >= MIB {
            write!(f, "{}.{} MiB/s", self.0 / MIB, self.0 % MIB * 10 / MIB)
        } else {
            write!(f, "{} KiB/s", self.0 / KIB)
        }
    }
}

/* ---- a body that goes to the console ---- */

struct MemSink<'a> {
    body: &'a mut alloc::vec::Vec<u8>,
}

impl http::Sink for MemSink<'_> {
    fn take(&mut self, data: &[u8]) -> usize {
        /* Capped: without a path to save it to, a body is only ever looked
         * at. */
        let room = http::MAX_RESPONSE.saturating_sub(self.body.len());
        let take = data.len().min(room);
        if take == 0 {
            return 0;
        }
        if self.body.try_reserve(take).is_err() {
            return 0;
        }
        self.body.extend_from_slice(&data[..take]);
        take
    }
}

/* ---- why a request produced nothing ---- */

fn report_failure(resp: &Response, out: &mut Output) {
    out.set_status(1);
    /* TLS gets its own line: "failed" for a rejected certificate would send
     * the reader looking in the wrong place. */
    if resp.tls_failed != 0 {
        let _ = writeln!(out, "wget: TLS handshake refused -- bad certificate, or no \
protocol in common (dmesg has the reason)");
    } else if resp.url_too_long != 0 {
        let _ = writeln!(out, "wget: URL, or a redirect's target, longer than {} characters",
            MAX_URL_LEN - 1);
    } else {
        let _ = writeln!(out, "wget: failed");
    }
}

fn report_head(resp: &Response, location: &[u8], out: &mut Output) {
    if !(200..300).contains(&resp.status) || resp.truncated != 0 { out.set_status(1); }
    let _ = writeln!(out, "HTTP {}, {} bytes", resp.status, resp.body_len);

    let len = location.iter().position(|b| *b == 0).unwrap_or(location.len());
    if len != 0 {
        let _ = writeln!(out, "Location: {}",
            core::str::from_utf8(&location[..len]).unwrap_or("?"));
    }
}

/* ---- the command ---- */

pub fn wget(args: &str, out: &mut Output) {
    let mut url = "";
    let mut path = "";

    /* wget [-o <path>] <url> [path] -- the flag and the trailing argument
       mean the same thing, whichever reads better. */
    let mut tokens = args.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "-o" {
            match tokens.next() {
                Some(next) if path.is_empty() => path = next,
                Some(_) => { out.set_status(2); let _ = writeln!(out, "wget: extra output path"); return; }
                None => { out.set_status(2); let _ = writeln!(out, "wget: -o needs a path"); return; }
            }
        } else if url.is_empty() {
            /* A cut-down URL would fetch some other resource. */
            if token.len() >= MAX_ARG_URL {
                out.set_status(2); let _ = writeln!(out, "wget: URL longer than {} characters", MAX_ARG_URL - 1);
                return;
            }
            url = token;
        } else if path.is_empty() {
            path = token;
        } else {
            out.set_status(2);
            let _ = writeln!(out, "wget: extra argument");
            return;
        }
    }

    if url.is_empty() {
        out.set_status(2); let _ = writeln!(out, "usage: wget [-o <path>] <url> [path]");
        return;
    }

    if DEVICES.count() == 0 {
        out.set_status(1); let _ = writeln!(out, "no network device");
        return;
    }

    if !path.is_empty() {
        to_file(url, path, out);
        return;
    }

    /* No file: the body is kept in memory, capped at MAX_RESPONSE. */
    let mut body = alloc::vec::Vec::new();
    let mut location = [0u8; MAX_LOCATION];
    let resp = {
        let mut sink = MemSink { body: &mut body };
        http::get_with_location(url.as_bytes(), &mut sink, &mut location)
    };

    if resp.ok == 0 {
        report_failure(&resp, out);
        return;
    }

    report_head(&resp, &location, out);

    if !body.is_empty() {
        let shown = body.len().min(MAX_DISPLAY);
        out.write_bytes(&body[..shown]);
        let _ = writeln!(out);
        if body.len() > shown {
            let _ = writeln!(out, "... ({} bytes truncated)", body.len() - shown);
        }
    }

    if resp.truncated != 0 {
        let _ = writeln!(out, "wget: body truncated, pass a path to save it to a file");
    }
}

/// What a body streamed into a file came to.
struct Download {
    resp: Response,
    /// A redirect's target that was not followed.
    location: [u8; MAX_LOCATION],
    /// What reached the file, and whether the last of it did.
    written: usize,
    flushed: bool,
    /// The watcher stopped it.
    stopped: bool,
    /// How long it all took.
    ns: u64,
}

/// `url`'s answer streamed into `file`, told to `watch` as it comes -- or
/// None out of memory.
fn download(url: &str, file: &Open<'static>, watch: &mut dyn Watch) -> Option<Download> {
    let mut buf = alloc::vec::Vec::new();
    buf.try_reserve_exact(WRITE_BUF).ok()?;
    buf.resize(WRITE_BUF, 0);

    let mut location = [0u8; MAX_LOCATION];
    let started = kcore::time::boot_time_ns();
    let mut sink = FileSink {
        file, watch, buf: buf.into_boxed_slice(), used: 0, written: 0, length: 0, started, stopped: false,
    };
    let resp = http::get_with_location(url.as_bytes(), &mut sink, &mut location);
    /* What a stopped download had buffered is not wanted: the file goes. */
    let flushed = !sink.stopped && sink.flush();
    Some(Download { resp, location, written: sink.written, flushed, stopped: sink.stopped,
                    ns: kcore::time::boot_time_ns().saturating_sub(started) })
}

/// Downloads to a file, streaming. Says why on the way out when it fails.
fn to_file(url: &str, path: &str, out: &mut Output) {
    /* A file to write from the beginning, made if it is missing and emptied
     * if it is not -- through the filesystem layer itself: this crate is in
     * the kernel image with it. */
    let vfs = match fs::vfs_instance() {
        Some(vfs) if !path.is_empty() && path.len() < MAX_PATH => vfs,
        _ => { out.set_status(1); let _ = writeln!(out, "wget: cannot open {} for writing", path); return; }
    };
    let file = match Open::new(vfs, path.as_bytes(), OPEN_WRITE | OPEN_CREATE | OPEN_TRUNCATE) {
        Some(file) => file,
        None => { out.set_status(1); let _ = writeln!(out, "wget: cannot open {} for writing", path); return; }
    };

    let got = download(url, &file, &mut Printed { out: &mut *out, who: "wget", reported: None });
    let Some(got) = got else {
        out.set_status(1); let _ = writeln!(out, "wget: out of memory");
        return;
    };
    let Download { resp, location, written, flushed, ns, .. } = got;

    /* The handle goes before the file may be taken away: an open one keeps
     * the filesystem from removing it. */
    drop(file);

    /* Nothing landed -- a failed request, or an answer with no body: do not
     * leave an empty file behind. */
    if written == 0 {
        vfs.remove(path.as_bytes());
    }

    if resp.ok == 0 {
        report_failure(&resp, out);
        return;
    }

    report_head(&resp, &location, out);

    if !flushed {
        out.set_status(1);
        return;
    }

    if resp.truncated != 0 {
        let _ = writeln!(out, "wget: incomplete, {} bytes saved to {}", written, path);
        return;
    }

    let _ = writeln!(out, "saved {} bytes to {} in {}.{} s, {}", written, path,
        ns / NS_PER_SEC, ns % NS_PER_SEC / (NS_PER_SEC / 10), Rate::of(written, ns));
}

/* ---- a download a module asks for ---- */

/// Why `fetch` left no file: the request's failure (`http::Failure`), an
/// answer that is not a body, or the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    /// The URL is none this client fetches, or too long.
    Url,
    Resolve,
    Connect,
    Tls,
    /// The request did not go, or no whole answer came back.
    Answer,
    Redirects,
    NoMemory,
    /// No network device to fetch through.
    NoDevice,
    /// An answer other than 2xx -- a 404's page is no body of the URL's --
    /// or a redirect that leads to no http: the status.
    Status(u16),
    /// There is a file at the path already, which is not written over.
    Exists,
    /// The file could not be made.
    Create,
    /// A write failed: a full filesystem, most likely.
    Write,
    /// The body was cut short: an idle timeout, or a peer that closed early.
    Cut,
    /// The caller said to stop.
    Cancelled,
}

impl From<http::Failure> for Fetch {
    fn from(f: http::Failure) -> Fetch {
        match f {
            http::Failure::Url | http::Failure::None => Fetch::Url,
            http::Failure::Resolve => Fetch::Resolve,
            http::Failure::NoDevice => Fetch::NoDevice,
            http::Failure::Connect => Fetch::Connect,
            http::Failure::Tls => Fetch::Tls,
            http::Failure::Answer => Fetch::Answer,
            http::Failure::Redirects => Fetch::Redirects,
            http::Failure::NoMemory => Fetch::NoMemory,
        }
    }
}

/// `url`'s body, by HTTP or HTTPS, in a new file at `path` -- made here, never
/// one that is there -- `progress` handed the bytes in it so far and the
/// body's length (0 when the server did not say) as they come, and asked
/// whether to go on: the body's length, or why not, and then no file. Only a
/// 2xx answer is a body: what a server says with a 404 is no image.
pub fn fetch(url: &str, path: &str, progress: &mut dyn FnMut(u64, u64) -> bool) -> Result<u64, Fetch> {
    if url.is_empty() || url.len() >= MAX_URL_LEN {
        return Err(Fetch::Url);
    }
    if DEVICES.count() == 0 {
        return Err(Fetch::NoDevice);
    }
    let vfs = fs::vfs_instance().ok_or(Fetch::Create)?;
    if path.is_empty() || path.len() >= MAX_PATH {
        return Err(Fetch::Create);
    }
    if vfs.stat(path.as_bytes()).is_some() {
        return Err(Fetch::Exists);
    }
    /* Made, then opened: `create` refuses a path that is there, so what is
     * written is this download's own file, and its to remove. */
    if !vfs.create(path.as_bytes(), false) {
        return Err(Fetch::Create);
    }
    let Some(file) = Open::new(vfs, path.as_bytes(), OPEN_WRITE) else {
        vfs.remove(path.as_bytes());
        return Err(Fetch::Create);
    };

    let got = download(url, &file, &mut Handed { progress });
    /* Closed before it may be removed. */
    drop(file);
    let result = match got {
        None => Err(Fetch::NoMemory),
        Some(d) if d.stopped => Err(Fetch::Cancelled),
        Some(d) if d.resp.ok == 0 => Err(Fetch::from(d.resp.failure)),
        Some(d) if d.resp.url_too_long != 0 => Err(Fetch::Url),
        Some(d) if !(200..300).contains(&d.resp.status) => Err(Fetch::Status(d.resp.status.clamp(0, 999) as u16)),
        Some(d) if !d.flushed => Err(Fetch::Write),
        Some(d) if d.resp.truncated != 0 => Err(Fetch::Cut),
        Some(d) => Ok(d.written as u64),
    };
    if result.is_err() {
        vfs.remove(path.as_bytes());
    }
    result
}
