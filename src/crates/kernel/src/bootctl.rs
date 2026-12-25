//! Complete releases on ext4 and kernel-only updates of RAID boot disks.
//! GRUB's installer entry remains independent of the two update slots.
mod system;
use alloc::vec::Vec;
use core::fmt::Write;
use block::{Disk, PartKind};
use bootfat::{Device, File, Volume, Result, ENV_BYTES, SLOT_BYTES, SECTOR, image,
              state::{self, State, Release, BASE}};
use fs::vfs::{Open, OPEN_READ};
use kcore::{cmd::{Command, Output}, dma::DmaBuffer, sync::TryLock};
use sha2::{Digest, Sha256};

const USAGE: &str = "bootctl status | list | install <image> <sha256> | try [id] | commit | cancel | rollback | remove <id> | factory | stage <kernel.elf>";
const ABI: &str = match option_env!("NOS_MODULE_ABI") { Some(v) => v, None => "" };
const LEGACY: &str = "no supported bootctl loader on this boot";
const LOCAL: u8 = u8::MAX;
const OOM: &str = "out of memory";
static BUSY: TryLock<()> = TryLock::new(());

pub fn init() {
    // GRUB has already consumed the flag. Fail back through panic=10 if
    // the trial guard was truncated or the kernel could not arm its timer.
    let mut line = [0; 256];
    let n = kcore::procinfo::cmdline(&mut line);
    let trial = Boot::parse(&line[..n]).is_ok_and(|boot| boot.trial);
    if trial && !crate::deadman::trial_armed() {
        panic!("bootctl: trial without a working deadline");
    }
    match Command::register("bootctl", USAGE, cmd) {
        Ok(handle) => core::mem::forget(handle),
        Err(_) => kcore::klog!(0, "bootctl: cannot register command"),
    }
}

struct Boot<'a> {
    id: &'a str,
    generation: &'a str,
    level: u8,
    serial: u32,
    running: char,
    trial: bool,
    version: Release,
    capable: bool,
}

impl<'a> Boot<'a> {
    // Shared by the early watchdog check and the command. The root
    // filesystem is not available during the early check.
    fn parse(cmdline: &'a [u8]) -> Result<Self> {
        let line = core::str::from_utf8(cmdline).map_err(|_| LEGACY)?;
        let arg = |key: &str| {
            let mut found = line.split_ascii_whitespace().filter_map(|s| s.strip_prefix(key));
            let value = found.next().ok_or(LEGACY)?;
            if found.next().is_some() { return Err("duplicate boot parameter"); }
            Ok(value)
        };
        let token = arg("bootctl=")?;
        let (level, id, generation, serial, mode) = if let Some(mode) = token.strip_prefix("local") {
            if line.split_ascii_whitespace().any(|s| s.starts_with("raid=") || s.starts_with("raidgen=")) {
                return Err(LEGACY);
            }
            (LOCAL, "local", "1", 0, mode)
        } else {
            let (level, id) = arg("raid=")?.split_once(',').ok_or(LEGACY)?;
            let level = match level { "1" => 1, "0" => 0, _ => return Err(LEGACY) };
            let generation = arg("raidgen=")?;
            if id.len() != 32 || generation.len() != 16 || token.len() != 10
                || !id.bytes().chain(generation.bytes()).all(|b| b.is_ascii_hexdigit())
                || !token.as_bytes()[..8].iter().all(u8::is_ascii_hexdigit) { return Err(LEGACY); }
            let serial = u32::from_str_radix(&token[..8], 16).map_err(|_| LEGACY)?;
            (level, id, generation, serial, &token[8..])
        };
        let [mode, which] = *mode.as_bytes() else { return Err(LEGACY) };
        let trial = match mode { b'n' | b'N' => false, b't' | b'T' => true, _ => return Err(LEGACY) };
        let running = char::from(which);
        let capable = mode.is_ascii_uppercase();
        let version = if capable {
            match arg("nosver=")? {
                "-" => Release::BASE,
                name => Release::parse(name)?,
            }
        } else { Release::BASE };
        if running == BASE && version != Release::BASE { return Err(LEGACY); }
        if !matches!(running, 'a' | 'b' | BASE) || (trial && running == BASE) { return Err(LEGACY); }
        Ok(Self { id, generation, level, serial, running, trial, version, capable })
    }

    fn check_generation(&self) -> Result<()> {
        let marker = open("/boot/raid-generation")?;
        let mut buf = [0; 16];
        if marker.size() != 16 || marker.read(&mut buf) != Some(16) || buf != self.generation.as_bytes() {
            return Err("not the current installed boot generation");
        }
        Ok(())
    }

