//! Unattended observation of recorded effects. The queue is disposable.
//! The durable lease epoch fences checkpoint writes, never VM execution.

use super::*;
use api::Api;
use config::Context;
use operations::Observation;
use std::collections::{BTreeMap, BTreeSet};

const PREFIX: &str = "operations/";
const TTL: u64 = 30;
const WORK: usize = 16;

struct Claim {
    owner: String,
    epoch: u64,
    modified: u64,
    renew: Instant,
}

impl Claim {
    fn update(&mut self, ctx: &Context, action: &str) -> Result<()> {
        let mut api = database::control(ctx)?;
        let mut p = database::params(ctx);
        p.put("lease", string("nosctl-controller"))?;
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

    fn work(&mut self, ctx: &Context, o: &Options, claim: &mut Claim, once: bool) -> Result<()> {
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
        let mut completed = 0;
        let mut errors = 0;
        for (_, id) in due {
            if Instant::now() >= claim.renew {
                claim.update(ctx, "renew")?;
            }
            match operations::observe(ctx, o, id, claim.epoch) {
                Ok(Observation::Pending) => {}
                Ok(state) => {
                    self.pending.remove(&id);
                    if matches!(state, Observation::Finished) {
                        completed += 1;
                    }
                    continue;
                }
                Err(e) => {
                    errors += 1;
                    eprintln!("operation {id} needs rechecking ({})", e.1);
                }
            }
            if let Some((at, attempt)) = self.pending.get_mut(&id) {
                *attempt = (*attempt + 1).min(6);
                *at = Instant::now() + Duration::from_secs(1 << *attempt);
            }
        }
        if once || completed > 0 || errors > 0 {
            commands::show(
                obj!("completed"=>V::Int(completed), "pending"=>V::Int(self.pending.len() as i128),
                "errors"=>V::Int(errors), "revision"=>V::Int(self.revision.into())),
            )?;
        }
        if once && errors > 0 {
            return Err("some observations failed".into());
        }
        Ok(())
    }
}

fn lead(
    ctx: &Context,
    o: &Options,
    once: bool,
    claim: &mut Claim,
    agent: Option<&std::path::Path>,
) -> Result<()> {
    let mut api = database::control(ctx)?;
    let mut queue = Queue::load(&mut api, ctx)?;
    let mut power_due = Instant::now();
    let mut cursor = 0;

    loop {
        if Instant::now() >= claim.renew {
            claim.update(ctx, "renew")?;
        }
        queue.work(ctx, o, claim, once)?;
        if Instant::now() >= power_due {
            let mut db = database::control(ctx)?;
            let shards = shard::recover(ctx, &mut db);
            if let Err(e) = &shards {
                eprintln!("distributed transaction recovery deferred ({})", e.1);
            }
            db.io.get_mut().sock.until = o.deadline();
            let rows = database::scan(&mut db, &database::params(ctx), "resources/vm/")?;
            let mut failed = false;
            for _ in 0..rows.len().min(if once { usize::MAX } else { WORK }) {
                if Instant::now() >= claim.renew {
                    claim.update(ctx, "renew")?;
                }
                if cursor >= rows.len() {
                    cursor = 0;
                }
                let row = &rows[cursor];
                cursor += 1;
                db.io.get_mut().sock.until = o.deadline();
                if let Err(e) = managed::reconcile(ctx, &mut db, row, claim.epoch, agent) {
                    eprintln!("{} blocked ({})", row.text("key"), e.1);
                    failed = true;
                }
            }
            if once {
                shards?;
            }
            if once && failed {
                return Err("some placements are blocked".into());
            }
            power_due = Instant::now() + Duration::from_secs(5);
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

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    if ctx.direct || ctx.control.is_empty() || ctx.cluster.is_empty() {
        return Err("controller needs a bound cluster and control database".into());
    }
    if a.pop()? != "run" || o.dry || o.wait.is_some() || o.node.is_some() || o.via.is_some() {
        return Err("expected controller run [--once]".into());
    }
    let once = a.flag("--once");
    let agent = a.opt("--fence-agent")?.map(std::path::PathBuf::from);
    if agent
        .as_ref()
        .is_some_and(|p| !p.is_absolute() || !p.is_file())
    {
        return Err("pass an absolute path to the trusted fence verifier".into());
    }
    a.done()?;
    let mut claim = Claim {
        owner: format!("worker-{}", operations::ticket()?),
        modified: 0,
        epoch: 0,
        renew: Instant::now(),
    };
    loop {
        let result = claim.update(ctx, "grant").and_then(|_| {
            let result = lead(ctx, o, once, &mut claim, agent.as_deref());
            let released = claim.update(ctx, "revoke");
            result.and(released)
        });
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
