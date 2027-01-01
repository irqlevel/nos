//! Locate a confirmed NBS or VNet member. Only read operations belong in
//! discovery. The caller submits a mutation once, on the returned connection.
use super::*;
use inventory::registry;
use request::Request;

fn budget(end: Instant, remaining: usize) -> Instant {
    if remaining <= 1 {
        return end;
    }
    let now = Instant::now();
    now + (end.saturating_duration_since(now) / remaining.clamp(1, 4) as u32)
        .min(Duration::from_secs(5))
}

fn active(api: &mut Api, p: &str, expected: Option<&str>) -> Result<V> {
    let s = api.call(p, "status", &obj!(), "read")?;
    if s.get("stopped") != Some(&V::Null) || s.at("member") != &V::Bool(true) {
        return Err("not an active member".into());
    }
    let g = read(api, p, expected)?;
    config::check_hex(g.field("group_id")?, 32)?;
    if s.get("node").is_some() && s.at("node").as_u64() != g.at("member").as_u64() {
        return Err("member changed during discovery".into());
    }
    Ok(g)
}

fn incarnation(g: &V, name: &str) -> Option<u64> {
    g.at("hosts")
        .as_list()?
        .iter()
        .find(|h| h.text("host") == name)?
        .at("member")
        .as_u64()
}

// A registry may contain disjoint groups of the same kind. The common
// case (one group covering every host) needs no additional probes.
fn unique(ctx: &Context, view: &V, p: &str, g: &V, end: Instant) -> Result<()> {
    let others: Vec<_> = view
        .list("hosts")?
        .iter()
        .map(|h| h.text("name"))
        .filter(|h| ctx.hosts.contains_key(*h) && incarnation(g, h).is_none())
        .collect();
    let until = budget(end, 2);
    for other in parallel(&others, |name| {
        let mut api = target(ctx, name, view, until)?;
        active(&mut api, p, None)
    })
    .into_iter()
    .flatten()
    {
        if other.at("group_id") != g.at("group_id") {
            return Err(
                format!("multiple {p} groups in this registry, choose --via MEMBER").into(),
            );
        }
    }
    Ok(())
}

fn peer(ctx: &Context, view: &V, p: &str, g: &V, name: &str, end: Instant) -> Result<(Api, V)> {
    let id = incarnation(g, name).ok_or("not in the confirmed group")?;
    let mut api = target(ctx, name, view, end)?;
    let next = active(&mut api, p, Some(g.field("group_id")?))?;
    if uint(&next, "member")? != id {
        return Err("different member incarnation".into());
    }
    Ok((api, next))
}

// Start on the verified registry connection. The first valid read pins
// the UUID and the member numbers for all further attempts.
fn discover(ctx: &Context, p: &str, expected: Option<&str>, end: Instant) -> Result<(Api, V, V)> {
    let (seed, view) = registry(ctx, None, end)?;
    let mut names = vec![seed.name.clone()];
    for h in view.list("hosts")? {
        let name = h.field("name")?;
        if name != seed.name && ctx.hosts.contains_key(name) {
            names.push(name.into());
        }
    }
    let mut first = Some(seed);
    let mut failures = vec![];
    for (i, name) in names.iter().enumerate() {
        let until = budget(end, names.len() - i);
        let mut open = || -> Result<_> {
            let mut api = match first.take() {
                Some(api) => api,
                None => target(ctx, name, &view, until)?,
            };
            api.io.get_mut().sock.until = until;
            let g = active(&mut api, p, expected)?;
            Ok((api, g))
        };
        match open() {
            Ok((api, g)) => {
                if expected.is_none() {
                    unique(ctx, &view, p, &g, end)?;
                }
                return Ok((api, view, g));
            }
            Err(e) => failures.push(format!("{name} ({})", e.1)),
        }
        if Instant::now() >= end {
            break;
        }
    }
    Err(format!(
        "no confirmed {p} member, check membership or use --via MEMBER: {}",
        failures.join(", ")
    )
    .into())
}

// A read or preflight may fail over. Actions and jobs are deliberately
// outside this loop, including when a write's response is lost.
fn select<T>(
    ctx: &Context,
    p: &str,
    expected: Option<&str>,
    end: Instant,
    probe: impl Fn(&mut Api, &V) -> Result<T>,
) -> Result<(Api, V, V, T)> {
    let (api, view, g) = discover(ctx, p, expected, end)?;
    let mut hosts = g
        .list("hosts")?
        .iter()
        .filter(|h| ctx.hosts.contains_key(h.text("host")))
        .collect::<Vec<_>>();
    hosts.sort_by_key(|h| (h.at("leader") != &V::Bool(true), h.text("host") != api.name));
    let mut first = Some(api);
    let mut failures = vec![];
    let mut code = 2;
    for (i, host) in hosts.iter().enumerate() {
        let name = host.field("host")?;
        let until = budget(end, hosts.len() - i);
        let mut attempt = || -> Result<_> {
            let (mut api, next) = if let Some(api) = first.take_if(|a| a.name == name) {
                (api, None)
            } else {
                let (api, next) = peer(ctx, &view, p, &g, name, until)?;
                (api, Some(next))
            };
            api.io.get_mut().sock.until = until;
            let result = probe(&mut api, next.as_ref().unwrap_or(&g))?;
            api.io.get_mut().sock.until = end;
            Ok((api, next, result))
        };
        match attempt() {
            Ok((api, next, result)) => return Ok((api, view, next.unwrap_or(g), result)),
            Err(e) => {
                if failures.is_empty() {
                    code = e.0;
                }
                failures.push(format!("{name} ({})", e.1));
            }
        }
        if Instant::now() >= end {
            break;
        }
    }
    Err(Error(
        code,
        format!("no available {p} endpoint: {}", failures.join(", ")),
    ))
}

