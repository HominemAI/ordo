import { readFileSync, writeFileSync } from 'node:fs';
import { test as base, expect, type Page } from '@playwright/test';
import { passkeyDevice } from '../../../e2e-shared/passkeys.js';
import { state } from './support.js';
const devices = new WeakMap<Page, Awaited<ReturnType<typeof passkeyDevice>>>();
export const test = base.extend<{ ownerPage: Page }>({
  ownerPage: async ({ page }, use) => {
    await signIn(page);
    try { await use(page); }
    finally {
      const device = devices.get(page)!;
      writeFileSync(`${state}/browser-owner-credentials.json`, JSON.stringify(await device.list()), { mode: 0o600 });
    }
  },
});
export async function signIn(page: Page, options: { state?: string; url?: string } = {}) {
  const device = await passkeyDevice(page);
  await device.add(JSON.parse(readFileSync(`${options.state ?? state}/browser-owner-credentials.json`, 'utf8')));
  devices.set(page, device);
  await page.goto(`${options.url ?? ''}/studio`);
  await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
  await expect(page.getByRole('heading', { name: 'Enquiry inbox' })).toBeVisible();
}
