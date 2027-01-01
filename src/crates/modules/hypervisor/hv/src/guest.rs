//! What `hv boot` and `hv start` share: the guest a command line describes,
//! built from files; its CPUs, placed on host CPUs and run each on a task of
//! its own; the report of how it ended; the ring its console is kept in;
//! and the console made safe to print.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use alloc::boxed::Box;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use hv::linux::Header;
use hv::place::Shape;
use hv::run::{Counts, GuestCpu, Host, LinuxGuest, Stop, Stopped, MAX_DISKS};
use hv::{Doorbells, Machine};
use kcore::consts::{NS_PER_MS, NS_PER_SEC, NS_PER_US};
use kcore::sync::Mutex;

use crate::config::Options;
use crate::disk::{QueuedDisk, Runner};
use crate::config::MAX_PCI;
use crate::passthrough::Passed;

/// How much of the file is read at once when streaming it into guest memory.
const CHUNK: usize = 64 * 1024;
/// The default guest RAM, and the range it may be given in.
pub const DEFAULT_MEM_MIB: u64 = 256;
const MIN_MEM_MIB: u64 = 64;
const MAX_MEM_MIB: u64 = hv::run::MAX_MEM_BYTES / (1024 * 1024);
/// The default command line of a guest of one CPU: the serial console, and
/// no local APIC -- the 8259 and the PIT alone, as such a guest was always
/// given. One of several CPUs needs its APIC, and gets the console alone.
const DEFAULT_CMDLINE: &str = "console=ttyS0 nolapic";
const DEFAULT_CMDLINE_SMP: &str = "console=ttyS0";
/// What a guest of several CPUs' command line gets when it has not got it,
/// and has no IO-APIC: a kernel that looked for one would turn its 8259's
/// line to the first CPU off (`hv::run`).
const NOAPIC: &str = "noapic";
/// What every guest's command line gets when it has not got it: the TSC's
/// rate in kHz, which is the host's -- a guest reads the host's TSC, offset
/// by nothing and scaled by nothing. A kernel that is not told measures it
/// against the PIT, every read an exit, and gives up when one read takes ten
/// times the fastest: a vCPU that shares its CPU with the host's own work --
/// cpu 0's, on the AX41 -- lost its TSC to jiffies one boot in two that way,
/// with and without SMP. Linux takes this as authoritative from 5.7 on; an
/// older one passes it on to init, as it does any parameter it does not know.
const TSC_KHZ: &str = "tsc_early_khz=";
/// How much of a guest's console is kept: its last this many bytes.
pub const CONSOLE_BYTES: usize = 64 * 1024;

/// A guest as a command line describes it.
pub struct Spec {
    pub kernel: String,
    /// Boot a PVH firmware image on the CloudHv machine, not plain Q35.
    pub firmware: bool,
    /// Microsoft's Hyper-V interface, for a firmware guest; KVM otherwise.
    pub hyperv: bool,
    pub initrd: Option<String>,
    /// `disk=`, as many as there are: files of nos's that are the guest's
    /// `vda`, `vdb`, ... in that order, and whether each is read-only
    /// (`disk=path:ro`).
    pub disks: Vec<(String, bool)>,
    /// `pci=`, as many as there are: the host's functions it holds.
    pub pci: Vec<(u16, u16, u16)>,
    pub mem_bytes: u64,
    pub cmdline: String,
    /// Bytes to type at its console once it is at a prompt.
    pub input: Vec<u8>,
    /// `secs=`, for `hv boot`.
    pub secs: Option<u64>,
    /// `cpu=`: the host CPU the guest's first CPU runs on.
    pub cpu: Option<u32>,
    /// `cpus=`: how many CPUs the guest has, each on a host CPU of its own.
    pub cpus: u32,
    /// `xapic`: its local APICs out of reset in xAPIC mode, reached through
    /// the page, rather than in x2APIC mode -- for a kernel that reads the
    /// page before it looks at the mode firmware left.
    pub xapic: bool,
    /// `ioapic`: an IO-APIC, which a guest of several CPUs routes its
    /// devices' interrupts through in place of the 8259 -- its local APICs
    /// out of reset in xAPIC mode with it, as `xapic` has them.
    pub ioapic: bool,
    /// `apicv` and `noapicv`: its local APICs' interrupts delivered, and
    /// their EOIs taken, by the CPU where it can (VT-x's virtual-interrupt
    /// delivery, for an x2APIC guest), or injected by the run loop. Neither,
    /// the CPU's where it takes another CPU's interrupts posted too.
    pub apicv: Option<bool>,
    /// `rxmod=US`: its NICs' receive interrupts no closer than this apart,
    /// 0 for each as its frame comes; unset, hv's default
    /// (`hv::run::RX_MODERATION_DEFAULT_NS`).
    pub rxmod_us: Option<u64>,
    /// `nooffload`: its NICs without their transmit offloads -- checksums
    /// and TCP's segmentation left to its own kernel, as before them.
    pub nooffload: bool,
    /// `log`: its console to the kernel log too, a line at a time.
    pub log: bool,
    /// `restart`, for `hv start`: boot it again when it resets itself.
    pub restart: bool,
    /// `force`, for `hv start`: its volumes of NBS's (`disk=nbs:<volume>`)
    /// attached for writing even where a host writes them now -- that
    /// host's writes fenced from then on. The first boot's alone: `launch`
    /// clears it once that one is built, and every boot after attaches
    /// plainly.
    pub force: bool,
    /// NBS volume, expected generation and fresh token. One boot only.
    pub managed_disks: Vec<(u64, u64, u64)>,
    pub managed_group: Option<[u8; 16]>,
    pub managed_port: Option<(u64, u64)>,
    /// `net`, for `hv start`: a NIC on the guests' switch. Which port is
    /// `nic`'s, once `hv start` has claimed one.
    pub net: bool,
    /// `port=`: the port of the switch to claim, rather than the first free
    /// one -- an address and a MAC the same at every start.
    pub port: Option<usize>,
    /// `network=`: the network on the switch it is on, whose guests it
    /// reaches -- alone, reaching none, without.
    pub network: Option<String>,
    /// `forward=`: nos's ports relayed to the guest's, once it runs.
    pub forwards: Vec<(u16, u16)>,
    /// `firewall=`: the firewall its NIC is judged by (`crate::firewalls`);
    /// `default` without.
    pub firewall: Option<String>,
    /// `public=`: the public address mapped one to one to it, once it has a
    /// port (`Switch::map_public`).
    pub public: Option<u32>,
    pub nic: Option<NicSpec>,
    /// Where its CPUs sit, as their CPUID tells them: what its placement
    /// made of them (`hv::place::Placement::shape`), once it has one --
    /// each a core of its own until then. Every boot of it is told the same.
    pub shape: Shape,
    /// The NUMA node its memory is taken from first (`kcore::numa`): the one
    /// asked for (`numa`), else its first CPU's, once it is placed, on a
    /// machine of more nodes than one; None -- the node of the CPU building
    /// it -- on one, and until then.
    pub node: Option<usize>,
    /// `node=`, or its vm.toml's: the NUMA node its CPUs are placed on and
    /// its memory taken from; where its first CPU falls when not said.
    pub numa: Option<usize>,
    /// `uuid=`, or its vm.toml's: the UUID its SMBIOS gives it -- a random
    /// one at each start when it has none (`identity`).
    pub uuid: Option<[u8; 16]>,
    /// What its SMBIOS calls it, its serial number: its folder's name, or
    /// its number for a VM with none; set as it starts.
    pub name: String,
}

impl Spec {
    /// What its placement says of it: the shape its CPUID tells, and the
    /// node its memory is taken from first -- the one asked for, else its
    /// first CPU's where there are nodes to choose between.
    pub fn placed(&mut self, place: &hv::place::Placement) {
        self.shape = place.shape.with_cpu(self.shape.cpu);
        self.node = match (self.numa, place.vcpus.first()) {
            (Some(node), _) => Some(node),
            (None, Some(&cpu)) if kcore::numa::node_count() > 1 => Some(kcore::numa::cpu_node(cpu)),
            _ => None,
        };
    }
}

/// A guest's NIC: its port on the switch.
pub struct NicSpec {
    pub port: usize,
    pub switch: Arc<crate::net::Switch>,
    /// The MTU its NIC tells the guest: a cluster network's; 0 on a host's.
    pub mtu: u16,
}

