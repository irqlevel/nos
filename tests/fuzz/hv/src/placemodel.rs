//! Where guests are put on the host's cores (`hypervisor/hv/src/place.rs`), held to
//! what it promises, by a reckoning of the fuzzer's own: under `Cores::Own`
//! no core with CPUs of two guests on it -- vCPUs or the task that serves a
//! guest's disks -- a guest's vCPUs filling the threads of its cores before
//! another is taken, its disks' task on a spare thread of its own cores
//! where there is one, otherwise on a free core only for a multi-core
//! guest, falling back to a vCPU's CPU of
//! its own; under either rule each vCPU on a CPU of its own the extension is
//! on for, the first where it was asked to be; and a guest refused only
//! where it has no place, for the reason that comes first. On a hybrid
//! part, under `Cores::Own`, a guest's vCPUs on one kind of core where one
//! has room for all of them -- the faster where it has, or the kind of the
//! CPU asked for -- and its disks' task, put on a core no guest had, on the
//! slower kind where its cache has one. The host is made up -- its threads
//! a core, how many cores share a cache, which cores are of the slower
//! kind, which CPUs are online and which the extension is on for -- and
//! guests are started and stopped on it, and the rule changed between, as
//! an input says.

use crate::place::{self, Cores, Placement, Refused, Taken, Topology};
use crate::targets::Input;
use crate::cpu::CpuSet;

/// The CPUs a mask has room for.
const CPUS: u32 = crate::consts::MAX_CPUS as u32;

/// A guest the model has started: its vCPUs' CPUs and its disks' task's.
struct Guest {
    vcpus: CpuSet,
    disk: CpuSet,
}

fn bit(cpu: u32) -> CpuSet {
    CpuSet::one(cpu as usize)
}

/// The cores any CPU of `cpus` is a thread of.
fn cores_of(topo: &Topology, cpus: CpuSet) -> CpuSet {
    (0..CPUS).filter(|&c| !(cpus & bit(c)).is_empty()).fold(CpuSet::EMPTY, |m, c| m | bit(topo.core(c)))
}

/// The CPUs of `mask` on any of `cores`.
fn on_cores(topo: &Topology, mask: CpuSet, cores: CpuSet) -> CpuSet {
    (0..CPUS).filter(|&c| !(mask & bit(c)).is_empty() && !(cores & bit(topo.core(c))).is_empty()).fold(CpuSet::EMPTY, |m, c| m | bit(c))
}

/// Two threads per physical core, with the second thread in the upper
/// half of the CPU table. A disk worker must not halve the VM capacity.
pub fn dense_host() {
    assert_eq!(CPUS, 256);
    let ids = core::array::from_fn(|i| ((i % 128) * 2 + i / 128) as u32);
    let topo = Topology::from_ids(1, 4, &ids);
    let all = (0..CPUS).fold(CpuSet::EMPTY, |set, cpu| set | bit(cpu));
    let mut taken = Taken::none();
    for count in 1..=128 {
        let p = place::place(&topo, Cores::Own, all, all, &taken, None, 2, true).unwrap();
        assert_eq!(p.vcpus.len(), 2);
        assert_eq!(p.vcpus[0].abs_diff(p.vcpus[1]), 128);
        assert!(p.vcpus.contains(&p.disk));
        taken.cpus |= bit(p.vcpus[0]) | bit(p.vcpus[1]) | bit(p.disk);
        assert_eq!(taken.cpus.count_ones(), count * 2);
    }
    assert_eq!(place::place(&topo, Cores::Own, all, all, &taken, None, 2, true),
               Err(Refused::NoCores { asked: 2, room: 0 }));
}

