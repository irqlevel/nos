//! Guest ticks = floor(host ticks * multiplier / 2^48) + offset.
//! Keep the frequency in VM state. A multiplier belongs to just one host.
pub const TOLERANCE_PPM: u64 = 250;
pub const MIN_HZ: u64 = 10_000_001; // Hyper-V's 10 MHz reference scale must fit in u64.
pub const MAX_HZ: u64 = 100_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scale(u64);

impl Default for Scale {
    fn default() -> Self { Self::ONE }
}

impl Scale {
    pub const ONE: Self = Self(1 << 48);

    pub fn multiplier(self) -> u64 { self.0 }

    pub fn select(host: u64, guest: u64, can_scale: bool) -> Result<Self, &'static str> {
        if host == 0 { return Err("unknown host TSC frequency"); }
        if !(MIN_HZ..=MAX_HZ).contains(&guest) { return Err("invalid guest TSC frequency"); }
        if host == guest { return Ok(Self::ONE); }
        if !can_scale {
            if u128::from(host.abs_diff(guest)) * 1_000_000 <= u128::from(guest) * u128::from(TOLERANCE_PPM) {
                return Ok(Self::ONE);
            }
            return Err("TSC rate mismatch and no hardware scaling for this CPU profile");
        }
        let ratio = ((u128::from(guest) << 48) + u128::from(host / 2)) / u128::from(host);
        if ratio == 0 || ratio > u128::from(u64::MAX) {
            return Err("guest TSC multiplier out of range");
        }
        Ok(Self(ratio as u64))
    }

    #[inline]
    pub fn ticks(self, raw: u64) -> u64 {
        if self == Self::ONE { raw } else { ((u128::from(raw) * u128::from(self.0)) >> 48) as u64 }
    }

    #[inline]
    pub fn read(self, raw: u64, offset: u64) -> u64 {
        self.ticks(raw).wrapping_add(offset)
    }

    pub fn offset_at(self, raw: u64, saved: u64) -> u64 {
        saved.wrapping_sub(self.ticks(raw))
    }

    /// Convert a guest deadline to host time. Round up so an interrupt
    /// cannot fire before the guest reaches the requested counter value.
    pub fn deadline(self, now: u64, guest_now: u64, deadline: u64, host_hz: u64) -> u64 {
        if host_hz == 0 || deadline <= guest_now { return now; }
        let ticks = (u128::from(deadline - guest_now) << 48).div_ceil(u128::from(self.0));
        let ns = ticks.saturating_mul(1_000_000_000).div_ceil(u128::from(host_hz));
        now.saturating_add(u64::try_from(ns).unwrap_or(u64::MAX))
    }
}
