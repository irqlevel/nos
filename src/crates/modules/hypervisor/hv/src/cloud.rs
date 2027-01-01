//! `hv create <name> <url> [words]`: a VM made of an image, qcow2 or raw,
//! in a folder of its own, for `hv start <name>` to boot. The host API also
//! takes `file`, a path directly under `/images`, and the shell takes that
//! path too; the local image is never moved or removed:
//!
//! - the URL's image downloaded into the folder by the kernel's own HTTP
//!   client (`kcore::http`: TLS, and the window a download of gigabytes
//!   wants), made the VM's raw disk (`image::convert`) -- or taken as it is,
//!   a raw one -- and grown to `size=`; a local qcow2 converted into the
//!   folder and a local raw copied with its holes left out;
//! - for Linux, cloud-init's NoCloud seed beside it, an ISO 9660 labelled
//!   cidata (`diskimage::iso`): its meta-data naming the machine, its
//!   user-data giving the image's own user the keys nos's sshd lets in
//!   (/etc/ssh/authorized_keys) -- and with `password=` a password, for its
//!   console -- or, given by the host API's caller, user-data of its own.
//!   The user-data is kept in the folder as `user-data`, for a clone's seed;
//! - and its vm.toml, written last: hvboot for Linux, or CloudHv with
//!   Hyper-V for `windows`; the downloaded disk first and Linux's seed
//!   second, read-only; on the switch, booted again when it reboots itself.
//!
//! The words after the URL are `hv start`'s but a kernel and an initrd, and
//! its own: `size=` (K, M, G or T), `password=`, `hvboot=`, and `windows`.
//! A Windows image must already boot by UEFI and contain its virtio drivers
//! and users: it gets no cloud-init seed. The host API's `os: "windows"`
//! selects the same path. The name is held while the folder is made, so no
//! VM of it starts and nothing else is done to it meanwhile -- and what it
//! is given meanwhile, a port of the switch, a device, no other VM is; the
//! files it makes are looked for before anything is fetched, and one there
//! refuses it. What fails, or is stopped, leaves nothing behind: what this
//! made goes, the folder too when this made it -- and what could not be
//! taken away is said. The image's URL is said without a user's name and
//! password, a query or a fragment: a job's log is every reader's.
//!
//! Or `hv create <name> image=nbs:<image> [words]` (N10d3): an image of
//! NBS's, which `hv image` made, cloned into a volume of the VM's own --
//! of its name, or `onto=nbs:<volume>`'s -- that writes only what it
//! changes, grown to `size=` where it is given; the seed and the vm.toml
//! as above, its first disk `nbs:<volume>`. NBS is asked through the
//! management bus (`crate::nbs`), and a clone this made goes with the rest
//! when a later step fails.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use diskimage::iso;
use diskimage::{detect, Format};
use kcore::consts::NS_PER_SEC;

use crate::config::{self, Config, Options};
use crate::guest;
use crate::image;
use crate::store::{self, Folder};
use crate::vms::Vms;
use crate::work::{self, Work};

/// Where the system image keeps hvboot.
pub const HVBOOT: &str = "/lib/hvboot";
/// The folder's files: the disk, the seed, and the user-data kept for a
/// clone's seed.
pub const DISK: &str = "disk.raw";
pub const SEED: &str = "seed.iso";
pub const USER_DATA: &str = "user-data";
/// What the image is downloaded as when its URL's last step is no name a
/// file of the folder's may have.
const IMAGE: &str = "image";
const MAX_IMAGE_NAME: usize = 64;
/// A cloud image's memory unless told: what Ubuntu's and Debian's boot to
/// their prompt and run cloud-init in.
const DEFAULT_MEM_MIB: u64 = 1024;
/// Windows' defaults: its two-CPU requirement and Cloud Hypervisor's 4 GiB.
const DEFAULT_WINDOWS_MEM_MIB: u64 = 4096;
const DEFAULT_WINDOWS_CPUS: u32 = 2;
/// The keys nos's sshd lets in, given to the guest's user.
const AUTHORIZED_KEYS: &str = "/etc/ssh/authorized_keys";
const MAX_KEYS_BYTES: usize = 64 * 1024;
pub const MAX_PASSWORD: usize = 128;
/// The most user-data a VM is given -- what a seed of cloud-init's holds
/// many times over.
pub const MAX_USER_DATA: usize = 64 * 1024;
const SECS_PER_DAY: u64 = 86_400;
const SECS_PER_HOUR: u64 = 3600;
const SECS_PER_MINUTE: u64 = 60;
/// The seed's label, as cloud-init's NoCloud looks for it.
const SEED_LABEL: &str = "cidata";
const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
/// How far apart the download's progress lines are, as wget's: a tenth of
/// the time so far, from two seconds to thirty.
const REPORT_MIN_NS: u64 = 2 * NS_PER_SEC;
const REPORT_MAX_NS: u64 = 30 * NS_PER_SEC;
const REPORT_SHARE: u64 = 10;
const NS_PER_TENTH: u64 = NS_PER_SEC / 10;

/// Bytes over a time, as a rate: MiB/s to a tenth from one up, KiB/s below.
pub struct Rate(u64);

