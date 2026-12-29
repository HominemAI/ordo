import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { expect, type APIRequestContext, type APIResponse } from '@playwright/test';
import { deploymentToken } from '../../../e2e-common/deployment-owner.mjs';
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
/**
 * The deployment owner, signed in at the identity service, in the
 * deployment's own space. The site's owners own the app's data there and
 * nothing of the deployment.
 */
export async function deployment(from: { state: string; page: string } = { state, ...stack() }) {
  const token = await deploymentToken(`${from.state}/deployment-owner.json`);
  return { Origin: from.page, Authorization: `Bearer ${token}`, 'X-Ordo-Space': 'system' };
}
export async function rows(response: APIResponse): Promise<Record<string, any>[]> {
  expect(response.status(), await response.text()).toBe(200);
  return (await response.json()).rows;
}
/**
 * Wait until both replicas serve a tenant just made. The replica that made it
 * serves it at once; the other learns of it in its own time and answers 403
 * `access_denied` until then. `headers` are the owner's, naming the tenant.
 */
export async function served(request: APIRequestContext, headers: Record<string, string>) {
  for (const door of [stack().door, stack().doorB]) {
    await expect.poll(async () => (await request.get(`${door}/op/campaignList`, { headers })).status(),
      { timeout: 30_000, message: `${door} serves tenant ${headers['X-Ordo-Space']}` }).toBe(200);
  }
}
/**
 * Delete a tenant, at `door`. The site has a change routine, and a tenant is
 * not deleted while that routine's listener is behind the tenant's log
 * (`space_pinned`). After a write the listener catches up when the drain next
 * visits, within `ORDO_TRIGGERS_IDLE_MAX_SECS` (10 s), so wait for that. Any
 * other refusal fails at once.
 */
export async function deleteTenant(request: APIRequestContext, door: string, headers: Record<string, string>, tenant: string) {
  await expect.poll(async () => {
    const response = await request.delete(`${door}/op/std.space.delete`, { headers, params: { confirm: tenant } });
    if (response.status() === 409 && (await response.json()).error.code === 'space_pinned') return false;
    await rows(response);
    return true;
  }, { timeout: 30_000, message: `tenant ${tenant} is deleted once its listener has caught up` }).toBe(true);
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
