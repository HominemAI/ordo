/**
 * The link to the deployment in Chromium (docs/plan-console.md 8): sign in
 * the stack's door with a passkey, then a write at the deployment that asks
 * for the owner's own touch there, relayed by the console, then unlink.
 * The door is `ordo-host`'s own sign-in routes and console key ops
 * (crates/ordo-console/examples/e2e_door.rs).
 */

import { expect, test, type Page } from '@playwright/test';
import { open, person, shownCodes } from '../support';
import { linkAsNamedOwner, recovered, savedAndContinue } from './support';

/** Answer the deployment's touch dialog when it is shown; it is not when a touch still counts. */
async function touchIfAsked(page: Page): Promise<void> {
  const prompt = page.getByRole('dialog', { name: 'Touch your passkey for the deployment' });
  const use = prompt.getByRole('button', { name: 'Use my passkey' });
  try {
    await use.waitFor({ state: 'visible', timeout: 3000 });
  } catch {
    return;
  }
  await use.click();
  await expect(prompt).toBeHidden();
}

test('link the deployment by sign-in, rotate the key with a relayed touch, write through it, unlink', async ({ browser }) => {
  const { context, page, device, problems } = await person(browser);
  // The console owner, back in with `ordo console recover`.
  await recovered(page);
  await shownCodes(page);
  await savedAndContinue(page);

  // Health says the console is not linked yet.
  await expect(page.getByRole('heading', { name: "The deployment's door" })).toBeVisible();
  await expect(page.getByText('The console is not linked to the deployment yet.')).toBeVisible();

  // The owner's new passkey at the deployment, made in this page and named
  // the owner there; then the console links by sign-in.
  await open(page, 'Connection');
  await expect(page.getByRole('heading', { name: 'Connection', level: 1 })).toBeVisible();
  await page.getByLabel(/Name for this console's key/).fill('e2e console');
  await linkAsNamedOwner(page, device);
  const keys = page.getByRole('list', { name: 'Console keys' });
  await expect(keys.getByRole('listitem')).toHaveCount(1);
  await expect(keys.getByText('this console')).toBeVisible();

  // A write at the deployment: it asks for the owner's touch there.
  await page.getByRole('button', { name: 'Rotate the key now' }).click();
  const prompt = page.getByRole('dialog', { name: 'Touch your passkey for the deployment' });
  await expect(prompt).toBeVisible();
  await prompt.getByRole('button', { name: 'Use my passkey' }).click();
  await expect(prompt).toBeHidden();
  await expect(page.getByRole('status')).toContainText('Rotated.');
  await expect(keys.getByRole('listitem')).toHaveCount(2);
  await expect(keys.getByText('revoked')).toBeVisible();

  // Health from the door.
  await open(page, 'Health');
  const door = page.getByRole('definition').filter({ hasText: 'ready' });
  await expect(door.first()).toBeVisible();

  // A tenant op through the link: the console's key acts for the owner.
  await open(page, 'Tenants');
  const table = page.getByRole('region', { name: 'Tenants, newest first' });
  await page.getByLabel('Name', { exact: true }).fill('Key Co');
  await page.getByLabel('Owner', { exact: true }).fill('usr_key');
  await page.getByRole('button', { name: 'Create tenant' }).click();
  await touchIfAsked(page);
  await expect(page.getByRole('status')).toContainText('Created Key Co.');
  await expect(table.getByRole('row', { name: /Key Co/ })).toContainText('Active');

  // Unlink. The touch given above may still count; if not, it asks.
  await open(page, 'Connection');
  await page.getByRole('button', { name: 'Unlink' }).click();
  await page.getByRole('button', { name: 'Yes, unlink' }).click();
  await touchIfAsked(page);
  await expect(page.getByRole('status')).toContainText('Unlinked.');
  await expect(page.getByRole('button', { name: 'Link with your passkey' })).toBeVisible();

  expect(problems).toEqual([]);
  await context.close();
});