/// `\n` for a newline and `\r` for carriage return, so that keys fit one word.
pub fn unescape(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    out.try_reserve_exact(text.len()).map_err(|_| String::from("out of memory"))?;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'n' | b'r') {
            out.push(if bytes[i + 1] == b'n' { b'\n' } else { b'\r' });
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

/// Read the words of `args` into a guest: `words`, then `spec`. `usage` is
/// what to say for none.
pub fn parse(args: &str, usage: &str) -> Result<Spec, String> {
    spec(words(args, usage)?)
}

/// What the words of `args` say of a guest, as said: a kernel, then
/// `key=value` options, and last `cmdline=` with the rest of the line. What
/// a vm.toml says is read into the same `Options` (`config::parse`).
pub fn words(args: &str, usage: &str) -> Result<Options, String> {
    let mut o = Options::default();
    let mut rest = args.trim_start();
    while !rest.is_empty() {
        /* cmdline= takes everything after it, spaces and all. */
        if let Some(line) = rest.strip_prefix("cmdline=") {
            o.cmdline = Some(String::from(line.trim_end()));
            break;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..end];
        rest = rest[end..].trim_start();

        if let Some(v) = word.strip_prefix("mem=") {
            o.mem_mib = Some(v.parse().map_err(|_| String::from("mem= wants a number of MiB"))?);
        } else if let Some(v) = word.strip_prefix("initrd=") {
            o.initrd = Some(String::from(v));
        } else if let Some(v) = word.strip_prefix("disk=") {
            if o.disks.len() >= MAX_DISKS {
                return Err(alloc::format!("at most {} disks", MAX_DISKS));
            }
            o.disks.push(crate::config::disk(v).ok_or_else(|| String::from("disk= wants a path, :ro after it for one read-only"))?);
        } else if let Some(v) = word.strip_prefix("pci=") {
            if o.pci.len() >= MAX_PCI {
                return Err(alloc::format!("at most {} host functions", MAX_PCI));
            }
            o.pci.push(crate::config::pci(v)
                .ok_or_else(|| String::from("pci= wants a host function, bus:device.function in hex"))?);
        } else if let Some(v) = word.strip_prefix("forward=") {
            o.forwards.push(crate::config::forward(v)
                .ok_or_else(|| String::from("forward= wants <nos's port>:<the guest's>, each 1..65535"))?);
        } else if let Some(v) = word.strip_prefix("network=") {
            if !crate::config::valid_network(v) {
                return Err(alloc::format!("network= wants a name -- a letter or a digit, then letters, digits, . _ \
                                           and -, at most {}", crate::config::NETWORK_NAME_MAX));
            }
            o.network = Some(String::from(v));
        } else if let Some(v) = word.strip_prefix("firewall=") {
            if !firewall::valid_name(v) {
                return Err(alloc::format!("firewall= wants a name -- a letter or a digit, then letters, digits, . _ \
                                           and -, at most {}", firewall::NAME_MAX));
            }
            o.firewall = Some(String::from(v));
        } else if let Some(v) = word.strip_prefix("address=") {
            o.address = Some(crate::config::public(v)
                .ok_or_else(|| String::from("address= wants an address a host may have -- a.b.c.d"))?);
        } else if let Some(v) = word.strip_prefix("public=") {
            o.public = Some(crate::config::public(v)
                .ok_or_else(|| String::from("public= wants an address a host may have -- a.b.c.d"))?);
        } else if let Some(v) = word.strip_prefix("port=") {
            o.port = Some(v.parse().map_err(|_| String::from("port= wants the number of a port of the switch"))?);
        } else if let Some(v) = word.strip_prefix("secs=") {
            o.secs = Some(v.parse().map_err(|_| String::from("secs= wants a number of seconds"))?);
        } else if let Some(v) = word.strip_prefix("cpus=") {
            o.cpus = Some(v.parse().map_err(|_| String::from("cpus= wants a number of CPUs"))?);
        } else if let Some(v) = word.strip_prefix("cpu=") {
            o.cpu = Some(v.parse().map_err(|_| String::from("cpu= wants a CPU number"))?);
        } else if o.processor.word(word).map_err(|e| alloc::format!("{} ({})", e, word))? {
            continue;
        } else if let Some(v) = word.strip_prefix("node=") {
            o.node = Some(v.parse().map_err(|_| String::from("node= wants a NUMA node's number"))?);
        } else if let Some(v) = word.strip_prefix("input=") {
            /* `\n`s made newlines: a word of a &str with two of its ASCII
             * bytes made one, so still UTF-8. */
            o.input = String::from_utf8(unescape(v)?).map_err(|_| String::from("input= that is not text"))?;
        } else if word == "log" {
            o.log = true;
        } else if word == "unsafe_interrupts" {
            o.unsafe_interrupts = true;
        } else if word == "xapic" {
            o.xapic = true;
        } else if word == "ioapic" {
            o.ioapic = true;
        } else if word == "apicv" {
            o.apicv = Some(true);
        } else if word == "noapicv" {
            o.apicv = Some(false);
        } else if word == "nooffload" {
            o.nooffload = true;
        } else if let Some(v) = word.strip_prefix("uuid=") {
            o.uuid = Some(crate::config::uuid(v).ok_or_else(|| String::from("uuid= wants 8-4-4-4-12 hex digits"))?);
        } else if let Some(v) = word.strip_prefix("rxmod=") {
            o.rxmod_us = Some(v.parse().map_err(|_| String::from("rxmod= wants microseconds"))?);
        } else if word == "restart" {
            o.restart = true;
        } else if word == "force" {
            o.force = true;
        } else if word == "net" {
            o.net = true;
        } else if word == "firmware" {
            o.firmware = true;
        } else if word == "hyperv" {
            o.hyperv = true;
        } else if o.kernel.is_empty() && !word.contains('=') {
            o.kernel = String::from(word);
        } else {
            return Err(alloc::format!("hv: \"{}\" is not an option here\n{}", word, usage));
        }
    }
    if o.kernel.is_empty() && o.firmware {
        o.kernel = String::from(crate::config::CLOUDHV);
    }
    if o.kernel.is_empty() {
        return Err(String::from(usage));
    }
    o.processor.resolve().map_err(String::from)?;
    Ok(o)
}

/// Named models and explicit feature requests must run on every online
/// CPU. Use a task per CPU in turn, as in the migration report. Building
/// the whole answer list in an interrupt would hold interrupts off for
/// dozens of CPUIDs on a nested host.
fn admit(shape: Shape) -> Result<(), String> {
    admit_clock(shape, shape.cpu.tsc_hz)
}

pub(crate) fn admit_clock(shape: Shape, rate: Option<u64>) -> Result<(), String> {
    let c = shape.cpu;
    if hv::profile_size(c.simd).is_none() {
        return Err(alloc::format!("model={} requires {} support and compatible XSAVE layouts on all online CPUs (hv info)",
                                  c.model.name(), c.simd.name()));
    }
    if rate.is_none() && c.model == hv::model::Model::Host && c.avx2.is_none() && c.aes.is_none() && c.sha.is_none() {
        return Ok(());
    }

    let digest = hv::policy::model_digest(shape);
    let clock = rate.map(|hz| hv::run::clock_scale(shape, hz).map(|scale| (hz, scale)))
        .transpose().map_err(String::from)?;
    let status = Mutex::new(None).map(Arc::new).ok_or_else(|| String::from("no memory for CPU check"))?;
    for cpu in kcore::cpu::online_mask().iter() {
        let mask = kcore::cpu::CpuSet::one(cpu as usize);
        let task = kcore::task::spawn_on_with("hv/model", mask, (shape, clock, digest, status.clone()), |(shape, clock, digest, status)| {
            let result = hv::policy::check_model(shape).and_then(|()| {
                if let Some((hz, expected)) = clock {
                    if hv::run::clock_scale(shape, hz)? != expected { return Err("different TSC multipliers"); }
                }
                if hv::policy::model_digest(shape) == digest { Ok(()) } else { Err("different guest CPUID or MSRs") }
            });
            *status.lock() = Some(result);
        }).ok_or_else(|| alloc::format!("cannot check CPU {}", cpu))?;
        drop(task); // join before reading this CPU's result
        let result = status.lock().take().unwrap_or(Err("CPU check did not run"));
        result.map_err(|e| alloc::format!("model={} unavailable on CPU {} ({})", c.model.name(), cpu, e))?;
    }
    Ok(())
}

pub(crate) fn check_model(model: hv::model::Model) -> Result<(), String> {
    let request = hv::model::Request { model: Some(model), ..Default::default() };
    admit(Shape::cores(1).with_cpu(request.resolve().map_err(String::from)?))
}

pub fn models(args: &str, out: &mut dyn Write) -> Result<(), String> {
    use hv::model::{Model, Request, Simd};
    let on = |enabled| if enabled { "on" } else { "off" };
    if args.trim().is_empty() {
        for model in Model::ALL {
            let level = model.default_simd();
            let _ = writeln!(out, "  {:18} avx512={} amx={} by default", model.name(),
                             on(level != Simd::Legacy), on(level == Simd::Amx));
        }
        let _ = writeln!(out, "Check with hv models model=<name> [tsc_hz=N] [avx2=on|off] [avx512=on|off] [amx=on|off] [aes=on|off] [sha=on|off]");
        return Ok(());
    }
    let mut request = Request::default();
    for word in args.split_ascii_whitespace() {
        if !request.word(word).map_err(String::from)? {
            return Err(alloc::format!("unknown CPU option {}", word));
        }
    }
    let c = request.resolve().map_err(String::from)?;
    let shape = Shape::cores(1).with_cpu(c);
    admit(shape)?;
    let _ = write!(out, "model={} available, signature {:#x}", c.model.name(), hv::policy::signature(shape).eax);
    for (name, enabled) in hv::policy::switches(shape) {
        let _ = write!(out, " {}={}", name, on(enabled));
    }
    let _ = writeln!(out);
    Ok(())
}

/// The guest `o` describes: what it leaves out given its default, and the
/// whole of it checked -- for words and for a vm.toml alike.
pub fn spec(o: Options) -> Result<Spec, String> {
    if let (Some(hz), Some(line)) = (o.processor.tsc_hz, &o.cmdline) {
        if line.split_ascii_whitespace().filter_map(|w| w.strip_prefix(TSC_KHZ))
            .any(|v| v.parse::<u64>().ok() != Some(hz / 1000)) {
            return Err(String::from("tsc_early_khz conflicts with tsc_hz"));
        }
    }
    let processor = o.processor.resolve().map_err(String::from)?;
    if o.address.is_some() {
        return Err(String::from("address= is hv create's, on a network of the cluster's: its port keeps the address \
                                 it was made at"));
    }
    let mem_mib = o.mem_mib.unwrap_or(DEFAULT_MEM_MIB);
    if !(MIN_MEM_MIB..=MAX_MEM_MIB).contains(&mem_mib) {
        return Err(alloc::format!("mem= must be {}..{} MiB", MIN_MEM_MIB, MAX_MEM_MIB));
    }
    let cpus = o.cpus.unwrap_or(1);
    if cpus == 0 || cpus as usize > hv::MAX_VCPUS {
        return Err(alloc::format!("cpus= must be 1..{}", hv::MAX_VCPUS));
    }
    let shape = Shape::cores(cpus).with_cpu(processor);
    admit(shape)?;
    if o.ioapic && cpus < 2 && !o.firmware {
        return Err(String::from(
            "ioapic wants cpus=2 or more: a guest of one CPU has no local APIC for it to deliver to"));
    }
    if o.firmware && !o.pci.is_empty() {
        return Err(String::from("firmware does not take pci=: the CloudHv machine has no host-function passthrough"));
    }
    if o.hyperv && !o.firmware {
        return Err(String::from("hyperv is a firmware guest's -- firmware too; an ordinary Linux guest keeps KVM"));
    }
    /* A node the machine has: its CPUs and its memory are where the guest
     * goes (`Cores::take`, `Spec::placed`) */
    let nodes = kcore::numa::node_count();
    if let Some(node) = o.node.filter(|&n| n as usize >= nodes) {
        return Err(alloc::format!("node={}: this machine has {} NUMA node{} -- numa says which", node, nodes,
                                  if nodes == 1 { "" } else { "s" }));
    }
    if o.disks.len() > MAX_DISKS {
        return Err(alloc::format!("at most {} disks", MAX_DISKS));
    }
    /* Past the most the NIC holds its interrupts apart, refused rather than
     * made the most without a word */
    let rxmod_max_us = hv::run::MAX_RX_MODERATION_NS / kcore::consts::NS_PER_US;
    if o.rxmod_us.is_some_and(|us| us > rxmod_max_us) {
        return Err(alloc::format!("rxmod= must be 0..{} us", rxmod_max_us));
    }
    let port = match o.port {
        Some(p) if !o.net => return Err(alloc::format!("port={} is a net guest's -- net too", p)),
        Some(p) if p as usize >= crate::net::MAX_PORTS => {
            return Err(alloc::format!("port= must be 0..{}", crate::net::MAX_PORTS - 1));
        }
        Some(p) => Some(p as usize),
        None => None,
    };
    if !o.forwards.is_empty() && !o.net {
        return Err(String::from("forward= is a net guest's -- net too"));
    }
    if o.network.is_some() && !o.net {
        return Err(String::from("network= is a net guest's -- net too"));
    }
    if o.firewall.is_some() && !o.net {
        return Err(String::from("firewall= is a net guest's -- net too"));
    }
    if o.public.is_some() && !o.net {
        return Err(String::from("public= is a net guest's -- net too"));
    }
    if o.forwards.len() > crate::forward::MAX_FORWARDS {
        return Err(alloc::format!("at most {} forwards", crate::forward::MAX_FORWARDS));
    }
    for (i, (host, _)) in o.forwards.iter().enumerate() {
        if o.forwards[..i].iter().any(|(h, _)| h == host) {
            return Err(alloc::format!("nos's port {} is forwarded twice", host));
        }
    }
    if o.pci.len() > MAX_PCI {
        return Err(alloc::format!("at most {} host functions", MAX_PCI));
    }
    /* Where interrupts are not remapped -- a unit without IR, or iommu=on
     * not given -- a function's DMA to the interrupt range is an interrupt
     * of the host's, of any vector: refused, unless the VM says it is
     * trusted with that (plans/gpu-passthrough.md). Remapped, it raises its
     * own vectors alone. */
    if !o.pci.is_empty() && !o.unsafe_interrupts && !kcore::iommu::remapping() {
        return Err(String::from("pci= gives a guest a host's function whose interrupts are not remapped -- \
                                 this machine's IOMMU does not remap them, and its DMA could raise any \
                                 interrupt of the host's: unsafe_interrupts too, for a guest trusted with that"));
    }
    if o.unsafe_interrupts && o.pci.is_empty() {
        return Err(String::from("unsafe_interrupts is a guest holding a host's function's -- pci= too"));
    }
    for (i, &(bus, slot, func)) in o.pci.iter().enumerate() {
        if o.pci[..i].contains(&(bus, slot, func)) {
            return Err(alloc::format!("the host function {:02x}:{:02x}.{:x} is named twice", bus, slot, func));
        }
    }
    /* A host's function's interrupt is its MSI, which only a local APIC
     * takes: a guest holding one has its APIC on, as one of several CPUs has */
    let cmdline = o.cmdline.unwrap_or_else(|| {
        String::from(if cpus > 1 || !o.pci.is_empty() { DEFAULT_CMDLINE_SMP } else { DEFAULT_CMDLINE })
    });
    let kernel = if o.kernel.is_empty() && o.firmware { String::from(crate::config::CLOUDHV) } else { o.kernel };
    Ok(Spec {
        node: None,
        numa: o.node.map(|n| n as usize),
        kernel,
        firmware: o.firmware,
        hyperv: o.hyperv,
        initrd: o.initrd,
        disks: o.disks,
        pci: o.pci,
        mem_bytes: mem_mib * 1024 * 1024,
        cmdline,
        input: o.input.into_bytes(),
        secs: o.secs,
        cpu: o.cpu,
        cpus,
        xapic: o.xapic,
        ioapic: o.ioapic,
        apicv: o.apicv,
        rxmod_us: o.rxmod_us,
        nooffload: o.nooffload,
        log: o.log,
        restart: o.restart,
        force: o.force,
        managed_disks: Vec::new(),
        managed_group: None,
        managed_port: None,
        net: o.net,
        port,
        network: o.network,
        forwards: o.forwards,
        firewall: o.firewall,
        public: o.public,
        nic: None,
        shape,
        uuid: o.uuid,
        name: String::new(),
    })
}

/// A UUID of version 4 -- random -- from the kernel's pool; one made of the
/// clock, should the pool have nothing yet, which it has once nos is up.
pub fn random_uuid() -> [u8; 16] {
    let mut u = [0u8; 16];
    if !kcore::random::fill_random(&mut u) {
        let t = kcore::time::boot_time_ns();
        u[..8].copy_from_slice(&t.to_le_bytes());
        u[8..].copy_from_slice(&t.rotate_left(29).wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    }
    u[6] = (u[6] & 0x0F) | 0x40;
    u[8] = (u[8] & 0x3F) | 0x80;
    u
}

/// What a guest's SMBIOS says it is: its UUID -- `spec`'s, or a random one
/// -- its name, and nos's version, as nos says it, its leading "nos " left
/// off.
fn identity(spec: &Spec) -> hv::run::Identity {
    let mut buf = [0u8; 96];
    let n = kcore::procinfo::version(&mut buf);
    let text = core::str::from_utf8(&buf[..n]).unwrap_or("");
    hv::run::Identity {
        uuid: spec.uuid.unwrap_or_else(random_uuid),
        serial: spec.name.clone(),
        version: String::from(text.strip_prefix("nos ").unwrap_or(text)),
    }
}

/// The command line the guest's kernel is given: `cmdline`; for a guest of
/// several CPUs, which has local APICs, and no IO-APIC, `noapic` after it
/// unless it says so already; and the TSC's rate, `tsc_khz`, unless it
/// names one already or the host does not know its own.
fn guest_cmdline(cmdline: &str, noapic: bool, tsc_khz: Option<u64>) -> Result<String, String> {
    let mut line = String::new();
    let add = |line: &mut String, word: &str| -> Result<(), String> {
        line.try_reserve(word.len() + 1).map_err(|_| String::from("out of memory"))?;
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
        Ok(())
    };
    add(&mut line, cmdline)?;
    if noapic && !cmdline.split_ascii_whitespace().any(|w| w == NOAPIC) {
        add(&mut line, NOAPIC)?;
    }
    if let Some(khz) = tsc_khz {
        if !cmdline.split_ascii_whitespace().any(|w| w.starts_with(TSC_KHZ)) {
            add(&mut line, &alloc::format!("{}{}", TSC_KHZ, khz))?;
        }
    }
    Ok(line)
}

/// Copy `len` bytes of the file at `path` into guest memory at `gpa`, a chunk
/// at a time. The file, from `offset` on, must be `len` bytes or more.
fn stream(guest: &LinuxGuest, path: &str, offset: u64, gpa: u64, len: u64) -> Result<(), String> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(CHUNK).map_err(|_| String::from("out of memory for a read buffer"))?;
    buf.resize(CHUNK, 0);

    let mut done = 0u64;
    while done < len {
        let want = ((len - done) as usize).min(CHUNK);
        let got = kcore::fs::read_at(path, offset + done, &mut buf[..want])
            .map_err(|e| alloc::format!("reading {}: {}", path, e))?;
        if got == 0 {
            return Err(alloc::format!("{} ended {} bytes short", path, len - done));
        }
        guest
            .memory()
            .write(gpa + done, &buf[..got])
            .map_err(|_| alloc::format!("guest has no memory at {:#x}", gpa + done))?;
        done += got as u64;
    }
    Ok(())
}

/// A guest built and not yet run: the guest, and its CPUs for their tasks.
pub struct Built {
    pub guest: LinuxGuest,
    pub cpus: Vec<GuestCpu>,
    /// The host's functions it holds (`pci=`): armed once the guest is
    /// shared (`Passed::arm`), and let go of before it is.
    pub passed: Vec<Passed>,
}

/// What the kernel file is, read and planned: a bzImage booted by the Linux
/// boot protocol (`hv::linux`), or an ELF booted by PVH's (`hv::pvh`) -- an
/// image that is not Linux's own, `hvboot` the one nos ships.
enum Image {
    Linux { header: Header, first: Vec<u8>, pm_offset: u64, layout: hv::linux::Layout },
    Pvh { image: hv::pvh::Image, layout: hv::pvh::Layout },
}

impl Image {
    /// Where the initrd goes, and how long it is.
    fn initrd(&self) -> (u64, u64) {
        match self {
            Image::Linux { layout, .. } => (layout.initrd_addr, layout.initrd_len),
            Image::Pvh { layout, .. } => (layout.initrd_addr, layout.initrd_len),
        }
    }
}

/// The kernel file, read at an offset, for `hv::pvh::Image::parse`: what
/// went wrong reading it is kept, so that a failed read is not reported as
/// a file that is not an image.
struct FileAt<'a> {
    path: &'a str,
    failed: Option<String>,
}

