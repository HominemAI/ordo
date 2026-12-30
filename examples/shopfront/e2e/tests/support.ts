import { execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { expect, type Browser, type Page } from '@playwright/test';
import { passkeyDevice } from '../../../e2e-shared/passkeys.js';

interface Stack { door: string; login: string; shop: string; admin: string; space: string; data: string }
export const stack = (): Stack => JSON.parse(readFileSync(
  `${process.env['E2E_STATE'] ?? fileURLToPath(new URL('../.stack', import.meta.url))}/stack.json`, 'utf8',
));

/** A name nobody else in the run has. */
export const named = (word: string) => `${word} ${randomUUID().slice(0, 8)}`;

/** Sign up with a passkey, starting and ending at `at`: the shop or the console. */
export async function signUp(page: Page, name: string, at: string) {
  await passkeyDevice(page);
  await page.goto(at);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page).toHaveURL((url) => url.origin === stack().login);
  await page.getByLabel('Your name').fill(name);
  await page.getByRole('button', { name: 'Sign up with a passkey' }).click();
  await expect(page).toHaveURL((url) => url.origin === at);
  await expect(page.locator('header')).toContainText(name);
}

/** Another person, in a browser context of their own. */
export async function another(browser: Browser, name: string, at: string): Promise<Page> {
  const page = await (await browser.newContext()).newPage();
  await signUp(page, name, at);
  return page;
}

export interface Product { name: string; cents: number }

/** The first `n` products in stock, as the catalogue shows them. */
export async function inStock(page: Page, n: number): Promise<Product[]> {
  const cards = page.getByRole('region', { name: 'Catalogue' }).getByRole('listitem')
    .filter({ has: page.getByRole('button', { name: /^Add to order/, disabled: false }) });
  await expect(cards.nth(n - 1)).toBeVisible();
  const found: Product[] = [];
  for (let i = 0; i < n; i++) {
    const card = cards.nth(i);
    const price = await card.locator('.price').innerText();
    found.push({ name: await card.getByRole('heading').innerText(), cents: Math.round(Number(price) * 100) });
  }
  return found;
}

/** Cents as the pages show money. */
export const money = (cents: number) => (cents / 100).toFixed(2);

/** Put a product in the order, `quantity` of it. */
export async function add(page: Page, product: Product, quantity: number) {
  await page.getByRole('button', { name: `Add to order: ${product.name}`, exact: true }).click();
  await page.getByLabel(`Quantity of ${product.name}`, { exact: true }).fill(String(quantity));
}

/** The orders under a heading, one card each: `My orders` or `Orders`. */
export const orders = (page: Page, heading: string) =>
  page.getByRole('region', { name: heading, exact: true }).locator('li.card');

/** Give a member a level on the shop, as its owner does. */
export function makeStaff(member: string) {
  const s = stack();
  execFileSync('node', [fileURLToPath(new URL('../../dev/seed.mjs', import.meta.url)), 'make-staff', member], {
    env: { ...process.env, SHOPFRONT_DOOR: s.door, SHOPFRONT_SPACE: s.space, SHOPFRONT_LOGIN_PAGE: s.login, SHOPFRONT_DATA: s.data },
  });
}
