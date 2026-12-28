/**
 * What the console flows share: where the stack is, a virtual passkey
 * device, a person signed in through the identity service, and the page
 * checks every step makes.
 */

import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { expect, type Browser, type BrowserContext, type Page } from '@playwright/test';
import { developerKit, join } from '../../../../examples/e2e-shared/developer.js';
import { passkeyDevice as virtualDevice } from '../../../../examples/e2e-shared/passkeys.js';

export interface Stack {
  readonly console: string;
  readonly data: string;
  readonly databaseUrl: string;
  readonly ordo: string;
  /** The supervised fake host's own address. */
  readonly host: string;
  /** The deployment's door the console links to (examples/e2e_door.rs). */
  readonly door: string;
  /** The identity service people sign in at, and what its host command needs. */
  readonly identity: string;
  readonly identityData: string;
  readonly identityBin: string;
  readonly identityDatabaseUrl: string;
  readonly psql: string;
  /** The file each fake host start appends `<pid> <ms>` to. */
  readonly starts: string;
  readonly logs: string;
}

/** The stack whose script wrote `dir`/stack.json. */
export function readStack(dir: string): Stack {
  return JSON.parse(readFileSync(`${dir}/stack.json`, 'utf8')) as Stack;
}

/** The running stack, as stack.sh wrote it. */
export function stack(): Stack {
  return readStack(process.env['E2E_STATE'] ?? fileURLToPath(new URL('../.stack', import.meta.url)));
}

/**
 * The passkey device of this page's context (examples/e2e-shared/passkeys.ts).
 * `lose()` wipes it: a lost passkey.
 */
export interface PasskeyDevice {
  lose: () => Promise<void>;
  count: () => Promise<number>;
  /**
   * Run `act` with only the passkey `id` (base64url) on the device, then
   * put the others back. A sign-in with no user named offers every
   * passkey for the relying party; this picks one, as a person would.
   */
  only: (id: string, act: () => Promise<void>) => Promise<void>;
}

export async function passkeyDevice(page: Page): Promise<PasskeyDevice> {
  const device = await virtualDevice(page);
  return {
    lose: device.clear,
    count: device.count,
    only: async (id, act) => {
      const b64 = (u: string) => u.replace(/-/g, '+').replace(/_/g, '/').replace(/=+$/, '');
      const others = (await device.list()).filter((c) => b64(c.id) !== b64(id));
      await device.remove(others);
      try {
        await act();
      } finally {
        await device.add(others);
      }
    },
  };
}

/** One person: a fresh browser profile with a passkey device. */
export async function person(browser: Browser) {
  const context: BrowserContext = await browser.newContext();
  const page = await context.newPage();
  const device = await passkeyDevice(page);
  const problems = watch(page);
  return { context, page, device, problems };
}

/**
 * Collect what must never happen on the page: a CSP refusal, an uncaught
 * error. CSP is `default-src 'self'`, so an inline script or style shows here.
 */
export function watch(page: Page): string[] {
  const problems: string[] = [];
  page.on('console', (m) => {
    const t = m.text();
    if (/Content Security Policy|Refused to/i.test(t)) problems.push(t);
  });
  page.on('pageerror', (e) => problems.push(`page error: ${e.message}`));
  return problems;
}

/** The page fits the screen: nothing scrolls sideways. */
export async function fits(page: Page): Promise<void> {
  const [scroll, width] = await page.evaluate(() => [document.documentElement.scrollWidth, window.innerWidth]);
  expect(scroll, 'the page scrolls sideways').toBeLessThanOrEqual(width);
}

/** The ten recovery codes on the screen that shows them once. */
export async function shownCodes(page: Page): Promise<string[]> {
  const list = page.getByRole('list', { name: 'Recovery codes' });
  await expect(list.getByRole('listitem')).toHaveCount(10);
  return list.getByRole('listitem').allInnerTexts();
}

/**
 * The signed-in console is up. It opens on the screen the address names,
 * so this checks the bar, not a heading.
 */
