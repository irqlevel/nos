//! Hold the paged image map to a flat array of sectors and flags.
//! Exercise the real map under the kernel's single-allocation ceiling.
#[path = "../../../../src/crates/layers/fs/src/image/runs.rs"]
mod runs;

use runs::{Map, Run};

pub fn check() {
    const BLOCKS: usize = 49152;
    let mut sectors = vec![0u64; BLOCKS];
    let mut unwritten = vec![false; BLOCKS];
    let mut map = Map::new(8);
    for b in 0..BLOCKS {
        let first = b as u64;
        sectors[b] = 8 + 16 * first;
        unwritten[b] = b % 3 == 0;
        assert!(map.add(Run { first, len: 1, sector: sectors[b], unwritten: unwritten[b] }));
    }
    assert_eq!(map.len(), BLOCKS);
    let mut state = 0xD72C_2175u32;
    let mut next = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state as usize
    };
    for pass in 0..6000 {
        let (lo, hi) = match pass {
            0 => (255, 257),
            1 => (256, 1024),
            2 => (513, 514),
            3 => (512, 515),
            5999 => (0, BLOCKS),
            _ => {
                let lo = next() % BLOCKS;
                (lo, (lo + next() % 367 + 1).min(BLOCKS))
            }
        };
        assert!(map.erase(lo as u64, hi as u64));
        let mut b = lo;
        while b < hi {
            let end = (b + next() % 11 + 1).min(hi);
            let mode = next() % 5;
            if mode != 0 && pass != 5999 {
                let sector = (b as u64 + 1) * 8;
                let fresh = mode == 1;
                assert!(map.add(Run { first: b as u64, len: (end - b) as u64, sector, unwritten: fresh }));
                for j in b..end {
                    sectors[j] = sector + (j - b) as u64 * 8;
                    unwritten[j] = fresh;
                }
            } else {
                sectors[b..end].fill(0);
                unwritten[b..end].fill(false);
            }
            b = end;
        }
        map.finish(hi as u64);
        let from = lo.saturating_sub(33);
        let to = (hi + 33).min(BLOCKS);
        let mut got = vec![u64::MAX; to - from];
        let mut flags = vec![true; to - from];
        map.fill(from as u64, &mut got, &mut flags);
        assert!(got == sectors[from..to] && flags == unwritten[from..to], "changed range at pass {pass}");
        let hole = (from..to).find(|&j| sectors[j] == 0);
        assert_eq!(map.first_hole(from as u64, to as u64), hole.map(|h| h as u64));
    }
    assert_eq!(map.len(), 0);
}
