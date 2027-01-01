//! Persistent, opt-in reconciliation. One row per logical resource, outside
//! the generic user namespace. No manifest can specify credentials or paths.
use super::*;
use controller::Election;
const PREFIX: &str = "intents/";

fn identity_key(m: &Manifest) -> String {
    let scope = m.host_id.as_deref().or(m.group_id.as_deref()).unwrap_or("");
    let port = if m.kind == "TCPForward" {
        m.port.unwrap_or(0)
    } else {
        0
    };
    let name = if m.kind == "TCPForward" { "" } else { &m.name };
    codec::hex(&web::x509::sha256(
        format!("{}/{scope}/{name}/{port}", m.kind).as_bytes(),
    ))
}

fn validate(m: &Manifest, mode: &str) -> Result<()> {
    if m.depends_on.is_some() {
        return Err("only standalone resource intents are supported".into());
    }
    match mode {
        "observe" => Ok(()),
        "enforce"
            if matches!(
                m.kind.as_str(),
                "NodeSettings" | "HostFirewall" | "VNetFirewall" | "TCPForward" | "VNetPort"
            ) || (m.kind == "NBSVolume" && m.create_id.is_none()) =>
        {
            Ok(())
        }
        _ => Err("this kind is observation only, use explicit apply or managed power".into()),
    }
}

fn unpack(ctx: &Context, row: &V) -> Result<(V, Manifest)> {
    let doc = parse(row.field("value")?.as_bytes(), &Limits::PARAMS)?;
    let m = manifest(doc.field("manifest")?)?;
    let id = identity_key(&m);
    if doc.field("cluster")? != ctx.cluster
        || doc.field("id")? != id
        || row.field("key")? != format!("{PREFIX}{id}")
    {
        return Err("resource identity changed".into());
    }
    validate(&m, doc.field("mode")?)?;
    Ok((doc, m))
}
fn preview(ctx: &Context, o: &Options, m: &Manifest) -> Result<V> {
    let dry = Options {
        dry: true,
        wait: None,
        ..o.clone()
    };
    execute(ctx, &dry, "preflight", m.clone(), false, None)
}

fn inspect(ctx: &Context, o: &Options, row: &V, claim: Option<&Election>) -> Result<V> {
    let (doc, m) = unpack(ctx, row)?;
    let review = preview(ctx, o, &m)?;
    let changed = review
        .at("change")
        .as_bool()
        .ok_or("uncertain resource state")?;
    if m.kind == "NodeSettings" && doc.field("host_id")? != review.field("host_id")? {
        return Err("node identity changed, register the new host explicitly".into());
    }
    let mut repaired = false;
    if changed && doc.text("mode") == "enforce" {
        if let Some(claim) = claim {
            let mut db = database::control(ctx)?;
            let mut p = database::params(ctx);
            p.put("id", doc.at("id").clone())?;
            p.put("action", string("authorize"))?;
            p.put("expected", row.at("modified").clone())?;
            p.put("controller_epoch", V::Int(claim.checked_epoch()?.into()))?;
            if db.call("rdb", "intent", &p, "action")?.at("matched") != &V::Bool(true) {
                return Err("resource intent or controller changed".into());
            }
            claim.checked_epoch()?;
            execute(ctx, o, "apply", m.clone(), false, Some(&review))?;
            if preview(ctx, o, &m)?.at("change") != &V::Bool(false) {
                return Err("resource repair not confirmed".into());
            }
            repaired = true;
        }
    }
    Ok(
        obj!("kind"=>string(m.kind),"name"=>string(m.name),"mode"=>doc.at("mode").clone(),
        "revision"=>row.at("modified").clone(),"drift"=>V::Bool(changed),"repaired"=>V::Bool(repaired),"comparison"=>review),
    )
}