    fn parents(&self) -> Result<[Disk; 2]> { block::raid::boot_parents(self.id.as_bytes(), self.level) }
}

fn open(path: &str) -> Result<Open<'static>> {
    fs::vfs_instance().and_then(|vfs| Open::new(vfs, path.as_bytes(), OPEN_READ))
        .ok_or("cannot open file")
}

struct Esp {
    disk: Disk,
    claim: usize,
    dma: DmaBuffer,
}

impl Esp {
    fn take(parent: Disk) -> Result<Self> {
        let mut found = (0..block::count()).filter_map(block::at).filter(|d| {
            d.parent() == Some(parent) && d.kind() == PartKind::Gpt(PartKind::ESP_GPT)
        });
        let disk = found.next().ok_or("missing EFI System Partition")?;
        if found.next().is_some() || disk.sector_size() != SECTOR as u64 {
            return Err("ambiguous or unsupported ESP");
        }
        let dma = DmaBuffer::new(1).ok_or(OOM)?;
        let claim = block::claim_as(disk.handle(), c"bootctl").map_err(|_| "ESP busy")?;
        Ok(Self { disk, claim, dma })
    }
}

impl Drop for Esp {
    fn drop(&mut self) { block::release(self.claim); }
}

impl Device for Esp {
    fn sectors(&self) -> u64 { self.disk.sectors() }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<()> {
        let page = self.dma.bytes_mut(0, buf.len()).ok_or("oversize ESP read")?;
        self.disk.read(sector, page).map_err(|_| "ESP read failed")?;
        buf.copy_from_slice(page);
        Ok(())
    }

    fn write(&mut self, sector: u64, buf: &[u8]) -> Result<()> {
        let page = self.dma.bytes_mut(0, buf.len()).ok_or("oversize ESP write")?;
        page.copy_from_slice(buf);
        self.disk.write(sector, page, false).map_err(|_| "ESP write failed")
    }

    fn flush(&mut self) -> Result<()> {
        self.disk.flush().map_err(|_| "ESP flush failed")
    }
}

type Pair = [Volume<Esp>; 2];

fn buffer(n: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(n).map_err(|_| OOM)?;
    buf.resize(n, 0);
    Ok(buf)
}

/// Check the candidate before withdrawing the old standby. Use the same
/// verifier on readback, including the bytes past the ELF.
fn scan(size: usize, abi: &str, mut read: impl FnMut(usize, &mut [u8]) -> Result<()>) -> Result<[u8; 32]> {
    if !(image::HEADER + image::FOOTER..=SLOT_BYTES).contains(&size) {
        return Err("unsupported image size (slot 48 MiB)");
    }
    let mut header = buffer(image::HEADER)?;
    let mut tail = [0u8; image::FOOTER];
    let mut page = buffer(4096)?;
    let mut hash = Sha256::new();
    let mut at = 0;
    while at < size {
        let n = page.len().min(size - at);
        read(at, &mut page[..n])?;
        if at < header.len() { header[at..at + n].copy_from_slice(&page[..n]); }
        let take = n.min((size - 32).saturating_sub(at));
        hash.update(&page[..take]);
        let j = at.max(size - image::FOOTER);
        if j < at + n {
            tail[j - (size - image::FOOTER)..at + n - (size - image::FOOTER)]
                .copy_from_slice(&page[j - at..n]);
        }
        at += n;
    }
    image::validate(&header, size, &tail, abi.as_bytes())?;
    let digest: [u8; 32] = hash.finalize().into();
    if digest != tail[image::FOOTER - 32..] { return Err("bad kernel SHA-256"); }
    Ok(digest)
}

fn source(src: &Open<'_>, buf: &mut [u8]) -> Result<()> {
    if src.read(buf) != Some(buf.len()) { return Err("short kernel read"); }
    Ok(())
}

fn verify_copies(pair: &mut Pair, state: State, slot: char, abi: &str, mut expected: Option<[u8; 32]>) -> Result<()> {
    let (file, len) = state.image(slot)?;
    let mut temp = [0; SECTOR];
    for vol in pair {
        let digest = scan(len, abi, |at, buf| {
            let split = buf.len() / SECTOR * SECTOR;
            let (whole, rest) = buf.split_at_mut(split);
            if !whole.is_empty() { vol.read(file, at, whole)?; }
            if !rest.is_empty() {
                vol.read(file, at + split, &mut temp)?;
                rest.copy_from_slice(&temp[..rest.len()]);
            }
            Ok(())
        })?;
        if expected.replace(digest).is_some_and(|d| d != digest) { return Err("kernel copies differ"); }
    }
    Ok(())
}

