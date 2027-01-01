//! Bound the work to one improving move. Rank using admitted CPU and
//! memory, then require a fresh migration preflight for the actual pair.
use super::*;
use config::Context;
use groups::uint;
use inventory::{parallel, registry, target, Inventory};
use std::cmp::Reverse;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
struct Host {
    cpu: u64,
    busy: u64,
    ram: u64,
    used: u64,
    assigned: u64,
    slots: u64,
    maintenance: bool,
}
fn percent(used: u64, total: u64) -> u64 {
    ((u128::from(used) * 100) / u128::from(total)).min(100) as u64
}
impl Host {
    fn pressure(&self) -> u64 {
        percent(self.busy, self.cpu).max(percent(self.used, self.ram))
    }
    fn gain(&self, other: &Self, cpu: u64, mem: u64) -> Option<u64> {
        if self.maintenance
            || other.maintenance
            || other.slots == 0
            || cpu == 0
            || mem == 0
            || other.busy.checked_add(cpu)? > other.cpu
            || other.used.checked_add(mem)? > other.ram
        {
            return None;
        }
        let src = Self {
            busy: self.busy.checked_sub(cpu)?,
            used: self.used.checked_sub(mem)?,
            ..*self
        };
        let dst = Self {
            busy: other.busy + cpu,
            used: other.used + mem,
            ..*other
        };
        // Avoid churn when the transfer would simply invert the imbalance.
        self.pressure()
            .checked_sub(src.pressure().max(dst.pressure()))
    }
}

fn samples(ctx: &Context, view: &V, end: Instant) -> Result<BTreeMap<String, Host>> {
    let (caps, busy) = if ctx.control.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let mut db = database::control(ctx)?;
        let base = database::params(ctx);
        (
            database::scan(&mut db, &base, "capacity/")?,
            database::scan(&mut db, &base, "reservations/node/")?,
        )
    };
    let mut probe = obj!("cpus"=>V::Int(1),"memory_mib"=>V::Int(64));
    if !ctx.control.is_empty() {
        probe.put("budget_group", string(&ctx.control))?;
    }
    parallel(view.list("hosts")?, |h| {
        let name = h.field("name")?;
        let mut api = target(ctx, name, view, end)?;
        let v = api.call("vm", "capacity", &probe, "read")?;
        let total = uint(&v, "cpus")?;
        let ram = uint(&v, "memory_bytes")? >> 20;
        if total == 0 || ram == 0 {
            return Err("empty host capacity".into());
        }
        let assigned = uint(&v, "assigned_vcpus")?;
        let mut cpu = total
            .saturating_sub(uint(&v, "available_cpus")?)
            .max(assigned);
        let mut used = ram.saturating_sub(uint(&v, "free_bytes")? >> 20);
        if let Some(b) = caps
            .iter()
            .find(|r| r.text("key").strip_prefix("capacity/") == Some(name))
        {
            cpu = cpu.saturating_add(
                uint(b, "reserved_cpus")?.saturating_sub(uint(&v, "resident_cpus")?),
            );
            used = used
                .saturating_add(uint(b, "reserved_mib")?.saturating_sub(uint(&v, "resident_mib")?));
        }
        let maintenance = h.at("maintenance") != &V::Bool(false)
            || !matches!(h.text("vote"), "voter" | "learner")
            || busy
                .iter()
                .any(|r| r.text("key").strip_prefix("reservations/node/") == Some(name));
        let slots = uint(&v, "vms_max")?.saturating_sub(uint(&v, "vms_listed")?);
        Ok((
            name.to_owned(),
            Host {
                cpu: total,
                busy: cpu,
                assigned,
                ram,
                used,
                maintenance,
                slots,
            },
        ))
    })
    .into_iter()
    .collect()
}
fn report(ctx: &Context, o: &Options) -> Result<()> {
    let end = o.deadline();
    let (_, view) = registry(ctx, o.via.as_deref(), end)?;
    let rows = samples(ctx, &view, end)?;
    if o.format != "json" {
        println!(
            "{:16} {:>12} {:>8} {:>7} {:>18} {:>7} {:>7} {:>7}",
            "HOST", "CPU USED/MAX", "VCPUS", "CPU %", "RAM MiB USED/MAX", "RAM %", "SLOTS", "HELD"
        );
    }
    let mut items = Vec::new();
    for (name, s) in rows {
        if o.format == "json" {
            items.push(obj!("node"=>string(name),"cpus"=>V::Int(s.cpu.into()),"used_cpus"=>V::Int(s.busy.into()),
                "assigned_vcpus"=>V::Int(s.assigned.into()),"memory_mib"=>V::Int(s.ram.into()),"used_mib"=>V::Int(s.used.into()),
                "slots_free"=>V::Int(s.slots.into()),"held"=>V::Bool(s.maintenance)));
        } else {
            println!(
                "{:16} {:>12} {:>8} {:>7} {:>18} {:>7} {:>7} {:>7}",
                name,
                format!("{}/{}", s.busy, s.cpu),
                s.assigned,
                percent(s.busy, s.cpu),
                format!("{}/{}", s.used, s.ram),
                percent(s.used, s.ram),
                s.slots,
                s.maintenance
            );
        }
    }
    if o.format == "json" {
        commands::show(obj!("items"=>V::List(items)))?;
    }
    Ok(())
}

