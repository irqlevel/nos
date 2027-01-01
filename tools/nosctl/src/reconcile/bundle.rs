//! Each resource commits separately in dependency order.
//! Reopen the same inputs on resume. Never replay a completed edit or prune.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const MAX_FILES: usize = 32;

struct Entry {
    file: String,
    spec: Manifest,
    needs: BTreeSet<usize>,
    lane: String,
}

struct Bundle {
    entries: Vec<Entry>,
    digest: String,
    order: Vec<usize>,
}

fn digest(bytes: &[u8]) -> String {
    codec::hex(&web::x509::sha256(bytes))
}

fn lane(m: &Manifest) -> String {
    match m.kind.as_str() {
        "VNet" | "VNetFirewall" | "VNetPort" => "vnet".into(),
        "NBSVolume" => "nbs".into(),
        "VirtualMachine" | "ManagedVM" => "managed".into(),
        _ => format!("host/{}", m.host.as_deref().unwrap_or(&m.name)),
    }
}

fn identities(m: &Manifest) -> Result<Vec<String>> {
    let owner = m.host_id.as_deref().or(m.group_id.as_deref()).unwrap_or("");
    let mut keys = vec![format!("{}/{owner}/{}", m.kind, m.name)];
    match m.kind.as_str() {
        "VirtualMachine" | "ManagedVM" => keys.push(format!("power/{}", m.name)),
        "TCPForward" => {
            keys[0] = format!("TCPForward/{owner}/{}", m.port.ok_or("missing TCP port")?)
        }
        "VMSettings" => keys.push(format!(
            "vm-uuid/{owner}/{}",
            m.uuid.as_deref().ok_or("missing VM UUID")?
        )),
        "NBSVolume" | "VNetFirewall" => keys.push(format!(
            "number/{}/{owner}/{}",
            m.kind,
            m.id.ok_or("missing resource ID")?
        )),
        "VNetPort" => {
            if let Some(ip) = &m.public_ip {
                keys.push(format!("address/{owner}/{ip}"));
            }
        }
        _ => {}
    }
    Ok(keys)
}

fn follows(m: &Manifest, other: &Manifest) -> bool {
    match (m.kind.as_str(), other.kind.as_str()) {
        ("VNetPort", "VNet") => true,
        ("VNetPort", "VNetFirewall") => m.group_id == other.group_id && m.firewall_id == other.id,
        ("ManagedVM", "VNetPort") => m.uuid == other.uuid,
        ("TCPForward", "VMSettings") => m.host_id == other.host_id && m.uuid == other.uuid,
        ("NBSVolume", "NBSVolume") => {
            m.expected_mib == Some(0)
                && other.expected_mib == Some(0)
                && m.group_id == other.group_id
                && m.id > other.id
        }
        _ => false,
    }
}

fn read_file(path: &Path) -> Result<String> {
    let f: File = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err("expected a regular manifest file".into());
    }
    let mut text = String::new();
    f.take(16385).read_to_string(&mut text)?;
    Ok(text)
}