impl hv::pvh::ReadAt for FileAt<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> hv::Result<usize> {
        kcore::fs::read_at(self.path, offset, buf).map_err(|e| {
            self.failed = Some(alloc::format!("reading {}: {}", self.path, e));
            hv::Error::BadAddress
        })
    }
}

/// Whether a guest's memory is the huge pool's: whenever the kernel has one
/// (`hugepages=`), every byte of every guest -- or the guest does not start.
pub fn from_pool() -> bool {
    kcore::frame::huge_pool().blocks != 0
}

/// Whether the huge pool has a guest of `mem_bytes` in it: whole 2 MiB
/// blocks, and that many of them free -- or what to tell the user.
pub(crate) fn pool_has(mem_bytes: u64) -> Result<(), String> {
    const MIB: u64 = 1024 * 1024;
    let block = kcore::frame::HUGE_SIZE;
    if mem_bytes % block != 0 {
        return Err(alloc::format!("mem= must be a multiple of {} MiB: the guest's memory is the huge pool's (hugepages=)",
                                  block / MIB));
    }
    let pool = kcore::frame::huge_pool();
    let want = mem_bytes / block;
    if pool.free < want {
        return Err(alloc::format!("{} MiB wants {} 2 MiB pages of the huge pool, which has {} of {} free ({} MiB)",
                                  mem_bytes / MIB, want, pool.free, pool.blocks, pool.free * block / MIB));
    }
    Ok(())
}

/// Read the kernel file's headers and plan where it goes in a guest of
/// `spec.mem_bytes`, beside an initrd of `initrd_len` bytes.
fn plan(spec: &Spec, initrd_len: u64) -> Result<Image, String> {
    /* The header is in the first page or two; read enough to parse it. */
    let mut first = Vec::new();
    first.try_reserve_exact(2 * kcore::consts::PAGE_SIZE).map_err(|_| String::from("out of memory"))?;
    first.resize(2 * kcore::consts::PAGE_SIZE, 0);
    let got = kcore::fs::read_at(&spec.kernel, 0, &mut first)
        .map_err(|e| alloc::format!("reading {}: {}", spec.kernel, e))?;
    first.truncate(got);
    let kernel_size = kcore::fs::size(&spec.kernel).map_err(|e| alloc::format!("{}: {}", spec.kernel, e))?;

    if hv::pvh::Image::is_elf(&first) {
        let mut file = FileAt { path: &spec.kernel, failed: None };
        let image = match hv::pvh::Image::parse(&mut file, kernel_size) {
            Ok(image) => image,
            Err(_) if file.failed.is_some() => return Err(file.failed.unwrap_or_default()),
            Err(hv::Error::NotImplemented) => {
                return Err(alloc::format!("{} is an ELF with no PVH entry note: not one this boots", spec.kernel));
            }
            Err(_) => return Err(alloc::format!("{} is not a PVH image this can load", spec.kernel)),
        };
        let layout = hv::pvh::plan_below(&image, spec.mem_bytes, low_end(spec), initrd_len)
            .map_err(|e| alloc::format!("the guest's memory does not fit its image: {}", e))?;
        return Ok(Image::Pvh { image, layout });
    }
    if spec.firmware {
        return Err(alloc::format!("{} is not a PVH ELF: firmware boots CloudHv's ELF entry", spec.kernel));
    }

    let header = Header::parse(&first)
        .map_err(|_| alloc::format!("{} is neither a 64-bit bzImage nor a PVH ELF", spec.kernel))?;
    let pm_offset = header.pm_offset();
    if pm_offset >= kernel_size {
        return Err(String::from("the image is shorter than its own setup"));
    }
    let kernel_len = kernel_size - pm_offset;
    let layout = hv::linux::plan_below(&header, spec.mem_bytes, low_end(spec), kernel_len, initrd_len)
        .map_err(|e| alloc::format!("the guest's memory does not fit its kernel: {}", e))?;
    Ok(Image::Linux { header, first, pm_offset, layout })
}

/// Where the guest's RAM below 4 GiB ends on Q35: below the PCI hole,
/// which also leaves room for the host's functions' BARs.
fn low_end(_spec: &Spec) -> u64 {
    hv::linux::HOLE_RAM_END
}

