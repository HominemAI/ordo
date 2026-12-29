/**
 * The identity service's page in a real browser with a virtual passkey:
 * sign-up by link, open sign-up into one app, the account, sign-out and
 * sign-in, a recovery code on a
 * new device, CLI approval and denial, and what a person sees when
 * something is wrong. Every page is checked for CSP refusals, page errors,
 * and sideways scrolling at phone width.
 */

import { createHash, randomBytes, generateKeyPairSync, sign } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { fileURLToPath } from 'node:url';
import { expect, test, type Browser, type Page } from '@playwright/test';
import { passkeyDevice } from '../../../../examples/e2e-shared/passkeys.js';

interface Stack {
  origin: string;
  console: string;
  data: string;
  bin: string;
  env: Record<string, string>;
}

function stack(): Stack {
  const dir = process.env['E2E_STATE'] ?? fileURLToPath(new URL('../.stack', import.meta.url));
  return JSON.parse(readFileSync(`${dir}/stack.json`, 'utf8')) as Stack;
}

/** A fresh invite link, as the host command makes one. */
function invite(label: string): string {
  const s = stack();
  const out = execFileSync(s.bin, ['invite', '--label', label], {
    env: { ...process.env, ...s.env },
    encoding: 'utf8',
  });
  const m = /https?:\/\/\S+\/join#\S+/.exec(out);
  if (!m) throw new Error(`no link in: ${out}`);
  return m[0];
}

/** A browser profile with its own virtual passkey device. */
async function person(browser: Browser) {
  const context = await browser.newContext();
  const page = await context.newPage();
  const device = await passkeyDevice(page);
  const problems: string[] = [];
  page.on('console', (m) => {
    if (/Content Security Policy|Refused to|TrustedHTML|Trusted Type/i.test(m.text())) problems.push(m.text());
  });
  page.on('pageerror', (e) => problems.push(`page error: ${e.message}`));
  return { context, page, problems, count: device.count, setAside: device.setAside };
}

/**
 * Keep what reaches a loopback server, except the icon a browser asks for by
 * itself: Firefox does so on a page served as text. `ordo login` answers only
 * `/callback` and passes over the rest, so the tests count the same way.
 */
function note(got: string[], url = ''): void {
  if (url !== '/favicon.ico') got.push(url);
}

/** Nothing scrolls sideways, at the current size and at phone width. */
async function fits(page: Page): Promise<void> {
  const size = page.viewportSize();
  for (const width of [size?.width ?? 1280, 360]) {
    await page.setViewportSize({ width, height: 740 });
    const [scroll, inner] = await page.evaluate(() => [document.documentElement.scrollWidth, window.innerWidth]);
    expect(scroll, `the page scrolls sideways at ${width}px`).toBeLessThanOrEqual(inner);
  }
  if (size) await page.setViewportSize(size);
}

async function saveCodes(page: Page): Promise<string[]> {
  const list = page.getByRole('list', { name: 'Recovery codes' });
  await expect(list.getByRole('listitem')).toHaveCount(10);
  const codes = await list.getByRole('listitem').allInnerTexts();
  const go = page.getByRole('button', { name: 'Continue' });
  await expect(go).toBeDisabled();
  await page.getByLabel('I saved these codes somewhere safe').check();
  await go.click();
  return codes;
}

async function join(page: Page, link: string, name: string): Promise<string[]> {
  await page.goto(link);
  await expect(page.getByRole('heading', { name: 'Join this deployment' })).toBeVisible();
  await fits(page);
  await page.getByRole('button', { name: 'Create a passkey' }).click();
  await expect(page.getByLabel('Your name')).toHaveAttribute('aria-invalid', 'true');
  await page.getByLabel('Your name').fill(name);
  await page.getByRole('button', { name: 'Create a passkey' }).click();
  await expect(page.getByRole('heading', { name: 'Save your recovery codes' })).toBeVisible();
  expect(new URL(page.url()).hash, 'the invite secret leaves the address bar').toBe('');
  await fits(page);
  const codes = await saveCodes(page);
  await expect(page).toHaveURL(/\/account$/);
  await expect(page.getByText(`Signed in as ${name}`)).toBeVisible();
  return codes;
}