fn load(dir: &Path) -> Result<Bundle> {
    if !dir.symlink_metadata()?.is_dir() {
        return Err("expected a manifest directory".into());
    }
    let mut files = BTreeMap::new();
    for file in dir.read_dir()? {
        let file = file?;
        if file.path().extension().is_none_or(|v| v != "toml") {
            continue;
        }
        let name = file
            .file_name()
            .into_string()
            .map_err(|_| "invalid filename")?;
        if label(&name)?.len() > 64 || !file.file_type()?.is_file() {
            return Err(format!("invalid bundle entry {name}").into());
        }
        if files.len() >= MAX_FILES {
            return Err("at most 32 manifests in a directory".into());
        }
        let text = read_file(&file.path())?;
        let spec = manifest(&text).map_err(|e| Error(e.0, format!("{name}: {}", e.1)))?;
        files.insert(name, (text, spec));
    }
    if files.is_empty() {
        return Err("no TOML manifests in directory".into());
    }
    let ids: BTreeMap<_, _> = files
        .keys()
        .cloned()
        .enumerate()
        .map(|(i, k)| (k, i))
        .collect();
    let mut data = vec![];
    let mut seen = BTreeMap::new();
    let mut entries = vec![];
    for (file, (text, spec)) in files {
        for key in identities(&spec)? {
            if let Some(prior) = seen.insert(key, file.clone()) {
                return Err(format!("duplicate resource in {prior} and {file}").into());
            }
        }
        for item in [&file, &text] {
            data.extend_from_slice(&(item.len() as u32).to_le_bytes());
            data.extend_from_slice(item.as_bytes());
        }
        let mut needs = BTreeSet::new();
        for name in spec.depends_on.iter().flatten() {
            let i = *ids
                .get(name)
                .ok_or_else(|| format!("{file} needs missing {name}"))?;
            if !needs.insert(i) {
                return Err(format!("duplicate dependency {name}").into());
            }
        }
        entries.push(Entry {
            file,
            lane: lane(&spec),
            spec,
            needs,
        });
    }
    for i in 0..entries.len() {
        for j in 0..entries.len() {
            if follows(&entries[i].spec, &entries[j].spec) {
                entries[i].needs.insert(j);
            }
        }
    }
    let mut order = Vec::new();
    let mut done = BTreeSet::new();
    while order.len() < entries.len() {
        let next = (0..entries.len())
            .find(|i| !done.contains(i) && entries[*i].needs.is_subset(&done))
            .ok_or("cyclic manifest dependencies")?;
        order.push(next);
        done.insert(next);
    }
    Ok(Bundle {
        entries,
        digest: digest(&data),
        order,
    })
}

fn child_id(r: &Record, i: usize) -> Result<(u64, u64)> {
    let child = r
        .data
        .at("plan")
        .list("children")?
        .get(i)
        .and_then(V::as_u64)
        .ok_or("missing bundle child ID")?;
    Ok((uint(&r.data, "id")?, child))
}

// A host can commit and lose the reply before the directory has a receipt.
// Only the exact transition from the child's saved table revision may
// advance the precondition of a dependent port. The child handler verifies
// the resource again before the dependent step is allowed to run.
fn recovered_table(plan: &V, preview: &V) -> Option<u64> {
    let params = plan.at("params");
    let (start, current) = match plan.text("kind") {
        "apply" if plan.text("action") == "create" && preview.text("action") == "unchanged" => {
            (params.at("revision"), preview.at("params").at("revision"))
        }
        "firewall_apply" if preview.at("change") == &V::Bool(false) => (
            params.at("table_revision"),
            preview.at("current").at("table_revision"),
        ),
        "port_apply" if preview.at("change") == &V::Bool(false) => {
            (params.at("revision"), preview.at("current").at("revision"))
        }
        _ => return None,
    };
    let next = start.as_u64()?.checked_add(1)?;
    (current.as_u64() == Some(next)).then_some(next)
}

