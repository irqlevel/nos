//! Guest profiles and validation shared by both x86 backends and the
//! host-side tests. The legacy profile keeps the old CPUID and wire image.

pub const ZMM: u64 = 7 << 5;
pub const TILECFG: u64 = 1 << 17;
pub const TILEDATA: u64 = 1 << 18;
pub const TILES: u64 = TILECFG | TILEDATA;
pub const XFD: u32 = 0x1C4;
pub const XFD_ERR: u32 = 0x1C5;
pub const XSS: u32 = 0xDA0;

// CPUID.D.1:EAX. Linux requires both XSAVES and XGETBV(1) for XFD.
pub const XSAVES: u32 = 1 << 3;
pub const XFD_FEATURE: u32 = 1 << 4;
pub const AMX_REQUIRED: u32 = (1 << 2) | XSAVES | XFD_FEATURE;

pub fn amx_available(d1: u32, backend_xsaves: bool) -> bool {
    backend_xsaves && d1 & AMX_REQUIRED == AMX_REQUIRED
}

/// Only user components are exposed. A Linux guest using XSAVES
/// initializes IA32_XSS even when no supervisor bits are enumerated.
pub fn xss_access(profile: Profile, write: Option<u64>) -> bool {
    profile == Profile::Amx && write.unwrap_or(0) == 0
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Profile {
    #[default]
    Legacy,
    Avx512,
    Amx,
}

impl Profile {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "legacy" => Self::Legacy,
            "avx512" => Self::Avx512,
            "amx" => Self::Amx,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self { Self::Legacy => "legacy", Self::Avx512 => "avx512", Self::Amx => "amx" }
    }

    pub const fn extra(self) -> u64 {
        match self { Self::Legacy => 0, Self::Avx512 => ZMM, Self::Amx => ZMM | TILES }
    }
}

/// XSETBV and snapshot import enforce the same dependencies. An allowed
/// component may currently be disabled with its previous contents saved.
pub fn valid_xcr0(value: u64, offered: u64) -> bool {
    const X87: u64 = 1;
    const SSE: u64 = 2;
    const AVX: u64 = 4;
    value & X87 != 0 && value & !(offered | X87) == 0
        && (value & AVX == 0 || value & SSE != 0)
        && (value & ZMM == 0 || value & ZMM == ZMM && value & AVX != 0)
        && (value & TILES == 0 || value & TILES == TILES)
}

/// Palette 1, eight 16 x 64-byte tiles. The gaps are reserved even on
/// CPUs which report fewer rows in use. Palette zero is the reset image.
pub fn valid_tiles(cfg: &[u8]) -> bool {
    if cfg.len() != 64 { return false; }
    if cfg[0] == 0 { return cfg.iter().all(|&b| b == 0); }
    cfg[0] == 1 && cfg[1] < 16
        && cfg[2..16].iter().chain(&cfg[32..48]).chain(&cfg[56..]).all(|&b| b == 0)
        && cfg[16..32].chunks_exact(2).zip(&cfg[48..56]).all(|(pair, &rows)| {
            let cols = u16::from_le_bytes([pair[0], pair[1]]);
            cols <= 64 && rows <= 16 && (rows == 0) == (cols == 0)
        })
}

/// Standard-format offsets. The layout is frozen when the vCPU is created.
/// Only the architectural payload is exported. Gaps can include an unused
/// MPX region or the PKRU component, which has its own field on the wire.
#[derive(Clone, Copy, Default)]
pub struct Layout {
    pub offsets: [usize; 5],
}

pub const IDS: [u32; 5] = [5, 6, 7, 17, 18];
const SIZES: [usize; 5] = [64, 512, 1024, 64, 8192];

impl Layout {
    pub fn size(self, profile: Profile) -> Option<usize> {
        let mut end = 832;
        for (i, id) in IDS.iter().enumerate() {
            if profile.extra() & (1 << id) == 0 { continue; }
            let at = self.offsets[i];
            if at < end || at % 64 != 0 { return None; }
            end = at.checked_add(SIZES[i])?;
        }
        (end <= 16384).then_some(end)
    }

    pub fn valid(self, profile: Profile, offered: u64, area: &[u8], mxcsr_mask: u32, xfd: u64, err: u64) -> bool {
        let allowed = if profile == Profile::Amx { TILEDATA } else { 0 };
        if self.size(profile) != Some(area.len()) || (xfd | err) & !allowed != 0 {
            return false;
        }
        let bv = u64::from_le_bytes(area[512..520].try_into().unwrap());
        let mxcsr = u32::from_le_bytes(area[24..28].try_into().unwrap());
        // The FXSAVE fallback still owns x87 and SSE when no XSAVE
        // components are advertised. PKRU is always stored separately.
        // Narrowing the guest's current XCR0 must preserve dormant lanes.
        let stored = (offered | 3) & (7 | profile.extra());
        if mxcsr & !mxcsr_mask != 0 || bv & !stored != 0
            || area[520..576].iter().any(|&b| b != 0) {
            return false;
        }
        if bv & TILECFG == 0 { return bv & TILEDATA == 0; }
        let at = self.offsets[3];
        let cfg = &area[at..at + 64];
        valid_tiles(cfg) && (bv & TILEDATA == 0 || cfg[0] == 1)
    }

    /// The caller passes a copy of the validated save area. XSTATE_BV,
    /// not the current XCR0, says which components have saved contents.
    pub fn scrub(self, profile: Profile, area: &mut [u8]) {
        if self.size(profile) != Some(area.len()) { return; }
        let bv = u64::from_le_bytes(area[512..520].try_into().unwrap());
        area[5] = 0;
        for st in area[32..160].chunks_exact_mut(16) {
            st[10..].fill(0);
        }
        if bv & 1 == 0 {
            area[..24].fill(0);
            area[32..160].fill(0);
        }
        if bv & 2 == 0 { area[160..416].fill(0); }
        area[416..512].fill(0);
        area[520..576].fill(0);
        if bv & 4 == 0 { area[576..832].fill(0); }
        let mut end = 832;
        for (i, id) in IDS.iter().enumerate() {
            if profile.extra() & (1 << id) == 0 { continue; }
            let at = self.offsets[i];
            area[end..at].fill(0);
            end = at + SIZES[i];
            if bv & (1 << id) == 0 { area[at..end].fill(0); }
        }
    }
}
