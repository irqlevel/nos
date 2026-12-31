// Pin a dashboard and each placement to one registry. A panel hostname
// is a display label. Only the authenticated registry name and incarnation
// identify a scheduling target.
import { connection, request, trackedVmJob } from './control';
import { host, hosts, link } from './hosts';
import { json, refused } from './route';

type Data = Record<string, unknown>;
type Member = { name: string; key: string; node: number | string; maintenance: boolean; vote: string };
type Peer = { id: string; member: Member };

async function scope(id: string) {
  const first = host(id);
  if (!first) throw Error('Unknown host');
  const control = await connection(link(first));
  if (!control) throw Error('No control database');
  const registry = await request(control.member, 'call/cluster/inventory', {});
  if (!registry.confirmed || registry.cluster_id !== control.cluster || !Array.isArray(registry.hosts))
    throw Error('Unconfirmed registry');
  const members: Member[] = registry.hosts;
  const peers = new Map<string, Peer>();
  const enrolled = hosts();
  for (let i = 0; i < enrolled.length; i += 4) {
    await Promise.all(enrolled.slice(i, i + 4).map(async row => {
      const me = await request(link(row), 'call/cluster/status', {}).catch(() => null);
      if (!me?.member || me.stopped || me.cluster_id !== control.cluster) return;
      const ipc = me.this_host as Data | null;
      const member = members.find(m => m.name === ipc?.name && m.key === ipc.key && String(m.node) === String(me.node));
      if (!member) return;
      if (peers.has(member.name)) throw Error('Duplicate enrolled identity for ' + member.name);
      peers.set(member.name, { id: row.id, member });
    }));
  }
  return { control, members, peers, seed: link(first) };
}

async function records(c: Awaited<ReturnType<typeof scope>>['control'], prefix: string) {
  const all = new Map<string, Data>();
  let cursor = {};
  let rev: unknown;
  let after = '';
  for (;;) {
    const page = await request(c.member, 'call/rdb/scan', { name: 'control', group_id: c.database, prefix, ...cursor });
    if (!Array.isArray(page.entries) || typeof page.more !== 'boolean' || (rev !== undefined && rev !== page.revision))
      throw Error('Control revision changed');
    rev = page.revision;
    for (const e of page.entries) {
      if (typeof e.key !== 'string' || !e.key.startsWith(prefix) || e.key <= after) throw Error('Unexpected cursor');
      all.set(e.key.slice(prefix.length), e);
      after = e.key;
    }
    if (!page.more) return all;
    if (!page.entries.length || all.size >= 65536) throw Error('Invalid RDB page');
    cursor = { after, revision: rev };
  }
}

export async function overview(id: string) {
  try {
    const { control: c, members, peers } = await scope(id);
    const [db, budgets, desired, plans] = await Promise.all([
      request(c.member, 'call/rdb/status', { name: 'control' }), records(c, 'capacity/'), records(c, 'desired/'), records(c, 'resources/vm/'),
    ]);
    if (!db.confirmed || db.group_id !== c.database || !Array.isArray(db.hosts)) throw Error('Control identity changed');
    function decision(m: Member, vm: Data) {
      const spec = plans.get(String(vm.name));
      const goal = desired.get(String(vm.name));
      if (!spec?.created || spec.created !== goal?.created || typeof spec.value !== 'string' || !vm.uuid) return;
      const plan = JSON.parse(spec.value);
      if (plan.cluster !== c.cluster || plan.name !== vm.name || plan.uuid !== vm.uuid) return;
      const node = m.name === plan.host ? plan.node : m.name === plan.standby ? plan.standby_id : null;
      if (node && String(node) === String(m.node)) return goal.value;
    }
    const nodes = [];
    for (let i = 0; i < members.length; i += 4) {
      nodes.push(...await Promise.all(members.slice(i, i + 4).map(async m => {
        const node = peers.get(m.name);
        const row = node && host(node.id);
        const reservation = budgets.get(m.name);
        const base = { name: m.name, vote: m.vote, maintenance: m.maintenance, id: row?.id,
          reservedCpu: Number(reservation?.reserved_cpus ?? 0), reservedMiB: Number(reservation?.reserved_mib ?? 0) };
        if (!row) return { ...base, cpus: undefined, memory: undefined, vms: undefined };
        const h = link(row);
        const [cpu, memory, inventory, worker, storage] = await Promise.all([
          request(h, 'call/system/info', {}).catch(() => null),
          request(h, 'call/system/memory', {}).catch(() => null),
          request(h, 'call/vm/list', {}).catch(() => null),
          request(h, 'call/control/status', {}).catch(() => null),
          request(h, 'call/nbs/status', {}).catch(() => null),
        ]);
        const vms = Array.isArray(inventory?.vms) ? inventory.vms.map(vm => ({
          name: vm.name, state: vm.state, cpus: vm.cpus, mib: vm.memory_mib, desired: decision(m, vm),
        })) : undefined;
        return { ...base, cpus: cpu?.cpus, memory: memory?.total_bytes, free: memory?.free_bytes,
          vms, volumes: storage?.member && !storage.stopped ? storage.volumes : undefined,
          worker: worker?.enabled && worker.group_id !== c.database ? undefined : worker?.enabled, blocked: worker?.blocked, epoch: worker?.controller_epoch };
      })));
    }
    return json(200, { group: c.database, nodes, revision: db.revision, keys: db.keys, bytes: db.bytes,
      members: db.hosts.map(m => ({ name: m.host, vote: m.vote, leader: m.leader })),
      partial: nodes.some(n => !('vms' in n) || !n.vms || !n.cpus || !n.memory) });
  } catch (e) { return refused(503, 'cluster', String(e)); }
}