/// Build the guest: its memory, the kernel and the initrd streamed into it,
/// and the rest of what the boot protocol wants laid out beside them; its
/// CPUs, rung by `doorbells`; its disks served for `runner`, who runs it.
pub fn build(machine: &Machine, spec: &Spec, runner: &Runner, doorbells: Arc<Doorbells>) -> Result<Built, String> {
    /* The image first, and its layout planned, before any of the guest's
     * memory is taken: a path that is not an image, or a kernel that does
     * not fit, costs nothing -- not a few gigabytes taken, zeroed and given
     * back. */
    let initrd_len = match &spec.initrd {
        Some(path) => kcore::fs::size(path).map_err(|e| alloc::format!("{}: {}", path, e))?,
        None => 0,
    };
    let image = plan(spec, initrd_len)?;
    let disks = open_disks(spec, runner)?;
    /* The host's functions before its memory is taken: one another guest
     * holds, or that has no MSI, costs nothing */
    let mut passed = Vec::new();
    passed.try_reserve_exact(spec.pci.len()).map_err(|_| String::from("out of memory"))?;
    for &(bus, slot, func) in &spec.pci {
        passed.push(Passed::open(bus, slot, func, &spec.pci)?);
    }
    let (mut guest, mut cpus) = new_machine(machine, spec, doorbells)?;
    for p in passed.iter_mut() {
        p.translate(&guest)?;
    }

    /* The 64-bit kernel at its load address -- or each of a PVH image's
     * segments at its own, the zeroes past its file bytes being the fresh
     * memory's -- then the initrd high. */
    match &image {
        Image::Linux { pm_offset, layout, .. } => {
            stream(&guest, &spec.kernel, *pm_offset, layout.kernel_addr, layout.kernel_len)?;
        }
        Image::Pvh { image, .. } => {
            for s in image.segments() {
                stream(&guest, &spec.kernel, s.offset, s.paddr, s.filesz)?;
            }
        }
    }
    if let Some(path) = &spec.initrd {
        let (addr, len) = image.initrd();
        stream(&guest, path, 0, addr, len)?;
    }

    /* Its devices before its furniture: the ACPI tables `load` lays out
     * describe the bus as it is then -- the host's functions last, on the
     * slots after its own devices', by their addresses on the host: a
     * device's functions one after another, in order, behind its port */
    add_devices(&mut guest, spec, runner, disks)?;
    passed.sort_unstable_by_key(|p| p.address());
    for p in passed.iter_mut() {
        let at = p.address();
        if let Some(f) = p.function() {
            guest.add_host_function(f, at).map_err(|e| {
                alloc::format!("{:02x}:{:02x}.{:x} on the guest's bus: {}", at.bus, at.device, at.function, e)
            })?;
        }
    }

    let tsc_khz = spec.shape.cpu.tsc_hz.or_else(kcore::time::cycle_counter_hz).map(|hz| hz / 1000).filter(|&khz| khz != 0);
    let apic = spec.cpus > 1 || !spec.pci.is_empty();
    let cmdline = guest_cmdline(&spec.cmdline, apic && !spec.ioapic, tsc_khz)?;
    let bsp = cpus.first_mut().ok_or_else(|| String::from("no guest: no CPU"))?;
    match &image {
        Image::Linux { header, first, layout, .. } => guest
            .load(bsp, header, first, *layout, cmdline.as_bytes())
            .map_err(|e| alloc::format!("laying out the guest: {}", e))?,
        Image::Pvh { image, layout } => guest.load_pvh(bsp, image, *layout, cmdline.as_bytes()).map_err(|e| match e {
            hv::Error::NoUnrestrictedGuest => {
                String::from("this CPU's VT-x has no unrestricted guest, and a PVH image starts with paging off")
            }
            e => alloc::format!("laying out the guest: {}", e),
        })?,
    }
    Ok(Built { guest, cpus, passed })
}

/// Build the guest of a state -- one that ran, saved (`hv restore`) or
/// moved here: its machine as `spec` describes it, alike to the one the
/// state was taken of, with no kernel loaded; the state put into it,
/// every device's and every CPU's (`LinuxGuest::restore`), which refuses a
/// state of another machine; and its memory filled by `fill` -- from a
/// file, or left to whoever filled it already.
pub fn build_restored(machine: &Machine, spec: &Spec, runner: &Runner, doorbells: Arc<Doorbells>,
                      state: &vmstate::VmState, fill: &mut dyn FnMut(&LinuxGuest) -> Result<(), String>)
    -> Result<Built, String>
{
    if !spec.pci.is_empty() {
        return Err(String::from("a guest holding a host's function has no state to restore"));
    }
    admit_clock(spec.shape, Some(state.vm.tsc_hz))?;
    let disks = open_disks(spec, runner)?;
    let (mut guest, mut cpus) = new_machine(machine, spec, doorbells)?;
    add_devices(&mut guest, spec, runner, disks)?;
    /* Its memory first: the state set its clocks going, and `rebase` moves
     * them on to its first run all the same. */
    fill(&guest)?;
    guest.restore(state, &mut cpus).map_err(|e| alloc::format!("its state: {}", e))?;
    Ok(Built { guest, cpus, passed: Vec::new() })
}

/// The guest of a VM coming from another host (plans/vm-migration.md),
/// built as `spec` describes it with nothing behind its devices yet: each
/// disk a stand-in as `disks` say the old host's guest saw it -- its shape
/// and its GET_ID -- and its NIC one of `nic`'s MAC and MTU, until the
/// handover gives it its volumes and its port (`LinuxGuest::set_disk_backend`,
/// `set_nic_backend`). Its memory fresh, for the pages to come into, and no
/// kernel: the state is put into it once it is all here.
pub fn build_coming(machine: &Machine, spec: &Spec, doorbells: Arc<Doorbells>, disks: &[hv::disk::Shape],
                    nic: Option<([u8; 6], u16)>) -> Result<Built, String> {
    if disks.len() != spec.disks.len() || nic.is_some() != spec.net {
        return Err(String::from("its devices are not its vm.toml's"));
    }
    if !spec.pci.is_empty() {
        return Err(String::from("a guest holding a host's function is not moved"));
    }
    let (mut guest, cpus) = new_machine(machine, spec, doorbells)?;
    if let Some((mac, mtu)) = nic {
        guest.add_nic_with(Box::new(hv::nic::Standin), mac, mtu).map_err(|e| alloc::format!("the NIC: {}", e))?;
    }
    for (shape, (path, _)) in disks.iter().zip(&spec.disks) {
        let standin = hv::disk::Standin::new(shape.bytes, shape.block, shape.read_only, shape.discards,
                                             shape.writes_zeroes)
            .ok_or_else(|| String::from("out of memory"))?;
        let end = shape.id.iter().position(|&b| b == 0).unwrap_or(shape.id.len());
        let id = core::str::from_utf8(&shape.id[..end]).map_err(|_| alloc::format!("{}: an id that is no text", path))?;
        guest.add_disk(Box::new(standin), id).map_err(|e| alloc::format!("{}: {}", path, e))?;
    }
    Ok(Built { guest, cpus, passed: Vec::new() })
}

/// The guest's disks, opened -- before its memory: the commonest refusal of
/// a start, an image another guest writes, a device in use, once came only
/// after gigabytes were taken and zeroed and the kernel read. All but a
/// volume taken by force, which fences the writer elsewhere: that one is
/// opened last of all (`add_devices`), so that what can still refuse the
/// guest has before another host's guest is cut off for it.
fn open_disks(spec: &Spec, runner: &Runner) -> Result<Vec<Option<QueuedDisk>>, String> {
    let mut disks: Vec<Option<QueuedDisk>> = Vec::new();
    disks.try_reserve_exact(spec.disks.len()).map_err(|_| String::from("out of memory"))?;
    for (i, (path, ro)) in spec.disks.iter().enumerate() {
        let index = u8::try_from(i).map_err(|_| String::from("more disks than a guest has"))?;
        if let Some(&(number, generation, token)) = spec.managed_disks.get(i) {
            let disk = QueuedDisk::open_handover(path, generation, token, runner, index)
                .map_err(nbsdrive::NotTaken::said)?;
            if disk.serial() != Some(alloc::format!("nbs-{}", number).as_str()) {
                return Err(String::from("managed disk was replaced"));
            }
            disks.push(Some(disk));
            continue;
        }
        let forced = spec.force && matches!(crate::devices::source(path), crate::devices::Source::Volume(_));
        disks.push(if forced { None } else { Some(QueuedDisk::open(path, *ro, false, runner, index)?) });
    }
    Ok(disks)
}

/// The guest's machine as `spec` describes it, with nothing in it yet: its
/// memory -- the huge pool's where there is one -- its CPUs, rung by
/// `doorbells`, and its options.
fn new_machine(machine: &Machine, spec: &Spec, doorbells: Arc<Doorbells>) -> Result<(LinuxGuest, Vec<GuestCpu>), String> {
    let huge = from_pool();
    if huge {
        pool_has(spec.mem_bytes)?;
    }
    let made = if spec.hyperv {
        LinuxGuest::new_hyperv_on(machine, spec.mem_bytes, huge, spec.cpus, doorbells, spec.node)
    } else if spec.firmware {
        LinuxGuest::new_firmware_on(machine, spec.mem_bytes, huge, spec.cpus, doorbells, spec.node)
    } else {
        LinuxGuest::new_holed_on(machine, spec.mem_bytes, huge, spec.cpus, doorbells, !spec.xapic, spec.ioapic, spec.node)
    };
    let (mut guest, mut cpus) = made.map_err(|e| match e {
        /* Another guest took the blocks between the look and the taking:
         * said as the look would have said it. */
        hv::Error::NoHugePages => pool_has(spec.mem_bytes).err().unwrap_or_else(|| alloc::format!("no guest: {}", e)),
        e => alloc::format!("no guest: {}", e),
    })?;
    if let Some(on) = spec.apicv {
        guest.set_apicv(on);
    }
    if let Some(us) = spec.rxmod_us {
        guest.set_rx_moderation(us.saturating_mul(kcore::consts::NS_PER_US));
    }
    guest.set_identity(identity(spec));
    if spec.nooffload {
        guest.set_offloads(false);
    }
    guest.configure_shape(spec.shape, &mut cpus)
        .map_err(|e| alloc::format!("model={}: {}", spec.shape.cpu.model.name(), e))?;
    Ok((guest, cpus))
}

/// The guest's devices, in the order its bus has them: its NIC, then its
/// disks -- `disks` as `open_disks` opened them, a volume taken by force
/// opened now.
fn add_devices(guest: &mut LinuxGuest, spec: &Spec, runner: &Runner, disks: Vec<Option<QueuedDisk>>)
    -> Result<(), String>
{
    if let Some(nic) = &spec.nic {
        guest.add_nic_with(Box::new(nic.switch.backend(nic.port)), nic.switch.mac_of(nic.port), nic.mtu)
            .map_err(|e| alloc::format!("the NIC: {}", e))?;
    }
    for (i, ((path, ro), opened)) in spec.disks.iter().zip(disks).enumerate() {
        let index = u8::try_from(i).map_err(|_| String::from("more disks than a guest has"))?;
        let letter = char::from(b'a'.saturating_add(index));
        let disk = match opened {
            Some(d) => d,
            None => QueuedDisk::open(path, *ro, true, runner, index)?,
        };
        let mut id = String::new();
        match disk.serial() {
            Some(s) => id.push_str(s),
            None => {
                let _ = write!(id, "nos-vd{}", letter);
            }
        }
        guest.add_disk(Box::new(disk), &id).map_err(|e| alloc::format!("{}: {}", path, e))?;
    }
    Ok(())
}

