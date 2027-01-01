//! Where a guest's CPUs go, and the host task that serves its disks: over
//! the host's cores as [`Topology`] has them, and the CPUs the guests
//! already running take.
//!
//! Two CPUs on one core's two threads share its execution units, its caches
//! and its buffers -- the ground every SMT side channel stands on (MDS, L1TF,
//! port contention): what one thread runs, the other can learn of. So by
//! default a guest's cores are its own ([`Cores::Own`]): it is given whole
//! cores no other guest has a CPU on, its vCPU or the task that serves its
//! disks, and its vCPUs fill their threads -- a vCPU a thread, as a cloud
//! sells them, where one a core would leave a thread idle beside each. A
//! guest that would need a core another has is refused, saying so; the
//! operator who wants guests on one core anyway -- a test machine of two --
//! says so ([`Cores::Shared`]), and gets the placement there was before.
//!
//! Pure code over masks and counts, nothing of the kernel's: the module
//! decides and takes its holds under one lock with what this says, and the
//! hv fuzzer holds what this says to a model of its own.

use alloc::vec::Vec;

use kcore::consts::MAX_CPUS;
use kcore::cpu::CpuSet;
pub use crate::model::Simd;
use crate::model::Cpu;

/// Logical CPUs grouped by physical core and last-level cache. Topology
/// comes from APIC IDs and CPUID. Hybrid parts also distinguish core kinds.
#[derive(Clone, Copy, Debug)]
pub struct Topology {
    cores: [u8; MAX_CPUS],
    caches: [u8; MAX_CPUS],
    slow: CpuSet,
}

impl Topology {
    pub fn of(smt_shift: u32, llc_shift: u32) -> Topology {
        Self::from_ids(smt_shift, llc_shift, &core::array::from_fn(|cpu| cpu as u32))
    }

    /// Group threads by hardware ID. Use a dense group number as the bit
    /// in a core set even when the hardware numbers are sparse or very high.
    pub fn from_ids(smt_shift: u32, llc_shift: u32, ids: &[u32; MAX_CPUS]) -> Topology {
        const _: () = assert!(MAX_CPUS <= 256);
        let groups = |shift| {
            let group = |cpu: usize| ids[cpu].checked_shr(shift).unwrap_or(0);
            let mut next = 0usize;
            let mut map = [0; MAX_CPUS];
            for cpu in 0..MAX_CPUS {
                if let Some(first) = (0..cpu).find(|&c| group(c) == group(cpu)) {
                    map[cpu] = map[first];
                } else {
                    map[cpu] = next as u8;
                    next += 1;
                }
            }
            map
        };
        Topology { cores: groups(smt_shift), caches: groups(llc_shift), slow: CpuSet::EMPTY }
    }

    /// The same machine, `slow` the CPUs of a hybrid part's slower kind of
    /// core -- Intel's E-cores, `crate::topology` asks each CPU which it is.
    pub const fn hybrid(self, slow: CpuSet) -> Topology {
        Topology { slow, ..self }
    }

    /// Whether CPU `cpu` is of the slower kind.
    #[inline]
    pub fn slow(&self, cpu: u32) -> bool {
        !(self.slow & bit(cpu)).is_empty()
    }

    /// The core CPU `cpu` is a thread of.
    #[inline]
    pub fn core(&self, cpu: u32) -> u32 {
        self.cores.get(cpu as usize).copied().map_or(MAX_CPUS as u32, u32::from)
    }

    /// The last-level cache CPU `cpu` shares.
    #[inline]
    pub fn llc(&self, cpu: u32) -> u32 {
        self.caches.get(cpu as usize).copied().map_or(MAX_CPUS as u32, u32::from)
    }
}

/// Whether a guest's cores are its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cores {
    /// Whole cores no other guest has a CPU on, its vCPUs filling their
    /// threads; refused where there are not enough.
    Own,
    /// A guest's CPUs on the cores fewest vCPUs are on, whoever's -- its own
    /// on cores apart, for speed -- as before there was a choice.
    Shared,
}

/// What the guests running take: the CPUs they are on, their vCPUs' and the
/// tasks' that serve their disks, and how many vCPUs are on each.
#[derive(Clone, Copy)]
pub struct Taken {
    pub cpus: CpuSet,
    pub load: [u32; MAX_CPUS],
}

impl Taken {
    pub const fn none() -> Taken {
        Taken { cpus: CpuSet::EMPTY, load: [0; MAX_CPUS] }
    }
}

