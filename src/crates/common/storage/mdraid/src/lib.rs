//! Linux MD version 1.2, two active roles. All addresses are 512-byte
//! sectors relative to a member partition. No implicit assembly by name.
#![no_std]
#![forbid(unsafe_code)]

pub const SECTOR: usize = 512;
pub const SUPER: u64 = 8;
pub const BYTES: usize = 4096;
const ROLES: usize = 256;
const CHECKSUM: usize = 216;
const FAULTY: u16 = 0xfffe;
const SPARE: u16 = 0xffff;
const RAID0_LAYOUT: u32 = 4096;
const CLEAN: u64 = u64::MAX;

pub type Id = [u8; 16];
type Result<T> = core::result::Result<T, &'static str>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Mirror,
    Stripe { chunk: u64 },
}

impl Level {
    pub fn number(self) -> u8 {
        match self {
            Self::Mirror => 1,
            Self::Stripe { .. } => 0,
        }
    }

    /// The role, sector on that member, and contiguous sector count.
    /// The caller bounds the request by the array's capacity.
    pub fn stripe(self, sector: u64, count: u64) -> Option<(usize, u64, u64)> {
        let Self::Stripe { chunk } = self else { return None };
        let row = sector.checked_div(chunk)?;
        let within = sector % chunk;
        Some(((row % 2) as usize, (row / 2) * chunk + within, count.min(chunk - within)))
    }
}

pub fn parse_id(hex: &[u8]) -> Option<Id> {
    let mut id = [0; 16];
    if hex.len() != 2 * id.len() { return None; }
    for (out, pair) in id.iter_mut().zip(hex.chunks_exact(2)) {
        let hi = char::from(pair[0]).to_digit(16)?;
        let lo = char::from(pair[1]).to_digit(16)?;
        *out = (hi * 16 + lo) as u8;
    }
    Some(id)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: Id,
    pub device: Id,
    pub level: Level,
    pub offset: u64,
    pub capacity: u64,
    pub events: u64,
    pub clean: bool,
    pub role: usize,
    number: u32,
    active: [Option<u32>; 2],
    slots: usize,
}

fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn wide(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// MD sums little-endian words, then folds the high half once.
fn checksum(b: &[u8], slots: usize) -> u32 {
    let mut sum = 0u64;
    let end = ROLES + slots * 2;
    for i in (0..end - 1).step_by(4) {
        if i == CHECKSUM { continue; }
        sum += if i + 4 <= end {
            u64::from(word(b, i))
        } else {
            u64::from(u16::from_le_bytes([b[i], b[i + 1]]))
        };
    }
    (sum as u32).wrapping_add((sum >> 32) as u32)
}

impl Member {
    /// Identify unrelated MD arrays before applying our narrow feature
    /// whitelist. A corrupted UUID cannot make a disk look absent.
    pub fn identity(b: &[u8]) -> Result<Id> {
        if b.len() < BYTES || word(b, 0) != 0xa92b4efc || word(b, 4) != 1 || wide(b, 144) != SUPER {
            return Err("expected MD 1.2");
        }
        let slots = word(b, 220) as usize;
        if !(2..=(BYTES - ROLES) / 2).contains(&slots) || checksum(b, slots) != word(b, CHECKSUM) {
            return Err("bad MD checksum or role table");
        }
        Ok(b[16..32].try_into().unwrap())
    }

    /// Superblock offsets follow mdp_superblock_1 in linux/raid/md_p.h.
    pub fn read(b: &[u8], sectors: u64) -> Result<Self> {
        let id = Self::identity(b)?;
        let slots = word(b, 220) as usize;
        let device = b[168..184].try_into().unwrap();
        if id == [0; 16] || device == [0; 16] || word(b, 92) != 2 || b[184] != 0
            || !matches!(word(b, 224), 0 | 512) {
            return Err("unsupported MD device");
        }
        let offset = wide(b, 128);
        let data = wide(b, 136);
        let size = wide(b, 80);
        if offset < SUPER + (BYTES / SECTOR) as u64 || offset > sectors || data == 0 || data > sectors - offset {
            return Err("MD data outside partition");
        }
        let chunk = u64::from(word(b, 88));
        let (level, capacity) = match (word(b, 72), word(b, 8), word(b, 76)) {
            (1, 0, 0) if chunk == 0 && size != 0 && size <= data => (Level::Mirror, size),
            // Equal-sized members only. No second strip zone or layout ambiguity.
            (0, RAID0_LAYOUT, 1 | 2) | (0, 0, 0) if size == 0 && chunk >= 8
                && chunk.is_power_of_two() && data % chunk == 0 => {
                (Level::Stripe { chunk }, data.checked_mul(2).ok_or("MD size overflow")?)
            }
            _ => return Err("unsupported MD level, layout, features or size"),
        };
        let number = word(b, 160);
        let mut active = [None; 2];
        for (i, pair) in b[ROLES..ROLES + slots * 2].chunks_exact(2).enumerate() {
            match u16::from_le_bytes([pair[0], pair[1]]) {
                role @ 0..=1 if active[role as usize].is_none() => active[role as usize] = Some(i as u32),
                FAULTY | SPARE => (),
                _ => return Err("invalid or duplicate MD role"),
            }
        }
        let role = active.iter().position(|v| *v == Some(number)).ok_or("inactive MD member")?;
        let clean = match wide(b, 208) {
            CLEAN => true,
            0 if level == Level::Mirror => false,
            _ => return Err("incomplete MD recovery"),
        };
        Ok(Self { id, device, level, offset, capacity, events: wide(b, 200), clean, role, number, active, slots })
    }

    /// Update the original superblock, preserving unrelated fields. Return
    /// only the whole sectors containing the role table and header.
    pub fn stamp(&mut self, b: &mut [u8], clean: bool, degraded: bool) -> Result<usize> {
        let next = self.events.checked_add(1).ok_or("MD events exhausted")?;
        if self.level != Level::Mirror || b.len() < BYTES || self.role > 1 {
            return Err("invalid MD transition");
        }
        if degraded {
            if let Some(other) = self.active[1 - self.role].take() {
                let at = ROLES + 2 * other as usize;
                b[at..at + 2].copy_from_slice(&FAULTY.to_le_bytes());
            }
        }
        self.events = next;
        self.clean = clean;
        b[200..208].copy_from_slice(&next.to_le_bytes());
        b[208..216].copy_from_slice(&if clean { CLEAN } else { 0 }.to_le_bytes());
        let sum = checksum(b, self.slots);
        b[CHECKSUM..CHECKSUM + 4].copy_from_slice(&sum.to_le_bytes());
        Ok((ROLES + 2 * self.slots).next_multiple_of(SECTOR))
    }

    fn excludes(&self, old: &Self) -> bool {
        self.clean && self.events > old.events && self.active[old.role].is_none()
            && old.active[self.role] == Some(self.number)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Assembly {
    Healthy,
    Compare,
    Single(usize),
}

/// Inputs indexed by role. A newer event count by itself does not establish
/// which member was written. Divergent writers require operator intervention.
pub fn assemble(slots: [Option<Member>; 2]) -> Result<Assembly> {
    match slots {
        [Some(a), Some(b)] => {
            if a.id != b.id || a.level != b.level || a.capacity != b.capacity || a.device == b.device
                || a.role != 0 || b.role != 1 || a.number == b.number {
                return Err("conflicting MD members");
            }
            if a.active == b.active && a.events == b.events && a.clean == b.clean {
                return Ok(if a.clean { Assembly::Healthy } else { Assembly::Compare });
            }
            if a.level == Level::Mirror {
                if a.excludes(&b) { return Ok(Assembly::Single(0)); }
                if b.excludes(&a) { return Ok(Assembly::Single(1)); }
            }
            Err("inconsistent MD histories")
        }
        [Some(m), None] | [None, Some(m)] if m.level == Level::Mirror && m.clean
            && slots.get(m.role) == Some(&Some(m)) => Ok(Assembly::Single(m.role)),
        _ => Err("missing member or unclean degraded mirror"),
    }
}
