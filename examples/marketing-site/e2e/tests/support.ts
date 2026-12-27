import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { expect, type APIRequestContext, type APIResponse } from '@playwright/test';
export const state = process.env['E2E_STATE'] ?? fileURLToPath(new URL('../.stack', import.meta.url));
export const stack = (): { door: string; doorB: string; page: string; ordo: string; psql: string; program: string; pg: { host: string; port: string; user: string; db: string } } => JSON.parse(readFileSync(`${state}/stack.json`, 'utf8'));
export async function owner(request: APIRequestContext, account = 'owner', from: { state: string; door: string; page: string } = { state, ...stack() }) {
  const response = await request.post(`${from.door}/auth/complete`, {
    headers: { Origin: from.page },
    data: { method: 'guest', kind: 'resume', secret: readFileSync(`${from.state}/${account}-secret`, 'utf8').trim() },
  });
  expect(response.status(), await response.text()).toBe(200);
  return { Origin: from.page, Authorization: `Bearer ${(await response.json()).token}`, 'X-Ordo-Space': 'system' };
}
export async function rows(response: APIResponse): Promise<Record<string, any>[]> {
  expect(response.status(), await response.text()).toBe(200);
  return (await response.json()).rows;
}
export async function refused(response: APIResponse, status: number, code: string) {
  expect(response.status(), await response.text()).toBe(status);
  expect((await response.json()).error.code).toBe(code);
}
export const normalize = (text: string) => text.replace(/("(?:request_id|requestId)"\s*:\s*)"[^"]*"/g, '$1"<request>"');
/**
 * Two refusals that must look alike. Each echoes the op name its caller
 * sent, which tells the caller nothing it did not already know; that echo is
 * checked against the request and the rest is compared byte for byte.
 */
export async function sameRefusal(a: APIResponse, b: APIResponse) {
  await refused(a, 403, 'access_denied');
  await refused(b, 403, 'access_denied');
  const asked = (r: APIResponse) => decodeURIComponent(new URL(r.url()).pathname.replace(/^\/op\//, ''));
  expect((await a.json()).error.op).toBe(asked(a));
  expect((await b.json()).error.op).toBe(asked(b));
  const withoutOp = (text: string) => normalize(text).replace(/("op"\s*:\s*)"[^"]*"/g, '$1"<op>"');
  expect(withoutOp(await a.text())).toBe(withoutOp(await b.text()));
}
