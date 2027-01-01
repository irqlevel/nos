//! Per-context write-ahead record. Only typed plans and non-secret receipts go here.
//! In particular never persist a provider response, credentials, URL or vm.toml.
use super::*;
use api::Api;
use config::Context;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::PathBuf,
};

const LIMIT: Limits = Limits {
    bytes: 4 * 1024 * 1024,
    values: 200000,
    members: 4096,
    ..Limits::PARAMS
};
pub fn ticket() -> Result<u64> {
    use std::io::Read;
    let mut b = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    // Exactly representable even by management clients using JSON doubles.
    Ok((u64::from_le_bytes(b) & ((1 << 53) - 1)).max(1))
}
fn root(ctx: &Context) -> Result<PathBuf> {
    if ctx.direct || ctx.cluster.is_empty() {
        return Err("select a bound cluster context".into());
    }
    let path = ctx.operations.join(label(&ctx.cluster)?);
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&path)?;
    let m = fs::symlink_metadata(&path)?;
    if !m.is_dir() || m.permissions().mode() & 0o077 != 0 {
        return Err("operations directory must be private".into());
    }
    Ok(path)
}
enum Journal {
    Local { path: PathBuf, _lock: File },
    Shared { context: Context, revision: u64 },
}

#[derive(Clone, Copy)]
pub enum Resource {
    Standalone,
    // Pin each journaled resource to one operation across restarts.
    Child { parent: u64, id: u64 },
    // An unchanged manifest can wait for installation but never write.
    Verify,
}

pub struct Record {
    pub data: V,
    journal: Journal,
    checkpoint_guard: Option<(&'static str, u64)>,
}

impl Record {
    pub fn observing(&self) -> bool {
        self.checkpoint_guard.is_some()
    }

    fn open(ctx: &Context, id: u64, plan: Option<V>) -> Result<Self> {
        Self::lookup(ctx, id, plan)?.ok_or_else(|| "operation not found".into())
    }

    fn lookup(ctx: &Context, id: u64, plan: Option<V>) -> Result<Option<Self>> {
        let fresh = plan
            .map(|plan| obj!("id"=>V::Int(id.into()),"cluster"=>string(&ctx.cluster),"plan"=>plan));
        let (data, journal) = if ctx.control.is_empty() {
            let path = root(ctx)?.join(format!("{id}.json"));
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .write(true)
                .open(path.with_extension("lock"))?;
            lock.try_lock()
                .map_err(|_| Error(1, "another client holds this operation".into()))?;
            let data = match fresh {
                Some(_) if path.try_exists()? => return Err("operation ID collision".into()),
                Some(new) => new,
                None if !path.try_exists()? => return Ok(None),
                None => parse(&fs::read(&path)?, &LIMIT)?,
            };
            (data, Journal::Local { path, _lock: lock })
        } else {
            // The compare on the previous modification revision is the
            // cross-workstation guard. No local file or lock is required.
            let (data, revision) = match fresh {
                Some(new) => (new, 0),
                None => match database::find_checkpoint(ctx, id)? {
                    Some(row) => row,
                    None => return Ok(None),
                },
            };
            (
                data,
                Journal::Shared {
                    context: ctx.clone(),
                    revision,
                },
            )
        };
        if data.field("cluster")? != ctx.cluster || groups::uint(&data, "id")? != id {
            return Err("foreign operation".into());
        }
        Ok(Some(Self {
            data,
            journal,
            checkpoint_guard: None,
        }))
    }

    pub fn child(ctx: &Context, parent: u64, id: u64) -> Result<Option<Self>> {
        if id == parent {
            return Err("invalid bundle operation ID".into());
        }
        let row = Self::lookup(ctx, id, None)?;
        if let Some(record) = &row {
            if groups::uint(record.data.at("plan"), "bundle_id")? != parent {
                return Err("operation belongs to another bundle".into());
            }
        }
        Ok(row)
    }

    pub fn resource(ctx: &Context, o: &Options, mut plan: V) -> Result<Self> {
        match o.resource {
            Resource::Standalone => Self::new(ctx, plan),
            Resource::Child { parent, id } => {
                plan.put("bundle_id", V::Int(parent.into()))?;
                Self::start(ctx, id, plan)
            }
            Resource::Verify => Err("resource changed since preflight".into()),
        }
    }

