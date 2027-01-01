//! Unattended observation of recorded effects. The queue is disposable.
//! The durable lease epoch fences checkpoint writes, never VM execution.

use super::*;
use api::Api;
use config::Context;
use operations::Observation;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{mpsc, Mutex};

const PREFIX: &str = "operations/";
const TTL: u64 = 30;
const WORK: usize = 16;

struct Claim {
    balance: bool,
    reconcile: bool,
    operations_only: bool,
    owner: String,
    epoch: u64,
    modified: u64,
    renew: Instant,
}

impl Claim {
    fn update(&mut self, ctx: &Context, action: &str) -> Result<()> {
        let mut bounded = ctx.clone();
        bounded.timeout = bounded.timeout.min(Duration::from_secs(TTL / 3));
        let mut api = database::control(&bounded)?;
        let mut p = database::params(ctx);
        p.put(
            "lease",
            string(if self.operations_only {
                "nosctl-observer"
            } else {
                "nosctl-controller"
            }),
        )?;
        p.put("owner", string(&self.owner))?;
        p.put("action", string(action))?;
        if action != "grant" {
            p.put("expected", V::Int(self.modified.into()))?;
        }
        if action != "revoke" {
            p.put("ttl", V::Int(TTL.into()))?;
        }
        let start = Instant::now();
        let reply = api.call("rdb", "lease", &p, "action")?;
        let epoch = groups::uint(&reply, "epoch")?;
        if reply.at("matched") != &V::Bool(true)
            || epoch == 0
            || (self.epoch != 0 && epoch != self.epoch)
        {
            return Err("lost controller lease".into());
        }
        self.epoch = epoch;
        self.modified = groups::uint(&reply, "revision")?;
        self.renew = start + Duration::from_secs(TTL / 3);
        Ok(())
    }
}

// Only this thread renews and revokes. The executor checks the local
// deadline between items. RDB still fences every conditional effect.
pub(crate) struct Election {
    balance: bool,
    reconcile: bool,
    operations_only: bool,
    epoch: u64,
    valid_until: Mutex<Instant>,
}
impl Election {
    pub(crate) fn checked_epoch(&self) -> Result<u64> {
        self.check()?;
        if self.operations_only || !self.reconcile {
            return Err("not a resource controller".into());
        }
        Ok(self.epoch)
    }
    fn check(&self) -> Result<()> {
        if Instant::now() >= *self.valid_until.lock().map_err(|_| "lease thread failed")? {
            return Err("controller lease lost".into());
        }
        Ok(())
    }
}
fn run_elected(
    ctx: &Context,
    o: &Options,
    once: bool,
    agent: Option<&std::path::Path>,
    claim: &mut Claim,
) -> Result<()> {
    let election = Election {
        balance: claim.balance,
        reconcile: claim.reconcile,
        operations_only: claim.operations_only,
        epoch: claim.epoch,
        valid_until: Mutex::new(claim.renew + Duration::from_secs(2 * TTL / 3)),
    };
    let (stop, rx) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let elected = &election;
        let worker = std::thread::Builder::new()
            .name("lease".into())
            .spawn_scoped(scope, move || -> Result<()> {
                loop {
                    let delay = claim.renew.saturating_duration_since(Instant::now());
                    if !matches!(rx.recv_timeout(delay), Err(mpsc::RecvTimeoutError::Timeout)) {
                        return claim.update(ctx, "revoke");
                    }
                    let result = claim.update(ctx, "renew");
                    let mut valid = elected
                        .valid_until
                        .lock()
                        .map_err(|_| "lease lock failed")?;
                    if let Err(e) = result {
                        *valid = Instant::now();
                        return Err(e);
                    }
                    *valid = claim.renew + Duration::from_secs(2 * TTL / 3);
                }
            })?;
        let result = lead(ctx, o, once, &election, agent);
        drop(stop);
        let release = worker.join().map_err(|_| "controller renewal failed")?;
        result.and(release)
    })
}

#[derive(Default)]
struct Report {
    completed: usize,
    errors: usize,
    recovered: usize,
    shard_errors: usize,
    checked: usize,
    blocked: usize,
}

#[derive(Default)]
struct Queue {
    revision: u64,
    pending: BTreeMap<u64, (Instant, u32)>,
}

fn operation(key: &str) -> Result<u64> {
    let id = number(key.strip_prefix(PREFIX).ok_or("invalid operation prefix")?)?;
    if id == 0 || key != format!("{PREFIX}{id}") {
        return Err("invalid operation ID".into());
    }
    Ok(id)
}

