/**
 * The console on a phone: a narrow touch screen. Runs after the runtime
 * flows, whose revisions, settings and secret it shows.
 */

import { expect, test } from '@playwright/test';
import { admin, fits, open, stack } from './support';

test('the console fits a phone: sign-in, Health, Runtime and Deployment people', async ({ browser }) => {
  const { context, page, problems } = await admin(browser, 'Pho');
  expect(page.viewportSize()!.width, 'a phone window').toBeLessThan(500);
  await fits(page);

  // Out, by the console's own page, and in again at the identity service.
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible();
  await fits(page);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page).toHaveURL(new RegExp(`^${stack().identity}/sign-in`));
  await fits(page);
  await page.getByRole('button', { name: 'Sign in with a passkey' }).click();

  await expect(page.getByRole('heading', { name: 'Health' })).toBeVisible();
  await expect(page.locator('.state [data-state]')).toBeVisible();
  await fits(page);

  // Runtime, with the revisions, settings and secret the runtime flows made.
  await open(page, 'Runtime');
  await expect(page.getByRole('heading', { name: 'Runtime', level: 1 })).toBeVisible();
  await expect(page.getByRole('list', { name: 'Revisions' }).getByRole('listitem').first()).toBeVisible();
  await page.getByText(/^Last log lines/).click();
  await page.getByLabel('Setting name', { exact: true }).fill('ORDO_A_RATHER_LONG_SETTING_NAME_FOR_A_NARROW_SCREEN');
  await page.getByLabel('Value', { exact: true }).fill('a-long-value-'.repeat(8));
  await expect(page.getByText(/^Add ORDO_A_RATHER_LONG/)).toBeVisible();
  await fits(page);
  await page.locator('li[data-revision="1"]').getByRole('button', { name: 'Roll back to this' }).click();
  await fits(page);
  await expect(page.getByRole('button', { name: 'Apply' })).toBeVisible();
  await page.getByRole('button', { name: 'Apply' }).scrollIntoViewIfNeeded();
  await expect(page.getByRole('button', { name: 'Apply' })).toBeInViewport({ ratio: 1 });

  await open(page, 'Deployment people');
  await expect(page.getByRole('heading', { name: 'Deployment people', level: 1 })).toBeVisible();
  await expect(page.getByRole('list', { name: 'People' })).toContainText('Pho');
  await fits(page);
  await page.getByRole('button', { name: 'Make an invite link' }).scrollIntoViewIfNeeded();
  await expect(page.getByRole('button', { name: 'Make an invite link' })).toBeInViewport({ ratio: 1 });
  await page.getByRole('button', { name: 'Sign out' }).scrollIntoViewIfNeeded();
  await expect(page.getByRole('button', { name: 'Sign out' })).toBeInViewport({ ratio: 1 });

  expect(problems).toEqual([]);
  await context.close();
});
