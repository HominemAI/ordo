/**
 * The background jobs on the Health screen (docs/plan-host-jobs.md C9), in
 * Chromium and in Firefox: a healthy deployment shows its jobs, and a job
 * that fails on 1 of 2 replicas shows with its cause and what it has stopped.
 * The jobs are ordo-host's own supervisor over jobs the stack can make fail
 * (crates/ordo-console/tests/support/jobs_door.rs).
 */

import { expect, test, type BrowserContext, type Page } from '@playwright/test';
import { admin, fits, stack } from './support';

test.describe.configure({ mode: 'serial' });

let ctx: BrowserContext;
let page: Page;
let problems: string[];

const WHY = 'the mail server refused the connection';

const jobs = () => page.getByRole('region', { name: 'Background jobs' });
const on = (node: string) => page.getByRole('region', { name: `Jobs on ${node}` });
const failing = () => page.getByRole('list', { name: 'Jobs that keep failing' });

/** What the stack's replicas do from now on. */
async function say(data: Record<string, unknown>): Promise<void> {
  const r = await page.request.post(`${stack().door}/e2e/jobs`, { data });
  expect(r.ok(), await r.text()).toBeTruthy();
}

test.beforeAll(async ({ browser }) => {
  ({ context: ctx, page, problems } = await admin(browser, 'Jo'));
});

test.afterAll(async () => {
  // The flows after this one have 1 replica.
  await page.request.post(`${stack().door}/e2e/jobs`, { data: { node: 'node-2', gone: true } });
  await ctx.close();
});

test.afterEach(() => {
  expect(problems, 'CSP refusals or page errors').toEqual([]);
});

test('a healthy deployment shows its jobs', async () => {
  await expect(page.getByRole('heading', { name: 'Health', level: 1 })).toBeVisible();
  await expect(jobs().getByRole('status')).toHaveText('No job keeps failing on 1 replica.', { timeout: 20_000 });
  await expect(failing()).toHaveCount(0);

  await page.getByText('node-1 (the leader): 4 jobs, none keeps failing').click();
  const mail = on('node-1').getByRole('row', { name: /Sends mail/ });
  await expect(mail).toContainText(/Waiting for its next run|Running now/);
  await expect(mail).toContainText('Never');
  await expect(mail).not.toContainText('Not yet');
  await expect(on('node-1').getByRole('row')).toHaveCount(5);

  await page.getByText('1 job this deployment does not run').click();
  await expect(jobs()).toContainText('ORDO_USAGE_LEDGER is off');
});

test('every replica shows, and only the leader runs the jobs of the leader', async () => {
  await say({ node: 'node-2' });
  await expect(jobs().getByRole('status')).toHaveText('No job keeps failing on 2 replicas.', { timeout: 20_000 });
  await page.getByText('node-2: 4 jobs, none keeps failing').click();
  await expect(on('node-2').getByRole('row', { name: /Deletes files nothing uses/ })).toContainText('Runs on the leader');
});

test('a job that keeps failing shows with its cause, and what it has stopped', async () => {
  await say({ node: 'node-2', job: 'mail.send', fails: WHY });
  await expect(jobs().getByRole('status')).toContainText('1 job keeps failing.', { timeout: 30_000 });
  const mail = failing().getByRole('listitem');
  await expect(mail).toHaveCount(1);
  await expect(mail).toContainText('Keeps failing');
  await expect(mail).toContainText('Sends mail (mail.send), on node-2');
  await expect(mail).toContainText('No mail is sent.');
  await expect(mail).toContainText(WHY);
  await expect(mail).toContainText(/Failed\s*\d+ times in a row/);
  await expect(mail).toContainText('nothing has to be restarted');
  // Its replica's table says so too, and the other replica's does not.
  await expect(on('node-2').getByRole('row', { name: /Sends mail/ })).toContainText(WHY);
  await expect(on('node-1').getByRole('row', { name: /Sends mail/ })).not.toContainText(WHY);
  await expect(page.getByLabel("The deployment's door")).toContainText('degraded');
  await fits(page);
  const wide = page.viewportSize()!;
  await page.setViewportSize({ width: 390, height: 800 });
  await fits(page);
  await page.setViewportSize(wide);
});

test('a job that works again is no longer listed, and its last failure stays', async () => {
  await say({ node: 'node-2', job: 'mail.send', fails: null });
  await expect(jobs().getByRole('status')).toHaveText('No job keeps failing on 2 replicas.', { timeout: 30_000 });
  await expect(failing()).toHaveCount(0);
  // The row closes by itself once nothing fails in it.
  await page.getByText('node-2: 4 jobs, none keeps failing').click();
  await expect(on('node-2').getByRole('row', { name: /Sends mail/ })).toContainText(WHY);
});