/// How a guest's run went: how it stopped, and what each of its CPUs
/// counted, its first CPU's first.
pub struct Ran {
    pub stopped: Stopped,
    pub counts: Vec<Counts>,
}

/// What a guest's CPUs counted, a slot each: each CPU's task writes its own
/// as it finishes.
struct Tally {
    counts: Mutex<Vec<Counts>>,
}

/// A CPU of a guest other than its first, and what its task runs it with.
struct ApRun<H: Host + Send + Sync + 'static> {
    guest: Arc<LinuxGuest>,
    cpu: GuestCpu,
    machine: Arc<Machine>,
    host: Arc<H>,
    deadline: u64,
    tally: Arc<Tally>,
}

/// The task of a guest's CPU other than its first: its guest until the
/// guest stops, then its count in the tally -- and its CPU dropped here,
/// before the task ends: under VT-x its VMCS is cleared off the host CPU it
/// was current on as it goes, by an IPI from task context.
fn ap_task<H: Host + Send + Sync + 'static>(run: ApRun<H>) {
    let ApRun { guest, mut cpu, machine, host, deadline, tally } = run;
    let counts = guest.run(&mut cpu, &machine, deadline, &*host);
    if let Some(slot) = tally.counts.lock().get_mut(cpu.index() as usize) {
        *slot = counts;
    }
    drop(cpu);
}

/// Run a built guest until it stops -- by itself, at `deadline`, or at
/// `host`'s request -- each of its CPUs on a task bound to its host CPU in
/// `placement`: the first on the task this is called on, which is bound to
/// `placement[0]` already, and every other on a task of its own, named
/// `hv/<name>/cpu<N>`. Returns once every CPU's task is done; or, when a
/// task cannot be made, why not, the guest stopped and the tasks made
/// joined.
pub fn run_cpus<H: Host + Send + Sync + 'static>(
    guest: &Arc<LinuxGuest>,
    mut cpus: Vec<GuestCpu>,
    placement: &[u32],
    machine: &Arc<Machine>,
    deadline: u64,
    host: &Arc<H>,
    name: &str,
) -> Result<Ran, String> {
    let n = cpus.len();
    if n == 0 || placement.len() != n {
        return Err(String::from("the guest's CPUs and their places do not match"));
    }
    /* Every CPU the guest runs on held at the performance preference for as
     * long as it does: a guest's CPUs idle between its ticks, and with the
     * boot's preference their clock dropped in each idle and climbed back at
     * each wake -- the first microseconds after it five to ten times slower
     * on the EX44, cyclictest's 66 us on average against 6 with the
     * preference at performance (round 14). Let go of as this returns. */
    let mut held = Vec::new();
    held.try_reserve_exact(n).map_err(|_| String::from("out of memory"))?;
    for &host_cpu in placement {
        held.push(kcore::cpu::Performance::hold(host_cpu));
    }
    let mut slots = Vec::new();
    slots.try_reserve_exact(n).map_err(|_| String::from("out of memory"))?;
    slots.resize(n, Counts::default());
    let tally = Arc::new(Tally { counts: Mutex::new(slots).ok_or_else(|| String::from("out of memory"))? });
    let mut tasks = Vec::new();
    tasks.try_reserve_exact(n - 1).map_err(|_| String::from("out of memory"))?;

    /* A guest of a state goes on from where its clocks stood when the state
     * was put into it: the time it took to get here is not its. */
    guest.rebase(&mut cpus);
    let aps = cpus.split_off(1);
    let mut bsp = cpus.pop().ok_or_else(|| String::from("no first CPU"))?;
    let mut failed = None;
    for (ap, &host_cpu) in aps.into_iter().zip(&placement[1..]) {
        let index = ap.index();
        let mut task_name = String::new();
        if task_name.try_reserve(name.len() + 16).is_err() {
            failed = Some(index);
            break;
        }
        let _ = write!(task_name, "hv/{}/cpu{}", name, index);
        let run = ApRun {
            guest: guest.clone(), cpu: ap, machine: machine.clone(), host: host.clone(), deadline,
            tally: tally.clone(),
        };
        match kcore::task::spawn_on_with(&task_name, kcore::cpu::CpuSet::one(host_cpu as usize), run, ap_task::<H>) {
            Some(task) => tasks.push(task),
            None => {
                failed = Some(index);
                break;
            }
        }
    }

    if let Some(index) = failed {
        /* The CPUs started see the stop and end; their tasks are joined
         * as the handles go. */
        guest.stop(Stop::Requested);
        drop(tasks);
        return Err(alloc::format!("no task for the guest's cpu {}", index));
    }
    let first = guest.run(&mut bsp, machine, deadline, &**host);
    /* Every other CPU's task, waited for: they see the guest stopped by the
     * time this CPU does, or are rung to. */
    drop(tasks);
    drop(bsp);

    let mut counts = core::mem::take(&mut *tally.counts.lock());
    if let Some(slot) = counts.first_mut() {
        *slot = first;
    }
    let stopped = guest.take_stopped()
        .unwrap_or(Stopped { stop: Stop::Requested, cpu: 0, dump: String::new() });
    Ok(Ran { stopped, counts })
}

/// What a device's report adds when a queue of its has its rings copied
/// rather than mapped: set up too often -- or with no address left for them
/// -- to be given a mapping, and the slower for it.
fn copied_note(copied: bool) -> &'static str {
    if copied { "; rings copied, not mapped -- set up too often, or no address left" } else { "" }
}

/// Why the guest stopped, in a line.
pub fn describe(stop: &Stop, out: &mut dyn Write) -> core::fmt::Result {
    match *stop {
        Stop::Halted { rip } => write!(out, "hlt with interrupts off at {:#x}, on every CPU it has", rip),
        Stop::Mmio { gpa, rip } if gpa & !0xFFF == hv::lapic::DEFAULT_BASE => write!(out,
            "a touch of the xAPIC's page at {:#x}, rip {:#x}, its local APIC in x2APIC mode or off, when the page is none of the APIC's -- a kernel that reads it before it looks at the mode firmware left wants `xapic`",
            gpa, rip),
        Stop::Mmio { gpa, rip } => write!(out,
            "a touch of guest physical {:#x}, no memory and no device there, rip {:#x}", gpa, rip),
        Stop::StringIo { port, input, rip } => write!(out,
            "an {} of port {:#x} at rip {:#x}: string port I/O, which nothing here emulates",
            if input { "INS" } else { "OUTS" }, port, rip),
        Stop::MmioDelivering { gpa, rip } => write!(out,
            "the CPU's own touch of a device's page at guest physical {:#x} as it delivered an interrupt or an \
             exception, rip {:#x} -- a stack or an IDT put on a device's page, the APIC's, the IO-APIC's, a host's \
             function's or the PCI configuration space's: no instruction to perform", gpa, rip),
        Stop::Shutdown { rip } => write!(out, "triple fault at {:#x}", rip),
        Stop::Reset { port, value, rip } => write!(out, "the guest asked for a reset, {:#04x} to port {:#x} ({}), at {:#x}",
            value, port, hv::run::reset_source(port), rip),
        Stop::Init { rip } => write!(out, "the guest asked for a reset, an INIT to its boot CPU, at {:#x}", rip),
        Stop::PowerOff { rip } => write!(out, "the guest powered itself off, S5 by its ACPI sleep control register, at {:#x}", rip),
        Stop::Panicked { rip } => write!(out, "the guest's kernel panicked, and said so to its panic device, at {:#x}", rip),
        Stop::Crashed { params } => write!(out, "Windows bugcheck {:#x}, arguments {:#x}, {:#x}, {:#x}, {:#x}, reported through Hyper-V",
                                           params[0], params[1], params[2], params[3], params[4]),
        Stop::MmioInsn { gpa, rip, error, bytes } => {
            write!(out, "an access of guest physical {:#x} at rip {:#x} not performed -- {}; its bytes",
                gpa, rip, error.describe())?;
            for b in &bytes.b[..usize::from(bytes.len)] {
                write!(out, " {:02x}", b)?;
            }
            Ok(())
        }
        Stop::CrInsn { rip, error, bytes } => {
            write!(out, "a mov to or from CR4 at rip {:#x} not performed -- {}; its bytes", rip, error.describe())?;
            for b in &bytes.b[..usize::from(bytes.len)] {
                write!(out, " {:02x}", b)?;
            }
            Ok(())
        }
        Stop::DrInsn { rip, error, bytes } => {
            write!(out, "a mov to or from DR0-DR3 at rip {:#x} not performed -- {}; its bytes", rip, error.describe())?;
            for b in &bytes.b[..usize::from(bytes.len)] {
                write!(out, " {:02x}", b)?;
            }
            Ok(())
        }
        Stop::Exception { vector, rip } => write!(out, "exception {} at {:#x}", vector, rip),
        Stop::Refused(r) => write!(out, "not entered: {:?}", r),
        Stop::Invalid => write!(out, "the CPU refused the entry (VMEXIT_INVALID on AMD-V, a VM-entry failure on VT-x)"),
        Stop::Budget => write!(out, "by the host, its time up"),
        Stop::Requested => write!(out, "on request"),
        Stop::Migrated => write!(out, "its state taken -- to another host, or into a file -- to go on from there"),
        Stop::Unexpected { exit, rip } => write!(out, "an exit with no handler: {:?} at {:#x}", exit, rip),
    }
}

/// `part` of `whole` in percent, the product in 128 bits: the CPUs' sleep
/// summed, times 100, is past 2^64 after a long enough run.
fn percent(part: u64, whole: u64) -> u64 {
    u64::try_from(u128::from(part) * 100 / u128::from(whole.max(1))).unwrap_or(u64::MAX)
}

