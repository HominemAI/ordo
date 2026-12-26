// Temporary: what the passkey device is in each browser. Removed after the run.
import { expect, test } from '@playwright/test';

test('probe: navigator.credentials before and after install', async ({ browser }) => {
  const read = async () => ({
    create: navigator.credentials.create.toString().replace(/\s+/g, ' ').slice(0, 90),
    get: navigator.credentials.get.toString().replace(/\s+/g, ' ').slice(0, 90),
    uvpaa: await PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable(),
  });
  for (const install of [false, true]) {
    const context = await browser.newContext();
    if (install) await context.credentials.install();
    const page = await context.newPage();
    await page.goto('/sign-in');
    const seen = await page.evaluate(read);
    console.log(`PROBE ${test.info().project.name} installed=${install} ${JSON.stringify(seen)}`);
    expect(seen.create.includes('[native code]')).toBe(!install);
    await context.close();
  }
});