/** Run SQL on the stack's database with psql (ORDO_PSQL names the binary). */
function sql(statement: string): string {
  const brew = '/opt/homebrew/opt/postgresql@17/bin/psql';
  const psql = process.env['ORDO_PSQL'] ?? (existsSync(brew) ? brew : 'psql');
  const s = stack();
  const url = s.env['ORDO_IDENTITY_DATABASE_URL']!;
  const password = /password=(\S+)/.exec(url)?.[1];
  return execFileSync(psql, [url, '-t', '-A', '-c', statement], {
    env: { ...process.env, ...(password ? { PGPASSWORD: password } : {}) },
    encoding: 'utf8',
  }).trim();
}

function passkeyItems(page: Page) {
  return page.getByRole('list', { name: 'Passkeys' }).getByRole('listitem');
}

test('sign up by link, manage passkeys and codes, sign out and in, recover on a new device', async ({ browser }) => {
  const dana = await person(browser);
  const { page } = dana;
  // The two browser projects share one service: the first start's invite is
  // Chromium's, and it is spent by the time Firefox runs.
  const first =
    test.info().project.name === 'browser' ? readFileSync(`${stack().data}/first-invite`, 'utf8').trim() : invite('Dana');
  let codes = await join(page, first, 'Dana');

  await test.step('the account lists one passkey and offers no way to remove it', async () => {
    await expect(passkeyItems(page)).toHaveCount(1);
    await expect(page.getByRole('button', { name: /^Remove/ })).toHaveCount(0);
    await expect(page.getByText('This is your only passkey.')).toBeVisible();
    await expect(page.getByText('You have 10 unused codes left.')).toBeVisible();
    await fits(page);
  });

  await test.step('a second passkey is added, then removed after a confirmation', async () => {
    // The same device cannot hold two: the browser refuses, and the page says why.
    await page.getByRole('button', { name: 'Add a passkey' }).click();
    await expect(page.getByRole('alert')).toHaveText(/already holds a passkey for your account/);
    // Another device: this one with its passkey set aside.
    const aside = await dana.setAside();
    await page.getByRole('button', { name: 'Add a passkey' }).click();
    await expect(page.getByRole('status')).toHaveText('Added a passkey.');
    await expect(passkeyItems(page)).toHaveCount(2);
    expect(await aside.back()).toHaveLength(1);
    expect(await dana.count()).toBe(1);
    const remove = page.getByRole('button', { name: /^Remove Passkey 2/ });
    await remove.click();
    const dialog = page.getByRole('dialog', { name: 'Remove this passkey?' });
    await expect(dialog).toBeVisible();
    await dialog.getByRole('button', { name: 'Keep it' }).click();
    await expect(passkeyItems(page)).toHaveCount(2);
    await remove.click();
    await dialog.getByRole('button', { name: 'Remove' }).click();
    await expect(page.getByRole('status')).toHaveText('Removed Passkey 2.');
    await expect(passkeyItems(page)).toHaveCount(1);
  });

  await test.step('new recovery codes replace the old ones', async () => {
    await page.getByRole('button', { name: 'Make new recovery codes' }).click();
    await expect(page.getByRole('heading', { name: 'Save your new recovery codes' })).toBeVisible();
    const fresh = await saveCodes(page);
    expect(fresh).not.toEqual(codes);
    codes = fresh;
    await expect(page.getByText('You have 10 unused codes left.')).toBeVisible();
  });

  await test.step('sign out, then sign in with the passkey', async () => {
    await page.getByRole('button', { name: 'Sign out' }).click();
    await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible();
    await fits(page);
    await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
    await expect(page).toHaveURL(/\/account$/);
    await expect(page.getByText('Signed in as Dana')).toBeVisible();
  });

  await test.step('a return address on another site is not followed', async () => {
    await page.getByRole('button', { name: 'Sign out' }).click();
    // Signing out ends by opening the sign-in page. A goto before it lands
    // is cancelled by that navigation (CI run 52279499296).
    await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible();
    await page.goto('/sign-in?return=https%3A%2F%2Fevil.example%2F');
    await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
    await expect(page).toHaveURL(/\/account$/);
  });

  await test.step('a recovery code on a new device makes a new passkey and nothing else', async () => {
    const laptop = await person(browser);
    const p = laptop.page;
    await p.goto('/sign-in');
    await p.getByText('Lost your passkey? Use a recovery code').click();
    await p.getByRole('textbox', { name: 'Recovery code' }).fill('0000-0000-0000-0000-0000-0000');
    await p.getByRole('button', { name: 'Use this code' }).click();
    await expect(p.getByRole('alert')).toHaveText(/That recovery code does not work/);
    await p.getByRole('textbox', { name: 'Recovery code' }).fill(codes[0]!.toLowerCase());
    await p.getByRole('button', { name: 'Use this code' }).click();
    await expect(p.getByRole('heading', { name: 'Make a new passkey' })).toBeVisible();
    // The session may do nothing else yet: the account sends it back here.
    await p.goto('/account');
    await expect(p.getByRole('heading', { name: 'Make a new passkey' })).toBeVisible();
    await p.getByRole('button', { name: 'Make a new passkey' }).click();
    await expect(p.getByRole('heading', { name: 'Save your new recovery codes' })).toBeVisible();
    await saveCodes(p);
    await expect(p).toHaveURL(/\/account$/);
    await expect(passkeyItems(p)).toHaveCount(1);
    expect(laptop.problems).toEqual([]);
    await laptop.context.close();
  });

  await test.step('the old device passkey no longer signs in', async () => {
    await page.goto('/account');
    await page.getByRole('button', { name: 'Sign out' }).click();
    await expect(page.getByRole('heading', { name: 'Sign in' })).toBeVisible();
    await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
    await expect(page.getByRole('alert')).toHaveText(/not accepted/);
  });

  expect(dana.problems).toEqual([]);
  await dana.context.close();
});

