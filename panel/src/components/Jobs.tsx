'use client';

import { useEffect, useState } from 'react';

import { JobWatch } from './JobWatch';
import type { Words } from '@/lib/i18n';

interface Job { id: number; provider: string; method: string; state: string; status: string | null; done: number; total: number;
  queued_ms: number; ended_ms: number }

/** The host's jobs, as they change; one opened, its log and result. */
export function Jobs({ host, w }: { host: string; w: Words }) {
  const [jobs, setJobs] = useState<Job[]>([]);
  const [open, setOpen] = useState<number | null>(null);
  useEffect(() => {
    const es = new EventSource(`/api/events/${host}`);
    es.onmessage = (m) => {
      const e = JSON.parse(m.data);
      if (e.type === 'jobs') setJobs(e.jobs);
    };
    return () => es.close();
  }, [host]);
  return (
    <div className="space-y-4">
      <h1 className="text-2xl font-semibold text-fg">{w.jobs}</h1>
      <ClusterOperations key={host} host={host} w={w} />
      {jobs.length === 0 && <p className="text-sm text-muted">{w.nothingYet}</p>}
      <ul className="space-y-2">
        {jobs.slice().reverse().map((j) => (
          <li key={j.id} className="rounded-xl border border-line bg-card">
            <button type="button" onClick={() => setOpen(open === j.id ? null : j.id)}
              className="flex w-full items-center justify-between px-4 py-2 text-left text-sm">
              <span className="font-mono">#{j.id} {j.provider}.{j.method}</span>
              <span className={j.status === 'ok' ? 'text-ok' : j.status ? 'text-bad' : 'text-muted'}>
                {j.status ?? (j.total ? `${j.done}/${j.total}` : j.state)}
              </span>
            </button>
            {open === j.id && <div className="px-4 pb-4"><JobWatch host={host} id={j.id} w={w} /></div>}
          </li>
        ))}
      </ul>
    </div>
  );
}


interface Operation {
  id: string; kind: string; node: string; complete: boolean; outcome: string; check: boolean;
}

function ClusterOperations({ host, w }: { host: string; w: Words }) {
  const [rows, setRows] = useState<Operation[] | null>(null);
  const [problem, setProblem] = useState('');
  const [reload, setReload] = useState(0);
  const [busy, setBusy] = useState(false);
  const url = '/api/h/' + host + '/operations';
  useEffect(() => {
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    let revision: string | undefined;
    async function read() {
      try {
        const path = revision === undefined ? url : url + '?after=' + encodeURIComponent(revision);
        const r = await fetch(path, { signal: controller.signal, cache: 'no-store' });
        const body = await r.json();
        if (controller.signal.aborted) return;
        if (!r.ok) throw Error(body.error?.message ?? w.failed);
        if (!body.unchanged) setRows(body.configured ? body.items : null);
        setProblem('');
        if (!body.configured) return;
        revision = String(body.revision);
        timer = setTimeout(read, 3000);
      } catch (e) {
        if (controller.signal.aborted) return;
        setProblem(String(e));
        revision = undefined;
        timer = setTimeout(read, 10000);
      }
    }
    void read();
    return () => { controller.abort(); clearTimeout(timer); };
  }, [url, reload, w.failed]);
  async function verify(id: string) {
    setBusy(true);
    try {
      const r = await fetch(url + '/' + id + '/verify', { method: 'POST' });
      if (!r.ok) throw Error((await r.json()).error?.message ?? w.failed);
      setReload(n => n + 1);
    } catch (e) { setProblem(String(e)); }
    finally { setBusy(false); }
  }
  if (!rows && !problem) return null;
  return (
    <section className="rounded-xl border border-line bg-card" data-testid="cluster-operations">
      <div className="flex items-center justify-between gap-3 px-4 py-3">
        <h2 className="font-semibold text-fg">{w.clusterOperations}</h2>
        <button type="button" className="text-sm text-accent" onClick={() => setReload(n => n + 1)}>{w.refresh}</button>
      </div>
      {problem && <p role="alert" className="px-4 pb-3 text-sm text-bad">{problem}</p>}
      {rows?.length === 0 && <p className="px-4 pb-3 text-sm text-muted">{w.nothingYet}</p>}
      <ul className="max-h-80 overflow-y-auto">
        {rows?.map(op => (
          <li key={op.id} className="flex flex-wrap items-center gap-3 border-t border-line px-4 py-3 text-sm">
            <span className="font-mono text-muted">#{op.id}</span>
            <span className="mr-auto">{op.kind} {op.node}</span>
            <span className={!op.complete ? 'text-muted' : op.outcome && op.outcome !== 'ok' ? 'text-bad' : 'text-ok'}>
              {!op.complete ? w.pending : op.outcome && op.outcome !== 'ok' ? w.failed : w.done}
            </span>
            {!op.complete && op.check && (
              <button type="button" className="text-accent" disabled={busy} onClick={() => void verify(op.id)}>
                {w.verifyJob}
              </button>
            )}
          </li>
        ))}
      </ul>
    </section>
  );
}
