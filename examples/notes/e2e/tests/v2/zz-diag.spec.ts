// TEMPORARY: measures how long a reload of the v2 page takes. Removed before review.
import { expect, test } from '@playwright/test';
import { owner } from '../people.js';
import { applyProgram, signedIn, stack, unique } from '../support.js';

test.beforeAll(() => { test.setTimeout(300_000); applyProgram(stack().programV2); });

test('diag: how long a reload takes while people sign up', async () => {
  test.setTimeout(600_000);
  const bo = await owner(unique('Bo'));
  await bo.page.goto(stack().pageV2);
  await signedIn(bo.page);
  const open = new Map<object, string>();
  let trail: string[] = [];
  let start = 0;
  const at = () => `${Date.now() - start}ms`;
  bo.page.on('request', (r) => { open.set(r, `${r.method()} ${r.url()} from ${at()}`); });
  bo.page.on('response', (r) => { trail.push(`${at()} ${r.status()} ${r.request().method()} ${r.url().slice(0, 110)}`); });
  bo.page.on('requestfinished', (r) => { open.delete(r); });
  bo.page.on('requestfailed', (r) => { open.delete(r); trail.push(`${at()} FAILED ${r.url().slice(0, 110)} ${r.failure()?.errorText}`); });
  let more = true;
  const others = (async () => {
    for (let n = 0; n < 8; n++) {
      const x = await owner(unique('Other'));
      await x.page.goto(stack().pageV2);
      await signedIn(x.page);
      await x.close();
    }
    more = false;
  })();
  const headers: Record<string, string> = { Origin: stack().page };
  bo.page.on('request', (r) => {
    const h = r.headers();
    if (new URL(r.url()).pathname.startsWith('/op/') && h.authorization && h['x-ordo-space']) {
      headers.Authorization = h.authorization;
      headers['X-Ordo-Space'] = h['x-ordo-space'];
    }
  });
  const took: number[] = [];
  const slow: string[] = [];
  while (more || took.length < 30) {
    // What the last isolation tests do just before the teardown: refused
    // reads, then about 9 s with nothing asked.
    if (headers.Authorization) {
      for (const [op, space] of [['myNotes', 'spc_00000000000000000000000000'], ['noSuchOp', headers['X-Ordo-Space']!]])
        await bo.context.request.get(`${stack().door}/op/${op}`, { headers: { ...headers, 'X-Ordo-Space': space! } });
      await bo.page.waitForTimeout(9_000);
    }
    trail = []; open.clear(); start = Date.now();
    await bo.page.goto(stack().pageV2);
    const box = bo.page.getByLabel('New note', { exact: true });
    let seen = '';
    while (!(await box.isVisible())) {
      const text = (await bo.page.locator('main').innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 120);
      if (text !== seen) { trail.push(`${at()} SHOWS ${text}`); seen = text; }
      if (Date.now() - start > 60_000) break;
      await bo.page.waitForTimeout(25);
    }
    const ms = Date.now() - start;
    took.push(ms);
    if (ms > 2_500) slow.push(`${ms}ms\n${trail.join('\n')}\nopen: ${[...open.values()].join(' | ')}`);
  }
  await others;
  const s = [...took].sort((a, b) => a - b);
  console.log(`DIAG reload: ${took.length} loads, median ${s[s.length >> 1]}ms, p95 ${s[Math.floor(s.length * 0.95)]}ms, max ${s.at(-1)}ms, over 2.5s: ${slow.length}\n${slow.slice(0, 6).join('\n=====\n')}`);
  await bo.close();
  expect(took.length).toBeGreaterThan(0);
});