test('a spent or broken invite link says what to do', async ({ browser }) => {
  const eli = await person(browser);
  const link = invite('Eli');
  await join(eli.page, link, 'Eli');
  const other = await person(browser);
  await other.page.goto(link);
  await other.page.getByLabel('Your name').fill('Someone');
  await other.page.getByRole('button', { name: 'Create a passkey' }).click();
  await expect(other.page.getByRole('alert')).toHaveText(/This link does not work/);
  await other.page.goto('/join');
  await expect(other.page.getByRole('heading', { name: 'This link is not complete' })).toBeVisible();
  expect([...eli.problems, ...other.problems]).toEqual([]);
  await eli.context.close();
  await other.context.close();
});

test('the CLI is approved with a passkey, the code reaches the loopback port, and deny sends nothing', async ({
  browser,
}) => {
  const got: string[] = [];
  const server = createServer((req, res) => {
    note(got, req.url);
    res.writeHead(200, { 'content-type': 'text/plain' });
    res.end('ordo login: you can close this tab');
  });
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
  const port = (server.address() as AddressInfo).port;
  try {
    const fay = await person(browser);
    const { page } = fay;
    await join(page, invite('Fay'), 'Fay');

    const verifier = randomBytes(32).toString('base64url');
    const challenge = createHash('sha256').update(verifier).digest('base64url');
    const state = randomBytes(16).toString('base64url');

    await page.goto(`/cli?port=${port}&state=${state}&code_challenge=${challenge}`);
    await expect(page.getByRole('heading', { name: 'Sign in the ordo command?' })).toBeVisible();
    await expect(page.getByText('Only approve a request you just started.')).toBeVisible();
    await expect(page.getByText(`port ${port} (127.0.0.1)`)).toBeVisible();
    await expect(page.getByText(/Fay \(p_/)).toBeVisible();
    await fits(page);
    await page.getByRole('button', { name: 'Deny' }).click();
    await expect(page.getByRole('heading', { name: 'Denied' })).toBeVisible();
    expect(got).toEqual([]);

    await page.goto(`/cli?port=${port}&state=${state}&code_challenge=${challenge}`);
    await page.getByRole('button', { name: 'Approve with my passkey' }).click();
    await expect.poll(() => got.length).toBe(1);
    // The page is still landing on the loopback page. A goto before it
    // lands is interrupted by that navigation (CI run 41390954363).
    await page.waitForURL(/^http:\/\/127\.0\.0\.1:\d+\/callback/);
    const back = new URL(got[0]!, 'http://127.0.0.1');
    expect(back.pathname).toBe('/callback');
    expect(back.searchParams.get('state')).toBe(state);
    const code = back.searchParams.get('code');
    expect(code).toBeTruthy();

    const redeemed = await fetch(`${stack().origin}/cli/redeem`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ code, verifier }),
    });
    expect(redeemed.status).toBe(200);
    const body = (await redeemed.json()) as { session?: string; person?: string };
    expect(body.session).toBeTruthy();

    // The browser-approved code is single-use, including with the right verifier.
    const reused = await fetch(`${stack().origin}/cli/redeem`, {
      method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ code, verifier }),
    });
    expect(reused.status).toBe(401);

    // Exercise the machine HTTP protocol with an actual Ed25519 client key.
    const { publicKey, privateKey } = generateKeyPairSync('ed25519');
    const publicBytes = publicKey.export({ format: 'der', type: 'spki' }).subarray(-32).toString('base64url');
    const exchange = await fetch(`${stack().origin}/token`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session: body.session, aud: 'ordo-deployment:main' }),
    });
    expect(exchange.status).toBe(200);
    const humanToken = (await exchange.json() as { token: string }).token;
    const humanHeaders = { 'content-type': 'application/json', Authorization: `Bearer ${humanToken}` };
    const made = await fetch(`${stack().origin}/machine-keys`, {
      method: 'POST', headers: humanHeaders,
      body: JSON.stringify({ name: 'release-journey-machine', publicKey: publicBytes, grants: ['deployment'], mints: [] }),
    });
    expect(made.status).toBe(200);
    const machine = await made.json() as { id: string };
    const begin = async () => {
      const r = await fetch(`${stack().origin}/machine/begin`, {
        method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ key: machine.id }),
      });
      expect(r.status).toBe(200);
      return (await r.json() as { challenge: string }).challenge;
    };
    const complete = (challenge: string, signature: string) => fetch(`${stack().origin}/machine/complete`, {
      method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ key: machine.id, challenge, signature }),
    });
    const machineChallenge = await begin();
    const signature = sign(null, Buffer.from(machineChallenge, 'base64url'), privateKey).toString('base64url');
    const bad = await complete(machineChallenge, Buffer.alloc(64).toString('base64url'));
    expect(bad.status).toBe(401);
    expect((await bad.json() as { error: string }).error).toBe('machine_refused');
    const authenticated = await complete(machineChallenge, signature);
    expect(authenticated.status).toBe(200);
    const machineSession = (await authenticated.json() as { token: string }).token;
    const replay = await complete(machineChallenge, signature);
    expect(replay.status).toBe(401);
    expect((await replay.json() as { error: string }).error).toBe('machine_refused');
    // A machine cannot mint another key without an explicit minting grant.
    const elevated = await fetch(`${stack().origin}/machine-keys`, {
      method: 'POST', headers: { ...humanHeaders, Authorization: `Bearer ${machineSession}` },
      body: JSON.stringify({ name: 'unapproved-child', publicKey: publicBytes, grants: ['deployment'] }),
    });
    expect(elevated.status).toBe(403);
    expect((await elevated.json() as { error: string }).error).toBe('mint_refused');
    const ended = await fetch(`${stack().origin}/machine-keys/${encodeURIComponent(machine.id)}/end`, { method: 'POST', headers: humanHeaders, body: '{}' });
    expect(ended.status).toBe(200);
    const after = await begin();
    const revoked = await complete(after, sign(null, Buffer.from(after, 'base64url'), privateKey).toString('base64url'));
    expect(revoked.status).toBe(401);
    expect((await revoked.json() as { error: string }).error).toBe('machine_refused');

    await page.goto('/cli?port=80&state=x&code_challenge=nope');
    await expect(page.getByRole('heading', { name: 'This request is not complete' })).toBeVisible();
    expect(fay.problems).toEqual([]);
    await fay.context.close();
  } finally {
    server.close();
  }
});

