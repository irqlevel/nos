//! CPU requests, kept apart from host admission. Defaults must resolve
//! identically at both ends of a migration, even when the destination
//! has more instructions.

pub use hvarch::x86::xstate::Profile as Simd;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Model {
    #[default]
    Host,
    Skylake,
    IceLake,
    Sapphire,
    Milan,
    Genoa,
    IvyBridge,
}

impl Model {
    pub const ALL: [Self; 7] = [
        Self::Host, Self::IvyBridge, Self::Skylake, Self::IceLake, Self::Sapphire, Self::Milan, Self::Genoa,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name().eq_ignore_ascii_case(name))
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::IvyBridge => "IvyBridge",
            Self::Skylake => "Skylake-Server",
            Self::IceLake => "IceLake-Server",
            Self::Sapphire => "SapphireRapids",
            Self::Milan => "EPYC-Milan",
            Self::Genoa => "EPYC-Genoa",
        }
    }

    pub fn default_simd(self) -> Simd {
        match self {
            Self::Host | Self::IvyBridge | Self::Milan => Simd::Legacy,
            Self::Skylake | Self::IceLake | Self::Genoa => Simd::Avx512,
            Self::Sapphire => Simd::Amx,
        }
    }

    /// CPUID.1:EAX including extended family and model. Keep the vendor
    /// and its MSR semantics paired with the physical backend.
    pub fn identity(self) -> Option<(&'static [u8; 12], u32, &'static str)> {
        Some(match self {
            Self::Host => return None,
            Self::IvyBridge => (b"GenuineIntel", 0x306a9, "NOS Intel Xeon (IvyBridge)"),
            Self::Skylake => (b"GenuineIntel", 0x50654, "NOS Intel Xeon (Skylake-Server)"),
            Self::IceLake => (b"GenuineIntel", 0x606a6, "NOS Intel Xeon (IceLake-Server)"),
            Self::Sapphire => (b"GenuineIntel", 0x806f4, "NOS Intel Xeon (SapphireRapids)"),
            Self::Milan => (b"AuthenticAMD", 0xa00f11, "NOS AMD EPYC-Milan"),
            Self::Genoa => (b"AuthenticAMD", 0xa10f10, "NOS AMD EPYC-Genoa"),
        })
    }
}

/// Preserve omitted settings through a vm.toml edit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub model: Option<Model>,
    pub tsc_hz: Option<u64>,
    pub avx2: Option<bool>,
    pub avx512: Option<bool>,
    pub amx: Option<bool>,
    pub aes: Option<bool>,
    pub sha: Option<bool>,
}

/// Effective settings for one VM. None for a stateless feature means
/// follow the host. A true setting is a requirement, never emulation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cpu {
    pub model: Model,
    pub simd: Simd,
    pub tsc_hz: Option<u64>,
    pub avx2: Option<bool>,
    pub aes: Option<bool>,
    pub sha: Option<bool>,
}

impl Cpu {
    pub const HOST: Self = Self {
        model: Model::Host, simd: Simd::Legacy, tsc_hz: None, avx2: None, aes: None, sha: None,
    };
}

impl Request {
    /// One CLI word. The caller handles other guest options. Refuse
    /// duplicates before resolving dependencies so order never wins.
    pub fn word(&mut self, word: &str) -> Result<bool, &'static str> {
        let Some((name, value)) = word.split_once('=') else { return Ok(false) };
        let duplicate = "duplicate CPU option";
        let switch = match name {
            "model" => {
                if self.model.is_some() { return Err(duplicate); }
                self.model = Some(Model::parse(value).ok_or("unknown CPU model (hv models)")?);
                return Ok(true);
            }
            "tsc_hz" => {
                if self.tsc_hz.is_some() { return Err(duplicate); }
                self.tsc_hz = Some(value.parse().map_err(|_| "tsc_hz expects a frequency in Hz")?);
                return Ok(true);
            }
            "avx2" => &mut self.avx2,
            "avx512" => &mut self.avx512,
            "amx" => &mut self.amx,
            "aes" => &mut self.aes,
            "sha" => &mut self.sha,
            _ => return Ok(false),
        };
        if switch.is_some() { return Err(duplicate); }
        *switch = Some(match value {
            "on" => true,
            "off" => false,
            _ => return Err("CPU feature expects on or off"),
        });
        Ok(true)
    }

    pub fn resolve(self) -> Result<Cpu, &'static str> {
        let model = self.model.unwrap_or_default();
        if let Some(hz) = self.tsc_hz {
            use hvarch::x86::tsc::{MIN_HZ, MAX_HZ};
            if model == Model::Host { return Err("tsc_hz needs a named CPU model"); }
            if !(MIN_HZ..=MAX_HZ).contains(&hz) { return Err("invalid guest TSC frequency"); }
        }
        let default = model.default_simd();
        // Turning a prerequisite off drops defaults below it. An
        // explicit request for a dependent feature must still fail.
        let wide = self.avx512.unwrap_or(self.amx == Some(true)
            || (self.avx2 != Some(false) && default != Simd::Legacy));
        let tiles = self.amx.unwrap_or(wide && default == Simd::Amx);
        if tiles && !wide { return Err("amx=on requires avx512=on"); }
        let simd = if tiles { Simd::Amx } else if wide { Simd::Avx512 } else { Simd::Legacy };
        if simd != Simd::Legacy && self.avx2 == Some(false) {
            return Err("avx512=on requires avx2=on");
        }
        if model != Model::Host {
            if simd == Simd::Amx && default != Simd::Amx { return Err("model has no AMX"); }
            if simd != Simd::Legacy && default == Simd::Legacy { return Err("model has no AVX-512"); }
            if model == Model::IvyBridge {
                if self.avx2 == Some(true) { return Err("IvyBridge has no AVX2"); }
                if self.sha == Some(true) { return Err("IvyBridge has no SHA"); }
            }
            if model == Model::Skylake && self.sha == Some(true) { return Err("Skylake-Server has no SHA"); }
        }
        let named = model != Model::Host;
        Ok(Cpu {
            model, simd, tsc_hz: self.tsc_hz,
            avx2: self.avx2.or(named.then_some(model != Model::IvyBridge)),
            aes: self.aes.or(named.then_some(true)),
            sha: self.sha.or(named.then_some(!matches!(model, Model::IvyBridge | Model::Skylake))),
        })
    }
}