    pub fn new(ctx: &Context, plan: V) -> Result<Self> {
        Self::start(ctx, ticket()?, plan)
    }

    fn start(ctx: &Context, id: u64, plan: V) -> Result<Self> {
        let directory = if plan.text("kind") == "bundle" {
            " -f DIRECTORY"
        } else {
            ""
        };
        let mut r = Self::open(ctx, id, Some(plan))?;
        r.save()?;
        if r.data.at("plan").get("bundle_id").is_none() {
            eprintln!("operation {id} (nosctl operation resume {id}{directory})");
        }
        Ok(r)
    }
    fn save(&mut self) -> Result<()> {
        let json = self.data.json();
        parse(json.as_bytes(), &LIMIT)?;
        let path = match &mut self.journal {
            Journal::Local { path, .. } => path,
            Journal::Shared {
                context: ctx,
                revision,
            } => {
                if json.len() > 8192 {
                    return Err("operation larger than RDB record limit".into());
                }
                let mut api = database::control(ctx)?;
                let mut params = database::params(ctx);
                params.put("operation", self.data.at("id").clone())?;
                params.put("expected", V::Int((*revision).into()))?;
                params.put("value", string(&json))?;
                if let Some((field, epoch)) = self.checkpoint_guard {
                    params.put(field, V::Int(epoch.into()))?;
                }
                let result = match api.call("rdb", "checkpoint", &params, "action") {
                    Ok(v) => v,
                    Err(e)
                        if self.data.at("complete") == &V::Bool(true)
                            || self.data.get("job-run").is_some() =>
                    {
                        // A worker or the panel can observe the same terminal job first.
                        let id = groups::uint(&self.data, "id")?;
                        if let Ok((other, latest)) = database::checkpoint(ctx, id) {
                            if self.data.as_object().is_some_and(|fields| {
                                fields.iter().all(|(k, v)| other.get(k) == Some(v))
                            }) {
                                *revision = latest;
                                return Ok(());
                            }
                        }
                        return Err(e);
                    }
                    Err(e) => return Err(e),
                };
                if result.at("matched") != &V::Bool(true) || groups::uint(&result, "changed")? == 0
                {
                    return Err("conflicting RDB checkpoint".into());
                }
                *revision = groups::uint(&result, "revision")?;
                return Ok(());
            }
        };
        let tmp = path.with_extension(format!("{}.tmp", ticket()?));
        let mut f = OpenOptions::new()
            .create_new(true)
            .mode(0o600)
            .write(true)
            .open(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        fs::rename(tmp, &*path)?;
        File::open(path.parent().ok_or("missing operations directory")?)?.sync_all()?;
        Ok(())
    }
    pub fn mark(&mut self, key: &str, v: V) -> Result<()> {
        self.data.put(key, v)?;
        self.save()
            .map_err(|e| Error(4, format!("checkpoint failed ({})", e.1)))
    }
    pub fn finish(&mut self) -> Result<()> {
        self.mark("complete", V::Bool(true))
    }
    // The modification revision of sent-run is the order in which the
    // host's reservations were granted. Later checkpoints preserve it.
    fn request(&self, mut body: V) -> Result<V> {
        let Journal::Shared { revision, context } = &self.journal else {
            return Err("create receipt needs a shared operation".into());
        };
        let claim = match self.data.get("claim_rev") {
            Some(v) => v.as_u64().ok_or("invalid claim revision")?,
            None if self.data.get("job-run").is_none() => *revision,
            None => return Err("missing claim revision".into()),
        };
        body.put("operation_id", self.data.at("id").clone())?;
        body.put("claim_rev", V::Int(claim.into()))?;
        body.put("control_group", string(&context.control))?;
        body.put(
            "owner_boot",
            string(self.data.at("sent-run").field("boot")?),
        )?;
        Ok(body)
    }

    pub fn job(
        &mut self,
        api: &mut Api,
        step: &str,
        method: &str,
        body: &V,
        wait: bool,
    ) -> Result<V> {
        let start = format!("sent-{step}");
        let accepted = format!("job-{step}");
        let epoch = commands::boot(api)?;
        let pin = obj!("name"=>string(&api.name),"id"=>string(api.host.field("id")?),"boot"=>string(&epoch));
        let id = if let Some(prior) = self.data.get(&start) {
            if *prior != pin {
                return Err(Error(
                    4,
                    "API host or boot changed, job number cannot be reused".into(),
                ));
            }
            self.data.at(&accepted).as_u64().ok_or_else(|| {
                Error(
                    4,
                    "submission outcome unknown, inspect jobs and resources before retrying".into(),
                )
            })?
        } else {
            if self.checkpoint_guard.is_some() {
                return Err("unattended submission refused".into());
            }
            commands::ready(api, "vm", method, "job")?;
            self.mark(&start, pin)?;
            let submission = if self.data.at("plan").text("dispatch") == "receipt-v1" {
                let args = self.request(body.clone())?;
                let reply = api.call("vmctl", "submit", &args, "action").map_err(|e| {
                    Error(
                        4,
                        format!("check create receipt with operation resume ({})", e.1),
                    )
                })?;
                self.data.put("claim_rev", args.at("claim_rev").clone())?;
                reply
            } else {
                match api.call("vm", method, body, "job") {
                    Err(e) if e.0 == 1 && step == "run" && e.1.starts_with("HTTP 4") => {
                        self.data.put("outcome", string("refused"))?;
                        self.finish()?;
                        return Err(e);
                    }
                    r => r?,
                }
            };
            let id = commands::job_id(&submission)?;
            self.mark(&accepted, V::Int(id.into()))?;
            id
        };
        let handle = format!("{}/{}/{epoch}/{id}", api.name, api.host.field("id")?);
        if !wait {
            return Ok(
                obj!("operation"=>self.data.at("id").clone(),"handle"=>string(handle),"id"=>V::Int(id.into())),
            );
        }
        api.follow_checked(id, Some(("vm", method)), self.checkpoint_guard.is_some())
    }
}
/// Track a regular VM job using only its name, owner and boot-scoped
/// handle. Job bodies can contain credentials and never enter RDB.
pub fn submit(ctx: &Context, api: &mut Api, method: &str, body: &V, wait: bool) -> Result<V> {
    if method == "create" && !ctx.control.is_empty() {
        let row = database::current(
            &mut database::control(ctx)?,
            &database::params(ctx),
            &format!("capacity/{}", api.name),
        )?;
        let mut args = body.clone();
        args.put("budget_group", string(&ctx.control))?;
        let count = |k| match &row {
            Some(r) => groups::uint(r, k).map(|v| V::Int(v.into())),
            None => Ok(V::Int(0)),
        };
        args.put("reserved_cpus", count("reserved_cpus")?)?;
        args.put("reserved_mib", count("reserved_mib")?)?;
        return submit_reserved(ctx, api, method, &args, wait, Some(&count("modified")?));
    }
    submit_reserved(ctx, api, method, body, wait, None)
}

pub fn submit_reserved(
    ctx: &Context,
    api: &mut Api,
    method: &str,
    body: &V,
    wait: bool,
    budget: Option<&V>,
) -> Result<V> {
    if ctx.control.is_empty() {
        return commands::job(api, "vm", method, body, wait, ctx.direct);
    }
    let mut plan = obj!("kind"=>string("job"),"provider"=>string("vm"),"method"=>string(method),
        "host"=>string(&api.name),"resource"=>string(body.text("name")));
    if method == "create" {
        for action in ["submit", "receipt"] {
            commands::ready(api, "vmctl", action, "action")?;
        }
        plan.put("dispatch", string("receipt-v1"))?;
    }
    if let Some(rev) = budget {
        plan.put("capacity_revision", rev.clone())?;
    }
    // A create has no earlier steps to resume. Write the plan, owner
    // and both reservations atomically on the first sent checkpoint.
    let mut r = if method == "create" {
        let id = ticket()?;
        eprintln!("operation {id} (nosctl operation resume {id})");
        Record::open(ctx, id, Some(plan))?
    } else {
        Record::new(ctx, plan)?
    };
    let result = r.job(api, "run", method, body, wait);
    finish_job(&mut r, result, wait)
}

fn finish_job(r: &mut Record, result: Result<V>, wait: bool) -> Result<V> {
    match result {
        Ok(mut v) => {
            if wait {
                r.data.put("outcome", string("ok"))?;
                r.finish()?;
                v.put("operation", r.data.at("id").clone())?;
            }
            Ok(v)
        }
        Err(e) if e.0 == 1 && r.data.get("job-run").is_some() => {
            r.data.put("outcome", string("failed"))?;
            r.finish()?;
            Err(e)
        }
        Err(e) => Err(e),
    }
}

fn recover_create(api: &mut Api, r: &mut Record, p: &V) -> Result<V> {
    let owner = r.data.at("sent-run");
    if owner.field("id")? != api.host.field("id")? || owner.field("name")? != api.name {
        return Err("create owner changed".into());
    }
    let mut args = r.request(obj!("name"=>string(p.field("resource")?)))?;
    // Only an explicit resume may close a missing request. A controller
    // could be observing between the live client's checkpoint and POST.
    args.put(
        "seal",
        V::Bool(!r.observing() && r.data.get("job-run").is_none()),
    )?;
    loop {
        let receipt = api.call("vmctl", "receipt", &args, "action")?;
        let id = groups::uint(&receipt, "id")?;
        let phase = receipt.field("state")?;
        if let Some(prior) = r.data.get("job-run") {
            if prior.as_u64() != Some(id) || id == 0 {
                return Err("create receipt changed".into());
            }
        }
        let outcome = match phase {
            "missing" if id == 0 && r.observing() => {
                return Err(Error(5, "waiting for submission".into()))
            }
            "absent" if id == 0 => "not_submitted",
            "queued" | "running" if id != 0 => {
                if r.observing() {
                    return Err(Error(5, "creation pending".into()));
                }
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            "ok" | "failed" | "interrupted" if id != 0 => phase,
            _ => return Err("invalid create receipt".into()),
        };
        if r.data.get("job-run").is_none() && id != 0 {
            r.data.put("claim_rev", args.at("claim_rev").clone())?;
            r.data.put("job-run", V::Int(id.into()))?;
        }
        r.data.put("outcome", string(outcome))?;
        r.finish()?;
        if matches!(outcome, "failed" | "interrupted") {
            return Err(Error(
                1,
                format!("create {outcome}, inspect VM before retrying"),
            ));
        }
        return Ok(
            obj!("operation"=>r.data.at("id").clone(), "id"=>V::Int(id.into()), "status"=>string(outcome)),
        );
    }
}

// An older owner has no durable job receipts. A different boot of the
// very same owner proves its old worker cannot still be running.
fn resolve(ctx: &Context, o: &Options, r: &mut Record, confirm: &str) -> Result<()> {
    let p = r.data.at("plan");
    if ctx.control.is_empty()
        || p.text("kind") != "job"
        || p.text("provider") != "vm"
        || p.text("method") != "create"
        || p.get("dispatch").is_some()
        || p.field("resource")? != confirm
        || r.data.get("complete").is_some()
    {
        return Err("expected an unfinished legacy create and matching --confirm VM".into());
    }
    let owner = r.data.at("sent-run");
    let end = o.deadline();
    let view = inventory::registry(ctx, o.via.as_deref(), end)?.1;
    let mut api = inventory::target(ctx, p.field("host")?, &view, end)?;
    if owner.field("name")? != api.name
        || owner.field("id")? != api.host.field("id")?
        || owner.field("boot")? == commands::boot(&mut api)?
    {
        return Err("legacy create requires the original owner after reboot".into());
    }
    r.data.put("outcome", string("interrupted"))?;
    r.finish()?;
    eprintln!("inspect {confirm} before retrying, creation may have completed");
    commands::show(r.data.clone())
}

fn resume_job(ctx: &Context, o: &Options, r: &mut Record, p: &V) -> Result<V> {
    if r.data.get("outcome").is_some() {
        r.finish()?;
        return Ok(r.data.clone());
    }
    let end = o.deadline();
    let view = inventory::registry(ctx, o.via.as_deref(), end)?.1;
    let host = p.field("host")?;
    let mut api = inventory::target(ctx, host, &view, end)?;
    if r.data.get("sent-run").is_none() || p.text("provider") != "vm" {
        return Err("job was not submitted, rerun with the original arguments".into());
    }
    if p.text("method") == "create" && p.text("dispatch") == "receipt-v1" {
        return recover_create(&mut api, r, p);
    }
    let result = r.job(&mut api, "run", p.field("method")?, &obj!(), true);
    finish_job(r, result, true)
}

pub enum Observation {
    Pending,
    Finished,
    AlreadyComplete,
}

/// Resume observations only. No path may submit a new external effect.
/// A stale lease cannot write the checkpoint even if it finished reading.
pub fn observe(
    ctx: &Context,
    o: &Options,
    id: u64,
    epoch: u64,
    operations_only: bool,
) -> Result<Observation> {
    let mut r = Record::open(ctx, id, None)?;
    if r.data.get("complete").is_some() {
        return Ok(Observation::AlreadyComplete);
    }
    r.checkpoint_guard = Some((
        if operations_only {
            "observer_epoch"
        } else {
            "controller_epoch"
        },
        epoch,
    ));
    let p = r.data.at("plan").clone();
    let result = match p.field("kind")? {
        "job"
            if r.data.get("job-run").is_some()
                || r.data.get("outcome").is_some()
                || (p.text("dispatch") == "receipt-v1" && r.data.get("sent-run").is_some()) =>
        {
            resume_job(ctx, o, &mut r, &p)
        }
        "image" if r.data.get("job-import").is_some() => image::resume(ctx, o, &mut r, &p),
        "migrate" if p.get("managed").is_none() && r.data.get("sent-move").is_some() => {
            migration::run(ctx, o, &mut r, &p)
        }
        "join" if r.data.get("job-join").is_some() => join::resume(ctx, o, &mut r, &p),
        "apply" if r.data.get("accepted").is_some() => reconcile::run(ctx, o, &mut r, &p),
        "tcp_forward" if r.data.get("accepted").is_some() => {
            reconcile::forward::run(ctx, o, &mut r, &p)
        }
        "host_firewall" if r.data.get("accepted").is_some() => {
            reconcile::local::run(ctx, o, &mut r, &p)
        }
        "firewall_apply" if r.data.get("accepted").is_some() => {
            reconcile::policy::run(ctx, o, &mut r, &p)
        }
        "port_apply" if r.data.get("accepted").is_some() => {
            reconcile::port::run(ctx, o, &mut r, &p)
        }
        "vm_settings" if r.data.get("accepted").is_some() => {
            reconcile::settings::run(ctx, o, &mut r, &p)
        }
        "volume_apply" if r.data.get("accepted").is_some() => {
            reconcile::volume::run(ctx, o, &mut r, &p)
        }
        "image_delete" => image::resume(ctx, o, &mut r, &p),
        "drain" | "remove" => drain::observe(ctx, o, &mut r, &p),
        _ => return Ok(Observation::Pending),
    };
    match result {
        Ok(_) => Ok(Observation::Finished),
        Err(Error(5, _)) => Ok(Observation::Pending),
        Err(Error(1, _)) if r.data.at("complete") == &V::Bool(true) => Ok(Observation::Finished),
        Err(e) => Err(e),
    }
}

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    let verb = a.pop()?;
    if o.node.is_some() || o.dry {
        return Err("use a recorded operation ID".into());
    }
    if verb == "list" {
        a.done()?;
        let mut rows = Vec::new();
        if !ctx.control.is_empty() {
            let mut api = database::control(ctx)?;
            for e in database::scan(&mut api, &database::params(ctx), "operations/")? {
                let v = parse(e.field("value")?.as_bytes(), &Limits::PARAMS)?;
                if v.text("cluster") != ctx.cluster {
                    return Err("foreign operation".into());
                }
                rows.push(obj!("id"=>v.at("id").clone(),"kind"=>v.at("plan").at("kind").clone(),"complete"=>V::Bool(v.get("complete").is_some())));
            }
            return commands::show(obj!("operations"=>V::List(rows)));
        }
        for entry in fs::read_dir(root(ctx)?)? {
            let path = entry?.path();
            if path.extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            let v = parse(&fs::read(&path)?, &LIMIT)?;
            rows.push(obj!("id"=>v.at("id").clone(),"kind"=>v.at("plan").at("kind").clone(),"complete"=>V::Bool(v.get("complete").is_some())));
        }
        return commands::show(obj!("operations"=>V::List(rows)));
    }
    let id = number(&a.pop()?)?;
    if verb == "resolve" {
        let confirm = a.need("--confirm")?;
        a.done()?;
        return resolve(ctx, o, &mut Record::open(ctx, id, None)?, &confirm);
    }
    let directory = if verb == "resume" { a.opt("-f")? } else { None };
    a.done()?;
    let mut r = Record::open(ctx, id, None)?;
    if let Some(path) = directory {
        if r.data.at("plan").text("kind") != "bundle" {
            return Err("-f is for a bundle operation".into());
        }
        return reconcile::bundle::command(
            ctx,
            o,
            "apply",
            std::path::Path::new(&path),
            false,
            Some(&mut r),
        );
    }
    if verb == "get" {
        if r.data.at("plan").text("kind") == "bundle" {
            let items = reconcile::bundle::items(&r.data)?;
            r.data.put("items", V::List(items))?;
        }
        return commands::show(r.data);
    }
    if verb != "resume" {
        return Err("expected list|get|resume|resolve".into());
    }
    let plan = r.data.at("plan").clone();
    if r.data.get("complete").is_some() {
        if o.wait == Some(true) && plan.text("kind") == "join" {
            return commands::show(join::resume(ctx, o, &mut r, &plan)?);
        }
        if o.wait == Some(true) && plan.text("kind") == "tcp_forward" {
            return commands::show(reconcile::forward::run(ctx, o, &mut r, &plan)?);
        }
        if o.wait == Some(true) && plan.text("kind") == "host_firewall" {
            return commands::show(reconcile::local::run(ctx, o, &mut r, &plan)?);
        }
        if o.wait == Some(true) && plan.text("kind") == "firewall_apply" {
            return commands::show(reconcile::policy::run(ctx, o, &mut r, &plan)?);
        }
        if o.wait == Some(true) && plan.text("kind") == "port_apply" {
            return commands::show(reconcile::port::run(ctx, o, &mut r, &plan)?);
        }
        if o.wait == Some(true) && plan.text("kind") == "vm_settings" {
            return commands::show(reconcile::settings::run(ctx, o, &mut r, &plan)?);
        }
        if o.wait == Some(true) && plan.text("kind") == "volume_apply" {
            return commands::show(reconcile::volume::run(ctx, o, &mut r, &plan)?);
        }
        if o.wait == Some(true) && plan.text("kind") == "apply" {
            return commands::show(reconcile::run(ctx, o, &mut r, &plan)?);
        }
        return commands::show(r.data);
    }
    let result = match plan.field("kind")? {
        "bundle" => return Err("resume this bundle with -f DIRECTORY".into()),
        "job" => resume_job(ctx, o, &mut r, &plan)?,
        "migrate" => migration::run(ctx, o, &mut r, &plan)?,
        "evacuate" => drain::evacuate(ctx, o, &mut r, &plan)?,
        "drain" | "remove" => drain::run(ctx, o, &mut r, &plan)?,
        "join" => join::resume(ctx, o, &mut r, &plan)?,
        "image" | "image_delete" => image::resume(ctx, o, &mut r, &plan)?,
        _ => resume_resource(ctx, o, &mut r, &plan)?,
    };
    commands::show(result)
}

pub fn resume_resource(ctx: &Context, o: &Options, r: &mut Record, plan: &V) -> Result<V> {
    match plan.field("kind")? {
        "apply" => reconcile::run(ctx, o, r, plan),
        "tcp_forward" => reconcile::forward::run(ctx, o, r, plan),
        "host_firewall" => reconcile::local::run(ctx, o, r, plan),
        "firewall_apply" => reconcile::policy::run(ctx, o, r, plan),
        "port_apply" => reconcile::port::run(ctx, o, r, plan),
        "vm_settings" => reconcile::settings::run(ctx, o, r, plan),
        "volume_apply" => reconcile::volume::run(ctx, o, r, plan),
        _ => Err("unknown resource operation".into()),
    }
}
