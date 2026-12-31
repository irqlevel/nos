//! One-shot VM placement. Probe only compute capacity across the registry.
//! Files, images and network state are checked on shortlists, never on a
//! host which already failed the cheap pass. Only the caller can submit a job.
use super::*;
use api::Api;
use config::Context;
use inventory::{member, parallel, registry, target, WORKERS};
use std::cmp::{Ordering, Reverse};

const SHORTLIST: usize = 2;
const COMPUTE: &[&str] = &["cpus", "memory_mib", "node", "os"];
const DETAIL: &[&str] = &[
    "name",
    "file",
    "image",
    "size_bytes",
    "onto",
    "network",
    "firewall",
    "port",
    "public",
    "forwards",
];

/// Allowlist both requests. In particular even the full check never
/// discloses a signed download URL, a password or cloud-init user data.
fn probes(body: &V) -> Result<(V, V)> {
    let password = body.get("password").is_some();
    let user_data = body.get("user_data").is_some();
    if password && user_data {
        return Err("include the password in user data or supply it separately".into());
    }
    if body.text("os") == "windows" && (password || user_data) {
        return Err("Windows images do not take cloud-init credentials".into());
    }
    if body.get("onto").is_some()
        && (body.get("image").is_none() || !body.text("onto").starts_with("nbs:"))
    {
        return Err("select --node explicitly to write to a device or existing volume".into());
    }
    if let Some(url) = body.get("url") {
        if !url
            .as_str()
            .is_some_and(|s| s.starts_with("https://") || s.starts_with("http://"))
        {
            return Err("expected an HTTP or HTTPS image URL".into());
        }
    }
    let mut quick = obj!();
    for &key in COMPUTE {
        if let Some(v) = body.get(key) {
            quick.put(key, v.clone())?;
        }
    }
    let mut full = quick.clone();
    for &key in DETAIL {
        if let Some(v) = body.get(key) {
            full.put(key, v.clone())?;
        }
    }
    Ok((quick, full))
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Score {
    bottleneck: u64,
    sum: u64,
    slots: u64,
    load: Reverse<u64>,
}

fn count(v: &V, k: &str) -> Result<u64> {
    v.at(k)
        .as_u64()
        .ok_or_else(|| format!("missing capacity field {k}").into())
}

/// Compare the fraction left after the request, in millionths. A guest
/// can fit shared CPUs even when another guest already uses each CPU.
fn remaining(free: u64, wanted: u64, total: u64, what: &str) -> Result<u64> {
    if wanted == 0 || total == 0 || free > total || wanted > free {
        return Err(format!("{what}: need {wanted}, available {free} of {total}").into());
    }
    Ok((((free - wanted) as u128 * 1_000_000) / u128::from(total)) as u64)
}

fn score(v: &V, detailed: bool, held: Option<&V>) -> Result<Score> {
    let cpus = count(v, "cpus")?;
    let assigned = count(v, "assigned_vcpus")?;
    let wanted = count(v, "required_cpus")?;
    let held_cpu = held.map_or(Ok(0), |e| count(e, "reserved_cpus"))?;
    let held_ram = held
        .map_or(Ok(0), |e| count(e, "reserved_mib"))?
        .saturating_mul(1024 * 1024);
    let resident_cpu = v.at("resident_cpus").as_u64().unwrap_or(0);
    let resident_ram = v
        .at("resident_mib")
        .as_u64()
        .unwrap_or(0)
        .saturating_mul(1024 * 1024);
    let available = count(v, "available_cpus")?
        .saturating_sub(held_cpu.saturating_sub(resident_cpu))
        .min(cpus.saturating_sub(held_cpu));
    let cpu = remaining(available, wanted, cpus, "vCPUs")?;
    let idle = cpus.saturating_sub(assigned).saturating_sub(wanted);
    let cpu = cpu.min(((u128::from(idle) * 1_000_000) / u128::from(cpus)) as u64);
    let ram = remaining(
        count(v, "free_bytes")?
            .saturating_sub(held_ram.saturating_sub(resident_ram))
            .min(count(v, "memory_bytes")?.saturating_sub(held_ram)),
        count(v, "required_bytes")?,
        count(v, "memory_bytes")?,
        "RAM",
    )?;
    let max = count(v, "vms_max")?;
    let used = count(v, "vms_listed")?;
    if used >= max {
        return Err("no free VM slot".into());
    }
    let mut s = Score {
        bottleneck: cpu.min(ram),
        sum: cpu + ram,
        slots: max - used,
        load: Reverse(assigned),
    };
    if detailed {
        let disk = remaining(
            count(v, "disk_free_bytes")?,
            count(v, "disk_required_bytes")?,
            count(v, "disk_bytes")?,
            "disk",
        )?;
        s.bottleneck = s.bottleneck.min(disk);
        s.sum += disk;
    }
    Ok(s)
}

fn order(a: &Score, b: &Score, pack: bool) -> Ordering {
    if pack {
        a.cmp(b)
    } else {
        b.cmp(a)
    }
}

// Equivalent machines should not make every create converge on the first
// two names in the registry. Keep the order reproducible across retries.
fn tie(vm: &str, host: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    (vm, host).hash(&mut hash);
    hash.finish()
}

fn writable(mounts: &V, folder: &str) -> Result<()> {
    let mount = mounts
        .list("mounts")?
        .iter()
        .filter(|m| {
            let path = m.text("path");
            path.starts_with('/')
                && (path == "/"
                    || path == folder
                    || folder
                        .strip_prefix(path)
                        .is_some_and(|s| s.starts_with('/')))
        })
        .max_by_key(|m| m.text("path").len())
        .ok_or("unknown VM filesystem")?;
    if mount.at("read_only") != &V::Bool(false) {
        return Err("read-only VM filesystem".into());
    }
    Ok(())
}

fn eligible(member: &V) -> Result<()> {
    if member.at("maintenance") != &V::Bool(false) {
        return Err("in maintenance or flag unavailable".into());
    }
    if !matches!(member.text("vote"), "voter" | "learner") {
        return Err("membership not ready".into());
    }
    Ok(())
}

fn detail(
    ctx: &Context,
    view: &V,
    name: &str,
    params: &V,
    end: Instant,
    held: Option<&V>,
) -> Result<(Api, Score, V)> {
    let mut api = target(ctx, name, view, end)?;
    commands::ready(&mut api, "vm", "create", "job")?;
    let v = api.call("vm", "capacity", params, "read")?;
    let score = score(&v, true, held)?;
    let mounts = api.call("fs", "mounts", &obj!(), "read")?;
    writable(&mounts, v.field("folder")?)?;
    Ok((api, score, v))
}

fn reject(name: &str, stage: &str, e: Error) -> V {
    obj!("node"=>string(name),"stage"=>string(stage),"reason"=>string(e.1))
}

pub fn select(
    ctx: &Context,
    opts: &Options,
    body: &V,
    policy: Option<&str>,
    end: Instant,
) -> Result<(Api, V)> {
    let policy = policy.unwrap_or("spread");
    if !matches!(policy, "spread" | "pack") {
        return Err("expected --placement spread|pack".into());
    }
    let pack = policy == "pack";
    let (mut quick, mut full) = probes(body)?;
    if !ctx.control.is_empty() {
        for probe in [&mut quick, &mut full] {
            probe.put("budget_group", string(&ctx.control))?;
        }
    }
    let (_, view) = registry(ctx, opts.via.as_deref(), end)?;
    let mut hosts = Vec::new();
    let mut rejected = Vec::new();
    let reservations = if ctx.control.is_empty() {
        vec![]
    } else {
        let mut api = database::control(ctx)?;
        database::scan(&mut api, &database::params(ctx), "reservations/")?
    };
    let mut budgets = std::collections::BTreeMap::new();
    if !ctx.control.is_empty() {
        let mut db = database::control(ctx)?;
        let base = database::params(ctx);
        if database::current(
            &mut db,
            &base,
            &format!("resources/vm/{}", body.field("name")?),
        )?
        .is_some()
        {
            return Err("name belongs to a managed VM".into());
        }
        for row in database::scan(&mut db, &base, "capacity/")? {
            budgets.insert(row.field("key")?["capacity/".len()..].to_owned(), row);
        }
    }
    let vm_key = format!("reservations/vm/{}", body.field("name")?);
    if reservations.iter().any(|entry| entry.text("key") == vm_key) {
        return Err("VM creation in progress".into());
    }

    for h in view.list("hosts")? {
        let name = h.field("name")?;
        if reservations
            .iter()
            .any(|entry| entry.text("key").strip_prefix("reservations/node/") == Some(name))
        {
            rejected.push(reject(name, "control", "VM creation in progress".into()));
            continue;
        }
        match eligible(h).and_then(|_| ctx.host(name)) {
            Ok(_) => hosts.push(name),
            Err(e) => rejected.push(reject(name, "registry", e)),
        }
    }
    let vm = body.field("name")?;
    hosts.sort_unstable_by_key(|host| (tie(vm, host), *host));
    // Bound a stalled peer's share of the deadline. Leave time for
    // detailed reads, reconfirmation and the single submission.
    let budget = end.saturating_duration_since(Instant::now()) / 3;
    let per_host = budget / hosts.len().div_ceil(WORKERS).max(1) as u32;
    let until = Instant::now() + budget;
    let scores = parallel(&hosts, |name| {
        let mut api = target(ctx, name, &view, until.min(Instant::now() + per_host))?;
        if api.host.at("client").text("role") != "admin" {
            return Err("administrator role required".into());
        }
        if api.host.text("arch") != "x86_64" {
            return Err("no VM backend for this architecture".into());
        }
        let v = api.call("vm", "capacity", &quick, "read")?;
        score(&v, false, budgets.get(*name))
    });
    let probes = hosts.len();
    let mut ranked = Vec::new();
    for (name, result) in hosts.into_iter().zip(scores) {
        match result {
            Ok(s) => ranked.push((name, s)),
            Err(e) => rejected.push(reject(name, "compute", e)),
        }
    }
    // Both passes preserve the VM-specific tie break despite completion order.
    ranked.sort_by(|a, b| order(&a.1, &b.1, pack));
    let mut checked = 0;
    for batch in ranked.chunks(SHORTLIST) {
        let until = Instant::now() + end.saturating_duration_since(Instant::now()) / 2;
        let results = parallel(batch, |(name, _)| {
            detail(ctx, &view, name, &full, until, budgets.get(*name))
        });
        let mut fits = Vec::new();
        checked += batch.len();
        for ((name, _), result) in batch.iter().zip(results) {
            match result {
                Ok(fit) => fits.push(fit),
                Err(e) => rejected.push(reject(name, "detail", e)),
            }
        }
        fits.sort_by(|a, b| order(&a.1, &b.1, pack));
        if fits.is_empty() {
            continue;
        }
        let (mut owner, _, capacity) = fits.remove(0);
        drop(fits);
        // Keep the checked TLS session. A new registry view can invalidate
        // the decision even when all resource checks passed.
        owner.io.get_mut().sock.until = end;
        let (_, now) = registry(ctx, opts.via.as_deref(), end)?;
        let current = member(&now, &owner.name)?;
        eligible(current)?;
        if current.at("node") != member(&view, &owner.name)?.at("node") {
            return Err("placement target changed membership".into());
        }
        inventory::verify(&mut owner, &now)?;
        let plan = obj!(
            "node"=>string(&owner.name), "provider"=>string("vm"), "method"=>string("create"),
            "policy"=>string(policy), "revision"=>now.at("applied").clone(),
            "computeProbes"=>V::Int(probes as i128), "computeFits"=>V::Int(ranked.len() as i128),
            "detailedChecks"=>V::Int(checked as i128),
            "reserved_cpus"=>budgets.get(&owner.name).map_or(V::Int(0),|r|r.at("reserved_cpus").clone()),
            "reserved_mib"=>budgets.get(&owner.name).map_or(V::Int(0),|r|r.at("reserved_mib").clone()),
            "capacity_revision"=>budgets.get(&owner.name).map_or(V::Int(0),|r|r.at("modified").clone()),
            "capacity"=>capacity, "rejected"=>V::List(rejected)
        );
        return Ok((owner, plan));
    }
    if opts.dry {
        let report = obj!(
            "node"=>V::Null, "policy"=>string(policy), "revision"=>view.at("applied").clone(),
            "computeProbes"=>V::Int(probes as i128), "computeFits"=>V::Int(ranked.len() as i128),
            "detailedChecks"=>V::Int(checked as i128), "rejected"=>V::List(rejected)
        );
        println!("{}", report.json());
        return Err(Error(1, "no suitable host".into()));
    }
    let reasons = rejected
        .iter()
        .map(|r| {
            format!(
                "{} ({}): {}",
                r.text("node"),
                r.text("stage"),
                r.text("reason")
            )
        })
        .collect::<Vec<_>>();
    Err(Error(
        1,
        format!("no suitable host\n{}", reasons.join("\n")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stopped_and_resident() {
        let held = obj!("reserved_cpus"=>V::Int(4),"reserved_mib"=>V::Int(4096));
        let sample = |cpu, ram| {
            obj!("cpus"=>V::Int(8),"available_cpus"=>V::Int(5),
            "assigned_vcpus"=>V::Int(3),"required_cpus"=>V::Int(3),"free_bytes"=>V::Int(5120<<20),
            "required_bytes"=>V::Int(3072<<20),"memory_bytes"=>V::Int(8192<<20),
            "resident_cpus"=>V::Int(cpu),"resident_mib"=>V::Int(ram),
            "vms_max"=>V::Int(32),"vms_listed"=>V::Int(2))
        };
        assert!(score(&sample(4, 0), false, Some(&held)).is_err());
        assert!(score(&sample(0, 4096), false, Some(&held)).is_err());
        assert!(score(&sample(3, 3072), false, Some(&held)).is_ok());
    }
    #[test]
    fn checked_math() {
        assert_eq!(remaining(u64::MAX, 1, u64::MAX, "x").unwrap(), 999999);
        for (f, n, t) in [(0, 1, 1), (1, 0, 1), (1, 2, 2), (2, 1, 1), (0, 0, 0)] {
            assert!(remaining(f, n, t, "x").is_err())
        }
    }
    #[test]
    fn mount_boundary() {
        let mounts = obj!("mounts"=>V::List(vec![
            obj!("path"=>string("/"),"read_only"=>V::Bool(true)),
            obj!("path"=>string("/vms"),"read_only"=>V::Bool(false)),
            obj!("path"=>string("/vms/reserved"),"read_only"=>V::Bool(true)),
        ]));
        assert!(writable(&mounts, "/vms/web").is_ok());
        assert!(writable(&mounts, "/vms-old/web").is_err());
        assert!(writable(&mounts, "/vms/reserved").is_err());
    }
}