fn publish(vol: &mut Volume<Esp>, file: File, data: &[u8; ENV_BYTES]) -> Result<()> {
    // All the variable fields are in sector zero. The other sector is
    // fixed padding, so a change needs a single sector write.
    vol.write(file, 0, &data[..SECTOR])?;
    vol.flush()?;
    let mut got = [0; ENV_BYTES];
    vol.read(file, 0, &mut got)?;
    if got != *data { return Err("boot environment readback failed"); }
    Ok(())
}

fn select(store: &mut Option<Pair>, boot: &Boot<'_>, state: State) -> Result<()> {
    let Some(pair) = store else {
        let mut block = [0; ENV_BYTES];
        state.encode(&mut block, boot.id, boot.generation)?;
        return local_write(SLOTS, &block);
    };
    let mut block = [0; ENV_BYTES];
    let mut before = [State::EMPTY; 2];
    for (i, vol) in pair.iter_mut().enumerate() {
        vol.read(File::Slots, 0, &mut block)?;
        before[i] = State::parse(&block, boot.id, boot.generation)?;
    }
    boot.parents()?;
    state::publish_pair(before, state, |i, value| {
        value.encode(&mut block, boot.id, boot.generation)?;
        publish(&mut pair[i], File::Slots, &block)
    })
}

fn once(store: &mut Option<Pair>, which: char) -> Result<()> {
    let mut block = [0; ENV_BYTES];
    state::set_once(&mut block, which)?;
    match store {
        None => local_write(ONCE, &block),
        Some(pair) => {
            publish(&mut pair[0], File::Once, &block)?;
            if which == BASE { publish(&mut pair[1], File::Once, &block)?; }
            Ok(())
        }
    }
}

const SLOTS: &str = "/boot/nos/slots.env";
const ONCE: &str = "/boot/nos/once.env";

fn local_read(path: &str) -> Result<[u8; ENV_BYTES]> {
    let vfs = system::root()?;
    if vfs.mount_id(path.as_bytes()) != vfs.mount_id(b"/") { return Err("wrong boot filesystem"); }
    let file = open(path)?;
    let mut block = [0; ENV_BYTES];
    if file.size() != ENV_BYTES || file.read(&mut block) != Some(ENV_BYTES) { return Err("invalid boot record"); }
    Ok(block)
}

fn local_write(path: &str, bytes: &[u8; ENV_BYTES]) -> Result<()> {
    // All changed bytes live in the first sector. Preserve the inode and
    // allocation GRUB's save_env expects. The other record is independent.
    let before = local_read(path)?;
    if before[SECTOR..] != bytes[SECTOR..] { return Err("unexpected environment padding"); }
    let file = Open::new(system::root()?, path.as_bytes(), fs::vfs::OPEN_WRITE).ok_or("cannot open boot record")?;
    if !file.write(&bytes[..SECTOR]) || !file.sync() || local_read(path)? != *bytes {
        return Err("boot environment readback failed");
    }
    Ok(())
}

pub(super) fn mounted() {
    let mut line = [0; 256];
    let n = kcore::procinfo::cmdline(&mut line);
    let Ok(boot) = Boot::parse(&line[..n]) else { return };
    if boot.version == Release::BASE { return; }
    // Never run the host's rc with modules from another release.
    if let Err(why) = system::verify(boot.version, true) {
        panic!("bootctl: {}: {}", boot.version.name(), why);
    }
    if !fs::vfs_instance().is_some_and(|v| v.bind_system(boot.version.name().as_bytes())) {
        panic!("bootctl: cannot bind system files");
    }
    kcore::klog!(0, "bootctl: running release {}", boot.version.name());
}

fn stage(store: &mut Option<Pair>, boot: &Boot<'_>, state: State, path: &str, version: Release) -> Result<State> {
    let input = open(path)?;
    let len = input.size();
    let checked = if version != Release::BASE { Some(system::verify(version, false)?) } else { None };
    let abi = checked.as_ref().map_or(ABI, |v| v.abi.as_str());
    let digest = scan(len, abi, |_, data| source(&input, data))?;
    if checked.as_ref().is_some_and(|v| v.len != len || v.digest != digest) { return Err("kernel changed during staging"); }
    let (safe, target) = state.prepare();
    let ready = state.stage_version(len, version)?;
    if store.is_some() && safe != state { select(store, boot, safe)?; }
    if let Some(pair) = store {
        let (file, _) = ready.image(target)?;
        if !input.seek(0) { return Err("kernel seek failed"); }
        let mut page = buffer(4096)?;
        for at in (0..len).step_by(4096) {
            let n = page.len().min(len - at);
            source(&input, &mut page[..n])?;
            let padded = n.next_multiple_of(SECTOR);
            page[n..padded].fill(0);
            for vol in pair.iter_mut() { vol.write(file, at, &page[..padded])?; }
        }
        for vol in pair.iter_mut() { vol.flush()?; }
        verify_copies(pair, ready, target, abi, Some(digest))?;
    }
    select(store, boot, ready)?;
    Ok(ready)
}

