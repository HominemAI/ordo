// Temporary probes, removed after the run. They log and assert nothing.
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { fileURLToPath } from 'node:url';
import { firefox, test, type Browser, type BrowserContext, type Page } from '@playwright/test';
import { passkeyDevice } from '../../../../examples/e2e-shared/passkeys.js';

const log = (what: string, seen: unknown) => console.log(`PROBE ${test.info().project.name} ${what} ${JSON.stringify(seen)}`);
const state = () => process.env['E2E_STATE'] ?? fileURLToPath(new URL('../.stack', import.meta.url));

test('probe: install order, color scheme, loopback requests', async ({ browser }) => {
  for (const first of ['install', 'page']) {
    const context = await browser.newContext();
    if (first === 'install') await context.credentials.install();
    const page = await context.newPage();
    if (first === 'page') await context.credentials.install();
    const loaded = await page.goto('/sign-in', { timeout: 15_000 }).then(() => 'loaded', (e) => String(e).slice(0, 80));
    log(`order=${first}-first`, loaded);
    await context.close();
  }
  const context = await browser.newContext({ colorScheme: 'dark' });
  const page = await context.newPage();
  await page.goto('/sign-in');
  log('dark', await page.evaluate(() => [matchMedia('(prefers-color-scheme: dark)').matches, getComputedStyle(document.body).backgroundColor]));
  await page.emulateMedia({ colorScheme: 'dark' });
  log('dark-emulateMedia', await page.evaluate(() => [matchMedia('(prefers-color-scheme: dark)').matches, getComputedStyle(document.body).backgroundColor]));
  const got: string[] = [];
  const server = createServer((req, res) => {
    got.push(req.url ?? '');
    res.writeHead(200, { 'content-type': 'text/plain' });
    res.end('ok');
  });
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
  await page.goto(`http://127.0.0.1:${(server.address() as AddressInfo).port}/callback`);
  await page.waitForTimeout(2000);
  log('loopback', got);
  server.close();
  await context.close();
});

async function joined(browser: Browser): Promise<{ context: BrowserContext; page: Page }> {
  const s = JSON.parse(readFileSync(`${state()}/stack.json`, 'utf8')) as { bin: string; env: Record<string, string> };
  const out = execFileSync(s.bin, ['invite', '--label', 'probe'], { env: { ...process.env, ...s.env }, encoding: 'utf8' });
  const context = await browser.newContext();
  const page = await context.newPage();
  return { context, page: (await context.credentials.install(), await page.goto(/https?:\/\/\S+\/join#\S+/.exec(out)![0]), page) };
}

test('probe: a passkey copied to another context after it signed', async ({ browser }) => {
  const one = await joined(browser);
  await one.page.getByLabel('Your name').fill('Probe');
  await one.page.getByRole('button', { name: 'Create a passkey' }).click();
  await one.page.getByLabel('I saved these codes somewhere safe').check();
  await one.page.getByRole('button', { name: 'Continue' }).click();
  await one.page.getByRole('button', { name: 'Sign out' }).click();
  await one.page.getByRole('button', { name: 'Sign in with a passkey' }).click();
  await one.page.waitForURL(/\/account$/);
  const held = await (await passkeyDevice(one.context)).list();
  const context = await browser.newContext();
  const device = await passkeyDevice(context);
  await device.add(held);
  const page = await context.newPage();
  await page.goto('/sign-in');
  await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
  await page.waitForTimeout(3000);
  log('copied-passkey', { url: page.url(), alerts: await page.getByRole('alert').allInnerTexts() });
  await one.context.close();
  await context.close();
});

// Firefox's own software authenticator, with no stand-in in the page.
test('probe: firefox softtoken prefs, real navigator.credentials', async ({ baseURL }) => {
  test.skip(test.info().project.name !== 'firefox', 'firefox prefs');
  const browser = await firefox.launch({
    firefoxUserPrefs: {
      'security.webauth.webauthn_enable_softtoken': true,
      'security.webauth.webauthn_enable_usbtoken': false,
    },
  });
  const page = await browser.newPage();
  await page.goto(`${baseURL}/sign-in`);
  log(
    'softtoken',
    await page.evaluate(async () => {
      try {
        const cred = (await navigator.credentials.create({
          publicKey: {
            rp: { id: 'localhost', name: 'probe' },
            user: { id: new Uint8Array(16), name: 'p', displayName: 'p' },
            challenge: new Uint8Array(32),
            pubKeyCredParams: [{ type: 'public-key', alg: -7 }],
            authenticatorSelection: { residentKey: 'required', userVerification: 'required' },
            timeout: 10_000,
          },
          signal: AbortSignal.timeout(12_000),
        })) as PublicKeyCredential;
        return { made: true, transports: (cred.response as AuthenticatorAttestationResponse).getTransports() };
      } catch (e) {
        return { made: false, error: String(e) };
      }
    }),
  );
  await browser.close();
});