impl Rate {
    pub fn of(bytes: u64, ns: u64) -> Rate {
        if ns == 0 {
            return Rate(0);
        }
        Rate(u64::try_from(u128::from(bytes) * u128::from(NS_PER_SEC) / u128::from(ns)).unwrap_or(u64::MAX))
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

/// Whether the word after `hv create <name>` is a URL: the other form.
pub fn is_url(word: &str) -> bool {
    word.starts_with("http://") || word.starts_with("https://")
}

/// Where the host's local image library is. A create names a file directly
/// in it, never a path elsewhere or one below another directory.
pub const LOCAL_DIR: &str = "/images";

/// Whether `word` is a path of a file directly under `LOCAL_DIR`.
pub fn is_local(word: &str) -> bool {
    word.strip_prefix(LOCAL_DIR).and_then(|rest| rest.strip_prefix('/')).is_some_and(|name| {
        !name.is_empty() && name != "." && name != ".." && !name.contains('/')
    })
}

/// The word `hv create <name>` takes an image of NBS's by (N10d3).
pub const IMAGE_WORD: &str = "image=nbs:";

/// Whether the word after `hv create <name>` names an image of NBS's.
pub fn is_image(word: &str) -> bool {
    word.strip_prefix(IMAGE_WORD).is_some_and(|i| !i.is_empty())
}

/// What a VM of a cloud's image is made with, beside what `hv start` takes:
/// where its disk comes from, the size its disk is grown to, a password for its
/// console, where hvboot is -- and user-data of the caller's own in place of
/// nos's, which only the host API gives.
pub struct Recipe<'a> {
    pub source: Source<'a>,
    /// CloudHv with Hyper-V and no cloud-init seed, for a prepared Windows disk.
    pub windows: bool,
    pub size: Option<u64>,
    /// A device of nos's the image is poured onto (`image::pour`) in place
    /// of a disk in the folder: its id or name (`devices::given`) -- given
    /// over what is on it, or another VM's, with `force` -- or a volume of
    /// NBS's (`nbs:<volume>`, `image::pour_volume`), taken from a writer
    /// elsewhere with `force`.
    pub onto: Option<&'a str>,
    pub force: bool,
    pub password: Option<&'a str>,
    pub hvboot: &'a str,
    pub user_data: Option<&'a str>,
    /// Its vm.toml's `protected`: stopped and deleted only when told
    /// `force` -- the management panel's VM.
    pub protected: bool,
}

/// Where a VM's disk comes from: a cloud's image by its URL, downloaded and
/// made a disk; a file of the host's local image library, converted or
/// copied without changing the source; or an image of NBS's
/// (`image=nbs:<image>`, N10d3), cloned into a volume of the VM's own -- its
/// name `onto=nbs:<volume>`'s, or the VM's -- and grown to `size=` where it
/// is given.
#[derive(Clone, Copy)]
pub enum Source<'a> {
    Url(&'a str),
    File(&'a str),
    Image(&'a str),
}

/// What a VM made of a cloud's image came to: its vm.toml, its disk's size,
/// and how many keys its user-data gave.
pub struct Created {
    pub file: String,
    pub disk_bytes: u64,
    pub keys: usize,
}

/// `hv create <name> <url|/images/file> [words]`, its name checked already,
/// and `force` taken out of its words.
pub fn command(root: &str, vms: &Vms, name: &str, from: &str, words: &str, force: bool, work: &mut dyn Work) {
    let source = match from.strip_prefix(IMAGE_WORD) {
        Some(image) => Source::Image(image),
        None if is_local(from) => Source::File(from),
        None => Source::Url(from),
    };
    let made = own_words(words).and_then(|(own, rest)| {
        let o = guest::words(&alloc::format!("{} {}", own.hvboot, rest), store::CREATE_USAGE)?;
        let recipe = Recipe { source, windows: own.windows, size: own.size, onto: own.onto, force,
                              password: own.password, hvboot: own.hvboot, user_data: None, protected: false };
        create(root, vms, name, &recipe, o, work)
    });
    if let Err(e) = made {
        kcore::task::set_exit_code(1);
        let _ = writeln!(work, "hv: {}", e);
    }
}

/// What this has made so far, to take away again if it fails: files, and
/// the folder when it made that too. A file is recorded once its create
/// has answered that it made it: a create that fails takes away what it
/// made (`kcore::fs::create`), and one refused for a file there already
/// made nothing of this work's.
pub struct Made {
    pub files: Vec<String>,
    pub folder: Option<String>,
    /// A volume of NBS's made -- a clone of an image (N10d3): deleted.
    pub volume: Option<crate::nbs::Root>,
}

impl Made {
    pub fn new() -> Made {
        Made { files: Vec::new(), folder: None, volume: None }
    }

    /// Everything kept from here on: the work is done.
    pub fn keep(&mut self) {
        self.files.clear();
        self.folder = None;
        self.volume = None;
    }

    /// What it made taken away -- the files, then the folder -- and what
    /// could not be, said in the kernel's log and returned: a folder left
    /// with a file in it is a name nothing else takes (`hv clone` and `hv
    /// create` find it there, `hv delete` finds no vm.toml in it), which
    /// was once left in silence.
    pub fn undo(&mut self) -> Vec<String> {
        let mut left = Vec::new();
        for path in self.files.iter().rev() {
            /* NotFound for nothing there and for one that would not go:
             * which, the look after says */
            if kcore::fs::remove(path).is_err() && kcore::fs::size(path).is_ok() {
                kcore::flog!(crate::HV, "{} could not be taken away -- left behind", path);
                if left.try_reserve(1).is_ok() {
                    left.push(path.clone());
                }
            }
        }
        if let Some(folder) = &self.folder {
            if kcore::fs::remove(folder).is_err() && kcore::fs::list(folder).is_ok() {
                kcore::flog!(crate::HV, "{} could not be taken away -- left behind", folder);
                if left.try_reserve(1).is_ok() {
                    left.push(folder.clone());
                }
            }
        }
        if let Some(volume) = &self.volume {
            if let Err(e) = volume.discard() {
                let volume = &volume.name;
                kcore::flog!(crate::HV, "nbs:{} could not be taken away -- left behind: {}", volume, e);
                if left.try_reserve(1).is_ok() {
                    left.push(alloc::format!("nbs:{}", volume));
                }
            }
        }
        self.keep();
        left
    }

    /// `why` a work failed, what it made taken away -- and what could not
    /// be said after it, for whoever reads why.
    pub fn undone(&mut self, why: String) -> String {
        let left = self.undo();
        if left.is_empty() {
            return why;
        }
        let mut said = why;
        for path in &left {
            let _ = write!(said, " -- {} could not be taken away: take it away by hand", path);
        }
        said
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        let _ = self.undo();
    }
}

/// The words of this form's own, taken out of the rest -- up to `cmdline=`,
/// whose words are the guest's.
struct Own<'a> {
    windows: bool,
    size: Option<u64>,
    onto: Option<&'a str>,
    password: Option<&'a str>,
    hvboot: &'a str,
}

fn own_words<'a>(words: &'a str) -> Result<(Own<'a>, String), String> {
    let mut own = Own { windows: false, size: None, onto: None, password: None, hvboot: HVBOOT };
    let mut rest = String::new();
    let mut tail = words.trim_start();
    while !tail.is_empty() {
        if tail.starts_with("cmdline=") {
            rest.push_str(tail);
            break;
        }
        let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let word = &tail[..end];
        tail = tail[end..].trim_start();
        if word == "windows" {
            own.windows = true;
        } else if let Some(v) = word.strip_prefix("size=") {
            own.size = Some(bytes(v).ok_or_else(|| String::from("size= wants a number of bytes, K, M, G or T after it"))?);
        } else if let Some(v) = word.strip_prefix("password=") {
            if v.is_empty() || v.len() > MAX_PASSWORD {
                return Err(alloc::format!("password= wants 1 to {} characters", MAX_PASSWORD));
            }
            own.password = Some(v);
        } else if let Some(v) = word.strip_prefix("hvboot=") {
            own.hvboot = v;
        } else if let Some(v) = word.strip_prefix("onto=") {
            if v.is_empty() || v == "nbs:" {
                return Err(String::from("onto= wants a device of nos's -- dev:<name>, part:<id> or disk:<id> -- or a \
                                         volume of NBS's, nbs:<volume>"));
            }
            own.onto = Some(v);
        } else {
            rest.push_str(word);
            rest.push(' ');
        }
    }
    Ok((own, rest))
}

/// `20G` and the like: binary multiples.
pub fn bytes(text: &str) -> Option<u64> {
    let (digits, shift) = match text.as_bytes().last()? {
        b'K' | b'k' => (&text[..text.len() - 1], 10),
        b'M' | b'm' => (&text[..text.len() - 1], 20),
        b'G' | b'g' => (&text[..text.len() - 1], 30),
        b'T' | b't' => (&text[..text.len() - 1], 40),
        _ => (text, 0),
    };
    let n: u64 = digits.parse().ok()?;
    n.checked_mul(1u64 << shift)
}

/// What the download is called in the folder: its URL's last step, when
/// that is a name of letters, digits, `.`, `_` and `-` the folder's own
/// files do not have.
fn image_name(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    let ok = !last.is_empty() && last.len() <= MAX_IMAGE_NAME && !last.starts_with('.')
        && last.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        && ![DISK, SEED].contains(&last) && !store::folders_own(last);
    if ok { last } else { IMAGE }
}

/// The URL as a line of what a create did says it: its scheme, host and
/// path -- nothing of a user's name and password before the host, nor of a
/// query, a signed URL's signature, or a fragment after it. A job's log is
/// read by every client of the host API that may read jobs, and was once
/// the URL whole as its first line.
fn url_said(url: &str) -> String {
    let url = &url[..url.find(['?', '#']).unwrap_or(url.len())];
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
            let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
            alloc::format!("{}://{}{}", scheme, host, path)
        }
        None => String::from(url),
    }
}