/// How the run ended and what it counted: what `hv boot` and `hv stop` say.
/// `counts` is each CPU's, the first CPU's first.
pub fn report(out: &mut dyn Write, guest: &LinuxGuest, stopped: &Stopped, counts: &[Counts], run_ns: u64) {
    let run_ns = run_ns.max(1);
    let stop = &stopped.stop;
    let mut total = Counts::default();
    for c in counts {
        total.add(c);
    }
    let _ = write!(out, "  stopped    ");
    let _ = describe(stop, out);
    let _ = writeln!(out, ", after {} ms", run_ns / NS_PER_MS);
    let _ = writeln!(out,
        "  exits      {} total: {} port in, {} port out, {} cpuid, {} rdmsr, {} wrmsr ({} #GP), {} irq, {} hlt, {} pause, {} host",
        total.exits, total.port_in, total.port_out, total.cpuid,
        total.msr_read, total.msr_write, total.msr_gp, total.irq + total.apic, total.hlt, total.pause, total.host);
    if total.hypercalls != 0 {
        let _ = writeln!(out, "  hypercalls {} total, {} errors: {} TLB flushes ({} timeouts), {} synthetic IPIs",
            total.hypercalls, total.hypercall_errors, total.flush_calls, total.flush_timeouts, total.ipi_calls);
    }
    if total.kicked != 0 {
        let _ = writeln!(out, "  kicked     {} entries turned back for a frame, a disk's answer or an IPI that came on the way in, \
                               or an edge of its timers -- {} of them", total.kicked, total.edges_passed);
    }
    if total.ud != 0 || total.wbinvd != 0 || total.cr8 != 0 || total.cr0 != 0 || total.reflected != 0 {
        let _ = writeln!(out, "  answered   {} #UD for instructions CPUID did not offer, {} WBINVD stepped past, {} CR8 from the shadow TPR, {} CR0 writes (VT-x), {} #DB and #AC given back",
            total.ud, total.wbinvd, total.cr8, total.cr0, total.reflected);
    }
    if total.split_locks != 0 {
        let _ = writeln!(out, "  splitlock  {} #ACs of split locks -- locked accesses across two cache lines -- each \
                               stepped past with the host's detection off", total.split_locks);
    }
    if total.cr4 != 0 {
        let _ = writeln!(out, "  cr4        {} reads and writes performed, {} writes refused with #GP",
            total.cr4, total.cr4_gp);
    }
    if total.dr != 0 {
        let _ = writeln!(out, "  dr0-3      {} reads and writes of its own, {} not made: a #GP or a #DB in their place",
            total.dr, total.dr_refused);
    }
    let absent = guest.absent_pages();
    if !absent.is_empty() {
        let _ = write!(out, "  absent     reads of no device answered with all ones at");
        for gpa in &absent {
            let _ = write!(out, " {:#x}", gpa);
        }
        let _ = writeln!(out);
    }
    for (msr, value, write) in guest.msr_faults() {
        let _ = if write {
            writeln!(out, "  #GP        wrmsr {:#x} <- {:#x}", msr, value)
        } else {
            writeln!(out, "  #GP        rdmsr {:#x}", msr)
        };
    }
    /* How much of the run the vCPUs' tasks spent asleep with the guest
     * halted: the host CPU an idle guest gives back. */
    let _ = writeln!(out, "  halted     slept {} ms in {} sleeps, {}% of the run{}; {} halts spun for a ring first, {} of them \
                           woken in the spin",
        total.slept_ns / NS_PER_MS, total.sleeps,
        percent(total.slept_ns, run_ns.saturating_mul(counts.len().max(1) as u64)),
        if counts.len() > 1 { " (of each CPU's, on average)" } else { "" }, total.polls, total.polled);
    /* What an exit costs the host past the world switch: its handling, and
     * the look at what is waiting before the next entry. */
    /* Of the exits the loop saw: those answered in the world switch's own
     * loop had none of its handling. */
    let exits = total.exits.saturating_sub(total.answered + total.hlt_answered).max(1);
    let msr_writes = total.msr_write.saturating_sub(total.answered).max(1);
    let _ = writeln!(out, "  loop       {} ns an exit handled and {} ns to the next entry, on average; {} ns a write of an MSR's \
                           handling; {} entries made without the loop's round; {} MSR writes ({} synthetic timer) \
                           answered in the world switch's own loop, the guest entered again from there, and {} HLTs \
                           ended there by an interrupt posted meanwhile",
        total.handled_ns / exits, total.to_entry_ns / exits, total.msr_write_ns / msr_writes, total.fast,
        total.answered, total.stimer_fast, total.hlt_answered);
    let ((irr, isr, imr), (m0, r0, run0)) = guest.irq_debug();
    let _ = writeln!(out, "  irq        {} from the 8259 ({} timer, {} serial), {} edges, {} blocked; PIC irr {:#04x} isr {:#04x} imr {:#04x}; PIT ch0 mode {} reload {} run {}",
        total.irq, total.irq0, total.irq4, total.edges0, total.blocked, irr, isr, imr, m0, r0, run0);
    if total.apic != 0 || counts.len() > 1 {
        let _ = writeln!(out, "  apic       {} interrupts from the local APICs, {} of their timers -- late past their edges \
                               by {} us on average, {} us at most, {} come on the way in and taken a round later, {} \
                               slept to short of them and spun; {} IPIs sent, {} taken; {} MSIs",
            total.apic, total.timer, total.timer_late_ns / total.timer.max(1) / NS_PER_US, total.timer_late_max / NS_PER_US,
            total.timer_raced, total.advanced, total.ipi_sent, total.ipi_taken, total.msi);
        let _ = writeln!(out, "  late       {} timer interrupts more than 1 ms past their edges: {} after a sleep that had \
                               the edge and woke more than 1 ms past its time ({} of them rung), {} after one that woke \
                               on time, {} after a sleep without that edge, {} after a spin or a sleep for good, {} with \
                               the loop round more than 1 ms after an exit, {} after an interrupt of the host's took the \
                               guest out, {} after an exit of its own, {} otherwise; {} sleeps ended more than 1 ms past \
                               their time ({} by a ring after it), {} us at most",
            total.late(), total.late_woke_late, total.late_woke_late_rung, total.late_woke_on_time,
            total.late_not_slept_for, total.late_spun, total.late_off_cpu, total.late_host, total.late_exit,
            total.late_other, total.overslept, total.overslept_rung, total.overslept_max / NS_PER_US);
        let w = total.worst;
        const HOW: [&str; 9] = ["nothing", "a sleep that had the edge and woke late", "a sleep that woke on time",
                                "a sleep without that edge", "a spin or a sleep for good",
                                "a round more than 1 ms after an exit", "an interrupt of the host's took the guest out",
                                "an exit of its own", "something else"];
        let rel = |t: u64| (t as i64).saturating_sub(w.due as i64) / NS_PER_US as i64;
        let _ = write!(out, "  worst      {} us past its edge, after {}", w.late / NS_PER_US,
                       HOW.get(usize::from(w.how)).copied().unwrap_or("?"));
        if w.entered != 0 {
            let _ = write!(out, ": the guest entered {} us from the edge, ", rel(w.entered));
            if w.asked == 0 {
                let _ = write!(out, "the host's timer asked for nothing, ");
            } else {
                let _ = write!(out, "the host's timer asked for {} us from it, ", rel(w.asked));
            }
            let _ = write!(out, "and left {} us from it", rel(w.left));
        }
        let _ = writeln!(out);
    }
    let (posted, notified) = guest.posted_stats();
    if posted != 0 {
        let _ = writeln!(out, "  posted     {} interrupts posted for a CPU to take in its guest, {} with a notification sent to the CPU it ran on",
            posted, notified);
    }
    let (host_msis, host_lost) = guest.host_msis();
    if host_msis != 0 {
        let _ = writeln!(out, "  host fn    {} MSIs of its host's functions sent on to it by the host's handlers of their real ones, {} of them taken by no CPU",
            host_msis, host_lost);
    }
    let served = guest.served_msis();
    if served != 0 {
        let _ = writeln!(out, "  served     {} MSIs its disks' tasks sent as they served, from outside every CPU -- no CPU woken or taken out of its guest to hand a completion over",
            served);
    }
    if total.vid != 0 {
        let _ = writeln!(out, "  apicv      {} entries with the CPU delivering the local APICs' interrupts itself and taking their EOIs (those are not among the APICs' above); {} EOIs it stopped the guest after, of level-triggered vectors",
            total.vid, total.eoi_exits);
    }
    if total.pv_eoi != 0 {
        let _ = writeln!(out, "  pv eoi     {} EOIs the guest made through its word (KVM's PV EOI or Hyper-V's VP assist), no exit of their own",
            total.pv_eoi);
    }
    if total.mmio_done != 0 {
        let _ = writeln!(out, "  mmio       {} accesses performed for the guest, its instructions decoded: the xAPIC page's and the IO-APIC's",
            total.mmio_done);
    }
    if let Some(io) = guest.ioapic_stats() {
        let _ = writeln!(out, "  ioapic     {} interrupts sent, {} of them level-triggered, {} ended by EOI, {} levels no local APIC took, {} of no delivery mode sent here",
            io.sent, io.level, io.eois, io.untaken, io.dropped);
    }
    if counts.len() > 1 {
        let states = guest.cpu_states();
        let _ = writeln!(out, "  cpus       {}, {} started by the guest ({} INITs, {} start-up IPIs taken)",
            counts.len(), guest.cpus_started(), total.init, total.started);
        for (i, c) in counts.iter().enumerate() {
            let (activity, host) = states.get(i).copied().unwrap_or((hv::run::Activity::Running, None));
            let _ = write!(out, "  cpu {:<2}     {} exits, {} apic irq, {} ipi sent, {} hlt, {} timer interrupts more than 1 \
                                 ms late, slept {}% -- {}",
                i, c.exits, c.apic, c.ipi_sent, c.hlt, c.late(), percent(c.slept_ns, run_ns), activity.name());
            match host {
                Some(h) => { let _ = writeln!(out, ", on host cpu {}", h); }
                None => { let _ = writeln!(out, ", never entered"); }
            }
        }
        /* Said of a guest that ran: one stopped before its first entry
         * started nothing, and that is no news about its kernel. */
        let never = (counts.len() as u64 - 1).saturating_sub(guest.cpus_started());
        if never != 0 && counts.first().is_some_and(|c| c.exits != 0) {
            let _ = writeln!(out, "  note       {} of its CPUs never started -- a kernel starts none booted with nolapic or without SMP, nor before it gets that far",
                never);
        }
    }
    let acpi = guest.acpi_stats();
    if acpi.used || acpi.presses != 0 {
        let _ = write!(out, "  acpi       {}; {} SCIs, the power button pressed {} times",
            if acpi.used { "taken by the guest's OS" } else { "not taken by the guest's OS" },
            acpi.scis, acpi.presses);
        if let Some(t) = acpi.other_sleep {
            let _ = write!(out, "; asked for sleep type {}, which is not offered", t);
        }
        let _ = writeln!(out);
    }
    if total.nmi != 0 || total.nmi_lost != 0 {
        let _ = writeln!(out, "  nmi        {} NMIs taken from the guest's other CPUs, {} dropped by a CPU waiting to be started",
            total.nmi, total.nmi_lost);
    }
    for (i, (sectors, s, broken, copied)) in guest.disk_stats().into_iter().enumerate() {
        let _ = write!(out, "  vd{}        {} MiB: {} reads ({} KiB), {} writes ({} KiB), {} flushes, {} errors",
            (b'a' + i as u8) as char, sectors * hv::disk::SECTOR / (1024 * 1024), s.reads, s.read_bytes / 1024,
            s.writes, s.written_bytes / 1024, s.flushes, s.errors);
        if s.discards != 0 || s.zeroings != 0 {
            let _ = write!(out, "; {} discards ({} KiB), {} writes of zeros ({} KiB)", s.discards,
                s.discarded_bytes / 1024, s.zeroings, s.zeroed_bytes / 1024);
        }
        let _ = write!(out, "; {} notifies, {} interrupts", s.notifies, s.interrupts);
        if s.cut != 0 {
            let _ = write!(out, "; {} passes cut short at {} KiB moved", s.cut, hv::disk::PASS_BYTES / 1024);
        }
        let _ = writeln!(out, "{}{}", if broken { "; stopped over a ring the driver broke" } else { "" },
            copied_note(copied));
    }
    for (i, (s, (pairs, active), broken, copied)) in guest.nic_stats().into_iter().enumerate() {
        let _ = write!(out, "  eth{}       {} frames sent, {} received, {} dropped; {} sends of TCP up to 64 KiB, {} received whole; \
            notifies {} to send, {} to receive; interrupts {} for sends, {} for receives",
            i, s.sent, s.received, s.dropped, s.large, s.whole, s.tx_notifies, s.rx_notifies, s.tx_interrupts,
            s.rx_interrupts);
        if pairs > 1 {
            let _ = write!(out, "; {} of {} queue pairs in use, {} commands ({} refused)", active, pairs, s.commands,
                s.refused);
        }
        if s.cut != 0 {
            let _ = write!(out, "; {} sending passes cut short at {} frames or {} KiB", s.cut, hv::nic::TX_PASS_FRAMES,
                hv::nic::TX_PASS_BYTES / 1024);
        }
        let _ = writeln!(out, "{}{}", if broken { "; stopped over a ring the driver broke" } else { "" },
            copied_note(copied));
    }
    let hot = guest.hot_ports(6);
    if !hot.is_empty() {
        let _ = write!(out, "  busiest in ports");
        for (port, count) in hot {
            let _ = write!(out, " {:#x}:{}", port, count);
        }
        let _ = writeln!(out);
    }
    let crash = guest.crash_kernels();
    if crash != 0 {
        let _ = writeln!(out, "  pvpanic    the guest's kernel panicked {} times with a crash kernel loaded, and booted it", crash);
    }
    if !matches!(stop, Stop::Halted { .. } | Stop::Budget | Stop::Requested | Stop::Reset { .. } | Stop::Init { .. }
        | Stop::PowerOff { .. } | Stop::Panicked { .. })
    {
        if counts.len() > 1 {
            let _ = writeln!(out, "  stopped by cpu {}:", stopped.cpu);
        }
        let _ = out.write_str(&stopped.dump);
    }
}