impl Queue {
    fn load(api: &mut Api, ctx: &Context) -> Result<Self> {
        let (rows, revision) = database::scan_at(api, &database::params(ctx), PREFIX)?;
        let mut pending = BTreeMap::new();
        let now = Instant::now();
        for row in rows {
            let id = operation(row.field("key")?)?;
            let doc = parse(row.field("value")?.as_bytes(), &Limits::PARAMS)?;
            if doc.text("cluster") != ctx.cluster || groups::uint(&doc, "id")? != id {
                return Err("foreign operation in control database".into());
            }
            if doc.get("complete").is_none() {
                pending.insert(id, (now, 0));
            }
        }
        Ok(Self { revision, pending })
    }

    fn changes(&mut self, api: &mut Api, ctx: &Context) -> Result<bool> {
        api.io.get_mut().sock.until = Instant::now() + ctx.timeout;
        let (page, next, more) =
            database::watch(api, &database::params(ctx), PREFIX, self.revision)?;
        for batch in page.list("batches")? {
            for event in batch.list("changes")? {
                let id = operation(event.field("key")?)?;
                if event.at("deleted") == &V::Bool(true) {
                    self.pending.remove(&id);
                } else {
                    self.pending.insert(id, (Instant::now(), 0));
                }
            }
        }
        self.revision = next;
        Ok(more)
    }

    fn work(
        &mut self,
        ctx: &Context,
        o: &Options,
        claim: &Election,
        once: bool,
        report: &mut Report,
    ) -> Result<()> {
        let now = Instant::now();
        let mut due = BTreeSet::new();
        for (&id, &(at, _)) in &self.pending {
            if at <= now {
                due.insert((at, id));
                if !once && due.len() > WORK {
                    due.pop_last();
                }
            }
        }
        for (_, id) in due {
            claim.check()?;
            match operations::observe(ctx, o, id, claim.epoch, claim.operations_only) {
                Ok(Observation::Pending) => {}
                Ok(state) => {
                    self.pending.remove(&id);
                    if matches!(state, Observation::Finished) {
                        report.completed += 1;
                    }
                    continue;
                }
                Err(e) => {
                    report.errors += 1;
                    eprintln!("operation {id} needs rechecking ({})", e.1);
                }
            }
            if let Some((at, attempt)) = self.pending.get_mut(&id) {
                *attempt = (*attempt + 1).min(6);
                *at = Instant::now() + Duration::from_secs(1 << *attempt);
            }
        }
        Ok(())
    }
}

fn lead(
    ctx: &Context,
    o: &Options,
    once: bool,
    claim: &Election,
    agent: Option<&std::path::Path>,
) -> Result<()> {
    let mut api = database::control(ctx)?;
    let mut queue = Queue::load(&mut api, ctx)?;
    let mut power_due = Instant::now();
    let mut balance_due = Instant::now();
    let mut intents = reconcile::saved::Worker::default();
    let mut cursor = 0;

    loop {
        claim.check()?;
        let mut report = Report::default();
        queue.work(ctx, o, claim, once, &mut report)?;
        if Instant::now() >= power_due {
            let mut db = database::control(ctx)?;
            match shard::recover(ctx, &mut db) {
                Ok((done, errors)) => {
                    report.recovered = done;
                    report.shard_errors = errors;
                }
                Err(e) => {
                    report.shard_errors += 1;
                    eprintln!("transaction recovery deferred ({})", e.1);
                }
            }
            if !claim.operations_only {
                drop(db);
                let mut db = database::control(ctx)?;
                let rows = match database::scan(&mut db, &database::params(ctx), "resources/vm/") {
                    Ok(v) => v,
                    Err(e) => {
                        report.blocked += 1;
                        eprintln!("placement scan failed ({})", e.1);
                        Vec::new()
                    }
                };
                for _ in 0..rows.len().min(if once { usize::MAX } else { WORK }) {
                    claim.check()?;
                    report.checked += 1;
                    if cursor >= rows.len() {
                        cursor = 0;
                    }
                    let row = &rows[cursor];
                    cursor += 1;
                    db.io.get_mut().sock.until = o.deadline();
                    if let Err(e) = managed::reconcile(ctx, &mut db, row, claim.epoch, agent) {
                        eprintln!("{} blocked ({})", row.text("key"), e.1);
                        report.blocked += 1;
                    }
                }
            }
            power_due = Instant::now() + Duration::from_secs(5);
        }
        let (seen, drift, repaired, conflicts) = if claim.reconcile {
            intents.turn(ctx, o, claim, once)?
        } else {
            (0, 0, 0, 0)
        };
        let mut balanced = V::Null;
        if claim.balance
            && Instant::now() >= balance_due
            && report.blocked == 0
            && report.errors == 0
        {
            claim.check()?;
            match balance::automatic(ctx, o, claim.epoch) {
                Ok(v) => balanced = v,
                Err(e) => {
                    eprintln!("balance deferred ({})", e.1);
                    report.blocked += 1;
                }
            }
            balance_due = Instant::now() + Duration::from_secs(300);
        }
        let errors = report.errors + report.shard_errors + report.blocked + conflicts;
        if once || errors + report.completed + report.recovered + drift > 0 || balanced != V::Null {
            commands::show(obj!("completed"=>V::Int(report.completed as i128),
                "pending"=>V::Int(queue.pending.len() as i128),"revision"=>V::Int(queue.revision.into()),
                "balanced"=>balanced,
                "resources_checked"=>V::Int(seen as i128),"drifted"=>V::Int(drift as i128),
                "repaired"=>V::Int(repaired as i128),"resource_errors"=>V::Int(conflicts as i128),
                "errors"=>V::Int(errors as i128),"operation_errors"=>V::Int(report.errors as i128),
                "shards_recovered"=>V::Int(report.recovered as i128),"shard_errors"=>V::Int(report.shard_errors as i128),
                "placements_checked"=>V::Int(report.checked as i128),"placements_blocked"=>V::Int(report.blocked as i128)))?;
        }
        if once && errors > 0 {
            return Err("some observations failed or placements are blocked".into());
        }
        if once {
            return Ok(());
        }
        match queue.changes(&mut api, ctx) {
            Ok(true) => {}
            Ok(false) => std::thread::sleep(Duration::from_secs(1)),
            Err(e) => {
                // A failed read or a compacted cursor never proves absence.
                eprintln!("controller rescan ({})", e.1);
                api = database::control(ctx)?;
                queue = Queue::load(&mut api, ctx)?;
            }
        }
    }
}