fn preflight(
    ctx: &Context,
    o: &Options,
    b: &Bundle,
    prior: &[V],
    resume: Option<&Record>,
) -> Result<(Vec<V>, String)> {
    let mut plans = vec![V::Null; b.entries.len()];
    let mut identities = vec![];
    let dry = Options {
        dry: true,
        wait: None,
        ..o.clone()
    };
    let mut allocations = 0;
    let mut advances = table_changes(prior);
    let mut subnets = vec![];
    for &i in &b.order {
        let e = &b.entries[i];
        let mut m = e.spec.clone();
        m.earlier_allocations = allocations;
        if let Some(rev) = m.revision.as_mut().filter(|_| m.kind == "VNetPort") {
            *rev = rev
                .checked_add(advances)
                .ok_or("table revision exhausted")?;
        }
        let mut p = execute(ctx, &dry, "preflight", m, false, None)
            .map_err(|err| Error(err.0, format!("{}: {}", e.file, err.1)))?;
        if p.at("blocked") == &V::Bool(true) {
            return Err(Error(
                1,
                format!("{} is blocked ({})", e.file, p.text("action")),
            ));
        }
        if e.spec.kind == "NBSVolume" && p.text("action") == "create" {
            allocations += 1;
        }
        if e.spec.kind == "VNet" {
            let net = subnet(p.at("params").field("subnet")?)?;
            if subnets.iter().any(|other| vnetmeta::overlap(*other, net)) {
                return Err(format!("overlapping network in {}", e.file).into());
            }
            subnets.push(net);
        }
        // Keep discovered identities stable even for kinds without a
        // host ID or group UUID in their file.
        let endpoint = match e.spec.kind.as_str() {
            "NodeSettings" => {
                identities.push(string(p.field("boot_id")?));
                p.field("host_id")?
            }
            "ManagedVM" => p.field("owner")?,
            "VNet" => p.at("params").field("group_id")?,
            _ => "",
        };
        identities.push(string(endpoint));
        if prior.get(i).is_some_and(done) && p.at("change") != &V::Bool(false) {
            return Err(format!("completed resource {} changed, review a new plan", e.file).into());
        }
        if let Some(record) = resume.filter(|_| e.lane == "vnet" && !prior.get(i).is_some_and(done))
        {
            let (parent, id) = child_id(record, i)?;
            if let Some(child) = Record::child(ctx, parent, id)? {
                if let Some(rev) = recovered_table(child.data.at("plan"), &p) {
                    p.put("recovered_revision", V::Int(rev.into()))?;
                    advances += 1;
                }
            }
        }
        if let Some(record) = resume.filter(|_| p.at("change") == &V::Bool(true)) {
            let expected = record
                .data
                .at("plan")
                .list("guards")?
                .get(i)
                .ok_or("missing bundle guard")?;
            if expected != guard(e, &p) {
                return Err(format!("{} changed since the first attempt", e.file).into());
            }
        }
        plans[i] = p;
    }
    Ok((plans, digest(V::List(identities).json().as_bytes())))
}

// These two providers hold their own decisions. Keep the original
// preconditions even if the CLI never received the first response.
fn guard<'a>(e: &Entry, plan: &'a V) -> &'a V {
    match e.spec.kind.as_str() {
        "NodeSettings" => plan.at("current"),
        "ManagedVM" | "VirtualMachine" => plan.at("revision"),
        _ => &V::Null,
    }
}

fn done(step: &V) -> bool {
    matches!(step.text("state"), "applied" | "unchanged")
}

fn table_changes(steps: &[V]) -> u64 {
    steps
        .iter()
        .filter(|s| done(s) && s.at("table_change") == &V::Bool(true))
        .count() as u64
}

fn step(e: &Entry, state: &str) -> V {
    obj!("file"=>string(&e.file),"state"=>string(state))
}

// Shared checkpoints only append evidence. A failed or blocked attempt
// remains visible even after a later explicit resume succeeds.
fn checkpoint(r: &mut Record, steps: &[V]) -> Result<()> {
    for (i, s) in steps.iter().enumerate() {
        let (key, value) = match s.text("state") {
            "pending" => continue,
            "blocked" => (format!("blocked-{i}"), V::Bool(true)),
            "failed" => (format!("failed-{i}"), s.at("exit").clone()),
            "applied" | "unchanged" => {
                let mut receipt = obj!("state"=>s.at("state").clone());
                if let Some(flag) = s.get("table_change") {
                    receipt.put("table_change", flag.clone())?;
                }
                (format!("done-{i}"), receipt)
            }
            _ => return Err("invalid bundle step".into()),
        };
        if r.data.get(&key).is_none() {
            r.mark(&key, value)?;
        }
    }
    Ok(())
}

pub(crate) fn items(data: &V) -> Result<Vec<V>> {
    data.at("plan")
        .list("files")?
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let mut row = obj!("file"=>f.clone());
            if let Some(s) = data.get(&format!("done-{i}")) {
                if !done(s) {
                    return Err("invalid bundle receipt".into());
                }
                row.put("state", s.at("state").clone())?;
                if let Some(flag) = s.get("table_change") {
                    row.put("table_change", flag.clone())?;
                }
            } else if let Some(exit) = data.get(&format!("failed-{i}")) {
                row.put("state", string("failed"))?;
                row.put("exit", exit.clone())?;
            } else {
                let blocked = data.get(&format!("blocked-{i}")).is_some();
                row.put("state", string(if blocked { "blocked" } else { "pending" }))?;
            }
            Ok(row)
        })
        .collect()
}

