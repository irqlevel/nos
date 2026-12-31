//! Distributed transactions over independent RDB groups. A logical database
//! has one durable coordinator in control. Its revision protects the whole
//! read predicate, including absent keys. Prepared participants retain
//! hidden rows and a persistent high-water mark until a recorded decision.
//! Every message is a conditional write. A timeout is never a decision.
use super::*;
use api::Api;
use config::Context;
use database::{current, params};
use groups::uint;
use inventory::{registry, target};
use std::collections::{BTreeMap, BTreeSet};

const MAPS: &str = "shards/maps/";
const MAX: usize = 16;

fn rev(row: Option<&V>) -> Result<u64> {
    row.map_or(Ok(0), |e| uint(e, "modified"))
}

fn write(key: &str, revision: u64, value: Option<&str>) -> V {
    match value {
        Some(s) => {
            obj!("key"=>string(key),"revision"=>V::Int(revision.into()),"op"=>string("put"),"value"=>string(s))
        }
        None => obj!("key"=>string(key),"revision"=>V::Int(revision.into()),"op"=>string("delete")),
    }
}

fn batch(api: &mut Api, base: &V, changes: Vec<V>) -> Result<u64> {
    let program = obj!("changes"=>V::List(changes)).json();
    if program.len() > 16384 {
        return Err("shard batch too large".into());
    }
    let mut body = base.clone();
    body.put("program", string(program))?;
    let result = api.call("rdb", "shard_txn", &body, "action")?;
    if result.at("matched") != &V::Bool(true) || uint(&result, "changed")? == 0 {
        return Err("shard batch lost a race, reread the decision".into());
    }
    uint(&result, "revision")
}

fn bucket(key: &str, n: usize) -> usize {
    let digest = web::x509::sha256(key.as_bytes());
    (u64::from_be_bytes(digest[..8].try_into().unwrap()) % n as u64) as usize
}

fn valid_key(key: &str) -> Result<&str> {
    if key.is_empty() || key.len() > 96 || key.chars().any(char::is_control) {
        return Err("invalid shard key".into());
    }
    Ok(key)
}

