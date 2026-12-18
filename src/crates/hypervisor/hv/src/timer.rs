//! The start of an emulated count, in host nanoseconds. After a restore
//! the count may be older than this host. Keep the time already counted
//! separately so even a fraction of a tick survives a move and a rebase.

#[derive(Clone, Copy)]
pub(crate) struct TimerStart {
    at: u64,
    prior: u64,
}

impl TimerStart {
    pub fn new(now: u64) -> Self {
        Self { at: now, prior: 0 }
    }

    pub fn restore(now: u64, elapsed: u64) -> Self {
        Self { at: now, prior: elapsed }
    }

    pub fn elapsed(self, now: u64) -> u64 {
        self.prior.saturating_add(now.saturating_sub(self.at))
    }

    /// When the count reaches this age. An edge before this host booted
    /// is already due. Keep the wide sum until after subtracting the age.
    pub fn deadline(self, age: u128) -> u64 {
        let at = age.saturating_add(u128::from(self.at)).saturating_sub(u128::from(self.prior));
        u64::try_from(at).unwrap_or(u64::MAX)
    }

    pub fn shift(&mut self, delta: u64) {
        self.at = self.at.saturating_add(delta);
    }
}