/// `"text"` as YAML has a double-quoted string: what a VM's name, a key's
/// comment or a password holds read as written, never as YAML -- all digits
/// or `true` a string still, a C1 control or U+2028 an escape rather than a
/// character PyYAML refuses in the stream or folds into a space. Everything
/// but printable ASCII is escaped (`\x`, `\u`, `\U`, which YAML reads back
/// as the character), so the seed's text is ASCII throughout.
fn quoted(text: &str) -> String {
    let mut q = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => q.push_str("\\\""),
            '\\' => q.push_str("\\\\"),
            ' ' => q.push(' '),
            c if c.is_ascii_graphic() => q.push(c),
            c if (c as u32) <= 0xFF => {
                let _ = write!(q, "\\x{:02x}", c as u32);
            }
            c if (c as u32) <= 0xFFFF => {
                let _ = write!(q, "\\u{:04x}", c as u32);
            }
            c => {
                let _ = write!(q, "\\U{:08x}", c as u32);
            }
        }
    }
    q.push('"');
    q
}

/// The keys nos's sshd lets in: the file's lines that are not comments.
pub fn keys() -> Vec<String> {
    let Ok(text) = kcore::fs::read(AUTHORIZED_KEYS, MAX_KEYS_BYTES) else { return Vec::new() };
    let Ok(text) = core::str::from_utf8(&text) else { return Vec::new() };
    text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect()
}

