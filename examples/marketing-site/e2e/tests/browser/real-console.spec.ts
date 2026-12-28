import { readFileSync, writeFileSync } from 'node:fs';
import { randomUUID } from 'node:crypto';
import { test, expect, type Page } from '@playwright/test';
import { state, owner, rows } from '../support.js';
import { ageTouch, join } from '../../../../e2e-shared/developer.js';
import { passkeyDevice } from '../../../../e2e-shared/passkeys.js';

/**
 * The real console, identity service and host, run by the real supervisor
 * (console-stack.sh): browser -> console -> host -> the tenants' database.
 * People sign in at the identity service, and the console calls the host with
 * their token. No console key is made.
 */
const stack = () => JSON.parse(readFileSync(`${state}/console.json`, 'utf8'));
const credentials = `${state}/console-admin-credentials.json`;
type Device = Awaited<ReturnType<typeof passkeyDevice>>;
/** Keep the admin's passkeys, with their counters, for the next test. */
const keep = async (device: Device) => writeFileSync(credentials, JSON.stringify(await device.list()), { mode: 0o600 });
const signOutButton = (page: Page) => page.getByRole('button', { name: 'Sign out', exact: true });
const codesShown = (page: Page) => page.getByRole('list', { name: 'Recovery codes' }).getByRole('listitem').allInnerTexts();

/** Out, and waited for: the service has ended the session. */
async function signOut(page: Page) {
  await signOutButton(page).click();
  await expect(page.getByText('You are signed out.')).toBeVisible();
}

async function open(page: Page, name: string) {
  const group = ['Health', 'Runtime'].includes(name) ? 'System' : 'Deployment';
  await page.getByRole('navigation', { name: 'Console', exact: true }).getByRole('link', { name: group, exact: true }).click();
  await page.getByRole('navigation', { name: `${group} pages` }).getByRole('link', { name, exact: true }).click();
}

/** The admin the first test joined, back in the console with their passkey. */
async function signedIn(page: Page) {
  const device = await passkeyDevice(page);
  await device.add(JSON.parse(readFileSync(credentials, 'utf8')));
  await page.goto(stack().url);
  await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
  await expect(signOutButton(page)).toBeVisible();
  return { device };
}

