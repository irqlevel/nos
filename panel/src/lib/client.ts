// The panel's own API, from a page: a host's call, a job started and
// watched. What a host refused comes back as its error's message.

export interface Refusal { code: string; message: string; field?: string }

export async function call(host: string, provider: string, method: string, params: unknown = {}):
    Promise<{ ok: true; data: unknown } | { ok: false; error: Refusal }> {
  const res = await fetch(`/api/h/${host}/call/${provider}/${method}`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(params),
  });
  const body = await res.json().catch(() => ({}));
  return res.ok ? { ok: true, data: body } : { ok: false, error: body.error ?? { code: String(res.status), message: res.statusText } };
}

// Track only the opaque operation ID while the page watches its job.
const operations = new Map<string, string>();

export function trackJob(host: string, id: number, operation: unknown) {
  if (operation) operations.set(host + '/' + id, String(operation));
}

export async function startJob(host: string, provider: string, method: string, params: unknown = {}):
    Promise<{ ok: true; id: number } | { ok: false; error: Refusal }> {
  const res = await fetch(`/api/h/${host}/jobs/${provider}/${method}`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(params),
  });
  const body = await res.json().catch(() => ({}));
  if (res.status === 202) trackJob(host, body.id, body.operation);
  return res.status === 202 ? { ok: true, id: body.id } : { ok: false, error: body.error ?? { code: String(res.status), message: res.statusText } };
}

export interface JobRecord {
  id: number; provider: string; method: string; state: string; status: string | null; done: number; total: number;
  notes: Array<{ seq: number; text: string }>; notes_next: number; result: unknown;
}

export async function jobRecord(host: string, id: number, since: number): Promise<JobRecord | null> {
  const res = await fetch(`/api/h/${host}/jobs/${id}?notes_since=${since}`);
  if (!res.ok) return null;
  const job = await res.json();
  const key = host + '/' + id;
  const operation = operations.get(key);
  if (job.state === 'done' && operation) {
    operations.delete(key);
    // If this acknowledgement is lost, Jobs can recheck the same handle.
    void fetch('/api/h/' + host + '/operations/' + operation + '/verify', { method: 'POST' }).catch(() => {});
  }
  return job;
}

export async function cancelJob(host: string, id: number) {
  await fetch(`/api/h/${host}/jobs/${id}/cancel`, { method: 'POST' });
}
