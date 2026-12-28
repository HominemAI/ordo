import { readFileSync, writeFileSync } from 'node:fs';
import { randomUUID } from 'node:crypto';
import { test, expect } from '@playwright/test';
import { state } from '../support.js';
import { passkeyDevice, type Passkey } from '../../../../e2e-shared/passkeys.js';

/**
 * A console with no identity service (console-stack.sh, E2E_SIGN_IN=own): its
 * own sign-in, its owners, and its key linked to host A. This file goes when
 * the console key and the console's own sign-in are removed. The console
 * people use is in real-console.spec.ts.
 */
// Console key -> real host. No e2e_door fixture.
test('the console with its own sign-in sets up, links, rotates its key, writes through it, unlinks and recovers', async ({ page }) => {
  const consoleState = JSON.parse(readFileSync(`${state}/own-console.json`, 'utf8'));
  const device = await passkeyDevice(page);
  const credentials = JSON.parse(readFileSync(`${state}/browser-owner-credentials.json`, 'utf8'));
  const deploymentIds = new Set(credentials.map((c: Passkey) => c.id));
  await device.add(credentials);
  async function deploymentOnly(act: () => Promise<void>) {
    const others = (await device.list()).filter(c => !deploymentIds.has(c.id));
    await device.remove(others);
    try { await act(); } finally {
      await device.add(others);
    }
  }
  async function open(name: string) {
    const group = ['Health', 'Runtime'].includes(name) ? 'System' : 'Deployment';
    await page.getByRole('navigation', { name: 'Console', exact: true }).getByRole('link', { name: group, exact: true }).click();
    await page.getByRole('navigation', { name: `${group} pages` }).getByRole('link', { name, exact: true }).click();
  }
  try {
    await page.goto(consoleState.url);
    await expect(page.getByRole('heading', { name: 'Set up the console' })).toBeVisible();
    await page.getByLabel('Code').fill(readFileSync(`${consoleState.data}/setup-code`, 'utf8').trim());
    await page.getByLabel(/Name for this passkey/).fill('Real-stack owner');
    await page.getByRole('button', { name: 'Continue with a passkey' }).click();
    await expect(page.getByRole('heading', { name: 'You are the console owner' })).toBeVisible();
    await expect(page.getByRole('list', { name: 'Recovery codes' }).getByRole('listitem')).toHaveCount(10);
    const recoveryCodes = await page.getByRole('list', { name: 'Recovery codes' }).getByRole('listitem').allInnerTexts();
    await page.getByLabel('I saved these codes').check();
    await page.getByRole('button', { name: 'Continue', exact: true }).click();
    await open('Connection');
    await deploymentOnly(async () => {
      await page.getByRole('button', { name: 'Link with your passkey' }).click();
      await expect(page.getByRole('status')).toContainText('Linked.');
    });
    await page.getByRole('button', { name: 'Rotate the key now' }).click();
    await deploymentOnly(async () => {
      const prompt = page.getByRole('dialog', { name: 'Touch your passkey for the deployment' });
      await prompt.getByRole('button', { name: 'Use my passkey' }).click();
      await expect(page.getByRole('status')).toContainText('Rotated.');
    });
    await expect(page.getByRole('list', { name: 'Console keys' })).toContainText('revoked');
    await open('Tenants');
    const name = `Console ${randomUUID()}`;
    await page.getByLabel('Name', { exact: true }).fill(name);
    // The owner the key acts for, who may delete it.
    await page.getByLabel('Owner', { exact: true }).fill(readFileSync(`${state}/browser-owner-principal`, 'utf8').trim());
    const creation = page.waitForResponse(r => r.url().endsWith('/api/tenants/create') && r.status() === 200);
    await page.getByRole('button', { name: 'Create tenant' }).click();
    await deploymentOnly(async () => {
      await page.getByRole('dialog', { name: 'Touch your passkey for the deployment' }).getByRole('button', { name: 'Use my passkey' }).click();
    });
    await expect(page.getByRole('status')).toContainText(`Created ${name}.`);
    const { created } = await (await creation).json();
    await page.getByRole('button', { name: `Delete ${name}`, exact: true }).click();
    const del = page.getByRole('dialog', { name: `Delete ${name}` });
    await expect(del.getByRole('button', { name: 'Delete for good' })).toBeDisabled();
    await del.getByLabel(/Type the tenant's id/).fill(created.space);
    await del.getByRole('button', { name: 'Delete for good' }).click();
    await expect(page.getByRole('status')).toContainText(`Deleted ${name}.`);
    await open('Connection');
    await page.getByRole('button', { name: 'Unlink', exact: true }).click();
    await page.getByRole('button', { name: 'Yes, unlink' }).click();
    await expect(page.getByRole('status')).toContainText('Unlinked.');
    await deploymentOnly(async () => {
      await page.getByRole('button', { name: 'Link with your passkey' }).click();
      await expect(page.getByRole('status')).toContainText('Linked.');
    });
    // Lose the console credential, recover through the actual page, and prove
    // the old recovery set cannot open another session.
    await page.getByRole('button', { name: 'Sign out', exact: true }).click();
    await device.remove((await device.list()).filter(c => !deploymentIds.has(c.id)));
    await page.getByRole('button', { name: /Use a recovery code/ }).click();
    await page.getByLabel('Recovery code').fill(recoveryCodes[0]!);
    await page.getByRole('button', { name: 'Use this code' }).click();
    await expect(page.getByRole('heading', { name: 'Add a new passkey' })).toBeVisible();
    await page.reload();
    await expect(page.getByRole('heading', { name: 'Add a new passkey' })).toBeVisible();
    await page.getByRole('button', { name: 'Add a passkey' }).click();
    await expect(page.getByRole('heading', { name: 'Your new passkey is ready' })).toBeVisible();
    const fresh = await page.getByRole('list', { name: 'Recovery codes' }).getByRole('listitem').allInnerTexts();
    expect(fresh).toHaveLength(10);
    expect(fresh.filter(code => recoveryCodes.includes(code))).toEqual([]);
    await page.getByLabel('I saved these codes').check();
    await page.getByRole('button', { name: 'Continue', exact: true }).click();
    await page.getByRole('button', { name: 'Sign out', exact: true }).click();
    await page.getByRole('button', { name: /Use a recovery code/ }).click();
    for (const code of [recoveryCodes[0]!, recoveryCodes[1]!]) {
      await page.getByLabel('Recovery code').fill(code);
      await page.getByRole('button', { name: 'Use this code' }).click();
      await expect(page.getByRole('alert')).toContainText('That code did not work');
    }
    await page.getByRole('button', { name: 'Back to sign in' }).click();
    // The console and the deployment share the rp id `localhost`, and the
    // virtual authenticator offers a passkey without the picker a person
    // sees. Leave it only the console's new passkey for this sign-in.
    const held = (await device.list()).filter(c => deploymentIds.has(c.id));
    await device.remove(held);
    try {
      await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
      await expect(page.getByRole('button', { name: 'Sign out', exact: true })).toBeVisible();
    } finally {
      // Later tests sign in to the deployment with these.
      await device.add(held);
    }
  } finally {
    const all = await device.list();
    writeFileSync(`${state}/console-owner-credentials.json`, JSON.stringify(all.filter(c => !deploymentIds.has(c.id))), { mode: 0o600 });
    writeFileSync(`${state}/browser-owner-credentials.json`, JSON.stringify(all.filter(c => deploymentIds.has(c.id))), { mode: 0o600 });
  }
});

test('the console\'s own invitation is single-use and owner removal revokes session, passkey and recovery', async ({ page, context, browser }) => {
  const consoleState = JSON.parse(readFileSync(`${state}/own-console.json`, 'utf8'));
  const device = await passkeyDevice(page);
  await device.add(JSON.parse(readFileSync(`${state}/console-owner-credentials.json`, 'utf8')));
  const second = await browser.newContext();
  const invited = await second.newPage();
  await passkeyDevice(invited);
  try {
    await page.goto(consoleState.url);
    await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
    await expect(page.getByRole('button', { name: 'Sign out', exact: true })).toBeVisible();
    await page.getByRole('navigation', { name: 'Console', exact: true }).getByRole('link', { name: 'Deployment', exact: true }).click();
    await page.getByRole('navigation', { name: 'Deployment pages' }).getByRole('link', { name: 'Owners', exact: true }).click();
    // The UI refuses to remove its only owner.
    await expect(page.getByRole('button', { name: 'Remove', exact: true })).toHaveCount(0);
    await page.getByRole('button', { name: 'Make an invite code' }).click();
    const code = (await page.getByLabel('Invite code').innerText()).trim();
    await invited.goto(consoleState.url);
    await invited.getByRole('button', { name: 'Have an invite code?' }).click();
    await invited.getByLabel('Code').fill(code);
    const label = `Invited ${randomUUID()}`;
    await invited.getByLabel(/Name for this passkey/).fill(label);
    await invited.getByRole('button', { name: 'Continue with a passkey' }).click();
    await expect(invited.getByRole('heading', { name: 'You are now a console owner' })).toBeVisible();
    const codes = await invited.getByRole('list', { name: 'Recovery codes' }).getByRole('listitem').allInnerTexts();
    expect(codes).toHaveLength(10);
    await invited.getByLabel('I saved these codes').check();
    await invited.getByRole('button', { name: 'Continue', exact: true }).click();
    await page.getByRole('button', { name: 'Done', exact: true }).click();
    const row = page.getByRole('listitem').filter({ hasText: label });
    await expect(row).toBeVisible();
    await invited.getByRole('button', { name: 'Sign out', exact: true }).click();
    await invited.getByRole('button', { name: 'Have an invite code?' }).click();
    await invited.getByLabel('Code').fill(code);
    await invited.getByRole('button', { name: 'Continue with a passkey' }).click();
    await expect(invited.getByRole('alert')).toContainText('That code did not work');
    // Return to a real active session before the original owner removes it.
    await invited.goto(consoleState.url);
    await invited.getByRole('button', { name: 'Sign in with a passkey' }).click();
    await expect(invited.getByRole('button', { name: 'Sign out', exact: true })).toBeVisible();
    await row.getByRole('button', { name: 'Remove', exact: true }).click();
    await row.getByRole('button', { name: 'Yes, remove' }).click();
    await expect(page.getByRole('status')).toContainText('Owner removed.');
    await expect(row).toHaveCount(0);
    await invited.reload();
    await expect(invited.getByRole('heading', { name: 'Sign in', exact: true })).toBeVisible();
    await invited.getByRole('button', { name: 'Sign in with a passkey' }).click();
    await expect(invited.getByRole('alert')).toBeVisible();
    await expect(invited.getByRole('button', { name: 'Sign out', exact: true })).toHaveCount(0);
    await invited.getByRole('button', { name: /Use a recovery code/ }).click();
    await invited.getByLabel('Recovery code').fill(codes[0]!);
    await invited.getByRole('button', { name: 'Use this code' }).click();
    await expect(invited.getByRole('alert')).toContainText('That code did not work');
    await page.reload();
    await expect(page.getByRole('heading', { name: 'Owners', exact: true })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Remove', exact: true })).toHaveCount(0);
  } finally {
    writeFileSync(`${state}/console-owner-credentials.json`, JSON.stringify(await device.list()), { mode: 0o600 });
    await second.close();
  }
});