fn apply(
    ctx: &Context,
    o: &Options,
    b: &Bundle,
    plans: &[V],
    r: &mut Record,
    prior: &[V],
) -> Result<()> {
    let mut steps = Vec::new();
    for (i, e) in b.entries.iter().enumerate() {
        steps.push(match prior.get(i) {
            Some(s) if done(s) => s.clone(),
            _ => step(e, "pending"),
        });
    }
    let mut new_table_changes = 0;
    let mut errors = vec![];
    let mut remaining: BTreeSet<_> = (0..steps.len()).filter(|i| !done(&steps[*i])).collect();
    while !remaining.is_empty() {
        // Serialize edits of a shared table or host. Across independent
        // owners use at most two workers, selected in topological order.
        let mut batch = vec![];
        let mut lanes = BTreeSet::new();
        for &i in &b.order {
            if !remaining.contains(&i) {
                continue;
            }
            let e = &b.entries[i];
            if e.needs.iter().any(|j| remaining.contains(j)) {
                continue;
            }
            if e.needs.iter().any(|j| !done(&steps[*j])) {
                steps[i] = step(e, "blocked");
                remaining.remove(&i);
            } else if lanes.insert(&e.lane) {
                batch.push(i);
                if batch.len() == 2 {
                    break;
                }
            }
        }
        let advances = table_changes(&steps);
        let results = parallel(&batch, |&i| {
            let e = &b.entries[i];
            let mut m = e.spec.clone();
            if m.kind == "VNetPort" {
                m.revision = Some(
                    m.revision
                        .ok_or("missing port revision")?
                        .checked_add(advances)
                        .ok_or("port revision exhausted")?,
                );
            }
            let p = &plans[i];
            let (parent, id) = child_id(r, i)?;
            let child =
                if prior.is_empty() || matches!(m.kind.as_str(), "NodeSettings" | "ManagedVM") {
                    None
                } else {
                    Record::child(ctx, parent, id)?
                };
            let changed = child.is_some() || p.at("change") == &V::Bool(true);
            let result = if let Some(mut child) = child {
                if child.data.text("outcome") == "refused" {
                    return Err("resource was refused, review a new plan".into());
                }
                let plan = child.data.at("plan").clone();
                operations::resume_resource(ctx, o, &mut child, &plan)?
            } else {
                let opts = Options {
                    resource: if changed {
                        operations::Resource::Child { parent, id }
                    } else {
                        operations::Resource::Verify
                    },
                    ..o.clone()
                };
                execute(ctx, &opts, "apply", m, false, Some(p))?
            };
            let mut next = step(e, if changed { "applied" } else { "unchanged" });
            // Only account for a VNet table advance proven by this
            // operation. A concurrent edit leaves subsequent CASes stale.
            let table = match e.spec.kind.as_str() {
                "VNet" if p.text("action") == "create" => p.at("params").at("revision").as_u64(),
                "VNetPort" => p.at("current").at("revision").as_u64(),
                "VNetFirewall" => p.at("current").at("table_revision").as_u64(),
                _ => None,
            };
            if let Some(recovered) = p.get("recovered_revision") {
                if result.at("revision") != recovered {
                    return Err("VNet table advanced during recovery, review a new plan".into());
                }
                next.put("table_change", V::Bool(true))?;
            } else if changed
                && table.is_some_and(|t| {
                    t.checked_add(new_table_changes + 1) == result.at("revision").as_u64()
                })
            {
                next.put("table_change", V::Bool(true))?;
            }
            Ok(next)
        });
        for (i, result) in batch.into_iter().zip(results) {
            remaining.remove(&i);
            let e = &b.entries[i];
            steps[i] = match result {
                Ok(s) => {
                    if s.at("table_change") == &V::Bool(true)
                        && plans[i].get("recovered_revision").is_none()
                    {
                        new_table_changes += 1;
                    }
                    s
                }
                Err(err) => {
                    let mut s = step(e, "failed");
                    s.put("exit", V::Int(err.0.into()))?;
                    errors.push(obj!("file"=>string(&e.file),"reason"=>string(err.1)));
                    s
                }
            };
        }
        checkpoint(r, &steps)?;
    }
    let complete = steps.iter().all(done);
    if complete && r.data.get("complete").is_none() {
        r.finish()?;
    }
    commands::show(
        obj!("kind"=>string("Bundle"),"operation"=>r.data.at("id").clone(),
        "complete"=>V::Bool(complete),"items"=>V::List(steps),"errors"=>V::List(errors)),
    )?;
    if !complete {
        return Err(Error(
            4,
            "bundle incomplete, inspect the results and resume with -f DIRECTORY".into(),
        ));
    }
    Ok(())
}

