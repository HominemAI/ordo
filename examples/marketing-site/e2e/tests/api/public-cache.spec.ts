import { randomUUID } from 'node:crypto';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import { mkdtemp, readFile, writeFile, rm, cp } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test as base, expect, type APIRequestContext, type APIResponse, type TestInfo } from '@playwright/test';
import { deployment, owner, rows, stack, state } from '../support.js';
import { sql, readsTable, waitingReads, withTableLocked } from '../reads.js';
import { withDeployment } from '../deployment.js';
const exec = promisify(execFile);
type Plans = { headers: Record<string, string>; add: () => Promise<{ name: string; id: string }> };
const test = base.extend<{ plans: Plans }>({
  plans: async ({ request }, use) => {
    const headers = await owner(request);
    const ids: string[] = [];
    try {
      await use({ headers, add: async () => {
        const name = `plan-${randomUUID()}`;
        const result = await rows(await request.post(`${stack().door}/op/addPlan`, {
          headers: { ...headers, 'Idempotency-Key': randomUUID() },
          data: { name, tagline: 'Cache test', price: '17.00', period: 'month', features: [], highlighted: false, rank: 50 },
        }));
        const id = result[0].created as string;
        expect(id).toBeTruthy();
        ids.push(id);
        return { name, id };
      } });
    } finally {
      for (const id of ids) await rows(await request.delete(`${stack().door}/op/std.plans.delete`, {
        headers: { ...headers, 'Idempotency-Key': randomUUID() }, params: { id },
      }));
    }
  },
});
const pricing = (request: APIRequestContext, door = stack().door) => request.get(`${door}/op/pricing`);
async function cached(response: APIResponse, cache: string) {
  const result = await rows(response);
  expect(response.headers()['x-ordo-cache']).toBe(cache);
  return result;
}
async function warm(request: APIRequestContext, door: string) {
  let answer: Record<string, any>[] = [];
  await expect.poll(async () => {
    const response = await pricing(request, door);
    answer = await rows(response);
    return response.headers()['x-ordo-cache'];
  }, { intervals: [100], message: `Warm pricing on ${door}` }).toBe('hit');
  return answer;
}

test('a cache hit reads nothing from the database', async ({ request, plans }) => {
  await plans.add(); // Force a miss even when another test warmed pricing.
  const miss = await cached(await pricing(request), 'miss');
  await withTableLocked('plans', async () => {
    for (let i = 0; i < 20; i++) expect(await cached(await pricing(request), 'hit')).toEqual(miss);
    expect(await waitingReads('plans', 'tagline'), 'No read behind a cached answer').toEqual([]);
  });
  // The control: a miss waits for the same lock.
  const added = await plans.add();
  const fresh = await readsTable('plans', 'tagline', () => pricing(request));
  expect(await cached(fresh, 'miss')).toEqual(expect.arrayContaining([expect.objectContaining({ name: added.name })]));
});

test('a write drops the cached answer, and the next read is fresh', async ({ request, plans }) => {
  const before = await warm(request, stack().door);
  const added = await plans.add();
  expect(before.some(row => row.name === added.name)).toBe(false);
  expect(await cached(await pricing(request), 'miss')).toEqual(expect.arrayContaining([expect.objectContaining({ name: added.name })]));
});

test('a write on one node drops the cached answer on the other node', async ({ request, plans }, testInfo) => {
  const before = await warm(request, stack().doorB);
  const added = await plans.add();
  expect(before.some(row => row.name === added.name)).toBe(false);
  const observed: { cache: string | undefined; fresh: boolean }[] = [];
  try {
    await expect.poll(async () => {
      const response = await pricing(request, stack().doorB);
      const data = await rows(response);
      const item = { cache: response.headers()['x-ordo-cache'], fresh: data.some(row => row.name === added.name) };
      observed.push(item);
      return item.cache === 'miss' && item.fresh;
    }, { intervals: [100], timeout: 20_000 }).toBe(true);
  } finally {
    await testInfo.attach('answers-after-commit', { body: JSON.stringify(observed, null, 2), contentType: 'application/json' });
    expect.soft(observed.filter(item => item.cache === 'hit' && !item.fresh), 'No stale cache hit after the write committed').toEqual([]);
  }
});

async function checkApply(request: APIRequestContext, testInfo: TestInfo, source: string, s = stack(), expected: 'miss' | 'hit' = 'miss') {
  for (const door of [s.door, s.doorB]) await warm(request, door);
  const folder = await mkdtemp(join(tmpdir(), 'ordo-marketing-deploy-'));
  try {
    await writeFile(join(folder, 'site.ordo'), source);
    await cp(join(s.program, '..', 'fn'), join(folder, 'fn'), { recursive: true });
    const result = await exec(s.ordo, ['apply', folder, '--direct', '--as', 'marketing-cache-e2e', '--wait-secs', '240'], {
      timeout: 260_000,
      env: { ...process.env, ORDO_PG_HOST: s.pg.host, ORDO_PG_PORT: s.pg.port, ORDO_PG_USER: s.pg.user, ORDO_PG_DB: s.pg.db,
        ORDO_SPACE: 'system', ORDO_KEY_PROVIDER: 'local', ORDO_MASTER_KEY: 'marketing-e2e-master', ORDO_DEV_UNSAFE_TEST_KEYS: '1',
        ORDO_TOKEN_KEY: '1'.repeat(64), ORDO_PAGE_KEY: '2'.repeat(64) },
    });
    await testInfo.attach('apply-output', { body: result.stdout + result.stderr, contentType: 'text/plain' });
    for (const door of [s.door, s.doorB]) {
      const response = await pricing(request, door);
      await rows(response);
      expect.soft(response.headers()['x-ordo-cache'], `First read after apply on ${door}`).toBe(expected);
    }
  } finally {
    await rm(folder, { recursive: true, force: true });
  }
}