pub fn locate(
    ctx: &Context,
    via: Option<&str>,
    p: &str,
    expected: Option<&str>,
    end: Instant,
) -> Result<(Api, V, V)> {
    if let Some(name) = via {
        let (mut api, view) = registry(ctx, Some(name), end)?;
        let g = read(&mut api, p, expected)?;
        return Ok((api, view, g));
    }
    let (api, view, g, ()) = select(ctx, p, expected, end, |_, _| Ok(()))?;
    Ok((api, view, g))
}

// Initialization has no group yet. Don't form a second group just
// because the first seed lacks this service or a host is unreachable.
fn initial(ctx: &Context, p: &str, end: Instant) -> Result<Api> {
    let (_, view) = registry(ctx, None, end)?;
    let mut hosts = view.list("hosts")?.to_vec();
    hosts.sort_by_key(|h| h.at("node").as_u64());
    let candidates = parallel(&hosts, |h| {
        let name = h.field("name")?;
        let mut api = target(ctx, name, &view, budget(end, 1))?;
        let providers = api.get("/v1/providers")?;
        if !providers
            .list("providers")?
            .iter()
            .any(|entry| entry.text("name") == p)
        {
            return Ok(None);
        }
        let status = api.call(p, "status", &obj!(), "read")?;
        if status.at("member") != &V::Bool(false) || status.get("stopped") != Some(&V::Null) {
            return Err(format!("{name} already has {p} membership or stopped state").into());
        }
        Ok((h.at("maintenance") == &V::Bool(false)
            && method(&providers, p, "init").ok() == Some("action"))
        .then_some(name.to_owned()))
    })
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    let name = candidates
        .into_iter()
        .flatten()
        .next()
        .ok_or("no eligible initial member, choose --via MEMBER")?;
    target(ctx, &name, &view, end)
}

pub fn request(
    ctx: &Context,
    o: &Options,
    r: &mut Request,
    end: Instant,
) -> Result<(Api, Option<V>)> {
    let p = r.provider;
    let m = r.method.as_str();
    if r.node.is_some() && o.via.is_some() {
        return Err("choose a single group endpoint".into());
    }
    let via = o.via.as_deref().or(r.node.as_deref());
    if via.is_some() || m == "init" {
        let mut api = match via {
            Some(name) => registry(ctx, Some(name), end)?.0,
            None => initial(ctx, p, end)?,
        };
        // A forced status is a diagnostic: even a stopped or unjoined
        // host must be able to report its own state.
        if m != "status" {
            let status = api.call(p, "status", &obj!(), "read")?;
            if status.get("stopped") != Some(&V::Null)
                || status.at("member").as_bool() != Some(m != "init")
            {
                return Err("wrong group membership or stopped member".into());
            }
        }
        commands::ready(&mut api, p, m, &r.kind)?;
        return Ok((api, None));
    }
    let (mut api, view, g, reply) = select(ctx, p, None, end, |api, _| {
        if matches!(m, "host_remove" | "host_replace") && r.body.text("host") == api.name {
            return Err("choose a surviving member".into());
        }
        commands::ready(api, p, m, &r.kind)?;
        if r.kind == "read" && !o.dry {
            return api.call(p, m, &r.body, "read").map(Some);
        }
        Ok(None)
    })?;
    if p == "nbs" && m == "volume_snapshot" {
        let disk = volume(&mut api, r.body.field("volume")?)?;
        if let Some(writer) = disk.at("writer").as_str().filter(|w| *w != api.name) {
            let (mut owner, _) = peer(ctx, &view, p, &g, writer, end)?;
            commands::ready(&mut owner, p, m, &r.kind)?;
            api = owner;
        }
    }
    if p == "nbs" && m == "device_drain" && r.body.get("host").is_none() {
        let devices = api.call(p, "devices", &obj!(), "read")?;
        let mut matching = devices
            .list("devices")?
            .iter()
            .filter(|d| d.text("id") == r.body.text("device"));
        let owner = matching
            .next()
            .ok_or("device not registered")?
            .field("host")?;
        if matching.next().is_some() {
            return Err("ambiguous device, specify --target-host".into());
        }
        r.body.put("host", string(owner))?;
    }
    Ok((api, reply))
}
