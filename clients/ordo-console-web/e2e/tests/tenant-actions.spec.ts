/**
 * What an admin may do in a tenant they are no member of, in Chromium. The
 * door opens a tenant's own ops to a deployment person and answers no role
 * for them (`yourRole` null, `yourDeploymentOps` the ops it opens), and each
 * screen offers what the door opens. The list's answer is a stand-in in the
 * door's shape (crates/ordo-console/tests/support/tenants_door.rs); the
 * door's check on each call is the real one.
 */

import { expect, test } from '@playwright/test';
import { admin, open } from './support';

test('an admin who is a member of no tenant acts in one from every screen', async ({ browser }) => {
  const { context, page, problems } = await admin(browser, 'Tam');

  await open(page, 'Tenants');
  const table = page.getByRole('region', { name: 'Tenants, newest first' });
  const globex = table.getByRole('row', { name: /Globex/ });
  // No role is claimed for them.
  await expect(globex).toContainText('Active');
  await expect(globex).not.toContainText('you:');
  await expect(globex.getByRole('button', { name: 'File bucket for Globex' })).toBeVisible();
  await expect(globex.getByRole('button', { name: 'Delete Globex' })).toBeVisible();
  await globex.getByRole('button', { name: 'Export Globex' }).click();
  await expect(page.getByRole('status')).toContainText('Exported Globex to');
  // Nothing of a tenant that is still being set up.
  await expect(table.getByRole('button', { name: /(Export|File bucket for|Delete) Half built/ })).toHaveCount(0);

  await open(page, 'People');
  // The stand-in holds people for Acme alone.
  await page.getByLabel('Tenant').selectOption({ label: 'Acme (you: deployment person)' });
  await page.getByRole('button', { name: 'Show people' }).click();
  await expect(page.getByRole('region', { name: '4 members' })).toBeVisible();

  await open(page, 'Shares and security');
  await page.getByLabel('Tenant', { exact: true }).selectOption({ label: 'Globex (spc_theirs), you: deployment person' });

  await open(page, 'Grantees');
  await page.getByLabel('Tenant', { exact: true }).selectOption({ label: 'Globex (spc_theirs), you: deployment person' });
  await page.getByRole('button', { name: 'Show grantees' }).click();
  // The door lets a deployment person change a row, so the page offers it.
  await expect(page.getByRole('button', { name: /^Turn (on|off) / }).first()).toBeVisible();

  expect(problems).toEqual([]);
  await context.close();
});