pub(crate) fn command(
    ctx: &Context,
    o: &Options,
    cmd: &str,
    dir: &Path,
    exit: bool,
    resume: Option<&mut Record>,
) -> Result<()> {
    let b = load(dir)?;
    let mut options = o.clone();
    let mut prior = vec![];
    if let Some(record) = resume.as_ref() {
        let plan = record.data.at("plan");
        if plan.field("digest")? != b.digest {
            return Err("bundle inputs changed, review a new plan".into());
        }
        let saved = plan.at("via").field("name")?;
        if o.via.as_deref().is_some_and(|name| name != saved) {
            return Err("different bundle endpoint".into());
        }
        options.via = Some(saved.to_string());
        if plan.at("wait_ready") == &V::Bool(true) {
            options.wait = Some(true);
        }
        prior = items(&record.data)?;
        if prior.len() != b.entries.len()
            || prior
                .iter()
                .zip(&b.entries)
                .any(|(s, e)| s.text("file") != e.file)
        {
            return Err("invalid bundle checkpoint".into());
        }
    }
    let (api, view) = registry(ctx, options.via.as_deref(), o.deadline())?;
    let via = identity(&view, &api.name)?;
    options.via = Some(api.name);
    let (plans, scope) = preflight(ctx, &options, &b, &prior, resume.as_deref())?;
    let change = plans.iter().any(|p| p.at("change") == &V::Bool(true));
    if cmd == "diff" || o.dry {
        let items = b
            .order
            .iter()
            .map(|&i| {
                let e = &b.entries[i];
                let needs = e
                    .needs
                    .iter()
                    .map(|&j| string(&b.entries[j].file))
                    .collect();
                obj!("file"=>string(&e.file),"depends_on"=>V::List(needs),"plan"=>plans[i].clone())
            })
            .collect();
        commands::show(
            obj!("kind"=>string("Bundle"),"change"=>V::Bool(change),"items"=>V::List(items)),
        )?;
        if exit && change {
            return Err(Error(5, "changes pending".into()));
        }
        return Ok(());
    }
    if let Some(r) = resume {
        let p = r.data.at("plan");
        if p.at("via") != &via || p.field("scope")? != scope {
            return Err("bundle targets changed since review".into());
        }
        return apply(ctx, &options, &b, &plans, r, &prior);
    }
    if !change {
        if o.wait == Some(true) {
            options.resource = operations::Resource::Verify;
            for &i in &b.order {
                let e = &b.entries[i];
                execute(
                    ctx,
                    &options,
                    "apply",
                    e.spec.clone(),
                    false,
                    Some(&plans[i]),
                )
                .map_err(|err| Error(err.0, format!("{}: {}", e.file, err.1)))?;
            }
        }
        let steps = b.entries.iter().map(|e| step(e, "unchanged")).collect();
        return commands::show(
            obj!("kind"=>string("Bundle"),"complete"=>V::Bool(true),"items"=>V::List(steps)),
        );
    }
    let guards = b
        .entries
        .iter()
        .zip(&plans)
        .map(|(e, p)| guard(e, p).clone())
        .collect();
    let files = b.entries.iter().map(|e| string(&e.file)).collect();
    let children = b
        .entries
        .iter()
        .map(|_| operations::ticket().map(|n| V::Int(n.into())))
        .collect::<Result<Vec<_>>>()?;
    let plan = obj!("kind"=>string("bundle"),"files"=>V::List(files),"children"=>V::List(children),"guards"=>V::List(guards),"via"=>via,"scope"=>string(scope),
        "digest"=>string(&b.digest),"wait_ready"=>V::Bool(o.wait==Some(true)));
    let mut r = Record::new(ctx, plan)?;
    apply(ctx, &options, &b, &plans, &mut r, &prior)
}