/// When it is, as the seed's ISO 9660 records it.
fn now() -> iso::When {
    let wall = kcore::time::wall_clock_secs();
    let (days, secs) = (wall / SECS_PER_DAY, wall % SECS_PER_DAY);
    let (y, m, d) = hv::civil(days);
    iso::When {
        year: y as u16,
        month: m as u8,
        day: d as u8,
        hour: (secs / SECS_PER_HOUR) as u8,
        minute: (secs / SECS_PER_MINUTE % 60) as u8,
        second: (secs % 60) as u8,
    }
}

/// cloud-init's user-data as nos writes it: the image's own user given
/// `keys`, and the password when there is one -- nothing of the machine's
/// own, which the meta-data names, so that a clone's seed gives it as it is.
pub fn user_data(keys: &[String], password: Option<&str>) -> String {
    let mut user = String::from("#cloud-config\n");
    if !keys.is_empty() {
        user.push_str("ssh_authorized_keys:\n");
        for k in keys {
            let _ = writeln!(user, "  - {}", quoted(k));
        }
    }
    if let Some(p) = password {
        let _ = write!(user, "password: {}\nchpasswd:\n  expire: false\n", quoted(p));
    }
    user
}

/// cloud-init's seed for the VM `name`: its meta-data naming the machine,
/// with an instance-id of its own -- a new one for every VM made or cloned,
/// so that cloud-init runs for it as for a new machine: its own name, its
/// own SSH host keys -- and `user_data`. Each of the meta-data's strings is
/// YAML's double-quoted: a VM's name may be `1.5`, `1_000` or `true`
/// (`store::valid_name`), which bare is no string to the YAML cloud-init
/// reads it with, and its hostname was then not set.
pub fn seed(name: &str, user_data: &str) -> Result<Vec<u8>, String> {
    let mut meta = String::new();
    let id = alloc::format!("nos-{}-{}", name, kcore::time::wall_clock_secs());
    let _ = write!(meta, "instance-id: {}\nlocal-hostname: {}\n", quoted(&id), quoted(name));
    let files = [iso::File { name: "meta-data", data: meta.as_bytes() },
                 iso::File { name: USER_DATA, data: user_data.as_bytes() }];
    iso::image(SEED_LABEL, &files, now()).map_err(|e| alloc::format!("the seed: {}", e))
}

/// A VM made of a cloud's image, `<root>/<name>`, as `recipe` says, with
/// `o` -- `hv start`'s words, or the host API's parameters -- for its
/// vm.toml: its loader and disk, with Linux's seed second. Its lines, its
/// progress and whether to stop are `work`'s; what it came
/// to is the hypervisor's log's too, a shell's or the host API's.
pub fn create(root: &str, vms: &Vms, name: &str, recipe: &Recipe, o: Options, work: &mut dyn Work)
              -> Result<Created, String> {
    let made = make(root, vms, name, recipe, o, work);
    let (what, from) = match recipe.source {
        Source::Url(url) => ("", url),
        Source::File(file) => ("the local image ", file),
        Source::Image(image) => ("the image ", image),
    };
    let onto = recipe.onto.unwrap_or("");
    let (on, onto) = if onto.is_empty() { ("", "") } else { (", poured onto ", onto) };
    match &made {
        Ok(c) => kcore::flog!(crate::HV, "vm {} made of {}{}{}{} -- {}, a {} MiB disk", name, what, from, on, onto,
                              c.file, c.disk_bytes.div_ceil(MIB)),
        Err(why) => kcore::flog_limited!(crate::HV, "vm {} not made of {}{} -- {}", name, what, from, why),
    }
    made
}

/// The create job and the read-only capacity check plan the same guest.
pub fn defaults(o: &mut Options, windows: bool, hvboot: &str) {
    if windows {
        o.firmware = true;
        o.hyperv = true;
        o.cpus = o.cpus.or(Some(DEFAULT_WINDOWS_CPUS));
    }
    o.kernel = String::from(if o.firmware { crate::config::CLOUDHV } else { hvboot });
    o.mem_mib = o.mem_mib.or(Some(if windows { DEFAULT_WINDOWS_MEM_MIB } else { DEFAULT_MEM_MIB }));
    o.net = true;
    o.restart = true;
}

