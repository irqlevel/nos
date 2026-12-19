//! Logical CPU sets shared with the kernel. Word zero holds CPUs 0 through 63.

use core::fmt;
use core::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

use crate::consts::MAX_CPUS;

pub const WORDS: usize = MAX_CPUS / 64;
const _: () = assert!(WORDS == 4 && MAX_CPUS == WORDS * 64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuSet(pub [u64; WORDS]);

impl CpuSet {
    pub const EMPTY: Self = Self([0; WORDS]);
    pub const ALL: Self = Self([!0; WORDS]);

    pub const fn one(cpu: usize) -> Self {
        let mut set = Self::EMPTY;
        if cpu < MAX_CPUS {
            set.0[cpu / 64] = 1u64 << (cpu % 64);
        }
        set
    }

    pub fn contains(self, cpu: usize) -> bool {
        cpu < MAX_CPUS && self.0[cpu / 64] & (1u64 << (cpu % 64)) != 0
    }

    pub fn is_empty(self) -> bool {
        self == Self::EMPTY
    }

    pub fn count_ones(self) -> u32 {
        self.0.iter().map(|w| w.count_ones()).sum()
    }

    pub fn iter(self) -> impl DoubleEndedIterator<Item = u32> {
        (0..MAX_CPUS as u32).filter(move |&i| self.contains(i as usize))
    }
}

impl BitAnd for CpuSet {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self {
        Self(core::array::from_fn(|i| self.0[i] & rhs.0[i]))
    }
}

impl BitAndAssign for CpuSet {
    fn bitand_assign(&mut self, rhs: Self) {
        *self = *self & rhs;
    }
}

impl BitOr for CpuSet {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(core::array::from_fn(|i| self.0[i] | rhs.0[i]))
    }
}

impl BitOrAssign for CpuSet {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = *self | rhs;
    }
}

impl Not for CpuSet {
    type Output = Self;

    fn not(self) -> Self {
        Self(self.0.map(|w| !w))
    }
}

impl fmt::LowerHex for CpuSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            f.write_str("0x")?;
        }
        let mut words = self.0.iter().rev().skip_while(|&&w| w == 0);
        write!(f, "{:x}", words.next().unwrap_or(&0))?;
        for word in words {
            write!(f, "{:016x}", word)?;
        }
        Ok(())
    }
}