test('an admin joins, manages a disposable tenant, restarts the host and recovers with a code', async ({ page, request }) => {
  const consoleState = stack();
  const device = await passkeyDevice(page);
  // The page's own token, for calls made beside it, and its reauths.
  let authorization = '';
  let touches = 0;
  page.on('request', r => {
    const sent = r.headers()['authorization'];
    if (sent && r.url().includes('/d/main/api/')) authorization = sent;
    if (r.method() === 'POST' && r.url().endsWith('/identity/touch/finish')) touches += 1;
  });
  try {
    let recoveryCodes: string[] = [];
    await join(page, readFileSync(`${consoleState.identityData}/first-invite`, 'utf8').trim(), 'Site admin', async () => {
      recoveryCodes = await codesShown(page);
    });
    expect(recoveryCodes).toHaveLength(10);
    await page.goto(consoleState.url);
    await expect(signOutButton(page)).toBeVisible();
    await expect.poll(() => authorization).not.toBe('');
    const session = await page.request.get(`${consoleState.url}/d/main/api/session`, { headers: { authorization } });
    ageTouch(consoleState.psql, consoleState.identityDatabaseUrl, (await session.json()).person);
    await page.reload();

    // The first change asks for a reauth, which the page takes at the service.
    await open(page, 'Tenants');
    const name = `Console ${randomUUID()}`;
    await page.getByLabel('Name', { exact: true }).fill(name);
    await page.getByLabel('Owner', { exact: true }).fill(readFileSync(`${state}/browser-owner-principal`, 'utf8').trim());
    const creation = page.waitForResponse(r => r.url().endsWith('/api/tenants/create') && r.status() === 200);
    await page.getByRole('button', { name: 'Create tenant' }).click();
    await expect(page.getByRole('status')).toContainText(`Created ${name}.`);
    expect(touches).toBe(1);
    const createdResponse = await creation;
    const tenant = (await createdResponse.json()).created.space;
    const original = createdResponse.request().postDataJSON();
    expect(original.idempotencyKey).toEqual(expect.any(String));
    const replay = await page.request.post(createdResponse.url(), {
      headers: { Origin: consoleState.url, authorization }, data: original,
    });
    expect(replay.status()).toBe(200);
    expect((await replay.json()).created.space).toBe(tenant);

    const row = page.getByRole('region', { name: 'Tenants, newest first' }).getByRole('row').filter({ hasText: name });
    await expect(row).toContainText('Active');
    await page.getByRole('button', { name: `Pause ${name}`, exact: true }).click();
    const pause = page.getByRole('dialog', { name: `Pause ${name}` });
    await pause.getByLabel('Reason').selectOption('billing');
    await pause.getByRole('button', { name: 'Pause tenant' }).click();
    await expect(row).toContainText('Paused');
    await page.getByRole('button', { name: `Resume ${name}`, exact: true }).click();
    await expect(row).toContainText('Active');
    await open(page, 'Usage');
    await page.getByRole('button', { name: 'Set a quota', exact: true }).click();
    const quota = page.getByRole('dialog', { name: 'Set a quota', exact: true });
    await quota.getByLabel('Tenant', { exact: true }).selectOption({ label: name });
    await quota.getByLabel('Counts', { exact: true }).selectOption({ label: 'Requests' });
    await quota.getByLabel('Limit', { exact: true }).fill('100000');
    await quota.getByLabel('Per', { exact: true }).selectOption({ label: 'A day' });
    await quota.getByRole('button', { name: 'Save quota' }).click();
    await expect(page.getByRole('status').filter({ hasText: `Saved: ${name}` })).toBeVisible();
    await page.reload();
    const quotaRow = page.getByRole('region', { name: 'Quotas' }).getByRole('row').filter({ hasText: name });
    await expect(quotaRow).toContainText('100,000');
    await expect(quotaRow).toContainText('a day');
    // The admin is no member of it, and the door opens its own ops to a
    // deployment person: the page offers them, and names no role.
    await open(page, 'Tenants');
    await expect(row).not.toContainText('you:');
    await expect(row.getByRole('button', { name: `Export ${name}`, exact: true })).toBeVisible();
    await page.getByRole('button', { name: `Delete ${name}`, exact: true }).click();
    const del = page.getByRole('dialog', { name: `Delete ${name}` });
    await expect(del.getByRole('button', { name: 'Delete for good' })).toBeDisabled();
    await del.getByLabel(/Type the tenant's id/).fill(tenant);
    await del.getByRole('button', { name: 'Delete for good' }).click();
    await expect(page.getByRole('status')).toContainText(`Deleted ${name}.`);
    await expect(row.filter({ hasText: 'Active' })).toHaveCount(0);
    // Restart an actual supervised host and verify acknowledged data survives.
    const appHeaders = await owner(request);
    const campaign = (await rows(await request.post(`${consoleState.runtimeDoor}/op/createCampaign`, {
      headers: appHeaders, data: { title: 'Survives runtime restart', brief: 'Persisted before restart', tags: [], budget: '5.00', due: null,
        created: new Date().toISOString().replace(/\.\d{3}Z$/, 'Z') },
    })))[0].created;
    await open(page, 'Runtime');
    await page.getByRole('button', { name: 'Restart', exact: true }).click();
    await page.getByRole('button', { name: 'Yes, restart' }).click();
    await expect(page.getByRole('status')).toContainText('Restarted.', { timeout: 150_000 });
    // "Restarted." means the supervisor started the host again; it serves
    // once its boot is done.
    await expect.poll(() => request.get(`${consoleState.runtimeDoor}/health/live`, { timeout: 2000 })
      .then(r => r.status()).catch(() => 0), { timeout: 60_000 }).toBe(200);
    expect((await rows(await request.get(`${consoleState.runtimeDoor}/op/oneCampaign`, {
      headers: appHeaders, params: { id: campaign },
    })))[0]).toMatchObject({ title: 'Survives runtime restart', brief: 'Persisted before restart' });
    await rows(await request.delete(`${consoleState.runtimeDoor}/op/deleteCampaign`, { headers: appHeaders, params: { id: campaign } }));
    await open(page, 'Usage');
    await expect(page.getByRole('heading', { name: 'Usage', exact: true })).toBeVisible();
    await expect(page.getByRole('region', { name: 'Quotas' })).toBeVisible();
    // Lose the passkey, recover at the identity service, and prove the old
    // recovery set cannot open another session.
    await signOut(page);
    await device.clear();
    await page.goto(consoleState.url);
    const useCode = async (code: string) => {
      await page.getByRole('textbox', { name: 'Recovery code' }).fill(code);
      await page.getByRole('button', { name: 'Use this code' }).click();
    };
    await page.getByText('Lost your passkey? Use a recovery code').click();
    await useCode(recoveryCodes[0]!);
    await expect(page.getByRole('heading', { name: 'Make a new passkey' })).toBeVisible();
    await page.reload();
    await page.getByRole('button', { name: 'Make a new passkey' }).click();
    await expect(page.getByRole('heading', { name: 'Save your new recovery codes' })).toBeVisible();
    const fresh = await codesShown(page);
    expect(fresh).toHaveLength(10);
    expect(fresh.filter(code => recoveryCodes.includes(code))).toEqual([]);
    await page.getByLabel('I saved these codes somewhere safe').check();
    await page.getByRole('button', { name: 'Continue', exact: true }).click();
    await signOut(page);
    await page.goto(consoleState.url);
    await page.getByText('Lost your passkey? Use a recovery code').click();
    for (const code of [recoveryCodes[0]!, recoveryCodes[1]!]) {
      await useCode(code);
      await expect(page.getByRole('alert')).toContainText('That recovery code does not work');
    }
    await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
    await expect(signOutButton(page)).toBeVisible();
  } finally {
    await keep(device);
  }
});

// Keep this separate from recovery/runtime checks: a failure in those checks
// must not skip maintenance coverage once an admin has joined.
test('real console maintenance windows persist, reject invalid ranges, edit and remove skips', async ({ page }) => {
  const { device } = await signedIn(page);
  async function settled(message: string, role: 'status' | 'alert' = 'status') {
    const result = page.getByRole(role).filter({ hasText: message });
    await expect(result).toBeVisible();
  }
  function local(days: number, hour: number) {
    const d = new Date();
    d.setDate(d.getDate() + days);
    const pad = (n: number) => String(n).padStart(2, '0');
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(hour)}:00`;
  }
  try {
    await open(page, 'Maintenance');
    await expect(page.getByRole('heading', { name: 'Maintenance windows', level: 1 })).toBeVisible();
    const label = `Release rehearsal ${randomUUID()}`;
    await page.getByLabel('Starts (your local time)').fill(local(1, 2));
    await page.getByLabel('Ends (your local time)').fill(local(1, 3));
    await page.getByLabel('Message').fill(label);
    await page.getByRole('button', { name: 'Add window' }).click();
    await settled('Added window');
    const windows = page.getByRole('list', { name: 'Windows', exact: true });
    await page.reload();
    await expect(windows.getByText(label, { exact: true })).toBeVisible();
    await page.getByLabel('Starts (your local time)').fill(local(2, 5));
    await page.getByLabel('Ends (your local time)').fill(local(2, 4));
    await page.getByLabel('Message').fill('Backwards');
    await page.getByRole('button', { name: 'Add window' }).click();
    await settled('ends after it starts', 'alert');
    await expect(windows.getByRole('listitem').filter({ hasText: 'Backwards' })).toHaveCount(0);
    await page.getByLabel('Repeats on a schedule').check();
    await page.getByLabel('Schedule (cron, 5 fields, UTC)').fill('0 3 * * 0');
    await page.getByLabel('Length (minutes)').fill('60');
    await page.getByLabel('Message').fill(`${label} weekly`);
    await page.getByRole('button', { name: 'Add window' }).click();
    await settled('Added window');
    const weekly = windows.getByRole('listitem').filter({ hasText: `${label} weekly` });
    await weekly.getByRole('button', { name: 'Edit', exact: true }).click();
    await page.getByLabel('Length (minutes)').fill('90');
    await page.getByRole('button', { name: 'Save window' }).click();
    await settled('Saved window');
    await weekly.getByRole('button', { name: 'Skip a range' }).click();
    await weekly.getByLabel('From', { exact: true }).fill(local(0, 0));
    await weekly.getByLabel('To', { exact: true }).fill(local(8, 0));
    await weekly.getByLabel('Reason (optional)').fill('Release rehearsal');
    await page.getByRole('button', { name: 'Skip these times' }).click();
    await settled('Skipping window');
    await expect(page.getByRole('list', { name: 'Upcoming windows' }).getByText('skipped').first()).toBeVisible();
    await weekly.getByRole('button', { name: 'Remove skip' }).click();
    await settled('Removed skip');
    // Delete only the windows this journey created.
    for (const message of [`${label} weekly`, label]) {
      const row = windows.getByRole('listitem').filter({ has: page.getByText(message, { exact: true }) });
      await row.getByRole('button', { name: 'Delete', exact: true }).click();
      await page.getByRole('group', { name: /Confirm delete window/ }).getByRole('button', { name: 'Delete window' }).click();
      await settled('Deleted window');
      await expect(row).toHaveCount(0);
    }
    await page.reload();
    await expect(windows.getByText(label)).toHaveCount(0);
  } finally {
    await keep(device);
  }
});

test('an invitation is single-use, and ending access revokes session, passkey and recovery', async ({ page, browser }) => {
  const consoleState = stack();
  const { device } = await signedIn(page);
  const second = await browser.newContext();
  const invited = await second.newPage();
  await passkeyDevice(invited);
  const people = page.getByRole('list', { name: 'People' });
  const end = async (who: string) => {
    await people.getByRole('listitem').filter({ hasText: who }).getByRole('button', { name: 'End access' }).click();
    const confirm = page.getByRole('form', { name: `End access for ${who}` });
    await confirm.getByLabel('Name').fill(who);
    await confirm.getByRole('button', { name: 'End access' }).click();
  };
  try {
    await open(page, 'Deployment people');
    // The service refuses to end its only admin.
    await end('Site admin');
    await expect(page.getByRole('alert')).toContainText("the deployment's last admin");
    await page.getByRole('button', { name: 'Cancel', exact: true }).click();

    const label = `Invited ${randomUUID()}`;
    await page.getByLabel('Who it is for (optional)').fill(label);
    await page.getByRole('button', { name: 'Make an invite link' }).click();
    const link = (await page.getByLabel('Invite link').innerText()).trim();
    let codes: string[] = [];
    await join(invited, link, label, async () => { codes = await codesShown(invited); });
    expect(codes).toHaveLength(10);

    // The link is spent: a third browser cannot join with it.
    const third = await browser.newContext();
    const late = await third.newPage();
    await passkeyDevice(late);
    await late.goto(link);
    await late.getByLabel('Your name').fill('Someone');
    await late.getByRole('button', { name: 'Create a passkey' }).click();
    await expect(late.getByRole('alert')).toContainText('This link does not work');
    await third.close();

    // A real active session, before the first admin ends it.
    await invited.goto(consoleState.url);
    await expect(signOutButton(invited)).toBeVisible();
    await page.getByRole('button', { name: 'Done', exact: true }).click();
    await page.reload();
    await expect(people).toContainText(label);
    await end(label);
    await expect(page.getByRole('status')).toContainText(`${label} can no longer sign in.`);
    await expect(people).not.toContainText(label);
    await invited.reload();
    await expect(invited.getByRole('heading', { name: 'Sign in', exact: true })).toBeVisible();
    await invited.getByRole('button', { name: 'Sign in with a passkey' }).click();
    await expect(invited.getByRole('alert')).toContainText('not accepted');
    await expect(signOutButton(invited)).toHaveCount(0);
    await invited.getByText('Lost your passkey? Use a recovery code').click();
    await invited.getByRole('textbox', { name: 'Recovery code' }).fill(codes[0]!);
    await invited.getByRole('button', { name: 'Use this code' }).click();
    await expect(invited.getByRole('alert')).toContainText('That recovery code does not work');
    await page.reload();
    await expect(people.getByRole('listitem')).toHaveCount(1);
  } finally {
    await keep(device);
    await second.close();
  }
});