fn make(root: &str, vms: &Vms, name: &str, recipe: &Recipe, mut o: Options, work: &mut dyn Work)
        -> Result<Created, String> {
    /* Checked as a start would check it, before anything is fetched: a VM
     * that cannot boot is no use made. */
    if o.initrd.is_some() {
        return Err(String::from("initrd= is no cloud image's: hvboot boots the one its disk's GRUB names"));
    }
    if o.secs.is_some() {
        return Err(String::from("secs= is hv boot's -- a vm runs until hv stop"));
    }
    if recipe.windows && (recipe.password.is_some() || recipe.user_data.is_some()) {
        return Err(String::from("password= and user-data are cloud-init's: a Windows image must already contain its \
                                 users and remote access; it gets no seed"));
    }
    if recipe.windows && recipe.hvboot != HVBOOT {
        return Err(String::from("hvboot= is Linux's: Windows boots CloudHv"));
    }
    if recipe.user_data.is_some_and(|u| u.len() > MAX_USER_DATA) {
        return Err(alloc::format!("its user-data is more than {} bytes", MAX_USER_DATA));
    }
    /* Two answers to one question: the user-data's would be the one
     * cloud-init reads, and the password was dropped without a word. */
    if recipe.user_data.is_some() && recipe.password.is_some() {
        return Err(String::from("a password and user-data of its own both -- the user-data is what cloud-init \
                                 reads: give the password in it"));
    }
    /* A clone of an image is grown to size= whatever its name. */
    if recipe.onto.is_some() && recipe.size.is_some() && matches!(recipe.source, Source::Url(_) | Source::File(_)) {
        return Err(String::from("size= is a file's: a device's disk is the device's size, a volume's the \
                                 volume's"));
    }
    defaults(&mut o, recipe.windows, recipe.hvboot);
    o.uuid = o.uuid.or_else(|| Some(crate::guest::random_uuid()));
    let path = store::join(root, name).ok_or_else(|| String::from("out of memory"))?;
    let folder = Folder { name: String::from(name), path };
    let file = store::join(&folder.path, store::CONFIG).ok_or_else(|| String::from("out of memory"))?;
    if kcore::fs::size(&file).is_ok() {
        return Err(alloc::format!("{} is there already -- not written over", file));
    }
    if kcore::fs::size(&o.kernel).is_err() {
        return Err(alloc::format!("no {} -- the guest's loader is not there", o.kernel));
    }
    /* The files this makes, looked for before anything is fetched: one
     * there already -- what `hv delete <vm> keep-disks` leaves -- refused
     * the create that wrote it at the end of a download of gigabytes, every
     * time. */
    let disk_file = (recipe.onto.is_none() && matches!(recipe.source, Source::Url(_) | Source::File(_))).then_some(DISK);
    let seed_files = if recipe.windows { [None, None] } else { [Some(SEED), Some(USER_DATA)] };
    for f in [disk_file, seed_files[0], seed_files[1]].into_iter().flatten() {
        let there = store::join(&folder.path, f).ok_or_else(|| String::from("out of memory"))?;
        if kcore::fs::size(&there).is_ok() {
            return Err(alloc::format!("{} is there already -- not written over: take it away, or make the vm with \
                                       another name", there));
        }
    }
    /* Held from here on: no start of it, and no other create, clone or
     * delete of it, until this is done -- the vm.toml written last, by a
     * create that refuses one there. What it is given -- a port, devices --
     * is kept with the hold, no other VM's meanwhile. */
    let held = vms.reserve(name, crate::vms::MADE)?;
    /* Its first disk: a file in its folder -- or the device the image is
     * poured onto, by its id, where it may be given -- or the volume; or an
     * image's clone (N10d3), of the VM's name unless onto=nbs: names it. */
    let onto = match (recipe.source, recipe.onto) {
        /* The VM's name is its clone's: a name with a capital in it is a VM's
         * and no volume's, refused before anything is made */
        (Source::Image(_), None) if !nbsmeta::valid_volume(name) => {
            return Err(alloc::format!("{} is no volume's name, which its clone would have: onto=nbs:<volume> names \
                                       it", name));
        }
        (Source::Image(_), None) => Some((Onto::Clone(name), alloc::format!("nbs:{}", name))),
        (Source::Image(_), Some(word)) => match crate::devices::source(word) {
            crate::devices::Source::Volume(v) => Some((Onto::Clone(v), String::from(word))),
            _ => return Err(String::from("onto= of a VM of an image is its clone's name, nbs:<volume>")),
        },
        (Source::Url(_) | Source::File(_), Some(word)) => match crate::devices::source(word) {
            crate::devices::Source::Volume(v) => Some((Onto::Volume(v), String::from(word))),
            _ => {
                let (disk, id) = crate::devices::given(word)?;
                Some((Onto::Device(disk), id))
            }
        },
        (Source::Url(_) | Source::File(_), None) => None,
    };
    let mut theirs = core::mem::take(&mut o.disks);
    let onto_device = match &onto {
        Some((Onto::Device(disk), id)) => Some((disk, id.as_str())),
        _ => None,
    };
    store::give_devices(root, vms, &held, &mut theirs, onto_device, recipe.force)?;
    if let Some((Onto::Volume(v) | Onto::Clone(v), _)) = &onto {
        if theirs.iter().any(|(w, _)| crate::devices::source(w) == crate::devices::Source::Volume(v)) {
            return Err(String::from("onto= is one of its disk= too"));
        }
    }
    o.disks.push((onto.as_ref().map_or_else(|| String::from(DISK), |(_, id)| id.clone()), false));
    if !recipe.windows {
        o.disks.push((String::from(SEED), true));
    }
    o.disks.extend(theirs);
    /* `address=` is the port's on a network of the cluster's, made below:
     * carried out once and never in the vm.toml -- as `hv create <name>
     * <kernel>` has it -- and so out of the options before they are checked */
    let cluster_address = o.address.take();
    let mut config = Config::new(o);
    config.protected = recipe.protected;
    store::options_checked(&folder, &config)?;
    /* A port of its own is no other VM's: by its vm.toml, as it runs, or
     * given to one being made. */
    if let Some(p) = config.options.port {
        store::take_port(root, vms, &held, Some(p))?;
    }
    /* On a network of the cluster's its firewall is vnet's, kept with its
     * port and not in its vm.toml. */
    let cluster = config.options.network.as_deref().and_then(config::cluster_network).map(String::from);
    if cluster.is_some() && (config.options.port.is_some() || config.options.public.is_some()) {
        return Err(String::from("port= and public= are the host's networks': on a network of the cluster's its port \
                                 is vnet's, and its public address (`vnet ip`)"));
    }
    let cluster_firewall = if cluster.is_some() { config.options.firewall.take() } else { None };
    if cluster.is_none() && cluster_address.is_some() {
        return Err(String::from("address= is for a network of the cluster's (network=vnet:<name>): a host's \
                                 network's port has its address -- port= for one of its own"));
    }
    let text = config::render(&config).ok_or_else(|| String::from("out of memory"))?;
    /* Its port there made now, where a conflict shows at once -- and
     * deleted again where the VM is not made. */
    let mut port = None;
    if let (Some(network), Some(uuid)) = (cluster.as_deref(), config.options.uuid) {
        let a = crate::vnet::attach(&uuid, network, cluster_address, cluster_firewall.as_deref(), true)?;
        let _ = writeln!(work, "{} given port {} on {}{} at {}, judged by its firewall {}", name, a.port,
                         crate::vnet::PREFIX, network, netwire::Ipv4(a.identity.ip), a.firewall.name);
        port = Some(uuid);
    }
    let detach = |e: String| -> String {
        match port.map(|uuid| crate::vnet::detach(&uuid)) {
            Some(Err(why)) => alloc::format!("{} -- and its port of vnet's left ({}): `vnet port delete` it", e, why),
            _ => e,
        }
    };

    let mut made = Made::new();
    if kcore::fs::list(&folder.path).is_err() {
        if store::make_dirs(&folder.path).is_err() {
            return Err(detach(alloc::format!("{} could not be made", folder.path)));
        }
        made.folder = Some(folder.path.clone());
    }
    match fill(&folder, recipe, onto.map(|(disk, _)| disk), &text, &file, config.options.firmware, &mut made, work) {
        Ok(created) => {
            made.keep();
            Ok(created)
        }
        Err(e) => Err(detach(made.undone(e))),
    }
}