/// The last `CONSOLE_BYTES` a guest wrote to its console, and how many it
/// has written in all -- so a reader can ask for what came after a point it
/// saw, and learn it lost some if the ring went round in between.
pub struct Ring {
    buf: Vec<u8>,
    /// Where the oldest kept byte is.
    head: usize,
    len: usize,
    total: u64,
}

impl Ring {
    /// None when the memory is not there; the whole ring is taken now, so
    /// that `push` never allocates.
    pub fn new() -> Option<Ring> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(CONSOLE_BYTES).ok()?;
        buf.resize(CONSOLE_BYTES, 0);
        Some(Ring { buf, head: 0, len: 0, total: 0 })
    }

    pub fn push(&mut self, byte: u8) {
        let cap = self.buf.len();
        if self.len < cap {
            self.buf[(self.head + self.len) % cap] = byte;
            self.len += 1;
        } else {
            self.buf[self.head] = byte;
            self.head = (self.head + 1) % cap;
        }
        self.total += 1;
    }

    /// Bytes written in all.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Where the oldest byte still kept is: anything before it is gone.
    pub fn oldest(&self) -> u64 {
        self.total - self.len as u64
    }

    /// The kept bytes from absolute position `from` on (from the oldest kept
    /// if it is older), onto `out`, at most `max`. False if memory ran out.
    pub fn since(&self, from: u64, max: usize, out: &mut Vec<u8>) -> bool {
        let oldest = self.oldest();
        let from = from.max(oldest).min(self.total);
        let skip = (from - oldest) as usize;
        let n = (self.len - skip).min(max);
        if out.try_reserve(n).is_err() {
            return false;
        }
        let cap = self.buf.len();
        /* The last `n` of what is after `from`, when `max` cuts it short. */
        let start = skip + (self.len - skip - n);
        for i in 0..n {
            out.push(self.buf[(self.head + start + i) % cap]);
        }
        true
    }

    /// The first `max` of the kept bytes from absolute position `from` on
    /// -- from the oldest kept if it is older -- onto `out`: where they
    /// begin, for a reader that pages through the console a piece at a
    /// time. None if memory ran out.
    pub fn page(&self, from: u64, max: usize, out: &mut Vec<u8>) -> Option<u64> {
        let oldest = self.oldest();
        let from = from.max(oldest).min(self.total);
        let skip = (from - oldest) as usize;
        let n = (self.len - skip).min(max);
        out.try_reserve(n).ok()?;
        let cap = self.buf.len();
        for i in 0..n {
            out.push(self.buf[(self.head + skip + i) % cap]);
        }
        Some(from)
    }

    /// Whether `needle` is among the kept bytes from absolute position
    /// `from` on.
    pub fn contains_since(&self, from: u64, needle: &[u8]) -> bool {
        if needle.is_empty() {
            return true;
        }
        let oldest = self.oldest();
        let skip = (from.max(oldest).min(self.total) - oldest) as usize;
        let len = self.len - skip;
        if needle.len() > len {
            return false;
        }
        let cap = self.buf.len();
        let at = |i: usize| self.buf[(self.head + skip + i) % cap];
        (0..=len - needle.len()).any(|s| needle.iter().enumerate().all(|(k, b)| at(s + k) == *b))
    }
}

/// The longest line of a guest's console the kernel log takes.
const LOG_LINE: usize = 256;
/// The longest control sequence `TermFilter` holds while it decides; a
/// longer one is let through as it is.
const CSI_MAX: usize = 32;

/// Where a byte of a guest's console is in an escape sequence: what
/// [`sanitize`] and [`LogLine`] leave out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Esc {
    Text,
    /// ESC: a sequence, one more byte long unless that byte is `[` or
    /// begins a string.
    Start,
    /// ESC [: a CSI sequence, to its final byte.
    Csi,
    /// A string sequence -- ESC ], ESC P, ESC X, ESC ^, ESC _: a title, a
    /// palette, a query -- to its BEL or its ST (ESC \). Its text was once
    /// printed, ESC ] taken for a sequence of two bytes.
    Str,
    /// An ESC inside a string: `\` ends it.
    StrEsc,
}

impl Esc {
    /// The state after `byte`, and whether `byte` is text. A newline ends
    /// any sequence cut short, and is the line's end still: a guest's
    /// broken sequence takes none of the lines after it.
    fn step(self, byte: u8) -> (Esc, bool) {
        match (self, byte) {
            (Esc::Text, b'\n') | (Esc::Csi | Esc::Str | Esc::StrEsc | Esc::Start, b'\n') => (Esc::Text, true),
            (Esc::Str, 0x07) => (Esc::Text, false),
            (Esc::Str | Esc::StrEsc, 0x1B) => (Esc::StrEsc, false),
            (Esc::StrEsc, b'\\') => (Esc::Text, false),
            (Esc::Str | Esc::StrEsc, _) => (Esc::Str, false),
            (_, 0x1B) => (Esc::Start, false),
            (Esc::Start, b'[') => (Esc::Csi, false),
            (Esc::Start, b']' | b'P' | b'X' | b'^' | b'_') => (Esc::Str, false),
            (Esc::Start, _) => (Esc::Text, false),
            (Esc::Csi, 0x40..=0x7E) => (Esc::Text, false),
            (Esc::Csi, _) => (Esc::Csi, false),
            (Esc::Text, _) => (Esc::Text, true),
        }
    }

    /// The state a C1 control -- `c`, 0x80 to 0x9F, as the second byte of
    /// its UTF-8 form `C2 c` -- leaves it in: the ESC form's. A terminal
    /// reading UTF-8 takes `C2 9B` for a CSI and `C2 9D` for an OSC.
    fn c1(c: u8) -> Esc {
        match c {
            0x9B => Esc::Csi,
            0x90 | 0x98 | 0x9D | 0x9E | 0x9F => Esc::Str,
            _ => Esc::Text,
        }
    }
}

/// The most lines of one guest's console the kernel log takes at once, and
/// how many a second after that: the host's log -- dmesg, its serial line,
/// netconsole on a box with no other console -- is the host's, and a guest
/// that prints as fast as it can would otherwise have it for its own. A
/// boot's worth goes through whole.
const LOG_BURST: u64 = 1000;
const LOG_LINES_PER_SEC: u64 = 50;

/// A guest's split locks said at most once in this long: one spinning on a
/// split lock is millions of them, the log one line of it every five seconds
/// with how many came between.
const SPLIT_LOCK_SAY_NS: u64 = 5 * NS_PER_SEC;

/// A guest's split locks for the kernel log (`Host::split_lock`): the first
/// said, and then one line a `SPLIT_LOCK_SAY_NS` at most, whatever its CPUs
/// do -- each of them on its own task, so no lock: an atomic when the last
/// line was said, and one of how many came since that were not.
pub struct SplitLocks {
    said: AtomicU64,
    unsaid: AtomicU64,
}

impl SplitLocks {
    pub const fn new() -> SplitLocks {
        SplitLocks { said: AtomicU64::new(0), unsaid: AtomicU64::new(0) }
    }

    /// CPU `cpu` of the guest `who` names made a split lock at `rip`, which
    /// the run loop steps it past: said, unless one was said lately or
    /// another of its CPUs is saying one now -- then counted for the next.
    pub fn note(&self, who: core::fmt::Arguments<'_>, cpu: u32, rip: u64) {
        /* 0 is "never said": a boot's first nanosecond is taken as its second */
        let now = kcore::time::boot_time_ns().max(1);
        let last = self.said.load(Ordering::Acquire);
        if (last != 0 && now.saturating_sub(last) < SPLIT_LOCK_SAY_NS)
            || self.said.compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire).is_err()
        {
            self.unsaid.fetch_add(1, Ordering::Relaxed);
            return;
        }
        /* The hypervisor's file log's: what a guest did, not what the host
         * did (docs/logs.md) */
        let unsaid = self.unsaid.swap(0, Ordering::AcqRel);
        if unsaid == 0 {
            kcore::flog!(crate::HV, "{}: a split lock at rip {:#x} on its cpu {} -- a locked access across two cache \
                                     lines, the bus taken from every core while it ran", who, rip, cpu);
        } else {
            kcore::flog!(crate::HV, "{}: a split lock at rip {:#x} on its cpu {} -- a locked access across two cache \
                                     lines, the bus taken from every core while it ran; {} more since the last line",
                         who, rip, cpu, unsaid);
        }
    }
}

/// A guest's console for the kernel log, a line at a time: printable ASCII
/// only, escape sequences left out whole, the line cut at `LOG_LINE`; and
/// no more lines than `LOG_BURST` at once and `LOG_LINES_PER_SEC` after --
/// what is left out is counted, for the caller to say. Its room is taken
/// when it is made, so a byte never allocates.
pub struct LogLine {
    text: String,
    esc: Esc,
    /// Lines the log may take now, and when they were last topped up.
    tokens: u64,
    topped_at: u64,
    /// Lines left out that no notice has said yet, and when the last notice
    /// was in the log (`told`): one a second at most, so that saying what was
    /// left out does not cost the log as many lines again.
    dropped: u64,
    told_at: u64,
}

impl LogLine {
    pub fn new() -> Option<LogLine> {
        let mut text = String::new();
        text.try_reserve_exact(LOG_LINE).ok()?;
        let now = kcore::time::boot_time_ns();
        Some(LogLine { text, esc: Esc::Text, tokens: LOG_BURST, topped_at: now, dropped: 0, told_at: now })
    }