/// Where a guest goes: its vCPUs' CPUs, its first CPU's first, and the CPU
/// the task that serves its disks runs on -- with no disks, its first
/// vCPU's, which nothing runs on for them; and what its CPUID tells it of
/// that ([`Shape`]).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Placement {
    pub vcpus: Vec<u32>,
    pub disk: u32,
    pub shape: Shape,
}

/// What a guest is told of where its CPUs sit, by its CPUID
/// (`crate::policy`): one package of cores of one thread or two -- a CPU's
/// APIC ID its number, so a core's two threads are CPUs 2k and 2k+1 -- and
/// the last-level cache the package's, or each core's own.
///
/// Told so where it is so. Two of its CPUs are threads of one core only
/// where they are one host core's two threads, as `Cores::Own` gives them
/// -- and its kernel then schedules as on such a core, spreading over cores
/// first, and keeps its own processes apart there as on a core it shares:
/// the side channels between two threads of a core are between two of its
/// CPUs, which it can guard against only knowing. CPUs placed otherwise --
/// a core's two threads to CPUs that are not 2k and 2k+1, where a core had
/// one thread to give, or `Cores::Shared`'s CPUs on cores apart -- are each
/// a core of their own. Its CPUs share a cache only where they share the
/// host's last level.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Shape {
    pub cpu: Cpu,
    xcr0_mask: u64,
    cpus: u32,
    smt: bool,
    llc: bool,
}

impl Shape {
    pub fn with_cpu(mut self, cpu: Cpu) -> Self {
        self.cpu = cpu;
        let profile = cpu.simd;
        self.xcr0_mask = if cpu.model != crate::model::Model::Host {
            // PKRU and its XSAVE offset vary across generations. Named
            // profiles expose only the common x87, SSE, AVX and selected wide state.
            7 | profile.extra()
        } else if profile == Simd::Legacy { 0 }
        else { hvarch::x86::fp::supported() | profile.extra() };
        self
    }

    pub fn xcr0_mask(self) -> u64 {
        if self.xcr0_mask == 0 { hvarch::x86::fp::offered() } else { self.xcr0_mask }
    }

    /// A guest of `cpus` CPUs, each a core of its own, sharing the cache:
    /// what one is told whose CPUs' places are nobody's to say -- a guest of
    /// one CPU, or one the module did not place.
    pub const fn cores(cpus: u32) -> Shape {
        let cpus = if cpus > MAX_CPUS as u32 { MAX_CPUS as u32 } else { cpus };
        Shape { cpu: Cpu::HOST, xcr0_mask: 0, cpus, smt: false, llc: true }
    }

    /// What a guest whose CPUs run on the host's CPUs `vcpus`, in order, is
    /// told: threads of one core in twos where its CPUs 2k and 2k+1 are each
    /// on one host core and no other two of them are; the cache the
    /// package's where every one shares the first's last level.
    pub fn of(topo: &Topology, vcpus: &[u32]) -> Shape {
        let vcpus = &vcpus[..vcpus.len().min(MAX_CPUS)];
        let n = vcpus.len();
        let core = |i: usize| topo.core(vcpus[i]);
        let smt = n > 1 && (0..n).all(|i| (0..n).all(|j| i == j || (core(i) == core(j)) == (i / 2 == j / 2)));
        let llc = vcpus.first().is_none_or(|&first| vcpus.iter().all(|&cpu| topo.llc(cpu) == topo.llc(first)));
        Shape { cpu: Cpu::HOST, xcr0_mask: 0, cpus: n as u32, smt, llc }
    }

    /// Its CPUs.
    #[inline]
    pub fn cpus(&self) -> u32 {
        self.cpus
    }

    /// What it is, as a VM's state has it (`vmstate::Shape`): its CPUs, and
    /// whether they are threads of cores in twos and share one cache.
    pub fn parts(&self) -> (u32, bool, bool) {
        (self.cpus, self.smt, self.llc)
    }

    /// The shape a VM's state says: as many CPUs as a guest has at most.
    pub fn from_parts(cpus: u32, smt: bool, llc: bool) -> Shape {
        Shape { cpu: Cpu::HOST, xcr0_mask: 0, cpus: cpus.min(MAX_CPUS as u32), smt, llc }
    }

    /// An APIC ID's bits below its core's: 1 where a core is two threads.
    #[inline]
    pub fn smt_shift(&self) -> u32 {
        u32::from(self.smt)
    }

    /// A core's threads.
    #[inline]
    pub fn threads(&self) -> u32 {
        1 << self.smt_shift()
    }

    /// An APIC ID's bits below its package's: its threads' and its cores'.
    #[inline]
    pub fn package_shift(&self) -> u32 {
        let cores = self.cpus.div_ceil(self.threads());
        self.smt_shift() + cores.max(1).next_power_of_two().trailing_zeros()
    }

