'use client';

import Link from 'next/link';
import { useEffect, useState } from 'react';
import { bytes } from '@/lib/descriptor';
import { call } from '@/lib/client';

type Guest = { name: string; state: string; cpus?: number; mib?: number; desired?: string };
type Node = { name: string; id?: string; maintenance: boolean; vote: string; vms?: Guest[]; cpus?: number;
  memory?: number; free?: number; reservedCpu: number; reservedMiB: number; volumes?: number; worker?: boolean; blocked?: number; epoch?: number };
type View = { group: string; revision: number; keys: number; bytes: number; partial: boolean; nodes: Node[];
  members: { name: string; vote: string; leader: boolean }[] };

export function ClusterView({ locale, hosts }: { locale: string; hosts: { id: string; name: string }[] }) {
  const ru = locale === 'ru';
  const [picked, setPicked] = useState('');
  const [filter, setFilter] = useState('');
  const [data, setData] = useState<View>();
  const [problem, setProblem] = useState('');
  const [reload, setReload] = useState(0);
  const [changing, setChanging] = useState(false);
  const [failure, setFailure] = useState('');
  async function toggle(n: Node) {
    if (!data || !n.id || changing) return;
    const prompt = n.worker ? (ru ? 'Остановить контроллер на узле ' : 'Disable the controller on ')
      : (ru ? 'Включить контроллер и применение решений RDB на узле ' : 'Enable the controller and apply RDB decisions on ');
    if (!window.confirm(prompt + n.name + '?')) return;
    setChanging(true);
    setFailure('');
    try {
      const result = await call(n.id, 'control', n.worker ? 'disable' : 'enable', { group_id: data.group });
      if (!result.ok) throw Error(result.error.message);
    } catch (e) { setFailure(String(e)); }
    finally { setChanging(false); setReload(x => x + 1); }
  }
  const seed = hosts.find(h => h.id === picked)?.id ?? hosts[0]?.id;
  useEffect(() => {
    if (!seed) { setData(undefined); return; }
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    setData(undefined);
    async function read() {
      try {
        const response = await fetch('/api/h/' + seed + '/cluster-view', { signal: controller.signal, cache: 'no-store' });
        const body = await response.json();
        if (!response.ok) throw Error(body.error?.message);
        if (!controller.signal.aborted) { setData(body); setProblem(''); }
      } catch (e) {
        if (!controller.signal.aborted) { setProblem(String(e)); setData(undefined); }
      } finally {
        if (!controller.signal.aborted) timer = setTimeout(read, 15000);
      }
    }
    void read();
    return () => { controller.abort(); clearTimeout(timer); };
  }, [seed, reload]);
  const nodes = data?.nodes ?? [];
  const guests = nodes.flatMap(n => (n.vms ?? []).map(vm => ({ ...vm, node: n.name, host: n.id })));
  const matches = guests.filter(vm => [vm.name, vm.node, vm.state, vm.desired].join(' ').toLowerCase().includes(filter.toLowerCase()));
  const metrics = [
    [ru ? 'Узлы' : 'Nodes', nodes.filter(n => n.id).length + ' / ' + nodes.length],
    [ru ? 'ВМ работают' : 'VMs running', guests.filter(v => v.state === 'running').length + ' / ' + guests.length],
    ['CPU', nodes.reduce((sum,n) => sum + Number(n.cpus ?? 0), 0)],
    [ru ? 'Свободно RAM' : 'Free RAM', bytes(nodes.reduce((sum,n) => sum + Number(n.free ?? 0),0))],
    [ru ? 'Резерв RAM' : 'Reserved RAM', bytes(nodes.reduce((sum,n) => sum + n.reservedMiB,0)*1048576)],
  ];
  return <section className="space-y-4 rounded-xl border border-line bg-card p-4 text-sm" data-testid="cluster-view">
    <div className="flex flex-wrap items-center gap-3">
      <h2 className="mr-auto text-lg font-semibold text-fg">{ru ? 'Обзор кластера' : 'Cluster overview'}</h2>
      <select aria-label={ru ? 'Узел реестра' : 'Registry host'} className="rounded border border-line bg-bg px-2 py-1 text-fg"
        value={seed} disabled={changing} onChange={e => { setPicked(e.target.value); setFailure(''); }}>
        {hosts.map(h => <option key={h.id} value={h.id}>{h.name}</option>)}
      </select>
      <button type="button" className="text-accent" onClick={() => setReload(x => x+1)}>{ru ? 'Обновить' : 'Refresh'}</button>
    </div>
    {problem && <p className="text-muted">{problem}</p>}
    {failure && <p role="alert" className="text-fg">{failure}</p>}
    {data && <>
      {data.partial && <p className="text-fg-soft">{ru ? 'Неполные данные. Показаны доступные ресурсы.' : 'Partial inventory. Totals cover responding hosts.'}</p>}
      <dl className="grid grid-cols-2 gap-3 md:grid-cols-5">{metrics.map(([label, value]) => <div key={label} className="rounded-lg bg-bg p-3">
        <dt className="text-xs text-muted">{label}</dt><dd className="mt-1 text-xl font-semibold tabular-nums text-fg">{value}</dd>
      </div>)}</dl>
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-fg-soft">
        <strong className="text-fg">RDB · control</strong><span>rev {data.revision} · {data.keys} {ru ? 'ключей' : 'keys'} · {bytes(data.bytes)}</span>
        {data.members.map(m => <span key={m.name}>{m.name} · {m.leader ? 'leader' : m.vote}</span>)}
        <code className="break-all text-muted">{data.group}</code>
      </div>
      <div className="overflow-x-auto"><table className="w-full whitespace-nowrap text-left">
        <thead className="text-xs text-muted"><tr>{[ru ? 'Узел' : 'Node', 'CPU', ru ? 'Свободно / RAM' : 'Free / RAM',
          ru ? 'Резерв CPU / RAM' : 'CPU / RAM reserved', ru ? 'Томов NBS' : 'NBS volumes', ru ? 'Контроллер' : 'Controller'].map(k => <th key={k} className="px-2 py-2">{k}</th>)}</tr></thead>
        <tbody>{nodes.map(n => <tr key={n.name} className="border-t border-line text-fg-soft">
          <td className="px-2 py-2">{n.name} {n.maintenance ? '· maintenance' : ''}</td>
          <td className="px-2">{n.cpus ?? '—'}</td>
          <td className="px-2">{n.memory ? bytes(Number(n.free)) + ' / ' + bytes(Number(n.memory)) : '—'}</td>
          <td className="px-2">{n.reservedCpu} / {bytes(n.reservedMiB * 1048576)}</td>
          <td className="px-2">{n.volumes ?? '—'}</td>
          <td className="px-2">{n.worker ? 'epoch ' + n.epoch + ' · ' + n.blocked + (ru ? ' блокировок' : ' blocked') : n.worker === false ? (ru ? 'Выключен' : 'Off') : '—'}
            {n.id && n.worker !== undefined && <button type="button" disabled={changing} className="ml-3 text-accent"
              onClick={() => void toggle(n)}>{n.worker ? (ru ? 'Выключить' : 'Disable') : (ru ? 'Включить' : 'Enable')}</button>}
          </td>
        </tr>)}</tbody>
      </table></div>
      <div className="flex flex-wrap items-center gap-3">
        <h3 className="mr-auto font-medium text-fg">{ru ? 'Виртуальные машины' : 'Virtual machines'} · {matches.length}</h3>
        <input type="search" data-testid="cluster-filter" className="rounded border border-line bg-bg px-3 py-1 text-fg"
          value={filter} placeholder={ru ? 'Имя, узел, состояние' : 'Name, node, state'} onChange={e => setFilter(e.target.value)} />
        <Link className="text-accent" href={'/' + locale + '/h/' + seed + '/vms/new'}>{ru ? 'Создать ВМ' : 'Create VM'}</Link>
      </div>
      <ul className="max-h-80 overflow-y-auto">{matches.map(vm => <li key={vm.node + '/' + vm.name}
        className="flex flex-wrap items-center gap-3 border-t border-line px-2 py-2 text-fg-soft">
        <Link className="mr-auto font-medium text-accent" href={'/' + locale + '/h/' + vm.host + '/vms/' + encodeURIComponent(vm.name)}>{vm.name}</Link>
        <span>{vm.node}</span><span>{vm.cpus} vCPU · {vm.mib} MiB</span>
        <span className={vm.state === 'running' ? 'text-ok' : 'text-muted'}>{vm.state}</span>
        {vm.desired && <span>{ru ? 'Цель' : 'Desired'} · {vm.desired}</span>}
      </li>)}</ul>
    </>}
  </section>;
}
