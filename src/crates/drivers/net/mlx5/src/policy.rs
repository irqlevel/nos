//! Decisions made before the frame pool exists and checked again at probe.
//! Queue capacity costs one frame plus two pages of tail per RX slot.
use crate::layout::{refill::{DEEP, NORMAL}, rss::LANES};

const MAX_POOL: usize = 65536; // netframes= upper bound
const SPARES: usize = 4096;

#[derive(Clone, Copy)]
pub struct Plan {
    pub rss: usize,
    pub tx: usize,
    pub rx: usize,
    pub cpus: usize, // zero for the manual policy
    pub ports: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Queues {
    pub rss: bool,
    pub tx: bool,
    pub deep: bool,
    pub tune: bool,
}

impl Plan {
    fn explicit(self) -> bool {
        [self.rss, self.tx, self.rx].iter().any(|&v| v != usize::MAX)
    }

    /// The frame pool is global. Reserve working space for CPU caches,
    /// transmit traffic and the other drivers. Never grow an explicit pool.
    pub fn pool(self, requested: usize, free_pages: usize) -> usize {
        if self.ports == 0 || self.cpus == 0 || requested != 0 { return requested; }
        let frames = if self.explicit() {
            let mut n = self.ports.saturating_mul(NORMAL);
            if self.rss < self.ports { n = n.saturating_add((LANES - 1) * NORMAL); }
            if self.rx < self.ports {
                let lanes = if self.rx == self.rss { LANES } else { 1 };
                n = n.saturating_add(lanes * (DEEP - NORMAL));
            }
            n
        } else {
            let lanes = if self.cpus >= LANES { LANES } else { 1 };
            self.ports.saturating_mul(lanes * DEEP)
        };
        // At most a sixteenth of free memory for the automatic pool.
        // On small machines retain the existing default and its own cap.
        frames.saturating_add(SPARES.max(frames / 2)).min(MAX_POOL)
            .min(free_pages / 16).max(SPARES)
    }

    /// Explicit indices keep their original, independent meaning. With no
    /// selectors, split the actual remaining budget across unprobed ports.
    pub fn queues(self, slot: usize, available: usize, free_pages: usize) -> Queues {
        if self.explicit() || self.cpus == 0 {
            return Queues {
                rss: self.rss == slot, tx: self.tx == slot, deep: self.rx == slot,
                tune: self.cpus != 0 && [self.rss, self.tx, self.rx].contains(&slot),
            };
        }
        let left = self.ports.saturating_sub(slot).max(1);
        // Keep a quarter of free pool entries unposted. Allow two tail
        // pages per slot and keep their total below a quarter of free RAM.
        let slots = available.saturating_sub(available / 4).min(free_pages / 8) / left;
        let multi = self.cpus >= LANES && slots >= LANES * NORMAL;
        let lanes = if multi { LANES } else { 1 };
        Queues { rss: multi, tx: multi, deep: slots >= lanes * DEEP, tune: true }
    }
}

pub fn segmentation(checksum: bool, bytes: usize, segments: usize) -> (usize, usize) {
    if !checksum || bytes < 512 || segments < 2 { return (0, 0); }
    let bulk = segments.min(bytes / 1460);
    (segments, if bulk >= 2 { bulk } else { 0 })
}
