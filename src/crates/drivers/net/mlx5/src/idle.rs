//! Per-CQ notification sequence and the poller's quiet interval.
//! Shared by the kernel and tests/fuzz/mlx5/idle.rs.
use core::sync::atomic::{AtomicU32, Ordering::{Acquire, AcqRel}};

/// A worker samples its queues every 125 us. A short gap between bursts
/// should not put a round trip through MSI-X on the next packet.
const QUIET: u8 = 16;

#[derive(Default)]
pub struct Poll {
    last: u64,
    empty: u8,
}

impl Poll {
    pub fn parked(&mut self, enabled: bool, progress: u64, pending_tx: bool) -> bool {
        if enabled && !pending_tx && self.last == progress {
            self.empty = self.empty.saturating_add(1);
        } else {
            self.empty = 0;
        }
        self.last = progress;
        self.empty >= QUIET
    }
}

/// Bit 0 claims a single arm. Advance the sequence only when the EQ
/// actually delivers the completion event, never on a timeout or repoll.
#[derive(Default)]
pub struct Arm(AtomicU32);

impl Arm {
    pub fn claim(&self, consumer: u32) -> Option<u32> {
        let v = self.0.load(Acquire);
        if v & 1 != 0 { return None; }
        self.0.compare_exchange(v, v | 1, AcqRel, Acquire).ok()?;
        Some(((v >> 1) & 3) << 28 | (consumer & 0x00ff_ffff))
    }

    pub fn fired(&self) -> bool {
        let v = self.0.load(Acquire);
        v & 1 != 0 && self.0.compare_exchange(v, v.wrapping_add(1), AcqRel, Acquire).is_ok()
    }
}

pub fn cq_doorbell(word: u32, cqn: u32) -> u64 {
    ((u64::from(word) << 32) | u64::from(cqn & 0x00ff_ffff)).to_be()
}
