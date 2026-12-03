import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { randomUUID } from 'node:crypto';
import { expect, type APIRequestContext, type APIResponse } from '@playwright/test';
export const unique = (word: string) => `${word}-${randomUUID()}`;
export const stamp = () => new Date().toISOString().replace(/\.\d+Z$/, 'Z');
export const stack = (): { door: string; page: string; mail: string } => JSON.parse(readFileSync(
  `${process.env['E2E_STATE'] ?? fileURLToPath(new URL('../.stack', import.meta.url))}/stack.json`, 'utf8',
));
export interface Person { token: string; space: string }
export const headers = (who: Person) => ({ Origin: stack().page, Authorization: `Bearer ${who.token}`, 'X-Ordo-Space': who.space });
export async function read(request: APIRequestContext, who: Person, op: string, params: Record<string, string> = {}) {
  return request.get(`${stack().door}/op/${op}`, { headers: headers(who), params });
}
export async function rows(response: APIResponse): Promise<Record<string, any>[]> {
  expect(response.status(), await response.text()).toBe(200);
  return (await response.json()).rows;
}
export async function write(request: APIRequestContext, who: Person, op: string, data: object) {
  return rows(await request.post(`${stack().door}/op/${op}`, { headers: { ...headers(who), 'Idempotency-Key': unique('write') }, data }));
}
export async function founder(request: APIRequestContext, name: string): Promise<Person> {
  const address = `${unique(name)}@example.org`;
  const auth = (path: string, data: object) => request.post(`${stack().door}/auth/${path}`, { headers: { Origin: stack().page }, data });
  const begun = await auth('begin', { method: 'email', identifier: address });
  expect(begun.status(), await begun.text()).toBe(200);
  const { challenge, binder } = await begun.json();
  let code = '';
  await expect.poll(async () => {
    const response = await request.get(`${stack().mail}/messages`, { params: { to: address } });
    const mail = await response.json();
    code = /code is (\d+)/.exec(mail[0]?.data ?? '')?.[1] ?? '';
    return code;
  }).not.toBe('');
  const response = await auth('complete', { method: 'email', kind: 'email_code', challenge, binder, code });
  expect(response.status(), await response.text()).toBe(200);
  const done = await response.json();
  const who = { token: done.token as string, space: (done.space ?? '') as string };
  if (!who.space) {
    await expect.poll(async () => {
      const response = await request.get(`${stack().door}/auth/provisioning`, { headers: { Origin: stack().page, Authorization: `Bearer ${who.token}` } });
      const status = await response.json();
      expect(status.state, JSON.stringify(status)).not.toBe('failed');
      who.space = status.space ?? '';
      return status.state;
    }, { timeout: 120_000 }).toBe('ready');
  }
  await expect.poll(async () => (await read(request, who, 'myProjects')).status()).toBe(200);
  return who;
}
export async function project(request: APIRequestContext, who: Person) {
  const created = await write(request, who, 'std.projects.create', { name: unique('project'), summary: '', added: stamp() });
  const id = created[0].created as string;
  expect(id).toBeTruthy();
  const me = (await rows(await read(request, who, 'me')))[0].id;
  await write(request, who, 'std.team.create', { project: id, member: me });
  await write(request, who, 'createTask', { project: id, title: unique('task'), added: stamp() });
  expect(await rows(await read(request, who, 'board', { project: id }))).toHaveLength(1);
  return id;
}
/** `a` called `ops[0]`, `b` called `ops[1]`. */
export async function identicalRefusal(a: APIResponse, b: APIResponse, ops: [string, string]) {
  expect(a.status(), await a.text()).toBe(403);
  expect(b.status(), await b.text()).toBe(403);
  expect((await a.json()).error.code).toBe('access_denied');
  expect((await b.json()).error.code).toBe('access_denied');
  // A refusal echoes the op name the caller sent, which tells the caller
  // nothing it did not already know. Everything else must match.
  expect((await a.json()).error.op).toBe(ops[0]);
  expect((await b.json()).error.op).toBe(ops[1]);
  const normalize = (text: string) => text
    .replace(/("(?:request_id|requestId)"\s*:\s*)"[^"]*"/g, '$1"<request>"')
    .replace(/("op"\s*:\s*)"[^"]*"/g, '$1"<op>"');
  expect(normalize(await a.text())).toBe(normalize(await b.text()));
}

