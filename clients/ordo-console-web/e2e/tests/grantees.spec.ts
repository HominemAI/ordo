/**
 * The Grantees screen in Chromium (docs/plan-federation-service-spaces.md
 * I8): a tenant's list of the calling spaces it let in, a row another owner
 * set turned off with the owner's touch at the deployment, then on again.
 * The door's answers are stand-ins over memory
 * (crates/ordo-console/tests/support/shares_door.rs).
 */

import { expect, test } from '@playwright/test';
import { fits, person, recoverCode, savedAndContinue, shownCodes, linkAsNamedOwner, open } from './support';

test('see who a tenant let in, turn a row off and on', async ({ browser }) => {
  const { context, page, device, problems } = await person(browser);
  await page.goto('/');
  await page.getByRole('button', { name: 'Have an invite code?' }).click();
  await page.getByLabel('Code').fill(recoverCode());
  await page.getByRole('button', { name: 'Continue with a passkey' }).click();
  await expect(page.getByRole('heading', { name: 'Your new passkey is ready' })).toBeVisible();
  await shownCodes(page);
  await savedAndContinue(page);

  await open(page, 'Connection');
  await linkAsNamedOwner(page, device);

  // The list, in a tenant the owner owns: a touch at the deployment first.
  await open(page, 'Grantees');
  await expect(page.getByRole('heading', { name: 'Grantees', level: 1 })).toBeVisible();
  await page.getByLabel('Tenant', { exact: true }).selectOption({ label: 'Acme (spc_mine), you: owner' });
  await page.getByRole('button', { name: 'Show grantees' }).click();
  const prompt = page.getByRole('dialog', { name: 'Touch your passkey for the deployment' });
  await expect(prompt).toBeVisible();
  await prompt.getByRole('button', { name: 'Use my passkey' }).click();
  const list = page.getByRole('region', { name: /Grantees let in to spc_mine/ });
  const team = list.getByRole('row', { name: /spc_team/ });
  await expect(team).toContainText('viewer');
  await expect(team).toContainText('On');
  await expect(team).toContainText('mem_ben');
  await expect(list.getByRole('row', { name: /spc_oldteam/ })).toContainText('Off');

  // Turn off the row another owner set, inside the same touch.
  await page.getByRole('button', { name: 'Turn off viewer from spc_team' }).click();
  const confirm = page.getByRole('dialog', { name: 'Turn off this grantee?' });
  await confirm.getByRole('button', { name: 'Turn off' }).click();
  await expect(page.getByRole('status')).toContainText('viewer from spc_team is turned off.');
  await expect(team).toContainText('Off');
  await expect(team).toContainText('mem_owner');

  // And on again.
  await page.getByRole('button', { name: 'Turn on viewer from spc_team' }).click();
  await expect(page.getByRole('status')).toContainText('viewer from spc_team is let in again.');
  await expect(team).toContainText('On');

  // The screen fits a narrow window: one card a row.
  await page.setViewportSize({ width: 390, height: 844 });
  await fits(page);

  // Unlink, so a later spec links the door with its own passkey.
  await page.setViewportSize({ width: 1280, height: 800 });
  await open(page, 'Connection');
  await page.getByRole('button', { name: 'Unlink' }).click();
  await page.getByRole('button', { name: 'Yes, unlink' }).click();
  await expect(page.getByRole('status')).toContainText('Unlinked.');

  expect(problems).toEqual([]);
  await context.close();
});
