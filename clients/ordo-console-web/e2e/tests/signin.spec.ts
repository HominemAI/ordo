/**
 * Signing in to the console, in order: signed out, the page sends the
 * browser to the identity service; a new admin comes back signed in; sign
 * out and in; a recovery code forces a new passkey. Inviting an admin and
 * ending their access is in identity.spec.ts. Each test is one use case.
 */

import { expect, test } from '@playwright/test';
import { admin, open, person, shownCodes, signedIn, stack, type Admin } from './support';

test.describe.configure({ mode: 'serial' });

let ana: Admin;

test.beforeAll(async ({ browser }) => {
  ana = await admin(browser, 'Ana');
});

test.afterAll(async () => {
  await ana.context.close();
});

test.afterEach(() => {
  expect(ana.problems, 'CSP refusals or page errors').toEqual([]);
});

test('signed out, the console sends the browser to the identity service', async ({ browser }) => {
  const nobody = await person(browser);
  const res = await nobody.page.goto('/');
  expect(new URL(res!.url()).pathname).toBe('/d/main/');
  expect(res!.headers()['content-security-policy']).toContain("default-src 'self'");
  await expect(nobody.page).toHaveURL(new RegExp(`^${stack().identity}/sign-in`));
  await expect(nobody.page.getByRole('heading', { name: 'Sign in' })).toBeVisible();
  expect(nobody.problems).toEqual([]);
  await nobody.context.close();
});

test('a new admin lands on Health, and a reload stays signed in with nothing stored', async () => {
  const { page, context, codes } = ana;
  expect(new URL(page.url()).pathname).toBe('/d/main/');
  expect(new Set(codes).size).toBe(10);
  await expect(page.getByRole('heading', { name: 'Health' })).toBeVisible();
  await page.reload();
  await expect(page.getByRole('heading', { name: 'Health' })).toBeVisible();
  // The token stays in the page's memory, and the console sets no cookie:
  // the session cookie is the identity service's, out of the page's reach.
  const stored = await page.evaluate(() => [localStorage.length, sessionStorage.length]);
  expect(stored).toEqual([0, 0]);
  const cookies = await context.cookies();
  expect(cookies.map((c) => c.name)).not.toContain('ordo-console');
  expect(cookies.length).toBeGreaterThan(0);
  expect(cookies.every((c) => c.httpOnly)).toBe(true);
});

test('signs out, then back in with the passkey', async () => {
  const { page } = ana;
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page.getByText('You are signed out.')).toBeVisible();
  await page.getByRole('button', { name: 'Sign in' }).click();
  await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
  await signedIn(page);
  await expect(page.getByRole('heading', { name: 'Health' })).toBeVisible();
});

test('a recovery code signs in once, then forces a new passkey and new codes', async () => {
  const { page, context, device, codes } = ana;
  const useCode = async (code: string) => {
    await page.getByText('Lost your passkey? Use a recovery code').click();
    await page.getByRole('textbox', { name: 'Recovery code' }).fill(code);
    await page.getByRole('button', { name: 'Use this code' }).click();
  };
  const toSignIn = async () => {
    await page.getByRole('button', { name: 'Sign out' }).click();
    await page.getByRole('button', { name: 'Sign in' }).click();
    await expect(page).toHaveURL(new RegExp(`^${stack().identity}/sign-in`));
  };

  await open(page, 'Deployment people');
  await toSignIn();
  await device.lose();
  await useCode(codes[0]!);
  await expect(page.getByRole('heading', { name: 'Make a new passkey' })).toBeVisible();
  // The console does not open until the new passkey is made. Looked at in a
  // second tab: in Firefox the passkey stand-in never answered `create` on a
  // page that had been to the console and back in between.
  const tab = await context.newPage();
  await tab.goto('/');
  await expect(tab.getByRole('alert')).toBeVisible();
  await expect(tab.getByRole('navigation', { name: 'Console' })).toHaveCount(0);
  await tab.close();

  await page.getByRole('button', { name: 'Make a new passkey' }).click();
  await expect(page.getByRole('heading', { name: 'Save your new recovery codes' })).toBeVisible();
  const fresh = await shownCodes(page);
  expect(fresh.filter((c) => codes.includes(c))).toEqual([]);
  await page.getByLabel('I saved these codes somewhere safe').check();
  await page.getByRole('button', { name: 'Continue' }).click();
  await signedIn(page);
  expect(await device.count()).toBe(1);

  // The old set is gone.
  await toSignIn();
  await useCode(codes[1]!);
  await expect(page.getByRole('alert')).toHaveText(/That recovery code does not work/);

  // The new passkey signs in, back on the screen it left.
  await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
  await signedIn(page);
  await expect(page.getByRole('heading', { name: 'Deployment people' })).toBeVisible();
});
