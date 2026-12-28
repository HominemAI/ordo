/**
 * The Grantees screen in Chromium (docs/plan-federation-service-spaces.md
 * I8): a tenant's list of the calling spaces it let in, a row another owner
 * set turned off after a reauth at the identity service, then on again.
 * The door's answers are stand-ins over memory
 * (crates/ordo-console/tests/support/shares_door.rs).
 */

import { expect, test } from '@playwright/test';
import { admin, fits, open } from './support';

test('see who a tenant let in, turn a row off and on', async ({ browser }) => {
  const { context, page, problems, touches, letTouchAge } = await admin(browser, 'Gia');
  await letTouchAge();

  // The list, in a tenant the admin is no member of: a reauth first.
  await open(page, 'Grantees');
  await expect(page.getByRole('heading', { name: 'Grantees', level: 1 })).toBeVisible();
  await page.getByLabel('Tenant', { exact: true }).selectOption({ label: 'Acme (spc_mine), you: deployment person' });
  await page.getByRole('button', { name: 'Show grantees' }).click();
  await expect.poll(touches, 'a reauth at the identity service').toBe(1);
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

  expect(touches(), 'the one reauth covered every change').toBe(1);
  expect(problems).toEqual([]);
  await context.close();
});
