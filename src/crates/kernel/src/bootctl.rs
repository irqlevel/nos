//! Kernel-only updates of nos-install's paired RAID boot disks. No write
//! to a live filesystem or to either MD member. The original boot kernel
//! and its generation stay usable independently of the two update slots.
use alloc::vec::Vec;
use core::fmt::Write;
use block::{Disk, PartKind};
use bootfat::{Device, File, Volume, Result, ENV_BYTES, SLOT_BYTES, SECTOR, image,
              state::{self, State, BASE}};
use fs::vfs::{Open, OPEN_READ};
use kcore::{cmd::{Command, Output}, dma::DmaBuffer, sync::TryLock};
use sha2::{Digest, Sha256};

const USAGE: &str = "bootctl status | stage <kernel.elf> | try | commit | cancel | rollback | factory";
const ABI: &str = match option_env!("NOS_MODULE_ABI") { Some(v) => v, None => "" };
const LEGACY: &str = "no bootctl layout, use nos-install update on the boot array in Linux rescue";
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
        let (level, id) = arg("raid=")?.split_once(',').ok_or(LEGACY)?;
        let level = match level { "1" => 1, "0" => 0, _ => return Err(LEGACY) };
        let generation = arg("raidgen=")?;
        let token = arg("bootctl=")?;
        if id.len() != 32 || generation.len() != 16 || token.len() != 10
            || !id.bytes().chain(generation.bytes()).all(|b| b.is_ascii_hexdigit())
            || !token.as_bytes()[..8].iter().all(u8::is_ascii_hexdigit) { return Err(LEGACY); }
        let serial = u32::from_str_radix(&token[..8], 16).map_err(|_| LEGACY)?;
        let trial = match token.as_bytes()[8] { b'n' => false, b't' => true, _ => return Err(LEGACY) };
        let running = char::from(token.as_bytes()[9]);
        if !matches!(running, 'a' | 'b' | BASE) || (trial && running == BASE) { return Err(LEGACY); }
        Ok(Self { id, generation, level, serial, running, trial })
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
fn scan(size: usize, mut read: impl FnMut(usize, &mut [u8]) -> Result<()>) -> Result<[u8; 32]> {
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
    image::validate(&header, size, &tail, ABI.as_bytes())?;
    let digest: [u8; 32] = hash.finalize().into();
    if digest != tail[image::FOOTER - 32..] { return Err("bad kernel SHA-256"); }
    Ok(digest)
}

fn source(src: &Open<'_>, buf: &mut [u8]) -> Result<()> {
    if src.read(buf) != Some(buf.len()) { return Err("short kernel read"); }
    Ok(())
}

fn verify(pair: &mut Pair, state: State, slot: char, mut expected: Option<[u8; 32]>) -> Result<()> {
    let (file, len) = state.image(slot)?;
    let mut temp = [0; SECTOR];
    for vol in pair {
        let digest = scan(len, |at, buf| {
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

fn select(pair: &mut Pair, boot: &Boot<'_>, state: State) -> Result<()> {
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

fn once(vol: &mut Volume<Esp>, which: char) -> Result<()> {
    let mut block = [0; ENV_BYTES];
    state::set_once(&mut block, which)?;
    publish(vol, File::Once, &block)
}

fn stage(pair: &mut Pair, boot: &Boot<'_>, state: State, path: &str) -> Result<char> {
    let input = open(path)?;
    let len = input.size();
    let digest = scan(len, |_, data| source(&input, data))?;
    let (safe, target) = state.prepare();
    let ready = state.stage(len)?;
    let (file, _) = ready.image(target)?;
    if safe != state { select(pair, boot, safe)?; }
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
    verify(pair, ready, target, Some(digest))?;
    select(pair, boot, ready)?;
    Ok(target)
}

fn command(args: &str, out: &mut Output) -> Result<()> {
    let _guard = BUSY.try_lock().ok_or("boot update busy")?;
    let mut args = args.split_ascii_whitespace();
    let action = args.next().unwrap_or("status");
    let path = args.next();
    if args.next().is_some() || (action == "stage") != path.is_some() { return Err(USAGE); }
    let mut line = [0; 256];
    let n = kcore::procinfo::cmdline(&mut line);
    let boot = Boot::parse(&line[..n])?;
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
        if action == "status" {
            let s = states[i];
            let _ = writeln!(out, "  ESP {:08x}{} active={} previous={} staged={} once={}",
                vol.serial(), if i == 0 { " (boot)" } else { "" }, s.active, s.previous, s.staged, armed[i]);
        }
    }
    if action == "factory" {
        for vol in &mut pair { once(vol, BASE)?; }
        select(&mut pair, &boot, State::EMPTY)?;
        let _ = writeln!(out, "bootctl: installer kernel selected for next boot");
        return Ok(());
    }
    if states[0] != states[1] { return Err("ESP states differ, inspect both, bootctl factory selects the installer kernel"); }
    let current = states[0];
    let trial = boot.trial && boot.running != current.active;
    if action == "status" {
        let _ = writeln!(out, "bootctl: RAID{} generation {} running={} trial={} (x = installer)",
            boot.level, boot.generation, boot.running, trial);
        return Ok(());
    }
    if action == "cancel" {
        for vol in &mut pair { once(vol, BASE)?; }
        select(&mut pair, &boot, current.cancel())?;
        let _ = writeln!(out, "bootctl: trial cancelled, permanent kernel unchanged");
        return Ok(());
    }
    if armed != [BASE; 2] { return Err("trial already armed, reboot or bootctl cancel"); }
    if action == "commit" {
        let confirmed = current.commit(boot.running, trial)?;
        verify(&mut pair, current, boot.running, None)?;
        crate::deadman::confirm_boot(|| select(&mut pair, &boot, confirmed))?;
        let _ = writeln!(out, "bootctl: committed {} on both ESPs, deadman off", confirmed.active);
        return Ok(());
    }
    if boot.running != current.active { return Err("boot the permanent kernel first"); }
    match action {
        "stage" => {
            let slot = stage(&mut pair, &boot, current, path.ok_or(USAGE)?)?;
            let _ = writeln!(out, "bootctl: staged {} on both ESPs, verified", slot);
        }
        "try" => {
            verify(&mut pair, current, current.staged, None)?;
            boot.parents()?;
            if let Err(why) = once(&mut pair[0], current.staged) {
                once(&mut pair[0], BASE).map_err(|_| "trial may be armed, check both ESPs before reboot")?;
                return Err(why);
            }
            let _ = writeln!(out, "bootctl: trial {} armed for one boot, reboot then bootctl commit within 120 s", current.staged);
        }
        "rollback" => {
            let back = current.rollback()?;
            if back.active != BASE { verify(&mut pair, back, back.active, None)?; }
            select(&mut pair, &boot, back)?;
            let _ = writeln!(out, "bootctl: rollback to {} selected, reboot", back.active);
        }
        _ => return Err(USAGE),
    }
    Ok(())
}

fn cmd(args: &str, out: &mut Output) {
    if let Err(why) = command(args, out) { let _ = writeln!(out, "bootctl: {why}"); }
}