// A shared name does not identify a disk or a network across groups.
async function dependencies(h: ReturnType<typeof link>, node: string, p: Data) {
  async function group(provider: string) {
    const g = await request(h, 'call/' + provider + '/inventory', {});
    if (!g.confirmed || !g.group_id || !g.applied || !g.member || !Array.isArray(g.hosts) ||
        !g.hosts.some(row => row.host === node && row.member === g.member)) throw Error('Unconfirmed ' + provider + ' group');
    return g.group_id;
  }
  const network = p.network ? await group('vnet') : null;
  if (!p.image) return JSON.stringify([network]);
  const storage = await group('nbs');
  const image = await request(h, 'call/nbs/volume', { name: p.image, confirmed: true });
  if (image.name !== p.image || !image.volume || !['image', 'snapshot'].includes(String(image.kind)) ||
      image.health !== 'ok') throw Error('Image unavailable');
  return JSON.stringify([network, storage, image.volume, image.kind, image.size]);
}

export async function schedule(id: string, value: unknown) {
  try {
    const { policy, params: p } = value as { policy: string; params: Data };
    if (!['spread', 'pack'].includes(policy) || !p || typeof p.name !== 'string' ||
        !Number.isSafeInteger(p.cpus) || !Number.isSafeInteger(p.memory_mib) ||
        Boolean(p.url) === Boolean(p.image) || (p.image && (typeof p.image !== 'string' || !/^[a-z0-9][a-z0-9._-]{0,62}$/.test(p.image))) ||
        Object.keys(p).some(key => !['name', 'os', 'memory_mib', 'cpus', 'size_bytes', 'image', 'url', 'network', 'firewall', 'password'].includes(key)) ||
        (p.network && !String(p.network).startsWith('vnet:')) || (p.firewall && !p.network && p.firewall !== 'default'))
      return refused(400, 'placement', 'Choose a URL or NBS image without host-specific resources');
    const { control: c, peers, seed } = await scope(id);
    const wanted = await dependencies(seed, c.node, p);
    const ranked = await request(c.member, 'call/control/schedule', { policy, group_id: c.database,
      cpus: p.cpus, memory_mib: p.memory_mib });
    if (ranked.cluster_id !== c.cluster || ranked.group_id !== c.database || !Array.isArray(ranked.candidates))
      throw Error('Scheduler returned a different cluster');
    for (const candidate of ranked.candidates) {
      const peer = peers.get(candidate.host);
      const row = peer && host(peer.id);
      if (!peer || !row || peer.member.maintenance || String(peer.member.node) !== String(candidate.capacity?.node)) continue;
      const h = link(row);
      const probe: Data = { budget_group: c.database, reserved_cpus: candidate.reserved_cpus, reserved_mib: candidate.reserved_mib };
      for (const key of ['name', 'os', 'memory_mib', 'cpus', 'size_bytes', 'image', 'network', 'firewall']) {
        if (p[key] !== undefined) probe[key] = p[key];
      }
      const fit = await request(h, 'call/vm/capacity', probe).catch(() => null);
      if (!fit?.folder || await dependencies(h, peer.member.name, p).catch(() => null) !== wanted) continue;
      const check = await request(c.member, 'call/cluster/inventory', {});
      if (!check.confirmed || check.cluster_id !== c.cluster || !Array.isArray(check.hosts) ||
          !check.hosts.some(m => m.name === peer.member.name && m.node === peer.member.node && m.key === peer.member.key && m.maintenance === false))
        throw Error('Target changed or is draining');
      // Stop after selecting a host, including on an indeterminate response.
      const result = await trackedVmJob(row.id, 'create', { ...p, check_capacity: true },
        { database: c.database, cluster: c.cluster, node: peer.member.name, incarnation: String(peer.member.node),
          revision: String(candidate.capacity_revision) });
      if (!result) throw Error('Control route changed');
      if (!result.ok) return result;
      return json(202, { ...await result.json(), host: row.id, node: peer.member.name });
    }
    return refused(409, 'placement', 'No verified host fits this VM');
  } catch (e) { return refused(503, 'placement', String(e)); }
}