fn validate(ops: &[V]) -> Result<()> {
    if ops.is_empty() || ops.len() > MAX {
        return Err("expected 1..16 operations".into());
    }
    let mut keys = BTreeSet::new();
    for op in ops {
        let key = valid_key(op.field("key")?)?;
        if !keys.insert(key) {
            return Err("duplicate shard key".into());
        }
        let mut fields = vec!["op", "key"];
        if op.get("expected").is_some() {
            uint(op, "expected")?;
            fields.push("expected");
        }
        match op.field("op")? {
            "put" => {
                if op.at("value").as_str().is_none_or(|s| s.len() > 2048) {
                    return Err("expected string up to 2048 bytes".into());
                }
                fields.push("value");
            }
            "delete" => {}
            "check" if op.get("expected").is_some() => {}
            "add" => {
                let _ = op
                    .at("delta")
                    .signed_decimal()
                    .ok_or("expected signed delta")?;
                if uint(op, "min")? > uint(op, "max")? {
                    return Err("invalid counter bounds".into());
                }
                fields.extend(["delta", "min", "max"]);
            }
            _ => return Err("expected put, delete, check with expected, or bounded add".into()),
        }
        if op
            .as_object()
            .is_none_or(|f| f.iter().any(|(k, _)| !fields.contains(&k.as_str())))
        {
            return Err("unknown shard operation field".into());
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Root {
    map: String,
    routes: Vec<V>,
    revision: u64,
    epoch: u64,
    pruning: bool,
    seq: u64,
    phase: String,
    id: String,
    ops: Vec<V>,
}

impl Root {
    fn key(&self) -> String {
        format!("{MAPS}{}", self.map)
    }
    fn receipt(&self) -> String {
        if self.epoch == 0 {
            format!("shards/results/{}/{}", self.map, self.id)
        } else {
            format!("shards/results/{}/{}/{}", self.map, self.epoch, self.id)
        }
    }
    fn prefix(&self, ctx: &Context) -> String {
        format!("shards/data/{}/{}/", ctx.control, self.map)
    }
    fn encode(&self, phase: &str) -> String {
        let idle = phase == "I";
        let mut row = obj!("version"=>V::Int(if self.epoch==0 {1} else {2}),
             "routes"=>V::List(self.routes.clone()),"sequence"=>V::Int(self.seq.into()),
             "phase"=>string(phase),"id"=>string(if idle {""} else {&self.id}),
             "ops"=>V::List(if idle {vec![]} else {self.ops.clone()}));
        // Preserve the exact old encoding and its size until the operator
        // fences v1 clients by rotating the request epoch.
        if self.epoch != 0 {
            if let V::Object(fields) = &mut row {
                fields.push(("epoch".into(), V::Int(self.epoch.into())));
                fields.push(("pruning".into(), V::Bool(self.pruning)));
            }
        }
        row.json()
    }
    fn decode(row: &V) -> Result<Self> {
        let map = label(
            row.field("key")?
                .strip_prefix(MAPS)
                .ok_or("wrong catalog key")?,
        )?;
        let v = parse(row.field("value")?.as_bytes(), &Limits::PARAMS)?;
        let routes = v.list("routes")?.to_vec();
        let phase = v.field("phase")?;
        let epoch = match uint(&v, "version")? {
            1 => 0,
            2 => uint(&v, "epoch")?,
            _ => return Err("unsupported shard format".into()),
        };
        if (uint(&v, "version")? == 2 && epoch == 0)
            || !(2..=8).contains(&routes.len())
            || !matches!(phase, "I" | "P" | "A" | "C")
        {
            return Err("invalid shard directory or protocol version".into());
        }
        let root = Self {
            map: map.into(),
            routes,
            revision: uint(row, "modified")?,
            epoch,
            pruning: epoch != 0 && v.at("pruning") == &V::Bool(true),
            seq: uint(&v, "sequence")?,
            phase: phase.into(),
            id: v.text("id").into(),
            ops: v.list("ops")?.to_vec(),
        };
        if phase != "I" {
            label(&root.id)?;
            validate(&root.ops)?;
        }
        Ok(root)
    }
    fn participants(&self) -> Result<BTreeMap<usize, Vec<&V>>> {
        let mut out = BTreeMap::<usize, Vec<&V>>::new();
        for op in &self.ops {
            out.entry(bucket(op.field("key")?, self.routes.len()))
                .or_default()
                .push(op);
        }
        Ok(out)
    }
    fn fingerprint(&self, phase: &str) -> String {
        format!(
            "{}{}",
            phase,
            codec::hex(&web::x509::sha256(
                V::List(self.ops.clone()).json().as_bytes()
            ))
        )
    }
    fn transition(&mut self, db: &mut Api, ctx: &Context, next: &str) -> Result<()> {
        if !matches!(
            (self.phase.as_str(), next),
            ("I", "P") | ("P", "C" | "A") | ("C" | "A", "I")
        ) {
            return Err("illegal transaction transition".into());
        }
        let value = self.encode(next);
        if value.len() > 6500 {
            return Err("transaction and directory exceed 6500 bytes".into());
        }
        if next == "P" {
            let saved = Self::decode(
                &obj!("key"=>string(self.key()),"value"=>string(&value),"modified"=>V::Int(self.revision.into())),
            )?;
            if saved.fingerprint("P") != self.fingerprint("P") {
                return Err("transaction cannot be recovered exactly".into());
            }
        }
        let mut changes = vec![write(&self.key(), self.revision, Some(&value))];
        if next == "P" {
            changes.push(write(&self.receipt(), 0, Some(&self.fingerprint("P"))));
        }
        if next == "I" {
            let receipt =
                current(db, &params(ctx), &self.receipt())?.ok_or("lost transaction receipt")?;
            if receipt.field("value")? != self.fingerprint("P") {
                return Err("transaction identity changed".into());
            }
            changes.push(write(
                &self.receipt(),
                uint(&receipt, "modified")?,
                Some(&self.fingerprint(&self.phase)),
            ));
        }
        self.revision = batch(db, &params(ctx), changes)?;
        self.phase = next.into();
        Ok(())
    }
}

struct Participant {
    api: Api,
    base: V,
    prefix: String,
}

fn connect(ctx: &Context, view: &V, route: &V, prefix: String) -> Result<Participant> {
    let mut last = String::new();
    let name = route.field("name")?;
    let id = route.field("group_id")?;
    // Replica addresses are hints. The shard order and group UUID are
    // immutable, even during recovery after all old members were retired.
    let mut candidates = Vec::new();
    for h in route.list("hosts")? {
        candidates.push(h.as_str().ok_or("invalid shard host")?);
    }
    for h in ctx.hosts.keys() {
        if !candidates.contains(&h.as_str()) {
            candidates.push(h);
        }
    }
    let end = Instant::now() + ctx.timeout;
    for (i, &host) in candidates.iter().enumerate() {
        if ctx.host(host).is_err() || inventory::member(view, host).is_err() {
            continue;
        }
        let now = Instant::now();
        if now >= end {
            break;
        }
        let budget = (end.saturating_duration_since(now) / (candidates.len() - i) as u32)
            .clamp(Duration::from_millis(500), Duration::from_secs(5));
        let result = target(ctx, host, view, end.min(now + budget)).and_then(|mut api| {
            database::status(&mut api, name, Some(id))?;
            api.io.get_mut().sock.until = Instant::now() + ctx.timeout;
            Ok(api)
        });
        match result {
            Ok(api) => {
                return Ok(Participant {
                    api,
                    base: obj!("name"=>string(name),"group_id"=>string(id)),
                    prefix,
                })
            }
            Err(e) => last = e.1,
        }
    }
    Err(format!("shard {name} unavailable ({last})").into())
}

fn marker(phase: &str, seq: u64) -> String {
    format!("{phase}{seq:020}")
}

impl Participant {
    fn get(&mut self, key: &str) -> Result<Option<V>> {
        current(&mut self.api, &self.base, key)
    }
    fn fence(&self) -> String {
        format!("{}fence", self.prefix)
    }
    fn data(&self, key: &str) -> String {
        format!("{}kv/{key}", self.prefix)
    }
    fn stage(&self, key: &str) -> String {
        format!("{}prepared/{key}", self.prefix)
    }
    fn init(&mut self) -> Result<()> {
        let key = self.fence();
        if self.get(&key)?.is_none() {
            batch(
                &mut self.api,
                &self.base,
                vec![write(&key, 0, Some(&marker("A", 0)))],
            )?;
        }
        Ok(())
    }

    /// The fixed length marker always fits, including an abort on a full
    /// shard. Staging uses a longer key than promotion and reserves all
    /// extra keys and bytes needed for an irrevocable commit.
    fn apply(&mut self, root: &Root, ops: &[&V]) -> Result<bool> {
        let key = self.fence();
        let row = self.get(&key)?.ok_or("missing shard fence")?;
        let value = row.field("value")?;
        let phase = root.phase.as_str();
        let next = marker(phase, root.seq);
        if value == next {
            return Ok(true);
        }
        let seen = number(value.get(1..).ok_or("bad fence")?)?;
        let prepared = value == marker("P", root.seq);
        if seen > root.seq
            || (seen == root.seq && !prepared)
            || (phase == "C" && !prepared)
            || (seen < root.seq && !matches!(value.get(..1), Some("C" | "A")))
        {
            return Err("stale or conflicting shard decision".into());
        }
        let mut changes = vec![write(&key, uint(&row, "modified")?, Some(&next))];
        for op in ops {
            let name = op.field("key")?;
            let data = self.data(name);
            let staged = self.stage(name);
            let verb = op.field("op")?;
            if phase == "P" {
                let prior = self.get(&data)?;
                let was = rev(prior.as_ref())?;
                if op.get("expected").is_some() && uint(op, "expected")? != was {
                    return Ok(false);
                }
                changes.push(
                    obj!("op"=>string("check"),"key"=>string(&data),"revision"=>V::Int(was.into())),
                );
                let new = match verb {
                    "put" => op.at("value").as_str().ok_or("missing value")?.to_owned(),
                    "add" => {
                        let Some(n) = prior
                            .as_ref()
                            .and_then(|e| e.text("value").parse::<u64>().ok())
                            .and_then(|v| v.checked_add_signed(op.at("delta").signed_decimal()?))
                        else {
                            return Ok(false);
                        };
                        if !(uint(op, "min")?..=uint(op, "max")?).contains(&n) {
                            return Ok(false);
                        }
                        n.to_string()
                    }
                    _ => continue,
                };
                changes.push(write(&staged, 0, Some(&new)));
            } else if prepared && verb != "check" {
                let stage = if verb != "delete" {
                    let r = self
                        .get(&staged)?
                        .ok_or("staged value missing, retry recovery")?;
                    changes.push(write(&staged, uint(&r, "modified")?, None));
                    Some(r.at("value").as_str().ok_or("invalid stage")?.to_owned())
                } else {
                    None
                };
                if phase == "C" {
                    let was = rev(self.get(&data)?.as_ref())?;
                    changes.push(write(&data, was, stage.as_deref()));
                }
            }
        }
        match batch(&mut self.api, &self.base, changes) {
            Ok(_) => Ok(true),
            Err(e) if phase == "P" && e.0 == 1 && e.1.contains("Full") => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// A retry or a second controller can finish any of the three non-idle
/// phases. A recorded commit may only advance to fully published data.
fn drive(ctx: &Context, db: &mut Api, root: &mut Root) -> Result<bool> {
    let (_, view) = registry(ctx, None, Instant::now() + ctx.timeout)?;
    if root.phase == "P" {
        let mut yes = true;
        for (i, ops) in root.participants()? {
            let mut s = connect(ctx, &view, &root.routes[i], root.prefix(ctx))?;
            if !s.apply(root, &ops)? {
                yes = false;
                break;
            }
        }
        root.transition(db, ctx, if yes { "C" } else { "A" })?;
    }
    let committed = root.phase == "C";
    for (i, ops) in root.participants()? {
        let mut s = connect(ctx, &view, &root.routes[i], root.prefix(ctx))?;
        s.apply(root, &ops)?;
    }
    root.transition(db, ctx, "I")?;
    Ok(committed)
}

// Never forget a receipt while its ID can still be submitted. Rotating
// the epoch and refusing old clients is the linearization point. Reclaim
// only previous epochs, conditionally, in bounded batches.
fn prune(ctx: &Context, db: &mut Api, root: &mut Root) -> Result<usize> {
    let prefix = format!("shards/results/{}/", root.map);
    let mut changes = vec![];
    for e in database::scan(db, &params(ctx), &prefix)? {
        let key = e.field("key")?;
        let suffix = key.strip_prefix(&prefix).ok_or("invalid receipt")?;
        let epoch = match suffix.split_once('/') {
            Some((v, _)) => number(v)?,
            None => 0,
        };
        if epoch < root.epoch {
            changes.push(write(key, uint(&e, "modified")?, None));
            if changes.len() == 32 {
                break;
            }
        }
    }
    let count = changes.len();
    if count < 32 {
        root.pruning = false;
        changes.push(write(&root.key(), root.revision, Some(&root.encode("I"))));
    }
    let rev = batch(db, &params(ctx), changes)?;
    if !root.pruning {
        root.revision = rev;
    }
    Ok(count)
}

pub fn recover(ctx: &Context, db: &mut Api) -> Result<(usize, usize)> {
    let (mut done, mut errors) = (0, 0);
    for row in database::scan(db, &params(ctx), MAPS)? {
        let mut root = match Root::decode(&row) {
            Ok(root) => root,
            Err(e) => {
                errors += 1;
                eprintln!("{} unreadable ({})", row.text("key"), e.1);
                continue;
            }
        };
        if root.phase == "I" && root.pruning {
            db.io.get_mut().sock.until = Instant::now() + ctx.timeout;
            if let Err(e) = prune(ctx, db, &mut root) {
                errors += 1;
                eprintln!("{} receipt cleanup deferred ({})", root.map, e.1);
            }
        } else if root.phase != "I" {
            db.io.get_mut().sock.until = Instant::now() + ctx.timeout;
            if let Err(e) = drive(ctx, db, &mut root) {
                eprintln!(
                    "shard {} transaction {} unresolved ({})",
                    root.map, root.id, e.1
                );
                errors += 1;
            } else {
                done += 1;
            }
        }
    }
    Ok((done, errors))
}

fn create(ctx: &Context, o: &Options, db: &mut Api, map: String, shards: String) -> Result<()> {
    let end = o.deadline();
    let (_, view) = registry(ctx, None, end)?;
    let mut routes = Vec::new();
    let mut ids = BTreeSet::new();
    for spec in shards.split(',') {
        let (name, host) = spec.split_once('@').ok_or("expected database@node")?;
        let mut api = target(ctx, host, &view, end)?;
        let s = database::status(&mut api, label(name)?, None)?;
        commands::ready(&mut api, "rdb", "shard_txn", "action")?;
        if s.at("stable") != &V::Bool(true) || !ids.insert(s.field("group_id")?.to_owned()) {
            return Err("select distinct stable shard groups".into());
        }
        let mut hosts = vec![string(host)];
        for h in s.list("hosts")? {
            let peer = h.field("host")?;
            if peer != host && ctx.host(peer).is_ok() {
                hosts.push(string(peer));
            }
        }
        routes.push(
            obj!("name"=>string(name),"group_id"=>s.at("group_id").clone(),"hosts"=>V::List(hosts)),
        );
    }
    if !(2..=8).contains(&routes.len()) {
        return Err("select 2..8 shard groups".into());
    }
    let root = Root {
        map,
        routes,
        revision: 0,
        epoch: 0,
        pruning: false,
        seq: 0,
        phase: "I".into(),
        id: String::new(),
        ops: vec![],
    };
    if root.encode("I").len() > 2500 {
        return Err("directory exceeds 2500 bytes".into());
    }
    if !o.dry {
        for route in &root.routes {
            connect(ctx, &view, route, root.prefix(ctx))?.init()?;
        }
        batch(
            db,
            &params(ctx),
            vec![write(&root.key(), 0, Some(&root.encode("I")))],
        )?;
    }
    commands::show(obj!("map"=>string(root.map),"routes"=>V::List(root.routes)))
}

fn output(root: &Root, committed: bool, replay: bool) -> Result<()> {
    commands::show(
        obj!("id"=>string(&root.id),"committed"=>V::Bool(committed),"replayed"=>V::Bool(replay)),
    )
}

fn read(ctx: &Context, db: &mut Api, root: &Root, keys: Vec<String>) -> Result<()> {
    let (_, view) = registry(ctx, None, Instant::now() + ctx.timeout)?;
    let mut by_shard = BTreeMap::<usize, Vec<String>>::new();
    for k in keys {
        by_shard
            .entry(bucket(valid_key(&k)?, root.routes.len()))
            .or_default()
            .push(k);
    }
    let mut entries = Vec::new();
    let mut bytes = 0;
    for (i, route) in root.routes.iter().enumerate() {
        if !by_shard.is_empty() && !by_shard.contains_key(&i) {
            continue;
        }
        let mut s = connect(ctx, &view, route, root.prefix(ctx))?;
        let prefix = s.data("");
        let rows = if let Some(names) = by_shard.get(&i) {
            let mut rows = vec![];
            for k in names {
                if let Some(row) = s.get(&s.data(k))? {
                    rows.push(row);
                }
            }
            rows
        } else {
            database::scan(&mut s.api, &s.base, &prefix)?
        };
        for r in rows {
            let k = r
                .field("key")?
                .strip_prefix(&prefix)
                .ok_or("bad namespace")?;
            if bucket(k, root.routes.len()) != i {
                return Err("wrong shard".into());
            }
            bytes += r.json().len();
            if bytes > 32 * 1024 * 1024 {
                return Err("read exceeds 32 MiB, request fewer keys".into());
            }
            entries.push(obj!("key"=>string(k),"value"=>r.at("value").clone(),
                "modified"=>r.at("modified").clone(),"shard"=>route.at("name").clone()));
        }
    }
    // Never print a partial answer, including when a complete intervening
    // transaction started and ended during the read.
    if rev(current(db, &params(ctx), &root.key())?.as_ref())? != root.revision {
        return Err("shard revision changed, retry the read".into());
    }
    entries.sort_by(|a, b| a.text("key").cmp(b.text("key")));
    commands::show(obj!("entries"=>V::List(entries),"sequence"=>V::Int(root.seq.into())))
}

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    if ctx.control.is_empty() || ctx.direct || o.node.is_some() || o.via.is_some() {
        return Err("use a bound control database and the named shard directory".into());
    }
    let verb = a.pop()?;
    let map = a.pop()?;
    if label(&map)?.len() > 32 {
        return Err("map name exceeds 32 bytes".into());
    }
    let mut db = database::control(ctx)?;
    let row = current(&mut db, &params(ctx), &format!("{MAPS}{map}"))?;
    if verb == "create" {
        let shards = a.need("--shards")?;
        a.done()?;
        if row.is_some() {
            return Err("shard map already exists".into());
        }
        return create(ctx, o, &mut db, map, shards);
    }
    let mut root = Root::decode(&row.ok_or("shard map not found")?)?;
    match verb.as_str() {
        "status" => {
            a.done()?;
            return commands::show(
                obj!("map"=>string(map),"routes"=>V::List(root.routes),"phase"=>string(root.phase),
                                        "epoch"=>V::Int(root.epoch.into()),"pruning"=>V::Bool(root.pruning),
                                        "sequence"=>V::Int(root.seq.into()),"pending"=>string(root.id)),
            );
        }
        "compact" => {
            let epoch = number(&a.need("--epoch")?)?;
            if !o.dry && a.need("--confirm")? != map {
                return Err("confirm map name".into());
            }
            a.done()?;
            if root.phase != "I" {
                return Err("recover the pending transaction first".into());
            }
            let next = epoch.checked_add(1).ok_or("epoch exhausted")?;
            if epoch != root.epoch && next != root.epoch {
                return Err("stale receipt epoch".into());
            }
            let mut removed = 0;
            if !o.dry {
                if epoch == root.epoch {
                    root.epoch = next;
                    root.pruning = true;
                    root.revision = batch(
                        &mut db,
                        &params(ctx),
                        vec![write(&root.key(), root.revision, Some(&root.encode("I")))],
                    )?;
                }
                // A failed cleanup resumes using the same previous epoch.
                if root.pruning {
                    removed = prune(ctx, &mut db, &mut root)?;
                }
            }
            return commands::show(
                obj!("epoch"=>V::Int(next.into()),"removed"=>V::Int(removed as i128),
                "pruning"=>V::Bool(root.pruning)),
            );
        }
        "recover" => {
            a.done()?;
            if o.dry || root.phase == "I" {
                return commands::show(obj!("phase"=>string(root.phase)));
            }
            let committed = drive(ctx, &mut db, &mut root)?;
            return output(&root, committed, false);
        }
        "get" | "scan" => {
            if root.phase != "I" {
                return Err("transaction in progress, retry or run db shard recover".into());
            }
            if (verb == "get") == a.0.is_empty() {
                return Err("get requires keys, scan takes none".into());
            }
            return read(ctx, &mut db, &root, a.0);
        }
        "txn" => {}
        _ => return Err("expected create, status, txn, compact, recover, scan or get".into()),
    }
    let epoch = a
        .opt("--epoch")?
        .map(|s| number(&s))
        .transpose()?
        .unwrap_or(0);
    if epoch != root.epoch {
        return Err(format!(
            "request epoch expired, current epoch is {}. Do not retry an old ID in a new epoch",
            root.epoch
        )
        .into());
    }
    let id = a.need("--id")?;
    if label(&id)?.len() > 64 {
        return Err("transaction ID exceeds 64 bytes".into());
    }
    let raw = std::fs::read(a.need("-f")?)?;
    a.done()?;
    let v = parse(&raw, &Limits::PARAMS)?;
    let ops = v
        .as_list()
        .ok_or("transaction file must be a JSON array")?
        .to_vec();
    validate(&ops)?;
    if V::List(ops.clone()).json().len() > 4000 {
        return Err("transaction exceeds 4000 bytes".into());
    }
    if root.phase != "I"
        && (root.id != id || V::List(root.ops.clone()).json() != V::List(ops.clone()).json())
    {
        return Err("recover the pending transaction first".into());
    }
    root.ops = ops;
    root.id = id;
    if o.dry {
        let groups = root
            .participants()?
            .keys()
            .map(|&i| root.routes[i].at("name").clone())
            .collect();
        return commands::show(obj!("participants"=>V::List(groups)));
    }
    if root.phase == "I" {
        if let Some(result) = current(&mut db, &params(ctx), &root.receipt())? {
            let value = result.field("value")?;
            for phase in ["A", "C"] {
                if value == root.fingerprint(phase) {
                    return output(&root, phase == "C", true);
                }
            }
            return Err("transaction ID reused with another program or unresolved decision".into());
        }
        root.seq = root.seq.checked_add(1).ok_or("sequence exhausted")?;
        root.transition(&mut db, ctx, "P")?;
    }
    let committed = drive(ctx, &mut db, &mut root).map_err(|e| {
        Error(
            4,
            format!("recover {map} transaction {} ({})", root.id, e.1),
        )
    })?;
    output(&root, committed, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durable_signed_delta() {
        for n in [
            i64::MIN,
            -(1i64 << 53),
            -(1i64 << 53) + 1,
            0,
            (1i64 << 53) - 1,
            1i64 << 53,
            i64::MAX,
        ] {
            let op = obj!("op"=>string("add"),"delta"=>V::Int(n.into()),"min"=>V::Int(0),"max"=>V::Int(u64::MAX.into()),"key"=>string("account"));
            let parsed = parse(op.json().as_bytes(), &Limits::PARAMS).unwrap();
            assert_eq!(parsed.at("delta").signed_decimal(), Some(n));
            assert_eq!(op.json(), parsed.json());
            validate(&[parsed]).unwrap();
        }
        for invalid in [
            "+2",
            "00",
            "-0",
            "9223372036854775808",
            "-9223372036854775809",
        ] {
            assert_eq!(string(invalid).signed_decimal(), None);
        }
    }
}
