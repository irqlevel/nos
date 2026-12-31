// Server only. Shared operations are small RDB records, never job parameters,
// results, credentials, or client certificates. The local store pins IDs.
import { randomBytes } from 'node:crypto';
import { api, type HostLink } from './nosapi';
import { host, hosts, link } from './hosts';
import { store } from './store';
import { json, refused } from './route';

type Data = Record<string, unknown>;
type Binding = { cluster: string; database: string };
type Control = Binding & { member: HostLink; node: string; incarnation: string };

function object(v: unknown): Data {
  if (!v || typeof v !== 'object' || Array.isArray(v)) throw Error('Invalid RDB response');
  return v as Data;
}
function text(v: unknown): string {
  if (typeof v !== 'string' || !v) throw Error('Missing control identity');
  return v;
}
export async function request(h: HostLink, path: string, params?: Data): Promise<Data> {
  const r = await api(h, params ? 'POST' : 'GET', '/v1/' + path, params);
  if (r.status !== 200) throw Error('Control read or checkpoint failed (' + r.status + ')');
  return object(r.json);
}

export async function connection(h: HostLink): Promise<Control | null> {
  const local = store();
  const pin = 'rdb-host-' + h.id;
  const bound = local.prepare('SELECT value FROM settings WHERE key=?').get(pin)?.value;
  const providers = (await request(h, 'providers')).providers;
  if (!Array.isArray(providers)) throw Error('Invalid provider catalogue');
  if (!providers.some(p => p.name === 'cluster')) {
    if (bound) throw Error('Bound control member unavailable');
    return null;
  }
  const status = await request(h, 'call/cluster/status', {});
  if (!status.member || !status.cluster_id) {
    if (bound) throw Error('Registry identity unavailable');
    return null;
  }
  const cluster = text(status.cluster_id);
  if (bound && cluster !== bound) throw Error('Registry changed');
  const node = text(object(status.this_host).name);
  const key = 'rdb-cluster-' + cluster;
  const expected = local.prepare('SELECT value FROM settings WHERE key=?').get(key)?.value;
  const known = local.prepare('SELECT value FROM settings WHERE key=?');
  const peers = hosts().filter(other => other.id !== h.id);
  // The local member and pinned routes answer most calls. Only scan
  // unbound endpoints when there is no usable route among those.
  async function* routes() {
    yield h;
    const unknown: HostLink[] = [];
    for (const other of peers) {
      const pin = known.get('rdb-host-' + other.id)?.value;
      if (pin === cluster) yield link(other);
      else if (!pin) unknown.push(link(other));
    }
    for (let i = 0; i < unknown.length; i += 4) {
      const batch = await Promise.all(unknown.slice(i, i + 4).map(async remote => {
        const info = await request(remote, 'call/cluster/status', {}).catch(() => null);
        return info?.member && !info.stopped && info.cluster_id === cluster ? remote : null;
      }));
      for (const remote of batch) if (remote) yield remote;
    }
  }
  let configured = Boolean(expected || bound);
  for await (const member of routes()) {
    try {
      if (member.id === h.id && !providers.some(p => p.name === 'rdb')) continue;
      const registry = await request(member, 'call/cluster/inventory', {});
      if (!registry.confirmed || registry.cluster_id !== cluster || !Array.isArray(registry.hosts) ||
          !registry.hosts.some(row => row.name === node && row.node === status.node && row.key === object(status.this_host).key)) throw Error('Unconfirmed registry');
      const list = (await request(member, 'call/rdb/list', {})).databases;
      if (!Array.isArray(list)) throw Error('No database inventory');
      const slot = list.find(d => d.name === 'control');
      if (!slot || (!slot.member && !slot.stopped)) continue;
      configured = true;
      if (slot.stopped) continue;
      const db = await request(member, 'call/rdb/status', { name: 'control' });
      const database = text(db.group_id);
      if (!db.confirmed || database !== slot.group_id || (expected && database !== expected)) continue;
      // Concurrent first reads may discover two groups. Never replace the pin.
      local.prepare('INSERT OR IGNORE INTO settings(key,value) VALUES (?,?)').run(key, database);
      local.prepare('INSERT OR IGNORE INTO settings(key,value) VALUES (?,?)').run(pin, cluster);
      const read = local.prepare('SELECT value FROM settings WHERE key=?');
      if (read.get(key)?.value !== database || read.get(pin)?.value !== cluster) throw Error('Control identity changed');
      return { member, cluster, node, database, incarnation: String(status.node) };
    } catch {
      configured = true;
    }
  }
  if (configured) throw Error('Control database unavailable or identity changed');
  return null;
}