/// Where the image's disk is poured, in place of a file in the folder.
enum Onto<'a> {
    Device(kcore::block::Disk),
    /// A volume of NBS's, by its name.
    Volume(&'a str),
    /// An image of NBS's cloned into a volume of this name (N10d3).
    Clone(&'a str),
}

/// The folder's files, each kept in `made` as it is: the image, the disk
/// made of it -- or poured onto the device or the volume `onto`, or an
/// image of NBS's cloned into one -- Linux's user-data and seed, and last
/// the vm.toml.
fn fill(folder: &Folder, recipe: &Recipe, onto: Option<Onto<'_>>, text: &str, file: &str, firmware: bool,
        made: &mut Made, work: &mut dyn Work) -> Result<Created, String> {
    let join = |f: &str| store::join(&folder.path, f).ok_or_else(|| String::from("out of memory"));
    let seed_path = join(SEED)?;
    let user_path = join(USER_DATA)?;
    let size = match (recipe.source, onto) {
        (Source::Image(image), Some(Onto::Clone(volume))) => clone_image(image, volume, recipe.size, !recipe.windows, made, work)?,
        (source @ (Source::Url(_) | Source::File(_)), onto) => {
            let (download, temporary) = match source {
                Source::Url(url) => {
                    /* The URL's name where the path it makes is one the VFS takes. */
                    let named = image_name(url);
                    let named = if folder.path.len() + 1 + named.len() <= store::PATH_MAX { named } else { IMAGE };
                    let download = join(named)?;
                    download_to(url, &download, work)?;
                    made.files.push(download.clone());
                    (download, true)
                }
                Source::File(path) => (String::from(path), false),
                Source::Image(_) => return Err(String::from("an image of NBS's has no file to pour")),
            };
            let disk = join(DISK)?;

            /* Onto a device: poured, a downloaded source taken away after. A
             * local source is the image library's and stays where it is. What
             * a pour that fails or is stopped leaves on the device is the
             * device's -- the pour says so once it has written anything. */
            let poured = match onto {
                Some(Onto::Device(disk)) => {
                    let holder = alloc::format!("hv create {}", folder.name);
                    let poured = image::pour(&download, disk, &holder, work)?;
                    if temporary && kcore::fs::remove(&download).is_ok() {
                        made.files.retain(|f| *f != download);
                    }
                    Some(poured.size + poured.rest)
                }
                Some(Onto::Volume(v)) => {
                    let poured = image::pour_volume(&download, v, recipe.force, work)?;
                    if temporary && kcore::fs::remove(&download).is_ok() {
                        made.files.retain(|f| *f != download);
                    }
                    Some(poured.size + poured.rest)
                }
                /* `create` makes a clone of an image alone */
                Some(Onto::Clone(v)) => return Err(alloc::format!("nbs:{}: a file's image is poured, not cloned", v)),
                None => None,
            };
            match poured {
                Some(size) => size,
                None => file_disk(&download, &disk, recipe.size, temporary, made, work)?,
            }
        }
        (Source::Image(_), _) => return Err(String::from("a VM of an image has a clone of it for its disk")),
    };
    if work.cancelled() {
        return Err(String::from(work::STOPPED));
    }
    finish(folder, recipe, text, file, &user_path, &seed_path, size, firmware, made, work)
}

/// `url` downloaded into `path` by the kernel's own HTTP client, its
/// progress said as wget says it -- its URL without a user's name and
/// password, a query or a fragment: its length.
pub fn download_to(url: &str, path: &str, work: &mut dyn Work) -> Result<u64, String> {
    let _ = writeln!(work, "hv: {} -- into {}", url_said(url), path);
    let started = kcore::time::boot_time_ns();
    let mut reported = started;
    let mut progress = |done: u64, total: u64| {
        if work.cancelled() {
            return false;
        }
        work.progress(done, total);
        let now = kcore::time::boot_time_ns();
        let every = (now.saturating_sub(started) / REPORT_SHARE).clamp(REPORT_MIN_NS, REPORT_MAX_NS);
        if now.saturating_sub(reported) >= every {
            reported = now;
            let _ = write!(work, "download: {} MiB", done / MIB);
            if total != 0 {
                let _ = write!(work, " of {} MiB, {}%", total / MIB, (u128::from(done) * 100 / u128::from(total)).min(100));
            }
            let _ = writeln!(work, ", {}", Rate::of(done, now.saturating_sub(started)));
        }
        true
    };
    let len = kcore::http::fetch(url, path, &mut progress).map_err(|e| match e {
        kcore::http::Error::Cancelled => String::from(work::STOPPED),
        e => alloc::format!("{}: {}", url_said(url), e),
    })?;
    let ns = kcore::time::boot_time_ns().saturating_sub(started);
    let _ = writeln!(work, "download: {} bytes in {}.{} s, {}", len, ns / NS_PER_SEC, ns % NS_PER_SEC / NS_PER_TENTH,
                     Rate::of(len, ns));
    Ok(len)
}

/// Check the image and the target without creating a volume.
pub fn clone_size(image: &str, volume: &str, size: Option<u64>) -> Result<u64, String> {
    if !nbsmeta::valid_volume(volume) {
        return Err(alloc::format!("{} is no volume name", volume));
    }
    let of = crate::nbs::volume(image)?.ok_or_else(|| alloc::format!("no image nbs:{} -- `hv image` makes one", image))?;
    if of.kind == "volume" {
        return Err(alloc::format!("nbs:{} is a volume: a VM is made of an image, or a snapshot -- `hv image` makes \
                                   one", image));
    }
    if crate::nbs::volume(volume)?.is_some() {
        return Err(alloc::format!("nbs:{} is there already: a VM's disk is a clone of its own -- onto=nbs:<volume> \
                                   names it otherwise", volume));
    }
    if size.is_some_and(|s| s < of.size) {
        return Err(alloc::format!("size= is less than the image's disk, {} MiB", of.size.div_ceil(MIB)));
    }
    Ok(of.size)
}

/// Image `image` of NBS's cloned into volume `volume` -- one that is not
/// there yet: a VM's disk is its own -- kept in `made` as it is made, and
/// grown to `size` where it is given, never under the image's: its size.
fn clone_image(image: &str, volume: &str, size: Option<u64>, seed: bool, made: &mut Made, work: &mut dyn Work)
               -> Result<u64, String> {
    let original = clone_size(image, volume, size)?;
    let root = crate::nbs::clone(image, volume, seed)?;
    let id = root.id;
    made.volume = Some(root);
    let size = match size {
        Some(s) if s > original => {
            if crate::nbs::resize(volume, s)? != id {
                return Err(String::from("new NBS clone was replaced while resizing"));
            }
            s.div_ceil(MIB) * MIB
        }
        _ => original,
    };
    let _ = writeln!(work, "hv: nbs:{} cloned from nbs:{}, {} MiB -- thin: its chunks copied as they are written",
                     volume, image, size / MIB);
    Ok(size)
}

/// The downloaded or local image made the folder's disk -- converted, a
/// download renamed as it is, or a local raw copied without consuming it --
/// and grown to `size`: its size.
fn file_disk(download: &str, disk: &str, size: Option<u64>, temporary: bool, made: &mut Made,
             work: &mut dyn Work) -> Result<u64, String> {
    let (download, disk) = (String::from(download), String::from(disk));
    /* What it is, by its first bytes: from the heap, the task's stack
     * being 64 KiB. */
    let mut head = Vec::new();
    head.try_reserve_exact(diskimage::detect::HEAD).map_err(|_| String::from("out of memory"))?;
    head.resize(diskimage::detect::HEAD, 0);
    let n = kcore::fs::read_at(&download, 0, &mut head).map_err(|e| alloc::format!("{}: {}", download, e))?;
    match detect(&head[..n]) {
        Format::Qcow2 => {
            image::convert(&download, &disk, work)?;
            made.files.push(disk.clone());
            /* The disk is what the VM has; a downloaded image is temporary. */
            if temporary && kcore::fs::remove(&download).is_ok() {
                made.files.retain(|f| *f != download);
            }
        }
        Format::Raw if temporary => {
            kcore::fs::rename(&download, &disk).map_err(|e| alloc::format!("{} could not become {} -- {}", download, disk, e))?;
            made.files.retain(|f| *f != download);
            made.files.push(disk.clone());
        }
        Format::Raw => {
            crate::clone::copy_raw(&download, &disk, made, work)?;
        }
        format => return Err(image::refused(&download, format)),
    }
    if work.cancelled() {
        return Err(String::from(work::STOPPED));
    }
    grow(&disk, size)
}

/// Linux's user-data and seed, or nothing of cloud-init's for Windows, then
/// the vm.toml, each kept in `made`: what was made, the disk's `size` said.
#[allow(clippy::too_many_arguments)]
fn finish(folder: &Folder, recipe: &Recipe, text: &str, file: &str, user_path: &str, seed_path: &str, size: u64,
          firmware: bool, made: &mut Made, work: &mut dyn Work) -> Result<Created, String> {
    let (user_path, seed_path) = (String::from(user_path), String::from(seed_path));
    let loader = if firmware { "CloudHv" } else { "hvboot" };
    let keys = if recipe.windows { Vec::new() } else { keys() };
    if !recipe.windows {
        let user = match recipe.user_data {
            Some(u) => String::from(u),
            None => user_data(&keys, recipe.password),
        };
        kcore::fs::create(&user_path, user.as_bytes())
            .map_err(|e| alloc::format!("{} could not be written -- {}", user_path, e))?;
        made.files.push(user_path);
        let seed = seed(&folder.name, &user)?;
        kcore::fs::create(&seed_path, &seed).map_err(|e| alloc::format!("{} could not be written -- {}", seed_path, e))?;
        made.files.push(seed_path);
    }
    let owned;
    let text = if let Some(root) = &made.volume {
        let uuid = config::parse(text)?.options.uuid.ok_or("VM root requires a UUID")?;
        owned = root.record(&uuid) + text;
        if owned.len() > config::MAX_BYTES { return Err(String::from("VM configuration too large")); }
        owned.as_str()
    } else { text };
    kcore::fs::create(file, text.as_bytes()).map_err(|e| alloc::format!("{} could not be written -- {}", file, e))?;
    made.files.push(String::from(file));

    if recipe.windows {
        let _ = writeln!(work, "hv: {} written -- hv start {} boots it: {} with Hyper-V, a {} MiB disk, no cloud-init \
                                seed", file, folder.name, loader, size.div_ceil(MIB));
    } else if recipe.user_data.is_some() {
        let _ = writeln!(work, "hv: {} written -- hv start {} boots it: {}, a {} MiB disk, cloud-init given the \
                                user-data it was asked to", file, folder.name, loader, size.div_ceil(MIB));
    } else {
        let _ = writeln!(work, "hv: {} written -- hv start {} boots it: {}, a {} MiB disk, cloud-init given {} \
                                key{}{}", file, folder.name, loader, size.div_ceil(MIB), keys.len(),
                         if keys.len() == 1 { "" } else { "s" },
                         if recipe.password.is_some() { " and a password" } else { "" });
        if keys.is_empty() && recipe.password.is_none() {
            let _ = writeln!(work, "hv: no key in {} and no password= -- nobody can log in to it", AUTHORIZED_KEYS);
        }
    }
    Ok(Created { file: String::from(file), disk_bytes: size,
                 keys: if recipe.windows || recipe.user_data.is_some() { 0 } else { keys.len() } })
}

/// The disk grown to `size`, when given: never shrunk under what the image
/// holds. Its size, either way.
pub fn grow(disk: &str, size: Option<u64>) -> Result<u64, String> {
    let f = kcore::fs::File::open(disk, true).map_err(|e| alloc::format!("{}: {}", disk, e))?;
    let now = f.size().map_err(|e| alloc::format!("{}: {}", disk, e))?;
    let Some(want) = size else { return Ok(now) };
    if want < now {
        return Err(alloc::format!("size= {} MiB is less than the image's disk, {} MiB", want / MIB, now.div_ceil(MIB)));
    }
    if want > now {
        f.set_len(want).map_err(|e| alloc::format!("{}: {} bytes do not fit there -- {}", disk, want, e))?;
    }
    Ok(want)
}