pub fn place_target(r: &mut Input) {
    /* One, two or four threads a core; a cache shared by one to sixteen. */
    let smt = r.below(3) as u32;
    let llc = smt + r.below(5) as u32;
    /* Half the hosts hybrid: whole cores of the slower kind, as an input
     * picks them. */
    let slow_cores = if r.bool() { CpuSet(core::array::from_fn(|_| r.u64())) } else { CpuSet::EMPTY };
    let slow = (0..CPUS).filter(|&c| !(slow_cores & bit(c >> smt)).is_empty()).fold(CpuSet::EMPTY, |m, c| m | bit(c));
    let topo = Topology::of(smt, llc).hybrid(slow);
    // Even APIC IDs first, then their SMT siblings, as on the EPYC.
    // The high base also tests that raw hardware IDs never index a set.
    let half = CPUS / 2;
    let ids = core::array::from_fn(|i| 0x1000 + (i as u32 % half) * 2 + i as u32 / half);
    let sparse = Topology::from_ids(1, 4, &ids);
    invariant!(sparse.core(0) == sparse.core(half) && sparse.core(0) != sparse.core(1)
        && sparse.llc(0) == sparse.llc(half) && sparse.llc(0) != sparse.llc(8),
        "logical CPU indices changed SMT or cache grouping");
    /* Up to 256 CPUs, CPU 0 always among them and some missing -- a hybrid
     * part's cores of one thread leave holes in the numbering. */
    let count = 1 + r.below(u64::from(CPUS)) as u32;
    let mut online = CpuSet::EMPTY;
    for cpu in 0..count {
        if cpu == 0 || r.u8() >= 32 {
            online |= bit(cpu);
        }
    }
    let mut enabled = CpuSet::EMPTY;
    for cpu in 0..CPUS {
        if !(online & bit(cpu)).is_empty() && r.u8() >= 24 {
            enabled |= bit(cpu);
        }
    }
    let mut guests: Vec<Guest> = Vec::new();
    let mut own = r.u8() >= 32;
    while let Some(op) = r.op(5) {
        match op {
            0..=2 => {
                let n = 1 + if r.u8() < 200 { r.below(4) } else { r.below(16) } as u32;
                /* Now and then past the last CPU. */
                let wanted = (r.u8() < 48).then(|| r.below(u64::from(CPUS) + 2) as u32);
                let disks = r.bool();
                let mut taken = Taken::none();
                for g in &guests {
                    taken.cpus |= g.vcpus | g.disk;
                    for cpu in 0..CPUS {
                        if !(g.vcpus & bit(cpu)).is_empty() {
                            taken.load[cpu as usize] += 1;
                        }
                    }
                }
                let rule = if own { Cores::Own } else { Cores::Shared };
                let got = place::place(&topo, rule, enabled, online, &taken, wanted, n, disks);
                check(&topo, own, enabled, online, &taken, wanted, n, disks, &got);
                if let Ok(p) = got {
                    let vcpus = p.vcpus.iter().fold(CpuSet::EMPTY, |m, &c| m | bit(c));
                    guests.push(Guest { vcpus, disk: if disks { bit(p.disk) } else { CpuSet::EMPTY } });
                    placed(if own { "place: placed, own cores" } else { "place: placed, shared" });
                }
            }
            3 => {
                if !guests.is_empty() {
                    let i = r.below(guests.len() as u64) as usize;
                    guests.swap_remove(i);
                }
            }
            _ => own = !own,
        }
    }
}