    /// Whether the last-level cache is the whole package's: every CPU on
    /// one host cache. Each core's own otherwise.
    #[inline]
    pub fn llc_shared(&self) -> bool {
        self.llc
    }
}

/// Why a guest was given no place.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// The extension is on for no CPU.
    NoneOn,
    /// It is not on for the CPU asked for.
    NotOn(u32),
    /// More CPUs were asked for than it is on for: each of a guest's CPUs
    /// runs on a host CPU of its own.
    TooMany { asked: u32, on: u32 },
    /// The core of the CPU asked for has another guest's CPU on it.
    CoreTaken(u32),
    /// The cores no other guest has a CPU on hold fewer CPUs the extension
    /// is on for than were asked for.
    NoCores { asked: u32, room: u32 },
    /// A guest of no CPUs.
    NoCpus,
    /// Out of memory for the answer.
    NoMemory,
}

/// The CPU `cpu`'s bit in a mask -- 0 past the mask.
#[inline]
fn bit(cpu: u32) -> CpuSet {
    CpuSet::one(cpu as usize)
}

/// Where a guest of `n` CPUs goes, with disks or not, its first CPU on
/// `wanted` if it names one: on CPUs the extension is on for (`enabled`),
/// its disks' task on one that is online (`online`), and as `cores` says,
/// beside what the guests running `taken`.
pub fn place(topo: &Topology, cores: Cores, enabled: CpuSet, online: CpuSet, taken: &Taken, wanted: Option<u32>, n: u32,
             disks: bool) -> Result<Placement, Refused>
{
    if enabled.is_empty() {
        return Err(Refused::NoneOn);
    }
    if n == 0 {
        return Err(Refused::NoCpus);
    }
    if let Some(cpu) = wanted {
        if (enabled & bit(cpu)).is_empty() {
            return Err(Refused::NotOn(cpu));
        }
    }
    if n > enabled.count_ones() {
        return Err(Refused::TooMany { asked: n, on: enabled.count_ones() });
    }
    match cores {
        Cores::Own => own(topo, enabled, online, taken, wanted, n, disks),
        Cores::Shared => shared(topo, enabled, online, taken, wanted, n),
    }
}

/* ---- own: whole cores to a guest, its vCPUs filling their threads ---- */

/// The cores, by number, any of the CPUs in `cpus` is a thread of.
fn cores_of(topo: &Topology, cpus: CpuSet) -> CpuSet {
    let mut cores = CpuSet::EMPTY;
    for cpu in 0..MAX_CPUS as u32 {
        if !(cpus & bit(cpu)).is_empty() {
            cores |= bit(topo.core(cpu));
        }
    }
    cores
}

/// The CPUs of `mask` that are threads of core `core`.
fn threads(topo: &Topology, mask: CpuSet, core: u32) -> CpuSet {
    let mut out = CpuSet::EMPTY;
    for cpu in 0..MAX_CPUS as u32 {
        if !(mask & bit(cpu)).is_empty() && topo.core(cpu) == core {
            out |= bit(cpu);
        }
    }
    out
}

/// CPUs on which an own-core guest may run: enabled and without
/// any thread of the same core held by another guest or its disks.
fn unheld(topo: &Topology, enabled: CpuSet, held: CpuSet) -> CpuSet {
    let mut free = CpuSet::EMPTY;
    for cpu in 0..MAX_CPUS as u32 {
        if !(enabled & bit(cpu)).is_empty() && (held & bit(topo.core(cpu))).is_empty() {
            free |= bit(cpu);
        }
    }
    free
}

/// Capacity of a single additional guest, using the same exclusions as
/// placement. In shared mode an existing tenant counts as load only.
pub fn room(topo: &Topology, policy: Cores, enabled: CpuSet, taken: &Taken) -> u32 {
    match policy {
        Cores::Own => unheld(topo, enabled, cores_of(topo, taken.cpus)).count_ones(),
        Cores::Shared => enabled.count_ones(),
    }
}

