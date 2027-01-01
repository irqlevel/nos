//! Declarative provisioning. Use normal capacity admission and the durable
//! create receipt. Only the exact UUID returned by that job can be bound.
use super::*;
use std::collections::BTreeMap;

#[derive(Default, Clone)]
pub(super) struct Fields(pub BTreeMap<String, String>);

pub(super) fn recipe(m: &Manifest) -> Result<V> {
    if m.kind != "VirtualMachine"
        || !nbsmeta::valid_name(&m.name)
        || m.power.is_none()
        || m.fields.iter().any(|k| {
            !matches!(
                k.as_str(),
                "name"
                    | "uuid"
                    | "config_sha256"
                    | "kind"
                    | "apiVersion"
                    | "depends_on"
                    | "cpus"
                    | "memory"
                    | "size"
                    | "cpu_model"
                    | "image"
                    | "network"
                    | "firewall"
                    | "placement"
                    | "power"
                    | "restart"
                    | "tsc_mhz"
            )
        })
    {
        return Err("VirtualMachine requires a valid name, power and supported VM fields".into());
    }
    let f = &m.machine.0;
    let get = |k: &str| {
        f.get(k)
            .map(String::as_str)
            .ok_or_else(|| Error(2, format!("missing spec.{k}")))
    };
    let image = get("image")?;
    let network = get("network")?;
    let firewall = get("firewall")?;
    if !image.strip_prefix("nbs:").is_some_and(nbsmeta::valid_name)
        || !network
            .strip_prefix("vnet:")
            .is_some_and(vnetmeta::valid_network_name)
        || label(firewall).is_err()
    {
        return Err("expected an NBS image, VNet network and firewall".into());
    }
    let policy = f.get("placement").map_or("spread", String::as_str);
    let restart = f.get("restart").map_or("never", String::as_str);
    if !matches!(policy, "spread" | "pack") || !matches!(restart, "never" | "here" | "anywhere") {
        return Err("use spread|pack and never|here|anywhere".into());
    }
    // Parse using the same descriptor and units as imperative VM creation.
    // Credentials and cloud-init content are intentionally excluded from RDB.
    let mut args = vec![
        "create".into(),
        m.name.clone(),
        "--cpus".into(),
        m.cpus.ok_or("missing spec.cpus")?.to_string(),
    ];
    for k in ["image", "memory", "size", "network", "firewall"] {
        args.extend([format!("--{k}"), get(k)?.to_owned()]);
    }
    args.extend([
        "--cpu-model".into(),
        f.get("cpu_model").cloned().unwrap_or_else(|| "host".into()),
    ]);
    if let Some(rate) = f.get("tsc_mhz") {
        args.extend(["--tsc-mhz".into(), rate.clone()]);
    }
    let opts = Options {
        node: None,
        via: None,
        dry: true,
        wait: None,
        timeout: Duration::ZERO,
        format: String::new(),
        resource: operations::Resource::Standalone,
    };
    let body = request::Request::parse("vm", Args(args), &opts, false)?.body;
    if uint(&body, "size_bytes")? % (1 << 20) != 0 {
        return Err("root volume size must be a whole number of MiB".into());
    }
    Ok(obj!("create"=>body,"placement"=>string(policy),"restart"=>string(restart)))
}