/// Hold one answer to the model: `taken` the CPUs of the guests already
/// running, as the answer was given them.
#[allow(clippy::too_many_arguments)]
fn check(topo: &Topology, own: bool, enabled: CpuSet, online: CpuSet, taken_by: &Taken, wanted: Option<u32>, n: u32,
         disks: bool, got: &Result<Placement, Refused>)
{
    let taken = taken_by.cpus;
    /* The reason that comes first, or none. */
    let held = cores_of(topo, taken);
    let free = on_cores(topo, enabled, !held);
    let room = if own { free } else { enabled };
    let rule = if own { Cores::Own } else { Cores::Shared };
    assert_eq!(place::room(topo, rule, enabled, taken_by), room.count_ones(),
               "capacity disagrees with placement for enabled {:?} and taken {:?}", enabled, taken);
    let due = if (enabled).is_empty() {
        Some(Refused::NoneOn)
    } else if let Some(w) = wanted.filter(|&w| (enabled & bit(w)).is_empty()) {
        Some(Refused::NotOn(w))
    } else if n > enabled.count_ones() {
        Some(Refused::TooMany { asked: n, on: enabled.count_ones() })
    } else if let Some(w) = wanted.filter(|&w| own && !(held & bit(topo.core(w))).is_empty()) {
        Some(Refused::CoreTaken(w))
    } else if own && n > free.count_ones() {
        Some(Refused::NoCores { asked: n, room: free.count_ones() })
    } else {
        None
    };
    let p = match (got, due) {
        (Err(e), Some(d)) => {
            invariant!(*e == d, "refused for {:?} where the reason that comes first is {:?}", e, d);
            placed("place: refused, as due");
            return;
        }
        (Err(e), None) => panic!("invariant: refused for {:?} where a place exists: {} cpus, own {}, enabled \
                                  {:#x}, taken {:#x}, wanted {:?}", e, n, own, enabled, taken, wanted),
        (Ok(p), Some(d)) => panic!("invariant: placed at {:?} where it is due a refusal, {:?}", p, d),
        (Ok(p), None) => p,
    };

    let mine = p.vcpus.iter().fold(CpuSet::EMPTY, |m, &c| m | bit(c));
    /* What the guest is told of where its CPUs sit: threads of a core in
     * twos exactly where each host core it has holds the pair 2k and 2k+1
     * of its CPUs, or its last alone; one cache exactly where all of them
     * are on the first's. */
    let mut by_core: Vec<(u32, Vec<usize>)> = Vec::new();
    for (i, &cpu) in p.vcpus.iter().enumerate() {
        match by_core.iter_mut().find(|(core, _)| *core == topo.core(cpu)) {
            Some((_, ixs)) => ixs.push(i),
            None => by_core.push((topo.core(cpu), vec![i])),
        }
    }
    let count = p.vcpus.len();
    let twos = count > 1 && by_core.iter().all(|(_, ixs)| match ixs.as_slice() {
        [a, b] => a % 2 == 0 && *b == a + 1,
        [a] => count % 2 == 1 && *a == count - 1,
        _ => false,
    });
    let one_cache = p.vcpus.iter().all(|&cpu| topo.llc(cpu) == topo.llc(p.vcpus[0]));
    invariant!(p.shape.cpus() as usize == count && (p.shape.smt_shift() == 1) == twos
                   && p.shape.threads() == 1 << p.shape.smt_shift() && p.shape.llc_shared() == one_cache,
               "vCPUs {:?} told {:?}: threads in twos {}, one cache {}", p.vcpus, p.shape, twos, one_cache);
    invariant!(p.vcpus.len() as u32 == n && mine.count_ones() == n,
               "{} cpus asked for and given {:?}: not that many, each its own", n, p.vcpus);
    invariant!((mine & !enabled).is_empty(), "vCPUs {:?} on CPUs the extension is not on for ({:#x})", p.vcpus, enabled);
    if let Some(w) = wanted {
        invariant!(p.vcpus.first() == Some(&w), "cpu {} asked for and the first given {:?}", w, p.vcpus);
    }
    if disks {
        invariant!(!(online & bit(p.disk)).is_empty(), "the disks' task on cpu {}, which is not online", p.disk);
    }
    if !own {
        if disks {
            shared_disk(topo, online, taken_by, mine, &p);
        }
        return;
    }

    /* One kind of core where one has room: the CPU asked for's, or the
     * faster, then the slower. */
    let slow = (0..CPUS).filter(|&c| topo.slow(c)).fold(CpuSet::EMPTY, |m, c| m | bit(c));
    let (fast_room, slow_room) = ((free & !slow).count_ones(), (free & slow).count_ones());
    let one_kind = match wanted {
        Some(w) if topo.slow(w) => (slow_room >= n).then_some(slow),
        Some(_) => (fast_room >= n).then_some(!slow),
        None if fast_room >= n => Some(!slow),
        None if slow_room >= n => Some(slow),
        None => None,
    };
    if let Some(kind) = one_kind {
        invariant!((mine & !kind).is_empty(), "vCPUs {:?} of both kinds of core, or of the slower, where one kind ({:#x}) has \
                                       room for all {} -- the faster {}, the slower {}", p.vcpus, kind, n, fast_room,
                   slow_room);
    } else if !(mine & slow).is_empty() && !(mine & !slow).is_empty() {
        placed("place: own cores, both kinds");
    }

    /* Its cores are its own. */
    let cores = cores_of(topo, mine);
    invariant!((cores & held).is_empty(), "vCPUs {:?} on cores another guest has a CPU on ({:#x})", p.vcpus, held);
    /* Filled: every core of its but one with no thread the extension is on
     * for left over. */
    let partial = (0..CPUS).filter(|&c| !(cores & bit(c)).is_empty())
        .filter(|&core| !(on_cores(topo, free & !mine, bit(core))).is_empty()).count();
    invariant!(partial <= 1, "vCPUs {:?} leave {} of their cores with threads unused: not filled before the next \
                              was taken", p.vcpus, partial);
    if partial == 1 {
        placed("place: own cores, the last not filled");
    }
    if !disks {
        return;
    }
    let disk_core = bit(topo.core(p.disk));
    invariant!((disk_core & held).is_empty(), "the disks' task on cpu {}, whose core another guest has a CPU on", p.disk);
    let spare = on_cores(topo, online & !mine, cores);
    let elsewhere = on_cores(topo, online & !mine, !cores & !held);
    if !(spare).is_empty() {
        invariant!(!(spare & bit(p.disk)).is_empty(), "the disks' task on cpu {} with a thread of its own cores spare ({:#x})",
                   p.disk, spare);
        placed("place: disks on a spare thread of its own");
    } else if p.vcpus.iter().all(|&cpu| topo.core(cpu) == topo.core(p.vcpus[0])) {
        invariant!(Some(&p.disk) == p.vcpus.last(),
                   "one-core guest {:?} reserved another CPU {} for disk work", p.vcpus, p.disk);
        placed("place: disks beside a vCPU of its own");
    } else if !(elsewhere).is_empty() {
        invariant!(!(elsewhere & bit(p.disk)).is_empty(), "the disks' task on cpu {}, with no thread of its own cores spare \
                                                  and a core no guest has ({:#x})", p.disk, elsewhere);
        /* Its first vCPU's cache, where it has one of those; and of them a
         * slow core's, where there is one. */
        let home = topo.llc(p.vcpus[0]);
        let near = (0..CPUS).filter(|&c| !(elsewhere & bit(c)).is_empty() && topo.llc(c) == home).fold(CpuSet::EMPTY, |m, c| m | bit(c));
        let pool = if !(near).is_empty() { near } else { elsewhere };
        invariant!((pool & slow).is_empty() || !(slow & bit(p.disk)).is_empty(), "the disks' task on cpu {}, a fast core, where a \
                                                                    slow one was free ({:#x})", p.disk, pool & slow);
        placed("place: disks on a core no guest had");
    } else {
        invariant!(!(mine & bit(p.disk)).is_empty(), "the disks' task on cpu {}, with nowhere but its own vCPUs' CPUs",
                   p.disk);
        placed("place: disks beside a vCPU of its own");
    }
}

