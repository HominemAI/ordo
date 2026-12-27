import { readFileSync, writeFileSync } from 'node:fs';
const [door, page, state] = process.argv.slice(2);
for (const name of ['owner', 'cache-owner']) {
  const response = await fetch(`${door}/auth/complete`, {
    method: 'POST',
    headers: { Origin: page, 'Content-Type': 'application/json' },
    body: JSON.stringify({ method: 'guest', kind: 'new', display: `Site ${name}` }),
  });
  if (!response.ok) throw new Error(`Owner signup failed: ${response.status}`);
  const { token, guest_secret: secret } = await response.json();
  const principal = Buffer.from(token.split('.')[0], 'base64url').toString().split('|')[1];
  if (!principal || !secret) throw new Error('Owner signup did not return an identity');
  writeFileSync(`${state}/${name}-principal`, principal, { mode: 0o600 });
  writeFileSync(`${state}/${name}-secret`, secret, { mode: 0o600 });
}

// A passkey owner for browser workflows, enrolled in the browser under test
// (E2E_BROWSER) on the passkey device every suite uses. Only that device's
// credentials are persisted in the private, throwaway stack directory.
// E2E_NO_BROWSER=1 is a stack for request-level tests only: it launches no
// browser and has no passkey owner.
if (process.env.E2E_NO_BROWSER === '1') process.exit(0);
const playwright = await import('@playwright/test');
// This runs under plain Node, so the shared TypeScript helper (no imports of
// its own) is compiled here.
const ts = (await import('typescript')).default;
const helper = ts.transpileModule(readFileSync(new URL('../../e2e-shared/passkeys.ts', import.meta.url), 'utf8'), {
  compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2022 },
}).outputText;
const { passkeyDevice } = await import(`data:text/javascript,${encodeURIComponent(helper)}`);
const browser = await playwright[process.env.E2E_BROWSER || 'chromium'].launch();
try {
  const context = await browser.newContext();
  const tab = await context.newPage();
  const device = await passkeyDevice(tab);
  await tab.goto(`${page}/studio`);
  await tab.getByText('Create a passkey', { exact: true }).click();
  await tab.getByLabel('Your name (required)').fill('Studio browser owner');
  await tab.getByRole('button', { name: 'Create account', exact: true }).click();
  await tab.waitForFunction(() => sessionStorage.getItem('lumen.studio') !== null, undefined, { timeout: 120_000 }).catch(async error => {
    console.error('Browser owner registration screen:', await tab.locator('body').innerText());
    throw error;
  });
  const saved = JSON.parse(await tab.evaluate(() => sessionStorage.getItem('lumen.studio')));
  const principal = Buffer.from(saved.token.split('.')[0], 'base64url').toString().split('|')[1];
  if (!principal) throw new Error('Browser owner registration returned no principal');
  writeFileSync(`${state}/browser-owner-principal`, principal, { mode: 0o600 });
  writeFileSync(`${state}/browser-owner-credentials.json`, JSON.stringify(await device.list()), { mode: 0o600 });
} finally {
  await browser.close();
}