test('a change that needs a fresh touch asks for one, then succeeds', async ({ browser }) => {
  const gil = await person(browser);
  const { page } = gil;
  const codes = await join(page, invite('Gil'), 'Gil');
  // Age every live session's touch past the 5 minute window.
  sql('UPDATE sessions SET touched_at = 1 WHERE ended_at IS NULL');
  const refusals: string[] = [];
  page.on('response', async (r) => {
    if (r.status() === 403 && r.url().endsWith('/recovery-codes')) refusals.push(((await r.json()) as { error?: string }).error ?? '');
  });
  await page.getByRole('button', { name: 'Make new recovery codes' }).click();
  await expect(page.getByRole('heading', { name: 'Save your new recovery codes' })).toBeVisible();
  expect(refusals).toEqual(['presence_required']);
  const fresh = await saveCodes(page);
  expect(fresh).not.toEqual(codes);
  await expect(page.getByText('You have 10 unused codes left.')).toBeVisible();
  expect(Number(sql("SELECT max(touched_at) FROM sessions WHERE ended_at IS NULL"))).toBeGreaterThan(1_000_000);
  expect(gil.problems).toEqual([]);
  await gil.context.close();
});

test('the page follows a dark system theme', async ({ browser }) => {
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.goto('/sign-in');
  // Set after the page loads. Playwright's Firefox gives a context's
  // colorScheme to the tab's first browsing context only, and the service's
  // Cross-Origin-Opener-Policy replaces that one on the first load.
  await page.emulateMedia({ colorScheme: 'dark' });
  const dark = await page.evaluate(() => getComputedStyle(document.body).backgroundColor);
  await page.emulateMedia({ colorScheme: 'light' });
  const light = await page.evaluate(() => getComputedStyle(document.body).backgroundColor);
  expect(dark).not.toBe(light);
  await context.close();
});