/// Under `Cores::Shared`, the disks' task: on an online CPU none of the
/// guest's vCPUs is on, where there is one -- CPU 0 the last -- whose core
/// has the fewest vCPUs of all the guests, this one's counted, and of those
/// the fewest on the CPU itself; on a vCPU's CPU only where every online CPU
/// has one. Chosen by the other guests' load alone, it went to the guest's
/// own second vCPU's CPU while others stood idle.
fn shared_disk(topo: &Topology, online: CpuSet, taken: &Taken, mine: CpuSet, p: &Placement) {
    let load = |cpu: u32| taken.load[cpu as usize] + u32::from(!(mine & bit(cpu)).is_empty());
    let core_load = |cpu: u32| (0..CPUS).filter(|&c| topo.core(c) == topo.core(cpu)).map(load).sum::<u32>();
    let free = online & !mine;
    if !(free & !bit(0)).is_empty() {
        let pool = free & !bit(0);
        let best = (0..CPUS).filter(|&c| !(pool & bit(c)).is_empty()).map(|c| (core_load(c), load(c))).min();
        invariant!(!(pool & bit(p.disk)).is_empty() && Some((core_load(p.disk), load(p.disk))) == best,
                   "the disks' task on cpu {} (vCPUs {:?}): wanted one of {:#x} with the fewest vCPUs on its core, \
                    then on it -- {:?}", p.disk, p.vcpus, pool, best);
        placed("place: shared, disks on a CPU of no vCPU of its own");
    } else if !(free).is_empty() {
        invariant!(p.disk == 0, "the disks' task on cpu {}, where cpu 0 alone has no vCPU of its own", p.disk);
    } else {
        invariant!(!(mine & bit(p.disk)).is_empty(), "the disks' task on cpu {}, with nowhere but its own vCPUs' CPUs", p.disk);
        placed("place: shared, disks beside a vCPU of its own");
    }
}

/// What the answers were, for a run's report.
static PLACED: std::sync::Mutex<std::collections::BTreeMap<&'static str, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn placed(what: &'static str) {
    *PLACED.lock().unwrap_or_else(|e| e.into_inner()).entry(what).or_insert(0) += 1;
}

pub fn report() {
    for (what, n) in PLACED.lock().unwrap().iter() {
        println!("  {}: {}", what, n);
    }
}
