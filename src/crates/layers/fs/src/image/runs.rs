//! A held file's block map. The kernel heap has a limit on a single
//! allocation. A fragmented disk can have many more runs than fit in
//! one allocation, and a guest can split them further as it writes.
//! Keep sorted leaves, indexed by the last block of each. Inserting a
//! run moves at most one leaf's elements and occasionally a directory
//! of small descriptors. Holes take no space.

use alloc::vec::Vec;

/// 8 KiB per full leaf. Keep an upper bound on a single image's map
/// even for a disk that describes millions of one-block extents.
const LEAF: usize = 256;
const MAX_LEAVES: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Run {
    pub first: u64,
    pub len: u64,
    pub sector: u64,
    pub unwritten: bool,
}

impl Run {
    fn end(&self) -> u64 {
        self.first + self.len
    }
}

pub(super) struct Map {
    leaves: Vec<Vec<Run>>,
    pub per_block: u64,
}

impl Map {
    pub fn new(per_block: u64) -> Self {
        Self { leaves: Vec::new(), per_block }
    }

    pub fn runs(&self) -> impl Iterator<Item = &Run> {
        self.leaves.iter().flatten()
    }

    pub fn len(&self) -> usize {
        self.leaves.iter().map(Vec::len).sum()
    }

    /// The first leaf with a run ending after b, and the first such
    /// run in it. Empty leaves never remain in the directory.
    fn position(&self, b: u64) -> (usize, usize) {
        let p = self.leaves.partition_point(|page| page.last().is_some_and(|r| r.end() <= b));
        let i = self.leaves.get(p).map_or(0, |page| page.partition_point(|r| r.end() <= b));
        (p, i)
    }

    fn from(&self, b: u64) -> impl Iterator<Item = &Run> {
        let (p, i) = self.position(b);
        let mut pages = self.leaves[p..].iter();
        let first = pages.next().map_or(&[][..], |v| &v[i..]);
        first.iter().chain(pages.flatten())
    }

    pub fn first_hole(&self, from: u64, to: u64) -> Option<u64> {
        let mut b = from;
        for r in self.from(b) {
            if b >= to || r.first > b {
                break;
            }
            b = r.end();
        }
        (b < to).then_some(b)
    }

    /// Fill a whole stretch at once, including any holes before the
    /// next run. Only the image knows which unwritten blocks have
    /// writes pending, so it gets their sectors and their flags both.
    pub fn fill(&self, first: u64, out: &mut [u64], unwritten: &mut [bool]) {
        let mut at = 0;
        for r in self.from(first) {
            let start = r.first.saturating_sub(first).min(out.len() as u64) as usize;
            if start == out.len() {
                break;
            }
            out[at..start].fill(0);
            unwritten[at..start].fill(false);
            at = (r.end() - first).min(out.len() as u64) as usize;
            unwritten[start..at].fill(r.unwritten);
            let sector = r.sector + (first + start as u64 - r.first) * self.per_block;
            for (k, slot) in out[start..at].iter_mut().enumerate() {
                *slot = sector + k as u64 * self.per_block;
            }
            if at == out.len() {
                return;
            }
        }
        out[at..].fill(0);
        unwritten[at..].fill(false);
    }

    fn insert(&mut self, r: Run) -> bool {
        let (mut p, mut i) = self.position(r.first);
        if p == self.leaves.len() && p > 0 && self.leaves[p - 1].len() < LEAF {
            p -= 1;
            i = self.leaves[p].len();
        }
        if p == self.leaves.len() || self.leaves[p].len() == LEAF {
            if self.leaves.len() >= MAX_LEAVES || self.leaves.try_reserve(1).is_err() {
                return false;
            }
            let mut page = Vec::new();
            if page.try_reserve_exact(LEAF).is_err() {
                return false;
            }
            if p < self.leaves.len() {
                page.extend(self.leaves[p].drain(LEAF / 2..));
                self.leaves.insert(p + 1, page);
                if i >= LEAF / 2 {
                    p += 1;
                    i -= LEAF / 2;
                }
            } else {
                self.leaves.push(page);
            }
        }
        self.leaves[p].insert(i, r);
        true
    }

    fn split(&mut self, b: u64) -> bool {
        let (p, i) = self.position(b);
        let Some(page) = self.leaves.get_mut(p) else { return true };
        let r = page[i];
        if r.first >= b {
            return true;
        }
        let left = b - r.first;
        page[i].len = left;
        self.insert(Run { first: b, len: r.len - left, sector: r.sector + left * self.per_block, ..r })
    }

    /// Forget exactly the changed range. The caller drops this entire
    /// map if this or any later insertion fails.
    pub fn erase(&mut self, first: u64, end: u64) -> bool {
        if !self.split(first) || !self.split(end) {
            return false;
        }
        let (p, i) = self.position(first);
        let (q, j) = self.position(end);
        if p == q {
            if i < j {
                self.leaves[p].drain(i..j);
            }
        } else {
            if j != 0 {
                self.leaves[q].drain(..j);
            }
            self.leaves[p].truncate(i);
            self.leaves.drain(p + usize::from(i != 0)..q);
        }
        true
    }

    fn extend_left(&mut self, p: usize, i: usize, r: Run) -> bool {
        let prev = if i != 0 {
            &mut self.leaves[p][i - 1]
        } else if p != 0 {
            let Some(left) = self.leaves[p - 1].last_mut() else { return false };
            left
        } else {
            return false;
        };
        if prev.end() != r.first || prev.unwritten != r.unwritten
            || prev.sector + prev.len * self.per_block != r.sector
        {
            return false;
        }
        prev.len += r.len;
        true
    }

    /// The filesystem returns the replacement runs in ascending order.
    pub fn add(&mut self, r: Run) -> bool {
        let (p, i) = self.position(r.first);
        self.extend_left(p, i, r) || self.insert(r)
    }

    /// Join the right boundary after the last replacement run, even
    /// when the runs on the two sides are in different leaves.
    pub fn finish(&mut self, end: u64) {
        let (p, i) = self.position(end);
        let Some(page) = self.leaves.get(p) else { return };
        let r = page[i];
        if r.first == end && self.extend_left(p, i, r) {
            self.leaves[p].remove(i);
            if self.leaves[p].is_empty() {
                self.leaves.remove(p);
            }
        }
    }
}