test('open sign-up makes an account for one app and goes back to it', async ({ browser }) => {
  const got: string[] = [];
  const server = createServer((req, res) => {
    note(got, req.url);
    res.writeHead(200, { 'content-type': 'text/plain' });
    res.end('the notes app');
  });
  await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
  const app = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  try {
    // An admin of the service registers `notes` with open sign-up.
    const hal = await person(browser);
    await join(hal.page, invite('Hal'), 'Hal');
    // One handle per browser project: they share one service.
    const handle = `notes-${test.info().project.name}`;
    const registered = await hal.page.evaluate(async ([origin, handle]) => {
      const call = async (path: string, body: unknown, token?: string) => {
        const res = await fetch(path, {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'content-type': 'application/json', ...(token ? { authorization: `Bearer ${token}` } : {}) },
          body: JSON.stringify(body),
        });
        return (await res.json()) as Record<string, unknown>;
      };
      const { token } = await call('/token', { aud: 'ordo-deployment:main' });
      // An app registers where the browser may go back to, and is no
      // client origin of the service.
      return call('/deployments', { handle, returnUrls: [`${origin}/`], signUp: 'open' }, token as string);
    }, [app, handle] as const);
    expect(registered['signUp']).toBe('open');
    await hal.context.close();

    // Someone with no invite makes an account from the app's link.
    const ivy = await person(browser);
    const { page } = ivy;
    await page.goto(`/sign-up?deployment=${handle}&return=${encodeURIComponent(`${app}/back`)}`);
    await expect(page.getByRole('heading', { name: 'Create an account' })).toBeVisible();
    await fits(page);
    await page.getByLabel('Your name').fill('Ivy');
    await page.getByRole('button', { name: 'Create a passkey' }).click();
    await expect(page.getByRole('heading', { name: 'Save your recovery codes' })).toBeVisible();
    await saveCodes(page);
    await page.waitForURL(`${app}/back`);
    expect(got).toEqual(['/back']);

    // Signed in, the service's own deployment still takes people by invite.
    await page.goto('/sign-up?deployment=main');
    await expect(page.getByRole('heading', { name: 'Join this app' })).toBeVisible();
    await page.getByRole('button', { name: 'Join' }).click();
    await expect(page.getByRole('alert')).toHaveText(/takes people by invite only/);
    expect(ivy.problems).toEqual([]);
    await ivy.context.close();
  } finally {
    server.close();
  }
});