fn own(topo: &Topology, enabled: CpuSet, online: CpuSet, taken: &Taken, wanted: Option<u32>, n: u32, disks: bool)
    -> Result<Placement, Refused>
{
    let held = cores_of(topo, taken.cpus);
    if let Some(cpu) = wanted {
        if !(held & bit(topo.core(cpu))).is_empty() {
            return Err(Refused::CoreTaken(cpu));
        }
    }
    /* The CPUs a vCPU may be on: the extension on, the core no other
     * guest's. */
    let free = unheld(topo, enabled, held);
    if n > free.count_ones() {
        return Err(Refused::NoCores { asked: n, room: free.count_ones() });
    }
    /* One kind of core for the whole guest where one has room for it: its
     * kernel takes its CPUs for equals, and on the EX44 an E-core ran a busy
     * loop 16% slower than a P-core at the same clock, and with each at its
     * turbo 58%. The faster kind first, or the kind of the CPU asked for;
     * both only where neither has room alone. */
    let fast = free & !topo.slow;
    let slow = free & topo.slow;
    let pool = match wanted {
        Some(cpu) => {
            let kind = if topo.slow(cpu) { slow } else { fast };
            if kind.count_ones() >= n { kind } else { free }
        }
        None if fast.count_ones() >= n => fast,
        None if slow.count_ones() >= n => slow,
        None => free,
    };

    let mut vcpus = Vec::new();
    vcpus.try_reserve_exact(n as usize).map_err(|_| Refused::NoMemory)?;
    let mut chosen = CpuSet::EMPTY;
    let mut home: Option<u32> = None;
    /* The first core: the one asked for, or the best; then the best of the
     * rest until there are threads enough -- each filled, the CPU asked for
     * first, before the next is taken. */
    let mut next = wanted.map(|cpu| topo.core(cpu));
    while (vcpus.len() as u32) < n {
        let core = match next.take() {
            Some(core) => core,
            None => best_core(topo, pool, chosen, home).ok_or(Refused::NoCores { asked: n, room: free.count_ones() })?,
        };
        chosen |= bit(core);
        let mut on_core = threads(topo, pool, core);
        if let Some(cpu) = wanted.filter(|&cpu| topo.core(cpu) == core && vcpus.is_empty()) {
            vcpus.push(cpu);
            on_core &= !bit(cpu);
        }
        /* The higher threads first: CPU 0, where the boot CPU's own work
         * runs, the last a guest is given. */
        for cpu in (0..MAX_CPUS as u32).rev() {
            if (vcpus.len() as u32) < n && !(on_core & bit(cpu)).is_empty() {
                vcpus.push(cpu);
            }
        }
        if home.is_none() {
            home = vcpus.first().map(|&cpu| topo.llc(cpu));
        }
    }

    let disk = if disks { own_disk(topo, online, held, chosen, &vcpus, home) } else { vcpus[0] };
    Ok(Placement { shape: Shape::of(topo, &vcpus), vcpus, disk })
}

/// The free core a guest takes next, of those with a CPU in `free` it has
/// not `chosen`: one sharing the last-level cache `home` with its first,
/// where it has one; then of the faster kind; then not CPU 0's, where the
/// boot CPU's own work runs; then the one with the most threads to fill;
/// then the higher.
fn best_core(topo: &Topology, free: CpuSet, chosen: CpuSet, home: Option<u32>) -> Option<u32> {
    let mut best: Option<(u32, (bool, bool, bool, u32, u32))> = None;
    for cpu in 0..MAX_CPUS as u32 {
        if (free & bit(cpu)).is_empty() {
            continue;
        }
        let core = topo.core(cpu);
        if !(chosen & bit(core)).is_empty() {
            continue;
        }
        let key = (home.map_or(true, |h| topo.llc(cpu) == h), !topo.slow(cpu), core != topo.core(0),
                   threads(topo, free, core).count_ones(), core);
        if best.map_or(true, |(_, k)| key > k) {
            best = Some((core, key));
        }
    }
    best.map(|(core, _)| core)
}

/// Where a guest whose vCPUs have the cores `chosen` serves its disks: on a
/// thread of those cores no vCPU of its is on, where there is one online;
/// for a guest on one core keep the worker on that core even if this
/// means sharing the last vCPU. Otherwise a two-thread guest would
/// reserve a second entire core just to wait for I/O. For larger guests
/// prefer a core no guest has, sharing its cache where one does, of the
/// slower kind where there is one -- the task waits on the disk, and a fast
/// core is a guest's -- which the guest then holds as well; then on its own
/// last vCPU's CPU, sharing time with it rather than a core with another
/// guest. CPU 0 last at each.
fn own_disk(topo: &Topology, online: CpuSet, held: CpuSet, chosen: CpuSet, vcpus: &[u32], home: Option<u32>) -> u32 {
    let mine = vcpus.iter().fold(CpuSet::EMPTY, |m, &cpu| m | bit(cpu));
    let single_core = chosen.count_ones() == 1;
    let mut best: Option<(u32, (bool, bool, bool, bool, u32))> = None;
    for cpu in 0..MAX_CPUS as u32 {
        if (online & bit(cpu)).is_empty() || !(mine & bit(cpu)).is_empty() {
            continue;
        }
        let core = topo.core(cpu);
        let own_core = !(chosen & bit(core)).is_empty();
        if !own_core && (single_core || !(held & bit(core)).is_empty()) {
            continue;
        }
        let key = (own_core, home.map_or(true, |h| topo.llc(cpu) == h), topo.slow(cpu), cpu != 0, cpu);
        if best.map_or(true, |(_, k)| key > k) {
            best = Some((cpu, key));
        }
    }
    match best {
        Some((cpu, _)) => cpu,
        None => vcpus.last().copied().unwrap_or(0),
    }
}