fn verify(store: &mut Option<Pair>, state: State, slot: char, running: bool) -> Result<()> {
    let (_, len) = state.image(slot)?;
    let id = state.version(slot);
    if id != Release::BASE {
        let checked = system::verify(id, running)?;
        if len != checked.len { return Err("slot size differs from release"); }
        if let Some(pair) = store { verify_copies(pair, state, slot, &checked.abi, Some(checked.digest))?; }
    } else {
        verify_copies(store.as_mut().ok_or("missing release ID")?, state, slot, ABI, None)?;
    }
    Ok(())
}

fn read_state(boot: &Boot<'_>, action: &str, out: &mut Output) -> Result<(Option<Pair>, State, bool)> {
    let status = action == "status";
    if boot.level == LOCAL {
        let vfs = system::root()?;
        if boot.running == BASE && vfs.stat(SLOTS.as_bytes()).is_none() {
            if action != "install" && action != "factory" {
                if matches!(action, "list" | "status") { return Ok((None, State::EMPTY, false)); }
                return Err("no versions installed");
            }
            system::directory(vfs, "/boot/nos")?;
            let mut env = [0; ENV_BYTES];
            state::set_once(&mut env, BASE)?;
            if vfs.stat(ONCE.as_bytes()).is_none() { system::create(vfs, ONCE, &env)?; }
            if local_read(ONCE)? != env { return Err("inconsistent trial environment"); }
            State::EMPTY.encode(&mut env, boot.id, boot.generation)?;
            system::create(vfs, SLOTS, &env)?;
        }
        let state = State::parse(&local_read(SLOTS)?, boot.id, boot.generation)?;
        let once = state::once(&local_read(ONCE)?)?;
        if status {
            let _ = writeln!(out, "  disk active={} previous={} staged={} once={}", state.active, state.previous, state.staged, once);
        }
        return Ok((None, state, once != BASE));
    }
    boot.check_generation()?;
    let parents = boot.parents()?;
    let generation = boot.generation.as_bytes().try_into().map_err(|_| LEGACY)?;
    let mut pair = [Volume::open(Esp::take(parents[0])?, generation)?,
                    Volume::open(Esp::take(parents[1])?, generation)?];
    if pair[0].serial() == pair[1].serial() { return Err("duplicate ESP serial"); }
    if pair[1].serial() == boot.serial { pair.swap(0, 1); }
    if pair[0].serial() != boot.serial { return Err("boot ESP not found"); }
    let mut states = [State::EMPTY; 2];
    let mut armed = [BASE; 2];
    let mut bytes = [0; ENV_BYTES];
    for (i, vol) in pair.iter_mut().enumerate() {
        vol.read(File::Slots, 0, &mut bytes)?;
        states[i] = State::parse(&bytes, boot.id, boot.generation)?;
        vol.read(File::Once, 0, &mut bytes)?;
        armed[i] = state::once(&bytes)?;
        if status {
            let s = states[i];
            let _ = writeln!(out, "  ESP {:08x}{} active={} previous={} staged={} once={}",
                vol.serial(), if i == 0 { " (boot)" } else { "" }, s.active, s.previous, s.staged, armed[i]);
        }
    }
    if action != "factory" && states[0] != states[1] { return Err("ESP states differ, inspect both, bootctl factory selects the installer kernel"); }
    Ok((Some(pair), states[0], armed != [BASE; 2]))
}