function params(c: Control) { return { name: 'control', group_id: c.database }; }

async function checkpoint(c: Control, record: Data, expected: unknown) {
  const r = await request(c.member, 'call/rdb/checkpoint', {
    ...params(c), operation: record.id, expected, value: JSON.stringify(record),
  });
  if (!r.matched || typeof r.changed !== "number" || r.changed < 1 || !r.revision) throw Error('Conflicting checkpoint');
  return r.revision;
}

async function identity(h: HostLink, c: Control) {
  const [owner, info] = await Promise.all([request(h, 'host'), request(h, 'call/system/info', {})]);
  return { name: c.node, id: text(owner.id), boot: text(info.boot_id) };
}

/** A missing capability on an unmanaged host leaves the normal job path intact.
 * With a binding there is never a fallback after an uncertain submission. */
export async function trackedVmJob(hostId: string, method: string, body: unknown,
    selected?: Binding & { node: string; incarnation: string; revision: string }): Promise<Response | null> {
  const row = host(hostId);
  if (!row) return null;
  let operation: number | undefined;
  let submitted = false;
  try {
    const h = link(row);
    const c = await connection(h);
    if (!c) return null;
    if (selected && (c.node !== selected.node || c.incarnation !== selected.incarnation ||
        c.database !== selected.database || c.cluster !== selected.cluster)) throw Error('Placement changed');
    operation = randomBytes(6).readUIntBE(0, 6) + 1;
    const resource = method === 'create' ? text(object(body).name) : '';
    const tracked = method === 'create';
    if (tracked) {
      const providers = (await request(h, 'providers')).providers;
      const methods = Array.isArray(providers) && providers.find(p => p.name === 'vmctl')?.methods;
      if (!Array.isArray(methods) || !['submit', 'receipt'].every(m => methods.some(x => x.name === m && x.kind === 'action')))
        throw Error('Host does not support create receipts');
    }
    let capacity;
    if (tracked) {
      const key = 'capacity/' + c.node;
      const rows = (await request(c.member, 'call/rdb/get', { ...params(c), key })).entries;
      if (!Array.isArray(rows) || rows.length > 1 || (rows.length === 1 && (rows[0].key !== key ||
          !rows[0].modified || rows[0].reserved_cpus == null || rows[0].reserved_mib == null)))
        throw Error('Invalid capacity record');
      capacity = rows[0];
      if (selected && String(capacity?.modified ?? 0) !== selected.revision) throw Error('Capacity changed');
    }
    const plan = { kind: 'job', provider: 'vm', method, host: c.node, resource,
      ...(tracked ? { dispatch: 'receipt-v1', capacity_revision: capacity?.modified ?? 0 } : {}) };
    const record = { cluster: c.cluster, id: operation, plan, 'sent-run': await identity(h, c) };
    const rev = await checkpoint(c, record, 0);
    submitted = true;
    const result = tracked
      ? await api(h, 'POST', '/v1/call/vmctl/submit', { ...object(body), operation_id: operation,
        budget_group: c.database, reserved_cpus: capacity?.reserved_cpus ?? 0, reserved_mib: capacity?.reserved_mib ?? 0,
        claim_rev: rev, control_group: c.database, owner_boot: record['sent-run'].boot })
      : await api(h, 'POST', '/v1/jobs/vm/' + method, body);
    if (tracked && result.status !== 200) throw Error('Check create receipt');
    if (!tracked && result.status !== 202) {
      if (result.status >= 400 && result.status < 500) {
        await checkpoint(c, { ...record, complete: true, outcome: 'refused' }, rev);
      }
      return json(result.status, result.json);
    }
    const job = object(result.json);
    if (!job.id) throw Error('Missing job ID');
    const accepted = { ...record, 'job-run': job.id, ...(tracked ? { claim_rev: rev } : {}) };
    try {
      await checkpoint(c, accepted, rev);
    } catch (e) {
      if (!tracked) throw e;
      const fresh = await request(c.member, 'call/rdb/get', { ...params(c), key: 'operations/' + operation });
      const done = Array.isArray(fresh.entries) && fresh.entries.length === 1 && object(JSON.parse(text(fresh.entries[0].value)));
      if (!done || !done.complete || Object.entries(accepted).some(([k, v]) =>
        JSON.stringify(done[k]) !== JSON.stringify(v))) throw e;
    }
    return json(202, { ...job, operation });
  } catch (e) {
    return refused(503, 'control', submitted ? 'Check operation ' + operation + ' before retrying' : String(e));
  }
}

