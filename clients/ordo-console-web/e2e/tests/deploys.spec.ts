/**
 * The Deploys screen in Chromium (docs/plan-console.md 4.3, step 4): what
 * the door says of itself on Health, then preview and apply a program,
 * apply a second version, and roll the app back, on one reauth at the
 * identity service. The deploy ops are `ordo-host`'s own over the stack's
 * app database (crates/ordo-console/examples/e2e_door.rs).
 *
 * `windows` and `versions` run on the versions stored here: #1 active, #2
 * stored.
 */

import { expect, test } from '@playwright/test';
import { admin, open } from './support';

const V1 = `entity note {
  title: text
}

op listNotes unbounded =
  note[title]
`;

const V2 = `entity note {
  title: text
  body:  text?
}

op listNotes unbounded =
  note[title, body]
`;

test('health from the door, then preview, apply, apply again and roll back the app', async ({ browser }) => {
  const { context, page, problems, touches, letTouchAge } = await admin(browser, 'Dee');
  await letTouchAge();

  // Health from the door, with no key to link.
  await expect(page.getByRole('heading', { name: "The deployment's door" })).toBeVisible();
  await expect(page.getByText('The console is not linked to the deployment yet.')).toHaveCount(0);
  const door = page.getByRole('definition').filter({ hasText: 'ready' });
  await expect(door.first()).toBeVisible();

  // Deploys (step 4): preview, apply, apply a second version, roll the app back.
  await open(page, 'Deploys');
  await expect(page.getByRole('heading', { name: 'Deploys', level: 1 })).toBeVisible();
  await expect(page.getByText('No program is stored yet.')).toBeVisible();
  const program = (name: string, text: string) =>
    page.getByLabel('Program (.ordo file)').setInputFiles({ name, mimeType: 'text/plain', buffer: Buffer.from(text) });

  await program('notes.ordo', V1);
  await page.getByRole('button', { name: 'Preview' }).click();
  await expect.poll(touches, 'a reauth at the identity service').toBe(1);
  const plan = page.getByLabel('Preview');
  await expect(plan.getByText('The database is empty.')).toBeVisible();
  await expect(page.getByText('No program is stored yet.')).toBeVisible();
  await plan.getByRole('button', { name: 'Apply' }).click();
  await expect(page.getByRole('status')).toContainText('Every node serves it (1).');
  const versions = page.getByRole('list', { name: 'Stored versions' });
  await expect(versions.getByRole('listitem')).toHaveCount(1);

  await program('notes.ordo', V2);
  await page.getByRole('button', { name: 'Preview' }).click();
  await expect(plan.getByText('safe changes only')).toBeVisible();
  await expect(plan.getByRole('list', { name: 'Schema changes' })).toContainText('body');
  await plan.getByRole('button', { name: 'Apply' }).click();
  await expect(page.getByRole('status')).toContainText('Every node serves it (1).');
  await expect(versions.getByRole('listitem')).toHaveCount(2);

  // Roll the app back to the first version.
  await versions.getByRole('button', { name: 'Roll back the app to this' }).click();
  await page.getByRole('button', { name: 'Roll back the app', exact: true }).click();
  await expect(page.getByRole('status')).toContainText('Rolled the app back to');
  // By its number: 2 versions stored in one second list in no fixed order.
  await expect(versions.getByRole('listitem').filter({ hasText: '#1' }).getByText('active (new tenants)')).toBeVisible();
  await page.getByText(/Activation history/).click();
  await expect(page.getByRole('list', { name: 'Activations' }).getByRole('listitem')).toHaveCount(3);

  expect(touches(), 'the one reauth covered every change').toBe(1);
  expect(problems).toEqual([]);
  await context.close();
});
