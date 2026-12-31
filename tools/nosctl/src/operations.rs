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

pub struct Record {
    pub data: V,
    journal: Journal,
    controller_epoch: Option<u64>,
}

impl Record {
    pub fn observing(&self) -> bool {
        self.controller_epoch.is_some()
    }

    fn open(ctx: &Context, id: u64, plan: Option<V>) -> Result<Self> {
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
                None => parse(&fs::read(&path)?, &LIMIT)?,
            };
            (data, Journal::Local { path, _lock: lock })
        } else {
            // The compare on the previous modification revision is the
            // cross-workstation guard. No local file or lock is required.
            let (data, revision) = match fresh {
                Some(new) => (new, 0),
                None => database::checkpoint(ctx, id)?,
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
        Ok(Self {
            data,
            journal,
            controller_epoch: None,
        })
    }
    pub fn new(ctx: &Context, plan: V) -> Result<Self> {
        let id = ticket()?;
        let mut r = Self::open(ctx, id, Some(plan))?;
        r.save()?;
        eprintln!("operation {id} (nosctl operation resume {id})");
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
                if let Some(epoch) = self.controller_epoch {
                    params.put("controller_epoch", V::Int(epoch.into()))?;
                }
                let result = match api.call("rdb", "checkpoint", &params, "action") {
                    Ok(v) => v,
                    Err(e) if self.data.at("complete") == &V::Bool(true) => {
                        // A worker or the panel can observe the same terminal job first.
                        let id = groups::uint(&self.data, "id")?;
                        if let Ok((other, _)) = database::checkpoint(ctx, id) {
                            if self.data.as_object().is_some_and(|fields| {
                                fields.iter().all(|(k, v)| other.get(k) == Some(v))
                            }) {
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
            if self.controller_epoch.is_some() {
                return Err("unattended submission refused".into());
            }
            commands::ready(api, "vm", method, "job")?;
            self.mark(&start, pin)?;
            let submission = match api.call("vm", method, body, "job") {
                Err(e) if e.0 == 1 && step == "run" && e.1.starts_with("HTTP 4") => {
                    self.data.put("outcome", string("refused"))?;
                    self.finish()?;
                    return Err(e);
                }
                r => r?,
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
        api.follow_checked(id, Some(("vm", method)), self.controller_epoch.is_some())
    }
}
/// Track a regular VM job using only its name, owner and boot-scoped
/// handle. Job bodies can contain credentials and never enter RDB.
pub fn submit(ctx: &Context, api: &mut Api, method: &str, body: &V, wait: bool) -> Result<V> {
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
    if let Some(rev) = budget {
        plan.put("capacity_revision", rev.clone())?;
    }
    let mut r = Record::new(ctx, plan)?;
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
pub fn observe(ctx: &Context, o: &Options, id: u64, epoch: u64) -> Result<Observation> {
    let mut r = Record::open(ctx, id, None)?;
    if r.data.get("complete").is_some() {
        return Ok(Observation::AlreadyComplete);
    }
    r.controller_epoch = Some(epoch);
    let p = r.data.at("plan").clone();
    let result = match p.field("kind")? {
        "job" if r.data.get("job-run").is_some() || r.data.get("outcome").is_some() => {
            resume_job(ctx, o, &mut r, &p)
        }
        "image" if r.data.get("job-import").is_some() => image::resume(ctx, o, &mut r, &p),
        "migrate" if r.data.get("sent-move").is_some() => migration::run(ctx, o, &mut r, &p),
        "apply" if r.data.get("accepted").is_some() => reconcile::run(ctx, o, &mut r, &p),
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
    a.done()?;
    let mut r = Record::open(ctx, id, None)?;
    if verb == "get" {
        return commands::show(r.data);
    }
    if verb != "resume" {
        return Err("expected list|get|resume".into());
    }
    if r.data.get("complete").is_some() {
        return commands::show(r.data);
    }
    let plan = r.data.at("plan").clone();
    let result = match plan.field("kind")? {
        "job" => resume_job(ctx, o, &mut r, &plan)?,
        "migrate" => migration::run(ctx, o, &mut r, &plan)?,
        "drain" | "remove" => drain::run(ctx, o, &mut r, &plan)?,
        "apply" => reconcile::run(ctx, o, &mut r, &plan)?,
        "image" | "image_delete" => image::resume(ctx, o, &mut r, &plan)?,
        _ => return Err("unknown operation".into()),
    };
    commands::show(result)
}