/** Show only a summary. Rechecking an accepted job never submits another job. */
export async function operations(hostId: string, verify?: string, after?: string | null): Promise<Response> {
  const row = host(hostId);
  if (!row) return refused(404, 'not_found', 'No such host');
  try {
    const h = link(row);
    const c = await connection(h);
    if (!c) return json(200, { configured: false });
    if (!verify && after != null) {
      if (!/^(0|[1-9][0-9]{0,19})$/.test(after)) return refused(400, 'invalid', 'Invalid revision');
      // An old member or a compacted watch requires a fresh, consistent scan.
      const page = await request(c.member, 'call/rdb/watch',
        { ...params(c), prefix: 'operations/', after }).catch(() => null);
      if (page && Array.isArray(page.batches) && !page.batches.length && page.more === false &&
          /^\d{1,20}$/.test(String(page.revision)) && BigInt(String(page.revision)) >= BigInt(after)) {
        return json(200, { configured: true, database: c.database, unchanged: true, revision: page.revision });
      }
    }
    let cursor = {};
    let last = '';
    let revision: unknown;
    const items = [];
    do {
      const r = verify
        ? await request(c.member, 'call/rdb/get', { ...params(c), key: 'operations/' + verify })
        : await request(c.member, 'call/rdb/scan', { ...params(c), prefix: 'operations/', ...cursor });
      if (!Array.isArray(r.entries) || !/^\d{1,20}$/.test(String(r.revision)) ||
          typeof r.more !== 'boolean' || (revision !== undefined && r.revision !== revision)) throw Error('Stale page');
      revision = r.revision;
      for (const entry of r.entries) {
        if (typeof entry.key !== 'string' || entry.key <= last) throw Error('Invalid RDB cursor');
        last = entry.key;
        const op = object(JSON.parse(text(entry.value)));
        if (op.cluster !== c.cluster || last !== 'operations/' + op.id) throw Error('Foreign operation');
        const plan = object(op.plan);
        const local = plan.kind === 'job' && plan.provider === 'vm' && plan.host === c.node;
        const tracked = plan.method === 'create' && plan.dispatch === 'receipt-v1' && Boolean(op['sent-run']);
        const check = local && (tracked || Boolean(op['job-run']));
        if (verify) {
          if (verify !== String(op.id) || !check) throw Error('Wrong job identity');
          if (op.complete) return json(200, { complete: true });
          const sent = object(op['sent-run']);
          const owner = await identity(h, c);
          if (sent.id !== owner.id || sent.name !== owner.name) throw Error('Job owner changed');
          let outcome: string;
          if (tracked) {
            const claim = op.claim_rev ?? entry.modified;
            if (op['job-run'] && !op.claim_rev) throw Error('Missing claim revision');
            const receipt = await request(h, 'call/vmctl/receipt', { operation_id: op.id, claim_rev: claim,
              control_group: c.database, owner_boot: text(sent.boot), name: text(plan.resource), seal: !op['job-run'] });
            const id = String(receipt.id);
            if (op['job-run'] && String(op['job-run']) !== id) throw Error('Create receipt changed');
            if (id === '0' && receipt.state === 'absent') {
              outcome = 'not_submitted';
            } else {
              if (!/^[1-9][0-9]{0,19}$/.test(id)) throw Error('Missing job ID');
              if (receipt.state === 'queued' || receipt.state === 'running') return json(200, { complete: false });
              outcome = text(receipt.state);
              if (!['ok', 'failed', 'interrupted'].includes(outcome)) throw Error('Invalid receipt state');
              op['job-run'] = receipt.id;
              op.claim_rev = claim;
            }
          } else {
            const id = String(op['job-run']);
            if (sent.boot !== owner.boot || !/^\d{1,20}$/.test(id)) throw Error('Job boot changed');
            const job = await request(h, 'jobs/' + id + '?notes_since=0');
            if (String(job.id) !== id || job.provider !== plan.provider || job.method !== plan.method)
              throw Error('Job identity changed');
            if (job.state !== 'done') return json(200, { complete: false });
            outcome = text(job.status) === 'ok' ? 'ok' : 'failed';
          }
          try {
            await checkpoint(c, { ...op, complete: true, outcome }, entry.modified);
          } catch (e) {
            // A concurrent controller can commit this exact observation first.
            const fresh = await request(c.member, 'call/rdb/get', { ...params(c), key: last });
            if (!Array.isArray(fresh.entries) || fresh.entries.length !== 1 || fresh.entries[0].key !== last) throw e;
            const done = object(JSON.parse(text(fresh.entries[0].value)));
            if (done.complete !== true || done.outcome !== outcome ||
                Object.keys(op).some(k => JSON.stringify(done[k]) !== JSON.stringify(op[k]))) throw e;
          }
          return json(200, { complete: true });
        }
        items.push({ id: String(op.id), kind: plan.kind === 'job' ? 'vm.' + text(plan.method) : text(plan.kind),
          node: typeof plan.host === 'string' ? plan.host : '', complete: op.complete === true,
          outcome: typeof op.outcome === 'string' ? op.outcome : '', check });
      }
      if (verify) return refused(404, 'not_found', 'Operation not found');
      if (!r.more) break;
      if (!r.entries.length || items.length >= 65536) throw Error('Invalid RDB page');
      cursor = { after: last, revision };
    } while (true);
    return json(200, { configured: true, database: c.database, revision, items });
  } catch (e) {
    return refused(503, 'control', String(e));
  }
}