fn choose(ctx: &Context, o: &Options, min: u64, auto: bool) -> Result<Option<(u64, V)>> {
    let end = o.deadline();
    let all = inventory::scan(ctx, o, Inventory::Vms, end)?;
    if !all.complete() || all.view.at("stable") != &V::Bool(true) {
        return Err(Error(
            3,
            "need complete VM inventory and stable registry".into(),
        ));
    }
    let hosts = samples(ctx, &all.view, end)?;
    let base = database::params(ctx);
    let mut db = database::control(ctx)?;
    if !database::scan(&mut db, &base, "moving/")?.is_empty() {
        return Err("finish the active migration before rebalancing".into());
    }
    let mut managed = BTreeMap::new();
    for row in database::scan(&mut db, &base, "resources/vm/")? {
        let doc = managed::document(ctx, &row)?;
        managed.insert(doc.field("name")?.to_owned(), doc);
    }
    let mut ranked = Vec::new();
    for vm in &all.rows {
        if vm.text("state") != "running"
            || vm.at("folder") != &V::Bool(true)
            || vm.at("protected") != &V::Bool(false)
            || vm.text("uuid").is_empty()
        {
            continue;
        }
        let from = vm.field("owner")?;
        let name = vm.field("name")?;
        let uuid = vm.field("uuid")?;
        let Some(src) = hosts.get(from) else { continue };
        if let Some(d) = managed.get(name) {
            if d.text("host") != from
                || d.text("uuid") != uuid
                || d.text("restart") == "anywhere"
                || (auto && d.at("recipe").text("placement") != "spread")
            {
                continue;
            }
        } else if auto {
            continue;
        }
        for (to, dst) in &hosts {
            if to == from {
                continue;
            }
            if let Some(g) = src
                .gain(dst, uint(vm, "cpus")?, uint(vm, "memory_mib")?)
                .filter(|g| *g >= min)
            {
                ranked.push((Reverse(g), name, uuid, from, to));
            }
        }
    }
    ranked.sort_unstable();
    for (Reverse(gain), name, uuid, from, to) in ranked.into_iter().take(8) {
        let body = obj!("name"=>string(name),"host"=>string(to),"expected_uuid"=>string(uuid));
        match migration::plan(ctx, &all.view, from, body, end) {
            Ok(m) if !auto || m.get("managed").is_some() => return Ok(Some((gain, m))),
            Ok(_) => continue,
            Err(e) => eprintln!("{name} to {to} blocked ({})", e.1),
        }
    }
    Ok(None)
}
fn submit(ctx: &Context, o: &Options, p: &V, epoch: Option<u64>) -> Result<V> {
    let mut journal = p.clone();
    if let Some(epoch) = epoch {
        journal.put("balance_epoch", V::Int(epoch.into()))?;
    }
    let mut r = operations::Record::new(ctx, journal)?;
    migration::run(ctx, o, &mut r, p)
}

pub fn automatic(ctx: &Context, o: &Options, epoch: u64) -> Result<V> {
    let Some((_, p)) = choose(ctx, o, 10, true)? else {
        return Ok(V::Null);
    };
    submit(ctx, o, &p, Some(epoch))?;
    Ok(p.at("params").clone())
}

pub fn command(ctx: &Context, o: &Options, cmd: &str, mut a: Args) -> Result<()> {
    a.pop()?;
    if ctx.direct || o.node.is_some() || o.wait == Some(false) {
        return Err("select a cluster context".into());
    }
    if cmd == "node" {
        a.done()?;
        if o.dry || o.wait.is_some() {
            return Err("capacity is read-only".into());
        }
        return report(ctx, o);
    }
    if ctx.control.is_empty() {
        return Err("balance requires a bound control database".into());
    }
    let min = number(&a.opt("--min-gain")?.unwrap_or_else(|| "10".into()))?;
    if !(1..=100).contains(&min) {
        return Err("min-gain must be 1..100".into());
    }
    let expected = a.opt("--confirm")?;
    a.done()?;
    if o.dry && expected.is_some() {
        return Err("choose --dry-run or --confirm UUID".into());
    }
    let Some((gain, p)) = choose(ctx, o, min, false)? else {
        if expected.is_some() {
            return Err("no longer a suitable move".into());
        }
        return commands::show(obj!("move"=>V::Null));
    };
    if let Some(uuid) = expected {
        if uuid != p.at("params").field("expected_uuid")? {
            return Err("candidate changed, review a new plan".into());
        }
        return commands::show(submit(ctx, o, &p, None)?);
    }
    commands::show(obj!("gain_points"=>V::Int(gain.into()),"move"=>p))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_real_improvement() {
        let src = Host {
            cpu: 32,
            busy: 24,
            assigned: 24,
            ram: 128,
            used: 96,
            slots: 5,
            maintenance: false,
        };
        let dst = Host {
            busy: 8,
            used: 32,
            ..src
        };
        assert_eq!(src.gain(&dst, 4, 16), Some(13));
        assert_eq!(src.gain(&dst, 16, 64), Some(0));
        assert_eq!(src.gain(&dst, 20, 80), None);
        assert_eq!(
            src.gain(
                &Host {
                    maintenance: true,
                    ..dst
                },
                4,
                16
            ),
            None
        );
        assert_eq!(src.gain(&Host { slots: 0, ..dst }, 4, 16), None);
        assert_eq!(src.gain(&dst, 1, 1), Some(1));
    }
}