pub(super) fn command(
    ctx: &Context,
    o: &Options,
    cmd: &str,
    m: &Manifest,
    reviewed: Option<&V>,
    adopt: bool,
) -> Result<V> {
    if ctx.control.is_empty() || ctx.direct {
        return Err("VirtualMachine needs a bound control database".into());
    }
    let end = o.deadline();
    let name = &m.name;
    let spec = recipe(m)?;
    let power = m.power.as_deref().ok_or("missing power")?;
    let base = database::params(ctx);
    let mut db = database::control(ctx)?;
    if let Some(row) = database::current(&mut db, &base, &format!("resources/vm/{name}"))? {
        let doc = managed::document(ctx, &row)?;
        if doc.at("recipe") != &spec {
            return Err(
                "existing VM has a different or unmanaged creation spec, no replacement attempted"
                    .into(),
            );
        }
        let uuid = doc.field("uuid")?;
        if m.uuid.as_deref().is_some_and(|u| u != uuid)
            || m.config_sha256
                .as_deref()
                .is_some_and(|h| h != doc.text("config_sha256"))
        {
            return Err("VM UUID or configuration pin differs".into());
        }
        if reviewed.is_some_and(|p| p.text("uuid") != uuid) {
            return Err("VM identity changed after preflight".into());
        }
        let mut result = managed::power_manifest(ctx, o, cmd, name, Some((uuid, power)), reviewed)?;
        result.put("resource", string("VirtualMachine"))?;
        return Ok(result);
    }
    if reviewed.is_some_and(|p| p.text("action") != "create")
        || matches!(o.resource, operations::Resource::Verify)
    {
        return Err("VM disappeared after preflight".into());
    }
    let all = inventory::scan(ctx, o, inventory::Inventory::Vms, end)?;
    if adopt {
        let uuid = m.uuid.as_deref().ok_or("--adopt requires metadata.uuid")?;
        let hash = m
            .config_sha256
            .as_deref()
            .ok_or("--adopt requires metadata.config_sha256")?;
        config::check_hex(hash, 64)?;
        let row = all.unique(name)?;
        let owner = row.field("owner")?;
        let opts = Options {
            node: Some(owner.into()),
            dry: o.dry || cmd != "apply",
            ..o.clone()
        };
        let mut args = Args(vec![
            "--restart".into(),
            spec.field("restart")?.into(),
            "--power".into(),
            power.into(),
        ]);
        if spec.text("restart") == "anywhere" {
            args.0.extend(["--standby".into(), "auto".into()]);
        }
        let mut reply = managed::adopt(
            ctx,
            &opts,
            args,
            name,
            &mut db,
            None,
            Some((uuid, &spec, Some(hash))),
        )?;
        reply.put("change", V::Bool(true))?;
        reply.put("action", string("adopt"))?;
        if !opts.dry && o.wait == Some(true) {
            managed::power_manifest(ctx, o, "wait", name, Some((uuid, power)), None)?;
            reply.put("ready", V::Bool(true))?;
        }
        return Ok(reply);
    }
    if m.uuid.is_some() || m.config_sha256.is_some() {
        return Err("pinned VM was not found in control, review --adopt".into());
    }
    all.require_absent(name)?;
    let mut body = spec.at("create").clone();
    let (mut owner, plan) = placement::select(
        ctx,
        &Options {
            dry: false,
            ..o.clone()
        },
        &body,
        Some(spec.field("placement")?),
        end,
    )?;
    let host = owner.name.clone();
    let pin = identity(&all.view, &host)?;
    let mut result = obj!("kind"=>string("VirtualMachine"),"name"=>string(name),"action"=>string("create"),
        "owner"=>string(&host),"change"=>V::Bool(true),"revision"=>pin.clone(),"desired"=>string(power),"spec"=>spec.clone());
    if spec.text("restart") == "anywhere" {
        let spare = placement::standby(ctx, &all.view, &host, name, &body, end)?;
        result.put("standby", identity(&all.view, &spare)?)?;
        if reviewed.is_some_and(|p| p.at("standby") != result.at("standby")) {
            return Err("standby changed since preflight".into());
        }
    }
    if reviewed.is_some_and(|p| p.at("revision") != &pin) {
        return Err("selected host changed after preflight".into());
    }
    managed::route(ctx, &mut owner, &all.view)?;
    commands::ready(&mut owner, "vmctl", "bind", "action")?;
    commands::ready(&mut owner, "vmctl", "power", "job")?;
    commands::check_root_clone(ctx, &mut owner, &body, end)?;
    if o.dry || cmd != "apply" {
        return Ok(result);
    }
    body.put("check_capacity", V::Bool(true))?;
    body.put("budget_group", string(&ctx.control))?;
    for k in ["reserved_cpus", "reserved_mib"] {
        body.put(k, plan.at(k).clone())?;
    }
    let job = operations::submit_reserved(
        ctx,
        &mut owner,
        "create",
        &body,
        true,
        plan.get("capacity_revision"),
    )?;
    let uuid = job.at("result").field("uuid").map_err(|_| {
        Error(
            4,
            "create returned no UUID, inspect the stopped VM before adoption".into(),
        )
    })?;
    let mut args = Args(vec![
        "--restart".into(),
        spec.field("restart")?.into(),
        "--power".into(),
        power.into(),
    ]);
    if let Some(spare) = result.get("standby") {
        args.0.extend([
            "--standby".into(),
            spare.field("name")?.into(),
            "--prepare".into(),
        ]);
    }
    let opts = Options {
        node: Some(host.clone()),
        ..o.clone()
    };
    let binding = managed::adopt(
        ctx,
        &opts,
        args,
        name,
        &mut database::control(ctx)?,
        None,
        Some((uuid, &spec, None)),
    )
    .map_err(|e| {
        Error(
            4,
            format!(
                "created {name} ({uuid}) on {host}, inspect placement before retrying: {}",
                e.1
            ),
        )
    })?;
    result.put("uuid", string(uuid))?;
    result.put("operation", job.at("operation").clone())?;
    result.put("placement_revision", binding.at("revision").clone())?;
    result.put("applied", V::Bool(true))?;
    if o.wait == Some(true) {
        let verified = managed::power_manifest(ctx, o, "wait", name, Some((uuid, power)), None)?;
        result.put("ready", verified.at("ready").clone())?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    const VM: &str = r#"apiVersion = "nos/v1alpha1"
kind = "VirtualMachine"
[metadata]
name = "web"
[spec]
image = "nbs:ubuntu"
cpus = 2
memory = "2GiB"
size = "8GiB"
network = "vnet:lan"
firewall = "default"
power = "stopped"
"#;
    #[test]
    fn guarded_creation() {
        let spec = recipe(&manifest(VM).unwrap()).unwrap();
        assert_eq!(spec.at("create").at("memory_mib").as_u64(), Some(2048));
        assert_eq!(spec.at("create").at("size_bytes").as_u64(), Some(8 << 30));
        for change in [
            "password = \"abc\"",
            "url = \"http://example.org\"",
            "restart = \"always\"",
            "size_mib = 3",
            "cpu_model = \"unknown\"",
        ] {
            assert!(manifest(&format!("{VM}{change}\n")).is_err(), "{change}");
        }
        assert!(manifest(&VM.replace("nbs:ubuntu", "ubuntu")).is_err());
        assert!(manifest(&VM.replace("VirtualMachine", "VMSettings")).is_err());
    }
}