export async function signedIn(page: Page): Promise<void> {
  await expect(page.getByRole('navigation', { name: 'Console' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
}

/**
 * Open a console page by its name. The bar lists the groups and a second
 * row lists the open group's pages, so a page in the other group is reached
 * through its group first.
 */
export async function open(page: Page, name: string): Promise<void> {
  const groups = page.getByRole('navigation', { name: 'Console' });
  const group = GROUP_OF[name];
  if (!group) throw new Error(`no console page named ${name}`);
  if ((await groups.getByRole('link', { name: group, exact: true }).getAttribute('aria-current')) !== 'true') {
    await groups.getByRole('link', { name: group, exact: true }).click();
  }
  await page
    .getByRole('navigation', { name: `${group} pages` })
    .getByRole('link', { name, exact: true })
    .click();
}

const GROUP_OF: Record<string, string> = {
  Health: 'System',
  Runtime: 'System',
  Connection: 'Deployment',
  Deploys: 'Deployment',
  Rollouts: 'Deployment',
  Moves: 'Deployment',
  'Tenant builds': 'Deployment',
  Settings: 'Deployment',
  'Sign-in': 'Deployment',
  Maintenance: 'Deployment',
  Tenants: 'Deployment',
  People: 'Deployment',
  Shares: 'Deployment',
  Grantees: 'Deployment',
  Usage: 'Deployment',
  Owners: 'Deployment',
  'Deployment people': 'Deployment',
};

const kit = developerKit<Browser>(() => {
  const s = stack();
  return {
    ordo: s.ordo,
    identity: s.identity,
    identityOrigin: s.identity,
    identityData: s.identityData,
    identityBin: s.identityBin,
    identityDb: s.identityDatabaseUrl,
    logs: s.logs,
  };
}, person);

/** A deployment admin in the console, signed in at the identity service. */
export interface Admin extends Awaited<ReturnType<typeof person>> {
  /** Their id at the identity service (`p_...`). */
  readonly id: string;
  /** The recovery codes the service showed them once. */
  readonly codes: string[];
  /** The bearer the page last sent the console, for a call beside the page. */
  readonly bearer: () => string;
  /** How many reauths the page has taken at the identity service. */
  readonly touches: () => number;
  /**
   * Let the last reauth go stale, without the 5 minute wait: move it back
   * in the service's store, then load the page again, so its next token
   * carries the old touch.
   */
  readonly letTouchAge: () => Promise<void>;
}

/**
 * A new admin: invited with the service's host command, joined with a
 * passkey, then on the console. Their touch is fresh.
 */
export async function admin(browser: Browser, name: string): Promise<Admin> {
  const who = await person(browser);
  const { page } = who;
  const s = stack();
  let sent = '';
  let touches = 0;
  page.on('request', (r) => {
    const auth = r.headers()['authorization'];
    if (auth && r.url().startsWith(`${s.console}/`)) sent = auth;
    if (r.method() === 'POST' && r.url() === `${s.identity}/touch/finish`) touches += 1;
  });
  let codes: string[] = [];
  await join(page, kit.invite(name), name, async () => {
    codes = await shownCodes(page);
  });
  await page.goto('/');
  await signedIn(page);
  await expect.poll(() => sent, 'the page calls the console with a token').not.toBe('');
  const session = await page.request.get('/d/main/api/session', { headers: { authorization: sent } });
  expect(session.status()).toBe(200);
  const id = ((await session.json()) as { person?: string }).person ?? '';
  expect(id).toMatch(/^p_/);
  return {
    ...who,
    id,
    codes,
    bearer: () => sent,
    touches: () => touches,
    letTouchAge: async () => {
      const sql = `UPDATE sessions SET touched_at = touched_at - 3600 WHERE subject = '${id}'`;
      execFileSync(s.psql, ['-d', s.identityDatabaseUrl, '-v', 'ON_ERROR_STOP=1', '-qc', sql]);
      await page.reload();
      await signedIn(page);
    },
  };
}