/* ---- shared: as before there was a choice ---- */

/// How many vCPUs run on the core CPU `cpu` is a thread of: on it and on its
/// SMT siblings, with whom a vCPU there shares the core's execution units.
fn core_load(topo: &Topology, cpu: u32, load: &[u32; MAX_CPUS]) -> u32 {
    let core = topo.core(cpu);
    (0..MAX_CPUS as u32).filter(|&c| topo.core(c) == core).map(|c| load[c as usize]).sum()
}

/// The first CPU: `wanted`, or the CPU the extension is on for whose core
/// has fewest vCPUs already, of the faster kind of core where a hybrid part
/// has one, and of those the CPU itself -- the higher of any two that tie:
/// CPU 0 is where the boot CPU's own work runs, and the last to be given a
/// guest. Each other on a CPU none of the guest's has yet: one whose core
/// none of the guest's CPUs is on where there is one, since two threads of
/// a core share its execution units; then one sharing the first's
/// last-level cache, where the CPUs' lines and IPIs go no further; then one
/// of the first's kind of core; then the least loaded, as the first. And its
/// disks' task on an online CPU none of its vCPUs is on, whose core has the
/// fewest vCPUs -- its own counted -- and then the CPU itself, the higher of
/// two that tie, CPU 0 last; on a vCPU's only where every online CPU has
/// one. Chosen by the other guests' load alone, it went to the guest's own
/// second vCPU's CPU while others stood idle, and every completion took that
/// vCPU out of its guest.
fn shared(topo: &Topology, enabled: CpuSet, online: CpuSet, taken: &Taken, wanted: Option<u32>, n: u32)
    -> Result<Placement, Refused>
{
    let mut load = taken.load;
    let first = match wanted {
        Some(cpu) => cpu,
        None => {
            let mut best: Option<(u32, (u32, bool, u32))> = None;
            for cpu in 0..MAX_CPUS as u32 {
                if (enabled & bit(cpu)).is_empty() {
                    continue;
                }
                let key = (core_load(topo, cpu, &load), topo.slow(cpu), load[cpu as usize]);
                if best.map_or(true, |(_, k)| key <= k) {
                    best = Some((cpu, key));
                }
            }
            best.map(|(cpu, _)| cpu).ok_or(Refused::NoneOn)?
        }
    };
    let mut vcpus = Vec::new();
    vcpus.try_reserve_exact(n as usize).map_err(|_| Refused::NoMemory)?;
    vcpus.push(first);
    load[first as usize] += 1;
    let home = topo.llc(first);
    while (vcpus.len() as u32) < n {
        let mut best: Option<(u32, (bool, bool, bool, u32, u32))> = None;
        for cpu in 0..MAX_CPUS as u32 {
            if (enabled & bit(cpu)).is_empty() || vcpus.contains(&cpu) {
                continue;
            }
            let shares_core = vcpus.iter().any(|&c| topo.core(c) == topo.core(cpu));
            let key = (shares_core, topo.llc(cpu) != home, topo.slow(cpu) != topo.slow(first),
                       core_load(topo, cpu, &load), load[cpu as usize]);
            if best.map_or(true, |(_, k)| key <= k) {
                best = Some((cpu, key));
            }
        }
        let (cpu, _) = best.ok_or(Refused::TooMany { asked: n, on: enabled.count_ones() })?;
        load[cpu as usize] += 1;
        vcpus.push(cpu);
    }

    let mut disk: Option<(u32, (u32, u32))> = None;
    for cpu in 1..MAX_CPUS as u32 {
        if (online & bit(cpu)).is_empty() || vcpus.contains(&cpu) {
            continue;
        }
        let key = (core_load(topo, cpu, &load), load[cpu as usize]);
        if disk.map_or(true, |(_, k)| key <= k) {
            disk = Some((cpu, key));
        }
    }
    let disk = match disk {
        Some((cpu, _)) => cpu,
        None if !vcpus.contains(&0) => 0,
        None => vcpus.last().copied().unwrap_or(first),
    };
    Ok(Placement { shape: Shape::of(topo, &vcpus), vcpus, disk })
}