fn native(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    let verb = a.pop()?;
    let name = o
        .node
        .as_deref()
        .ok_or("choose --node for the local controller")?;
    if o.via.is_some() || o.wait.is_some() {
        return Err("select one controller host".into());
    }
    let end = o.deadline();
    let (_, view) = inventory::registry(ctx, None, end)?;
    let mut api = inventory::target(ctx, name, &view, end)?;
    let mut p = obj!();
    if verb != "status" {
        p.put("group_id", string(&ctx.control))?;
    }
    let kind = match verb.as_str() {
        "status" => "read",
        "schedule" => {
            p.put("cpus", V::Int(number(&a.need("--cpus")?)?.into()))?;
            p.put(
                "memory_mib",
                V::Int(request::size(&a.need("--memory")?, true)?.into()),
            )?;
            if let Some(policy) = a.opt("--placement")? {
                p.put("policy", string(policy))?;
            }
            "read"
        }
        "enable" | "disable" => "action",
        _ => return Err("expected run, status, schedule, enable or disable".into()),
    };
    a.done()?;
    commands::ready(&mut api, "control", &verb, kind)?;
    if o.dry && kind == "action" {
        return commands::show(obj!("host"=>string(name),"action"=>string(verb),"params"=>p));
    }
    let result = api.call("control", &verb, &p, kind)?;
    if result.get("group_id").is_some() && result.text("group_id") != ctx.control {
        return Err("host is configured for a different control group".into());
    }
    commands::show(result)
}

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    if ctx.direct || ctx.control.is_empty() || ctx.cluster.is_empty() {
        return Err("controller needs a bound cluster and control database".into());
    }
    if a.0.first().is_some_and(|s| s != "run") {
        return native(ctx, o, a);
    }
    if a.pop()? != "run" || o.dry || o.wait.is_some() || o.node.is_some() || o.via.is_some() {
        return Err("expected controller run [--once] [--operations-only]".into());
    }
    let once = a.flag("--once");
    let operations_only = a.flag("--operations-only");
    let balance = a.flag("--balance");
    if balance && operations_only {
        return Err("operations-only cannot move guests".into());
    }
    let reconcile = a.flag("--reconcile");
    if operations_only && reconcile {
        return Err("an operations worker cannot apply resource intents".into());
    }
    let agent = a.opt("--fence-agent")?.map(std::path::PathBuf::from);
    if operations_only && agent.is_some() {
        return Err("an operations worker cannot run a fence agent".into());
    }
    if agent
        .as_ref()
        .is_some_and(|p| !p.is_absolute() || !p.is_file())
    {
        return Err("pass an absolute path to the trusted fence verifier".into());
    }
    a.done()?;
    let mut claim = Claim {
        balance,
        reconcile,
        operations_only,
        owner: format!("worker-{}", operations::ticket()?),
        modified: 0,
        epoch: 0,
        renew: Instant::now(),
    };
    loop {
        let result = claim
            .update(ctx, "grant")
            .and_then(|_| run_elected(ctx, o, once, agent.as_deref(), &mut claim));
        if once {
            return result;
        }
        if let Err(e) = result {
            eprintln!("controller waiting to acquire lease ({})", e.1);
        }
        claim.epoch = 0;
        std::thread::sleep(Duration::from_secs(5));
    }
}
