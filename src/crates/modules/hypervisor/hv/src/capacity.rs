//! Host admission for automatic placement. The first read is entirely
//! in memory. Only shortlisted hosts inspect files, NBS and the network.
//! A read never fetches a URL, reserves a port or creates a folder.

use alloc::string::String;
use core::sync::atomic::{AtomicBool, Ordering};
use kcore::mgmt::Writer;

use crate::cloud::{self, Recipe, Source};
use crate::config::{self, Options};
use crate::{guest, store, State};

const MIB: u64 = 1024 * 1024;
// Leave space for the seed, configuration and filesystem bookkeeping.
const FOLDER_ALLOWANCE: u64 = 4 * MIB;
// A remote image has no known size until downloaded. Budget a temporary
// download and a converted disk, using the requested size when supplied.
const DOWNLOAD_ESTIMATE: u64 = 1024 * MIB;

// A second automatic job must not pass the same check during the first
// one's download. Explicit operations retain their normal admission rules.
static CREATING: AtomicBool = AtomicBool::new(false);

pub struct Admission(());

impl Admission {
    pub fn begin() -> Option<Self> {
        CREATING.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).ok().map(|_| Self(()))
    }

    pub fn busy() -> bool {
        CREATING.load(Ordering::Acquire)
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        CREATING.store(false, Ordering::Release);
    }
}

pub struct Compute {
    resident: (u64, u64),
    cpus: u32,
    available: u32,
    assigned: u64,
    wanted: u32,
    total: u64,
    free: u64,
    memory: u64,
    huge: bool,
    listed: usize,
}

impl Compute {
    pub fn write(&self, w: &mut Writer) {
        w.field_uint("cpus", u64::from(self.cpus));
        w.field_uint("resident_cpus", self.resident.0);
        w.field_uint("resident_mib", self.resident.1);
        w.field_uint("available_cpus", u64::from(self.available));
        w.field_uint("assigned_vcpus", self.assigned);
        w.field_uint("required_cpus", u64::from(self.wanted));
        w.field_uint("memory_bytes", self.total);
        w.field_uint("free_bytes", self.free);
        w.field_uint("required_bytes", self.memory);
        w.field_bool("huge", self.huge);
        w.field_uint("vms_listed", self.listed as u64);
        w.field_uint("vms_max", crate::vms::MAX_VMS as u64);
    }
}

/// Debit only reservations not already represented in physical usage.
#[derive(Clone, Copy, Default)]
pub struct Budget {
    pub group: Option<[u8; 16]>,
    pub cpus: u64,
    pub mib: u64,
}

pub fn compute(state: &State, mut options: Options, windows: bool, budget: Budget) -> Result<Compute, String> {
    hv::run::ensure_runnable(&state.machine).map_err(|e| alloc::format!("no guest can run here -- {}", e))?;
    cloud::defaults(&mut options, windows, cloud::HVBOOT);
    let spec = guest::spec(options)?;
    check(state, &spec, budget)
}

pub fn available(state: &State, spec: &guest::Spec) -> Result<Compute, String> {
    check(state, spec, Budget::default())
}