test('a comment-only apply keeps the version and every cached answer', async ({ request }, testInfo) => {
  // A comment changes nothing served: the apply finds the active version
  // already present, makes no new one, and the cached answers stay hits on
  // both nodes (owner, 2026-11-30).
  test.setTimeout(300_000);
  await checkApply(request, testInfo, `${await readFile(stack().program, 'utf8')}\n# Cache deploy ${randomUUID()}\n`, stack(), 'hit');
});

test('a new version drops every cached answer on both nodes', async ({ request }, testInfo) => {
  test.setTimeout(420_000);
  const source = await readFile(stack().program, 'utf8');
  expect(source).toContain('domain marketing @ 0.3.0');
  await withDeployment(request, testInfo, async s => {
    // The default rolling strategy returns before activation. This journey
    // deliberately selects the supported all-at-once policy before applying.
    await rows(await request.post(`${s.door}/op/std.deployment.setVersionSetting`, {
      headers: await deployment({ state: `${state}-deploy`, page: s.page }),
      data: { setting: 'rollout.strategy', value: 'all', reason: 'Validate cache invalidation on an acknowledged full deployment' },
    }));
    await checkApply(request, testInfo, source.replace('domain marketing @ 0.3.0', 'domain marketing @ 0.3.1'), s);
  });
});

test('two members never share one cached answer', async ({ request }) => {
  const headers = [await owner(request), await owner(request, 'cache-owner')];
  const principal = (h: Record<string, string>) => Buffer.from(h.Authorization.slice(7).split('.')[0], 'base64url').toString().split('|')[1];
  expect(principal(headers[0])).not.toBe(principal(headers[1]));
  // Warm a visitor's answer first: neither member may use it or each other's.
  const publicRows = await rows(await request.get(`${stack().door}/op/catalogue`));
  for (const member of headers) {
    const response = await readsTable('products', 'tagline', () => request.get(`${stack().door}/op/catalogue`, { headers: member }));
    expect(await rows(response)).toEqual(publicRows);
    expect(response.headers()['x-ordo-cache']).toBeUndefined();
  }
});

// DIAGNOSTIC, reverted: the old measurement and the new one, each timed on the rollup.
const wait = (ms: number) => new Promise(r => setTimeout(r, ms));
const due = async () => Number((await sql(`SELECT "next_due" FROM "$schedules" WHERE "name" = 'usage.rollup'`))[0][0]) * 1000;
const scans = async () => {
  const n = Number((await sql(`SELECT sum(seq_scan + coalesce(idx_scan, 0)) FROM pg_stat_user_tables WHERE relname = 'plans'`))[0][0]);
  console.log(`DIAG sample ${new Date().toISOString()} plans=${n}`);
  return n;
};
const settle = async () => { let a = await scans(); for (;;) { await wait(11_000); const b = await scans(); if (a === b) return b; a = b; } };
for (const lead of [28, 26, 24, 5]) test(`DIAG old measurement, rollup at start+${lead}`, async ({ request, plans }) => {
  test.setTimeout(300_000);
  let at = await due(); while (at - lead * 1000 < Date.now()) at += 60_000;
  await wait(at - lead * 1000 - Date.now());
  console.log(`DIAG lead ${lead} start ${new Date().toISOString()} due ${new Date(at).toISOString()}`);
  await plans.add(); await cached(await pricing(request), 'miss');
  const before = await settle();
  for (let i = 0; i < 20; i++) await cached(await pricing(request), 'hit');
  const after = await settle();
  console.log(`DIAG lead ${lead} result before=${before} after=${after} ${before === after ? 'PASS' : 'FAIL'}`);
});
for (const n of [1, 2]) test(`DIAG new measurement across a rollup ${n}`, async ({ request, plans }) => {
  test.setTimeout(300_000);
  await plans.add(); await cached(await pricing(request), 'miss');
  let at = await due(); while (at - 2000 < Date.now()) at += 60_000;
  await wait(at - 2000 - Date.now());
  await withTableLocked('plans', async () => {
    let seen: string[][] = [];
    for (const end = Date.now() + 15_000; !seen.length && Date.now() < end;) {
      await cached(await pricing(request), 'hit');
      seen = await sql(`SELECT regexp_replace(a.query, '\\\\s+', ' ', 'g') FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid WHERE NOT l.granted AND l.relation = '"plans"'::regclass`);
    }
    console.log(`DIAG waiting ${new Date().toISOString()} ${JSON.stringify(seen)}`);
    expect(seen.length).toBeGreaterThan(0);
    for (let i = 0; i < 20; i++) await cached(await pricing(request), 'hit');
    expect(await waitingReads('plans', 'tagline')).toEqual([]);
  });
});