    /// Whether the line that ended goes to the kernel log, at `now`: Some,
    /// with how many lines left out the caller is to say before it -- zero
    /// but once a second at most, the caller calling `told` once it has --
    /// or None, and it is one more left out.
    pub fn admit(&mut self, now: u64) -> Option<u64> {
        let earned = now.saturating_sub(self.topped_at).saturating_mul(LOG_LINES_PER_SEC) / NS_PER_SEC;
        if earned != 0 {
            let tokens = self.tokens.saturating_add(earned);
            if tokens >= LOG_BURST {
                self.tokens = LOG_BURST;
                self.topped_at = now;
            } else {
                /* The time those lines earned, and no more: the part of a
                 * line still being earned is kept. Moved to `now`, lines
                 * 15 ms apart were let through 33 a second, not 50. */
                self.tokens = tokens;
                self.topped_at += earned * NS_PER_SEC / LOG_LINES_PER_SEC;
            }
        }
        if self.tokens == 0 {
            self.dropped += 1;
            return None;
        }
        self.tokens -= 1;
        if self.dropped == 0 || now.saturating_sub(self.told_at) < NS_PER_SEC {
            return Some(0);
        }
        Some(core::mem::take(&mut self.dropped))
    }

    /// A notice `admit` asked for is in the log, at `now`, read after the
    /// log took it: the next a second after the log's own stamp on this one,
    /// which the log takes after `admit`'s `now` -- from that `now`, two
    /// notices were stamped 18 us short of a second apart.
    pub fn told(&mut self, now: u64) {
        self.told_at = now;
    }

    /// The lines left out that no notice has said yet: for the caller to say
    /// at the end.
    pub fn take_dropped(&mut self) -> u64 {
        core::mem::take(&mut self.dropped)
    }

    /// Take a byte; true when it ended a line, which `text` then holds until
    /// `clear`.
    pub fn push(&mut self, byte: u8) -> bool {
        let (esc, text) = self.esc.step(byte);
        self.esc = esc;
        if !text {
            return false;
        }
        if byte == b'\n' {
            return true;
        }
        if (0x20..0x7F).contains(&byte) && self.text.len() < LOG_LINE {
            self.text.push(byte as char);
        }
        false
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn clear(&mut self) {
        self.text.clear();
    }
}

/// A guest's console on its way to a person's terminal, for `hv attach`: as
/// it is -- colours, cursor movement, a line editor's redraws -- but for what
/// a terminal would answer or act on. A query is taken out: a device status
/// report, `ESC [ 6 n`; device attributes, `ESC [ c`, `ESC Z`; the window's
/// reports and moves, `ESC [ ... t`; DECRQM, `ESC [ ? Ps $ p`; DECREQTPARM,
/// `ESC [ x`; XTVERSION, `ESC [ > q`; ENQ, the answerback -- the terminal's
/// answer would be typed into the guest after the UART's own, or at nos's
/// prompt after the detach. The string sequences -- an operating-system
/// command, `ESC ]`, and `ESC P`, `ESC _`, `ESC ^`, `ESC X` -- are taken out
/// whole, to their end: they set a terminal's title, its clipboard, its
/// palette, nothing a guest should reach on the person's machine. Each of
/// those in its C1 form too, as UTF-8 writes it -- `C2 9B` a CSI, `C2 9D` an
/// OSC -- which a terminal reading UTF-8 takes for the same. And NULs,
/// which the kernel's printers end a string at. It keeps its place across
/// calls: a sequence may be cut anywhere between two reads of the console.
pub struct TermFilter {
    state: Term,
    csi: [u8; CSI_MAX],
    csi_len: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Term {
    Text,
    /// ESC.
    Esc,
    /// ESC [ and what has come of it, held in `csi`.
    Csi,
    /// A CSI too long to hold, let through to its final byte.
    CsiLong,
    /// A string sequence, dropped to its BEL or ST.
    Str,
    /// An ESC inside one: `\` ends it.
    StrEsc,
    /// A C2 held back: what follows it says whether it begins a C1
    /// control or a character.
    Lead,
}

const BEL: u8 = 0x07;
const ESC: u8 = 0x1B;
const NUL: u8 = 0x00;
/// ENQ: a terminal answers it with its answerback.
const ENQ: u8 = 0x05;
/// The first byte of a C1 control's UTF-8 form.
const C1_LEAD: u8 = 0xC2;

/// What `hv attach` writes to the person's terminal as it detaches: a soft
/// reset (DECSTR), the main screen back, the mouse's reports off, the
/// cursor shown, the ASCII set in G0 and shifted in -- so that a guest's
/// alternate screen, mouse mode, hidden cursor or line-drawing set does
/// not stay on nos's shell.
pub const TERM_RESET: &[u8] = b"\x1b[!p\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?25h\x1b(B\x0f";

impl TermFilter {
    pub fn new() -> TermFilter {
        TermFilter { state: Term::Text, csi: [0; CSI_MAX], csi_len: 0 }
    }

    /// `bytes`, filtered, onto `out`. Pushes at most `bytes.len() + CSI_MAX
    /// + 2` bytes: room taken for that allocates nothing here.
    pub fn filter(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        for &b in bytes {
            self.state = match self.state {
                Term::Text => Self::text(b, out),
                Term::Lead => match b {
                    /* A C1 control: as its ESC form */
                    0x9B => {
                        self.csi_len = 0;
                        Term::Csi
                    }
                    0x90 | 0x98 | 0x9D | 0x9E | 0x9F => Term::Str,
                    0x80..=0x9F => Term::Text,
                    /* A character's first byte after all */
                    _ => {
                        out.push(C1_LEAD);
                        Self::text(b, out)
                    }
                },
                Term::Esc => match b {
                    b'[' => {
                        self.csi_len = 0;
                        Term::Csi
                    }
                    b']' | b'P' | b'_' | b'^' | b'X' => Term::Str,
                    /* DECID: identify yourself -- a query too */
                    b'Z' => Term::Text,
                    ESC => {
                        out.push(ESC);
                        Term::Esc
                    }
                    NUL => Term::Esc,
                    _ => {
                        out.push(ESC);
                        out.push(b);
                        Term::Text
                    }
                },
                Term::Csi => match b {
                    0x20..=0x3F => {
                        if self.csi_len < CSI_MAX {
                            self.csi[self.csi_len] = b;
                            self.csi_len += 1;
                            Term::Csi
                        } else {
                            self.flush_csi(out);
                            out.push(b);
                            Term::CsiLong
                        }
                    }
                    /* The final byte: a query goes, anything else is let
                     * through whole. */
                    0x40..=0x7E => {
                        if !self.query(b) {
                            self.flush_csi(out);
                            out.push(b);
                        }
                        Term::Text
                    }
                    /* A control byte inside it: what came so far as it was,
                     * and the byte as text would have it. */
                    ESC => {
                        self.flush_csi(out);
                        Term::Esc
                    }
                    _ => {
                        self.flush_csi(out);
                        if b != NUL {
                            out.push(b);
                        }
                        Term::Text
                    }
                },
                Term::CsiLong => {
                    if b != NUL {
                        out.push(b);
                    }
                    if (0x40..=0x7E).contains(&b) { Term::Text } else { Term::CsiLong }
                }
                Term::Str => match b {
                    BEL => Term::Text,
                    ESC => Term::StrEsc,
                    _ => Term::Str,
                },
                Term::StrEsc => match b {
                    b'\\' => Term::Text,
                    ESC => Term::StrEsc,
                    _ => Term::Str,
                },
            };
        }
    }

    /// A byte of text: on, or the start of a sequence.
    fn text(b: u8, out: &mut Vec<u8>) -> Term {
        match b {
            ESC => Term::Esc,
            NUL | ENQ => Term::Text,
            C1_LEAD => Term::Lead,
            _ => {
                out.push(b);
                Term::Text
            }
        }
    }

    /// Whether the CSI held, ended by `last`, asks the terminal something
    /// -- which it would answer into the guest -- or moves its window.
    fn query(&self, last: u8) -> bool {
        let held = &self.csi[..self.csi_len];
        match last {
            b'n' | b'c' | b't' | b'x' => true,
            b'p' => held.contains(&b'$'),
            b'q' => held.first() == Some(&b'>'),
            _ => false,
        }
    }

    fn flush_csi(&mut self, out: &mut Vec<u8>) {
        out.push(ESC);
        out.push(b'[');
        out.extend_from_slice(&self.csi[..self.csi_len]);
        self.csi_len = 0;
    }

    /// `bytes`, filtered as `filter` does, onto `out` -- but for a sequence
    /// they end in the middle of, which is left out and the filter's place
    /// in it forgotten: how many of them were taken, the rest the next
    /// call's to begin with. For a reader that keeps nothing between pages
    /// of the console -- the host API's -- and so must not cut a sequence in
    /// two. All of them where the open sequence began at the first byte --
    /// one longer than a page -- so that the reader always gets on; and
    /// where it is a CSI too long to hold, which is let through as it comes.
    pub fn filter_whole(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> usize {
        /* Where the sequence open now began, and how much of `out` there
         * was then: nothing of it is pushed until it ends. */
        let mut open: Option<(usize, usize)> = None;
        for (i, &b) in bytes.iter().enumerate() {
            let was_text = self.state == Term::Text;
            self.filter(core::slice::from_ref(&b), out);
            if self.state == Term::Text {
                open = None;
            } else if was_text {
                open = Some((i, out.len()));
            }
        }
        match (open, self.state) {
            (Some((at, kept)), Term::Esc | Term::Csi | Term::Str | Term::StrEsc | Term::Lead) if at > 0 => {
                out.truncate(kept);
                *self = TermFilter::new();
                at
            }
            _ => bytes.len(),
        }
    }
}

/// The console's bytes as text a client shows: its control sequences
/// taken out, and every control character but the newline and the tab --
/// what `sanitize` leaves, and the bytes past ASCII kept as they are, for
/// the client to read as UTF-8. False if memory ran out.
pub fn printable(bytes: &[u8], out: &mut Vec<u8>) -> bool {
    if out.try_reserve(bytes.len()).is_err() {
        return false;
    }
    let mut esc = Esc::Text;
    /* Whether the byte last pushed was a C2 that may begin a C1 control */
    let mut lead = false;
    for &b in bytes {
        if lead && (0x80..=0x9F).contains(&b) {
            /* `C2 b` is a C1 control in UTF-8: out with the C2, and on as
             * its ESC form, which a client's terminal would take it for */
            out.pop();
            lead = false;
            esc = Esc::c1(b);
            continue;
        }
        let (next, text) = esc.step(b);
        esc = next;
        lead = false;
        if text && matches!(b, b'\n' | b'\t' | 0x20..=0x7E | 0x80..=0xFF) {
            out.push(b);
            lead = b == 0xC2;
        }
    }
    true
}

/// A guest's console as it is safe to print to whoever asked: printable
/// ASCII, newlines and tabs; escape sequences taken out whole -- a shell's
/// `ESC [ 6 n` printed to a terminal makes the terminal type its answer into
/// whatever reads it next -- carriage returns dropped, other control bytes
/// dropped, and anything above ASCII shown as `?`.
pub fn sanitize(bytes: &[u8], out: &mut Vec<u8>) -> bool {
    if out.try_reserve(bytes.len()).is_err() {
        return false;
    }
    let mut esc = Esc::Text;
    for &b in bytes {
        let (next, text) = esc.step(b);
        esc = next;
        if !text {
            continue;
        }
        match b {
            b'\n' | b'\t' | 0x20..=0x7E => out.push(b),
            0x80..=0xFF => out.push(b'?'),
            _ => {}
        }
    }
    true
}