fn check(state: &State, spec: &guest::Spec, budget: Budget) -> Result<Compute, String> {
    let before = state.vms.resident(budget.group);
    if state.vms.admission().0 != 0 { return Err(String::from("host is draining")); }
    let listed = state.vms.listed_count();
    if listed >= crate::vms::MAX_VMS {
        return Err(String::from("no free VM slot"));
    }
    let (cpus, available, assigned) = state.cores.room(&state.machine, spec.numa);
    if spec.cpus > available {
        return Err(alloc::format!("{} vCPUs requested, {} available", spec.cpus, available));
    }
    let pool = kcore::frame::huge_pool();
    let huge = pool.blocks != 0;
    let (total, free) = if huge {
        guest::pool_has(spec.mem_bytes)?;
        (pool.blocks * kcore::frame::HUGE_SIZE, pool.free * kcore::frame::HUGE_SIZE)
    } else {
        let m = kcore::system::memory();
        (m.total_pages.saturating_mul(m.page_bytes), m.free_pages.saturating_mul(m.page_bytes))
    };
    if spec.mem_bytes > free {
        return Err(alloc::format!("{} MiB RAM requested, {} MiB free", spec.mem_bytes / MIB, free / MIB));
    }
    let after = state.vms.resident(budget.group);
    if before != after { return Err(String::from("managed usage changed, retry capacity check")); }
    if u64::from(available).saturating_sub(budget.cpus.saturating_sub(after.0)) < u64::from(spec.cpus)
        || u64::from(cpus).saturating_sub(budget.cpus) < u64::from(spec.cpus)
        || free.saturating_sub(budget.mib.saturating_sub(after.1).saturating_mul(MIB)) < spec.mem_bytes
        || total.saturating_sub(budget.mib.saturating_mul(MIB)) < spec.mem_bytes {
        return Err(String::from("capacity reserved by managed VMs"));
    }
    Ok(Compute { resident: after, cpus, available, assigned, wanted: spec.cpus, total, free,
                 memory: spec.mem_bytes, huge, listed })
}

pub struct Storage {
    folder: String,
    free: u64,
    total: u64,
    required: u64,
    estimated: bool,
}

impl Storage {
    pub fn write(&self, w: &mut Writer) {
        w.field_str("folder", &self.folder);
        w.field_uint("disk_bytes", self.total);
        w.field_uint("disk_free_bytes", self.free);
        w.field_uint("disk_required_bytes", self.required);
        w.field_bool("estimated", self.estimated);
    }
}

pub fn inspect(state: &State, name: &str, recipe: &Recipe, options: &Options) -> Result<Storage, String> {
    if state.vms.status_of(name).is_some() || state.vms.doing(name).is_some() {
        return Err(alloc::format!("{} is already in use", name));
    }
    let loader = if recipe.windows { config::CLOUDHV } else { recipe.hvboot };
    kcore::fs::size(loader).map_err(|_| alloc::format!("missing guest loader {}", loader))?;
    let folder = store::join(&state.vms_root, name).ok_or_else(|| String::from("out of memory"))?;
    let space = kcore::fs::space(&folder).map_err(|_| alloc::format!("unknown free space on {}", folder))?;
    let overflow = || String::from("disk size overflow");
    let (disk, estimated) = match recipe.source {
        Source::Image(image) => {
            let clone = match recipe.onto {
                Some(word) => word.strip_prefix("nbs:").ok_or_else(|| String::from("expected an NBS clone name"))?,
                None => name,
            };
            cloud::clone_size(image, clone, recipe.size)?;
            (0, false)
        }
        _ if recipe.onto.is_some() => return Err(String::from("writing to an existing device or volume needs an explicit host")),
        Source::File(path) => {
            let size = crate::image::disk_size(path, &folder)?;
            let wanted = recipe.size.unwrap_or(size);
            if wanted < size {
                return Err(alloc::format!("disk smaller than the image's {} bytes", size));
            }
            (wanted, false)
        }
        Source::Url(_) => (recipe.size.unwrap_or(DOWNLOAD_ESTIMATE).checked_mul(2).ok_or_else(overflow)?, true),
    };
    let required = disk.checked_add(FOLDER_ALLOWANCE).ok_or_else(overflow)?;
    if required > space.free_bytes {
        return Err(alloc::format!("{} bytes required on {}, {} free", required, folder, space.free_bytes));
    }
    if let Some(network) = options.network.as_deref().and_then(config::cluster_network) {
        if options.port.is_some() || options.public.is_some() {
            return Err(String::from("host port or public address on a VNet network"));
        }
        if !crate::vnet::networks().iter().any(|n| n.name == network && n.free > 0) {
            return Err(alloc::format!("vnet:{} missing or no free addresses", network));
        }
    }
    store::port_for(&state.vms_root, &state.vms, options.port)?;
    Ok(Storage { folder, free: space.free_bytes, total: space.total_bytes, required, estimated })
}