pub fn command(ctx: &Context, o: &Options, mut a: Args) -> Result<()> {
    if ctx.direct
        || ctx.control.is_empty()
        || o.node.is_some()
        || o.via.is_some()
        || o.wait.is_some()
    {
        return Err("select a bound control context".into());
    }
    let verb = a.pop()?;
    let mut db = database::control(ctx)?;
    let mut p = database::params(ctx);
    if verb == "list" && !o.dry {
        a.done()?;
        let mut items = Vec::new();
        for row in database::scan(&mut db, &p, PREFIX)? {
            let (doc, m) = unpack(ctx, &row)?;
            items.push(
                obj!("id"=>doc.at("id").clone(),"name"=>string(m.name),"kind"=>string(m.kind),
                "revision"=>row.at("modified").clone(),"mode"=>doc.at("mode").clone()),
            );
        }
        return commands::show(obj!("items"=>V::List(items)));
    }
    let id = if verb == "register" {
        let path = a.need("-f")?;
        let mode = if a.flag("--enforce") {
            "enforce"
        } else {
            "observe"
        };
        let m = manifest(&std::fs::read_to_string(path)?)?;
        validate(&m, mode)?;
        let plan = preview(ctx, o, &m)?;
        let id = identity_key(&m);
        let mut doc = obj!("id"=>string(&id),"cluster"=>string(&ctx.cluster),"manifest"=>string(&m.canonical),"mode"=>string(mode));
        if m.kind == "NodeSettings" {
            doc.put("host_id", plan.at("host_id").clone())?;
        }
        let data = doc.json();
        if data.len() > 8192 {
            return Err("resource intent exceeds 8 KiB".into());
        }
        p.put("value", string(data))?;
        p.put("action", string("put"))?;
        id
    } else {
        let id = a.pop()?;
        config::check_hex(&id, 64)?;
        id
    };
    let key = format!("{PREFIX}{id}");
    let row = database::current(&mut db, &database::params(ctx), &key)?;
    let rev = row
        .as_ref()
        .map(|r| uint(r, "modified"))
        .transpose()?
        .unwrap_or(0);
    if matches!(verb.as_str(), "status" | "get") && !o.dry {
        a.done()?;
        let row = row.ok_or("unknown resource intent")?;
        if verb == "status" {
            return commands::show(inspect(ctx, o, &row, None)?);
        }
        let (mut doc, _) = unpack(ctx, &row)?;
        doc.put("revision", V::Int(rev.into()))?;
        return commands::show(doc);
    }
    let expected = a
        .opt("--expected")?
        .map(|v| number(&v))
        .transpose()?
        .unwrap_or(0);
    if verb == "forget" {
        if rev == 0 || (!o.dry && a.need("--confirm")? != id) {
            return Err("confirm the existing intent ID".into());
        }
        p.put("action", string("forget"))?;
    } else if verb != "register" {
        return Err("expected register, list, status, get or forget".into());
    }
    a.done()?;
    let same = verb == "register" && row.as_ref().is_some_and(|r| r.at("value") == p.at("value"));
    if expected != rev && !(expected == 0 && same) {
        return Err(Error(
            1,
            format!("resource intent revision is {rev}, review before using --expected"),
        ));
    }
    let mut revision = rev;
    if !o.dry && !same {
        commands::ready(&mut db, "rdb", "intent", "action")?;
        p.put("id", string(&id))?;
        p.put("expected", V::Int(rev.into()))?;
        let reply = db.call("rdb", "intent", &p, "action")?;
        if reply.at("matched") != &V::Bool(true) {
            return Err("intent changed".into());
        }
        revision = uint(&reply, "revision")?;
    }
    commands::show(
        obj!("id"=>string(id),"revision"=>V::Int(revision.into()),"change"=>V::Bool(!same),"dry_run"=>V::Bool(o.dry)),
    )
}

#[derive(Default)]
pub struct Worker {
    cursor: usize,
    next: Option<Instant>,
}
impl Worker {
    pub fn turn(
        &mut self,
        ctx: &Context,
        o: &Options,
        claim: &Election,
        once: bool,
    ) -> Result<(usize, usize, usize, usize)> {
        if self.next.is_some_and(|t| Instant::now() < t) {
            return Ok((0, 0, 0, 0));
        }
        let mut db = database::control(ctx)?;
        let rows = database::scan(&mut db, &database::params(ctx), PREFIX)?;
        let count = if once { rows.len() } else { rows.len().min(4) };
        let (mut drift, mut repaired, mut conflicts) = (0, 0, 0);
        for _ in 0..count {
            claim.checked_epoch()?;
            self.cursor %= rows.len();
            let row = &rows[self.cursor];
            self.cursor += 1;
            match inspect(ctx, o, row, Some(claim)) {
                Ok(result) => {
                    drift += usize::from(result.at("drift") == &V::Bool(true));
                    repaired += usize::from(result.at("repaired") == &V::Bool(true));
                }
                Err(e) => {
                    eprintln!("{} blocked ({})", row.text("key"), e.1);
                    conflicts += 1;
                }
            }
        }
        self.next = Some(Instant::now() + Duration::from_secs(10));
        Ok((count, drift, repaired, conflicts))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_input_and_targets() {
        let text="apiVersion = \"nos/v1alpha1\"\nkind = \"NodeSettings\"\n[metadata]\nname = \"node1\"\n[spec]\nlog_level = 2 # local note\n";
        let a = manifest(text).unwrap();
        assert!(!a.canonical.contains("local note"));
        assert_eq!(manifest(&a.canonical).unwrap().canonical, a.canonical);
        assert_eq!(
            identity_key(&a),
            identity_key(&manifest(&text.replace(" = 2", " = 5")).unwrap())
        );
        assert_ne!(
            identity_key(&a),
            identity_key(&manifest(&text.replace("node1", "node2")).unwrap())
        );
        assert!(validate(&a, "enforce").is_ok());
    }
}
