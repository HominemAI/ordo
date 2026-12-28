/**
 * The Maintenance windows screen and the Deploys screen's revoke in Chromium
 * (owner rulings 2026-11-04, docs/plan-versions.md 4, increment 2b): add a
 * one-off window and a repeating one, see the door's refusal as given, edit,
 * skip a range and remove the skip, delete with the in-page confirm; then
 * revoke a stored version with a reason and lift the mark, on one reauth. The door's ops
 * are `ordo-host`'s own over the stack's database
 * (crates/ordo-console/examples/e2e_door.rs).
 */

import { expect, test, type Page } from '@playwright/test';
import { admin, fits, open } from './support';

/** A `datetime-local` value `days` from now at `hour`, local time. */
function local(days: number, hour: number): string {
  const d = new Date();
  d.setDate(d.getDate() + days);
  const p = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(hour)}:00`;
}

test('add, refuse, edit, skip and delete maintenance windows; revoke a version and lift it', async ({ browser }) => {
  const { context, page, problems, touches, letTouchAge } = await admin(browser, 'Wren');
  await letTouchAge();

  await open(page, 'Maintenance');
  await expect(page.getByRole('heading', { name: 'Maintenance windows', level: 1 })).toBeVisible();
  await expect(page.getByText('No window is set.')).toBeVisible();

  // A one-off window. Its message is shown as written, never as markup.
  await page.getByLabel('Starts (your local time)').fill(local(1, 2));
  await page.getByLabel('Ends (your local time)').fill(local(1, 3));
  await page.getByLabel('Message').fill('Upgrade <b>not bold</b>');
  await page.getByRole('button', { name: 'Add window' }).click();
  await expect(page.getByRole('status')).toContainText('Added window');
  const upcoming = page.getByRole('list', { name: 'Upcoming windows' });
  await expect(upcoming.getByText('Upgrade <b>not bold</b>')).toBeVisible();

  // The door refuses an end before the start; its words show as given.
  await page.getByLabel('Starts (your local time)').fill(local(2, 5));
  await page.getByLabel('Ends (your local time)').fill(local(2, 4));
  await page.getByLabel('Message').fill('Backwards');
  await page.getByRole('button', { name: 'Add window' }).click();
  await expect(page.getByRole('alert')).toContainText('ends after it starts');

  // A repeating window, then edited.
  await page.getByLabel('Repeats on a schedule').check();
  await page.getByLabel('Schedule (cron, 5 fields, UTC)').fill('0 3 * * 0');
  await page.getByLabel('Length (minutes)').fill('60');
  await page.getByLabel('Message').fill('Weekly');
  await page.getByRole('button', { name: 'Add window' }).click();
  await expect(page.getByRole('status')).toContainText('Added window');
  const windows = page.getByRole('list', { name: 'Windows', exact: true });
  await expect(windows.locator(':scope > li')).toHaveCount(2);
  const weekly = windows.getByRole('listitem').filter({ hasText: 'Repeats' });
  await weekly.getByRole('button', { name: 'Edit' }).click();
  await expect(page.getByRole('heading', { name: 'Edit window' })).toBeVisible();
  await page.getByLabel('Message').fill('Weekly, later');
  await page.getByRole('button', { name: 'Save window' }).click();
  await expect(page.getByRole('status')).toContainText('Saved window');
  await expect(weekly.getByText('Weekly, later')).toBeVisible();

  // Skip the next 8 days of it, then remove the skip.
  await weekly.getByRole('button', { name: 'Skip a range' }).click();
  await weekly.getByLabel('From', { exact: true }).fill(local(0, 0));
  await weekly.getByLabel('To', { exact: true }).fill(local(8, 0));
  await weekly.getByLabel('Reason (optional)').fill('Holiday');
  await page.getByRole('button', { name: 'Skip these times' }).click();
  await expect(page.getByRole('status')).toContainText('Skipping window');
  await expect(upcoming.getByText('skipped').first()).toBeVisible();
  await weekly.getByRole('button', { name: 'Remove skip' }).click();
  await expect(page.getByRole('status')).toContainText('Removed skip');

  // Times in UTC on request.
  await page.getByLabel(/Show times in UTC/).check();
  await expect(upcoming.getByText(/UTC/).first()).toBeVisible();

  // Delete both, each with the in-page confirm.
  for (let left = 2; left > 0; left--) {
    await windows.getByRole('button', { name: 'Delete' }).first().click();
    await page.getByRole('group', { name: /Confirm delete window/ }).getByRole('button', { name: 'Delete window' }).click();
    await expect(page.getByRole('status')).toContainText('Deleted window');
  }
  await expect(page.getByText('No window is set.')).toBeVisible();

  // The screen fits a phone.
  await page.setViewportSize({ width: 390, height: 844 });
  await fits(page);
  await page.setViewportSize({ width: 1280, height: 800 });

  // Deploys: revoke the version that does not serve, with a reason, and lift it.
  await open(page, 'Deploys');
  const versions = page.getByRole('list', { name: 'Stored versions' });
  const second = versions.getByRole('listitem').filter({ hasText: '#2' });
  await expect(second).toBeVisible();
  await second.getByRole('button', { name: 'Revoke' }).click();
  // A version that does not serve names where its tenants go: the active
  // version unless another is chosen (plan-versions.md 1.11).
  const moveTo = second.getByLabel('Its tenants move to');
  await expect(moveTo).toBeVisible();
  await expect(moveTo.locator('option:checked')).toHaveText('The active version');
  await second.getByLabel('Reason').fill('bad build');
  await second.getByRole('button', { name: 'Revoke' }).click();
  await expect(page.getByRole('status')).toContainText('Revoked');
  await expect(second.getByText('revoked', { exact: true })).toBeVisible();
  await expect(second).toContainText('bad build');
  await second.getByRole('button', { name: 'Lift the revoke' }).click();
  await second.getByLabel('Reason').fill('fixed');
  await second.getByRole('button', { name: 'Lift the revoke' }).click();
  await expect(page.getByRole('status')).toContainText('Lifted the revoke');
  await expect(second.getByText('revoked', { exact: true })).toHaveCount(0);

  // Revoking the version that serves asks where to move.
  const serving = versions.getByRole('listitem').filter({ hasText: 'active (new tenants)' });
  await serving.getByRole('button', { name: 'Revoke' }).click();
  await expect(serving.getByLabel('It serves now. Move to')).toBeVisible();
  await expect(serving.getByLabel('Its tenants move to')).toHaveCount(0);
  await serving.getByRole('button', { name: 'Cancel' }).click();
  await page.setViewportSize({ width: 390, height: 844 });
  await fits(page);

  expect(touches(), 'the one reauth covered every change').toBe(1);
  expect(problems).toEqual([]);
  await context.close();
});