fn command(args: &str, out: &mut Output) -> Result<()> {
    let _guard = BUSY.try_lock().ok_or("boot update busy")?;
    let mut args = args.split_ascii_whitespace();
    let action = args.next().unwrap_or("status");
    let path = args.next();
    let expected = args.next();
    if args.next().is_some() || (action == "install") != expected.is_some()
        || (action != "try" && matches!(action, "install" | "remove" | "stage") != path.is_some()) {
        return Err(USAGE);
    }
    let mut line = [0; 256];
    let n = kcore::procinfo::cmdline(&mut line);
    let boot = Boot::parse(&line[..n])?;
    if !boot.capable && (matches!(action, "install" | "list" | "remove") || (action == "try" && path.is_some())) {
        return Err(LEGACY);
    }
    let (mut store, current, armed) = read_state(&boot, action, out)?;
    // The boot command line is immutable. A rollback selected after
    // commit changes the next default, but cannot reopen this trial.
    let trial = boot.trial && boot.running == current.staged;
    if action == "status" {
        if store.is_some() {
            let _ = writeln!(out, "bootctl: RAID{} generation {} running={} trial={} (x = installer)",
                boot.level, boot.generation, boot.running, trial);
        } else {
            let _ = writeln!(out, "bootctl: disk running={} trial={}", boot.running, trial);
        }
        let display = |id: Release| if id == Release::BASE { alloc::string::String::from("factory") }
            else { alloc::string::String::from(id.name()) };
        let _ = writeln!(out, "  release={} default={}", display(boot.version), display(current.version(current.active)));
        return Ok(());
    }
    if action == "factory" {
        once(&mut store, BASE)?;
        select(&mut store, &boot, State::EMPTY)?;
        let _ = writeln!(out, "bootctl: installer kernel selected for next boot");
        return Ok(());
    }
    if action == "list" { return system::list(current, boot.version, out); }
    if action == "cancel" {
        once(&mut store, BASE)?;
        select(&mut store, &boot, current.cancel())?;
        let _ = writeln!(out, "bootctl: trial cancelled, permanent kernel unchanged");
        if trial { let _ = writeln!(out, "bootctl: reboot now, the trial timer is still armed"); }
        return Ok(());
    }
    if armed { return Err("trial already armed, reboot or bootctl cancel"); }
    if current.version(boot.running) != boot.version { return Err("running release differs from boot slot"); }
    if action == "commit" {
        let confirmed = current.commit(boot.running, trial)?;
        verify(&mut store, current, boot.running, true)?;
        crate::deadman::confirm_boot(|| select(&mut store, &boot, confirmed))?;
        let _ = writeln!(out, "bootctl: committed {} on {}, deadman off", confirmed.active,
            if store.is_some() { "both ESPs" } else { "disk" });
        return Ok(());
    }
    if boot.running != current.active { return Err("boot the permanent kernel first"); }
    match action {
        "install" => system::install(path.ok_or(USAGE)?, expected.ok_or(USAGE)?, out)?,
        "remove" => {
            let id = Release::parse(path.ok_or(USAGE)?)?;
            system::remove(id, current, boot.version)?;
            let _ = writeln!(out, "bootctl: removed {}", id.name());
        }
        "stage" => {
            if store.is_none() || boot.version != Release::BASE {
                return Err("standalone kernel staging requires the original RAID system, use install for a complete release");
            }
            let ready = stage(&mut store, &boot, current, path.ok_or(USAGE)?, Release::BASE)?;
            let _ = writeln!(out, "bootctl: staged {} on both ESPs, verified", ready.staged);
        }
        "try" => {
            let ready = if let Some(name) = path {
                let id = Release::parse(name)?;
                if id == boot.version { return Err("release already running"); }
                // The trial adds the version token and deadman=120. Do
                // not arm a candidate with a truncated command line.
                if n.saturating_sub(boot.version.name().len()) + name.len() + 24 > 255 {
                    return Err("kernel command line too long for trial");
                }
                stage(&mut store, &boot, current, &system::kernel(id), id)?
            } else {
                verify(&mut store, current, current.staged, false)?;
                current
            };
            if store.is_some() { boot.parents()?; }
            if let Err(why) = once(&mut store, ready.staged) {
                once(&mut store, BASE).map_err(|_| "trial may be armed, check both ESPs before reboot")?;
                return Err(why);
            }
            let _ = writeln!(out, "bootctl: trial {} armed for one boot, reboot then bootctl commit within 120 s", ready.staged);
        }
        "rollback" => {
            let back = if current.saved != Release::BASE {
                let id = current.saved;
                stage(&mut store, &boot, current, &system::kernel(id), id)?.restore()?
            } else { current.rollback()? };
            if back.active != BASE { verify(&mut store, back, back.active, false)?; }
            select(&mut store, &boot, back)?;
            let _ = writeln!(out, "bootctl: rollback to {} selected, reboot", back.active);
        }
        _ => return Err(USAGE),
    }
    Ok(())
}

fn cmd(args: &str, out: &mut Output) {
    if let Err(why) = command(args, out) {
        out.set_status(1);
        let _ = writeln!(out, "bootctl: {why}");
    }
}