/** Bind each power change to the actual folder, registry, placement and
 * decision the operator saw. The controller performs the host action. */
export async function managedPower(hostId: string, name: string, body?: unknown): Promise<Response> {
  const row = host(hostId);
  if (!row) return refused(404, 'not_found', 'No such host');
  try {
    const h = link(row);
    const c = await connection(h);
    if (!c) throw Error('Control database unavailable');
    async function read(c: Control, key: string) {
      const r = await request(c.member, 'call/rdb/get', { ...params(c), key });
      if (!Array.isArray(r.entries) || r.entries.length !== 1 || r.entries[0].key !== key) {
        throw Error('Missing placement record');
      }
      return object(r.entries[0]);
    }
    const observed = await request(h, 'call/vm/get', { name });
    const spec = await read(c, 'resources/vm/' + name);
    const plan = object(JSON.parse(text(spec.value)));
    const decision = await read(c, 'desired/' + name);
    const value = text(decision.value);
    const standby = value.startsWith('standby-');
    const owner = text(standby ? plan.standby : plan.host);
    const vm = object(observed.vm);
    const id = plan.host === c.node ? plan.node : plan.standby === c.node ? plan.standby_id : null;
    if (!id || String(id) !== c.incarnation || text(observed.config_sha256) !== text(plan.config_sha256)) {
      throw Error('VM configuration or member identity changed');
    }
    if (observed.control_group !== c.database || plan.cluster !== c.cluster || plan.name !== name ||
        text(vm.uuid) !== text(plan.uuid) || spec.created !== decision.created || !spec.created ||
        !decision.modified || !/^(?:standby-)?(?:running|stopped)$|^fencing$/.test(value)) {
      throw Error('Placement identity changed');
    }
    const local = owner === c.node && value !== 'fencing';
    if (body === undefined) {
      return json(200, { owner, local, revision: String(decision.modified),
        power: value.replace(/^standby-/, ''), policy: plan.restart });
    }
    const { power, revision, uuid } = object(body);
    if (!local || uuid !== plan.uuid || revision !== String(decision.modified) ||
        (power !== 'running' && power !== 'stopped')) {
      return refused(409, 'conflict', 'Reload the VM placement');
    }
    const reply = await request(c.member, 'call/rdb/placement', {
      ...params(c), vm: name, action: 'power', power, expected: decision.modified,
    });
    if (!reply.matched) throw Error('Placement changed');
    return json(200, { committed: true, power });
  } catch (e) {
    return refused(503, 'control', String(e));
  }
}
