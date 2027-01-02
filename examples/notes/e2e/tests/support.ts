/**
 * What every flow shares: where the stack is, a virtual passkey, the mail
 * catcher, and the page's few common steps.
 */

import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { chromium, expect, type Browser, type BrowserContext, type Page } from '@playwright/test';

export interface Stack {
  readonly door: string;
  /** Staging's door: a second deployment, its identity handle `staging` (tests/clone). */
  readonly staging: string;
  readonly page: string;
  readonly pageV2: string;
  readonly programV2: string;
  /** examples/notes-v3, applied over notes v2 by tests/v3 (increment 7a). */
  readonly programV3: string;
  readonly provider: string;
  readonly mail: string;
  /** The identity service's address, where the deployment's people sign in. */
  readonly identity: string;
  /** Its data folder; its first start writes `first-invite` there. */
  readonly identityData: string;
  /** The identity service's binary, for its host commands (`deployment add`, `member add`). */
  readonly identityBin: string;
  /** Its database, as ORDO_IDENTITY_DATABASE_URL. */
  readonly identityDb: string;
  readonly program: string;
  readonly pg: { readonly host: string; readonly port: string; readonly user: string; readonly db: string };
  readonly ordo: string;
  /** The previous Ordo release's tag when the stack runs 2 images (tests/two-images); empty otherwise. */
  readonly previousRelease: string;
  /** Where the door writes exports (ORDO_EXIT_BUNDLE_DIR): `<dir>/<tenant>/<bundle>`. */
  readonly bundles: string;
  readonly logs: string;
}

let cached: Stack | null = null;

/** The running stack, as stack.sh wrote it to stack.json. */
export function stack(): Stack {
  if (cached) return cached;
  const target = process.env['E2E_TARGET'] ?? 'throwaway';
  if (target !== 'throwaway') {
    throw new Error(
      `E2E_TARGET=${target}: only the throwaway stack is built. A staging target with real credentials is phase 2.`,
    );
  }
  const dir = process.env['E2E_STATE'] ?? fileURLToPath(new URL('../.stack', import.meta.url));
  cached = JSON.parse(readFileSync(`${dir}/stack.json`, 'utf8')) as Stack;
  return cached;
}

/** A name no other test or run uses. */
/**
 * The swaps that take `notes` off notes v3's grant to note_viewer, as each
 * version made from v3's own file writes it after `seal`: the grant opens
 * the acl rows only, and the public op it opened goes. What a step that
 * renames, seals or moves a field of `notes` starts from. Read from the
 * file, so a changed grant fails here, by name.
 */
export const OFF_THE_GRANT: readonly (readonly [string, string])[] = [
  ["# note_viewer (examples/note-viewer) is a second deployment that reads these\n# notes through this deployment's door, never its tables. v3 changes nothing\n# it reads, so it reads through the move. This block is\n# notes' consent: the ops note_viewer may call, and nothing else. The tie to\n# note_viewer's id at the identity service is the setting\n# ORDO_GRANTEE_NOTE_VIEWER_CLIENT.\n#\n# - On behalf of a person, `myNotes` answers the notes that person may read\n#   here, as it does for this app's own page: this file's acl decides.\n# - As itself, with nobody signed in there, `publicNotes` answers the notes\n#   tagged `public`. `myNotes` answers nothing as itself: no acl row names a\n#   deployment.\ngrant note_viewer as itself {\n  myNotes\n  publicNotes\n  std.person.tenants\n}\n", "# notes is off note_viewer's grant here: it may read only the acl rows and the person's spaces.\ngrant note_viewer as itself {\n  std.notesAccess.list\n  std.person.tenants\n}\n"],
  ["\n# The notes tagged `public`, for anyone. `unguarded` because no acl row names\n# a visitor; the condition is what decides, and it is in the op, where it is\n# read. note_viewer shows them to people who are signed out.\nop publicNotes unguarded =\n  notes(tags contains \"public\")[id, title, body, created]\n  sort -created\n  take 100\n", ''],
];

export function unique(word: string): string {
  return `${word}${Date.now().toString(36)}${Math.floor(Math.random() * 1e6).toString(36)}`;
}

/**
 * A virtual passkey device on this page (Chrome DevTools' WebAuthn domain).
 * It holds discoverable credentials, verifies the user, and answers every
 * ceremony at once, as a person touching the sensor would.
 */
export async function passkeyDevice(page: Page): Promise<string> {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send('WebAuthn.enable');
  const { authenticatorId } = await cdp.send('WebAuthn.addVirtualAuthenticator', {
    options: {
      protocol: 'ctap2',
      transport: 'internal',
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  });
  return authenticatorId;
}

/** A fresh browser profile with a passkey device: one person. */
export async function person(browser: Browser): Promise<{ context: BrowserContext; page: Page }> {
  const context = await browser.newContext();
  const page = await context.newPage();
  await passkeyDevice(page);
  return { context, page };
}

/**
 * How long a new person's tenant may take to set up: the SDK's own wait
 * (`DEFAULT_TENANT_WAIT_MS`, two minutes). The page shows "Setting up your
 * account" until then.
 */
export const SETTING_UP_MS = 120_000;

/**
 * The signed-in screen is up: the new-note box shows. A new person's page
 * first shows "Setting up your account" while their tenant is made; that is
 * waited out on its own, longer, deadline.
 */
export async function signedIn(page: Page): Promise<void> {
  const notes = page.getByLabel('New note', { exact: true });
  const settingUp = page.getByRole('heading', { name: 'Setting up your account' });
  await expect(notes.or(settingUp)).toBeVisible({ timeout: 30_000 });
  await expect(settingUp).toBeHidden({ timeout: SETTING_UP_MS });
  await expect(notes).toBeVisible({ timeout: 30_000 });
}

/** Open the page and sign up with a passkey under `display`. */
export async function signUp(page: Page, display: string): Promise<void> {
  await page.goto('/');
  await page.getByLabel('Your name').fill(display);
  await page.getByRole('button', { name: 'Sign up with a passkey' }).click();
  await signedIn(page);
}

/** Sign in with the passkey this page's device already holds. */
export async function signIn(page: Page): Promise<void> {
  await page.getByRole('button', { name: 'Sign in with a passkey' }).click();
  await signedIn(page);
}

export async function signOut(page: Page): Promise<void> {
  await page.getByRole('button', { name: 'Sign out' }).click();
  await expect(page.getByRole('heading', { name: 'Sign up or sign in' })).toBeVisible();
}

/** Write a note and wait for it in the list. */
export async function addNote(page: Page, title: string, body = '', tags = ''): Promise<void> {
  await page.getByLabel('New note', { exact: true }).fill(title);
  if (body) await page.getByLabel('New note text').fill(body);
  if (tags) await page.getByLabel('Tags', { exact: true }).fill(tags);
  await page.getByRole('button', { name: 'Add note' }).click();
  await expect(noteInList(page, title)).toBeVisible();
}

/**
 * A note's button in the person's own list. It is the button that opens the
 * note; v2 puts Pin and Archive buttons beside it that name the note too.
 */
export function noteInList(page: Page, title: string) {
  return page.getByRole('region', { name: 'Your notes' }).locator('button.note').filter({ hasText: title });
}

/** The page has no sideways scroll: nothing is pushed off the right edge. */
export async function fitsWidth(page: Page): Promise<void> {
  const { scroll, inner } = await page.evaluate(() => ({
    scroll: document.documentElement.scrollWidth,
    inner: window.innerWidth,
  }));
  expect(scroll, `the page is ${scroll}px wide in a ${inner}px window`).toBeLessThanOrEqual(inner);
}

/** The button is on screen, inside the window sideways, and enabled. */
export async function reachable(page: Page, name: string | RegExp): Promise<void> {
  const button = page.getByRole('button', { name, exact: typeof name === 'string' }).first();
  await expect(button).toBeVisible();
  // The page can redraw the button just after it appears, for example when
  // the account's setup finishes. A scroll that lands on the old element
  // fails as "not attached", so it is tried again on the new one.
  await expect(async () => button.scrollIntoViewIfNeeded({ timeout: 2_000 })).toPass({ timeout: 10_000 });
  const box = await button.boundingBox();
  const width = await page.evaluate(() => window.innerWidth);
  expect(box, `${String(name)} has a box`).not.toBeNull();
  expect(box!.x, `${String(name)} starts on screen`).toBeGreaterThanOrEqual(0);
  expect(box!.x + box!.width, `${String(name)} ends on screen`).toBeLessThanOrEqual(width);
  await expect(button).toBeEnabled();
}

/** The account id the page shows under "About this account". */
export async function accountId(page: Page): Promise<string> {
  await page.getByText('About this account').click();
  const id = (await page.locator('footer code').first().textContent()) ?? '';
  await page.getByText('About this account').click();
  expect(id).toMatch(/^usr_/);
  return id;
}

// ── The mail catcher ──────────────────────────────────────────────────────

interface Mail {
  readonly to: readonly string[];
  readonly data: string;
  readonly at: number;
}

export async function mailFor(address: string): Promise<Mail[]> {
  const res = await fetch(`${stack().mail}/messages?to=${encodeURIComponent(address)}`);
  return (await res.json()) as Mail[];
}

/** Wait for the `n`th (from 0) message to `address`, and read the code in it. */
export async function codeFor(address: string, n: number): Promise<string> {
  let found: string | null = null;
  await expect
    .poll(
      async () => {
        const mail = await mailFor(address);
        const m = mail[n] ? /code is (\d+)/.exec(mail[n].data) : null;
        found = m?.[1] ?? null;
        return found;
      },
      { message: `an emailed code for ${address}`, timeout: 20_000 },
    )
    .not.toBeNull();
  return found as unknown as string;
}

// ── For an upgrade flow (notes v2 over a live v1) ─────────────────────────

/**
 * Apply another program to the running stack, as a deployment owner applies
 * a new version over a live one. A flow that writes data, applies v2 here,
 * and reads the data back is the upgrade check. The page is not rebuilt.
 *
 * `ordo apply` returns once the door serves the version: the swap is in, the
 * access engine is rebuilt, the routines are switched and every tenant's
 * database is brought to it (`$nodes`, docs/deploying.md). So a page may call
 * the new ops, and a routine the version adds runs, as soon as this returns.
 * Past `--wait-secs` the apply exits 1 and this throws, naming what the door
 * was still doing.
 */
export function applyProgram(dir: string): string {
  const s = stack();
  // `--direct`: the harness owns this stack's database and holds no
  // deployment-owner credential at the door. The stack runs no identity
  // service (stack.sh), so there is no machine key to mint, and a bearer
  // token for the deployment's own space would need a passkey sign-in
  // first. Each use is recorded in `ORDO_PG_DB` (the database this command
  // acts on) and the next boot writes it to the security log.
  return execFileSync(s.ordo, ['apply', dir, '--direct', '--as', 'notes-e2e', '--wait-secs', '240'], {
    env: ordoEnv(),
    encoding: 'utf8',
  });
}

/**
 * Apply `dir` unless the stack already serves `version`. A flow that sets
 * up the version it starts from calls this, so it runs alone and after the
 * flows before it alike. Applying v2 again after `ordo evolve` has taken the
 * database to v3 is refused, because v3 renames a column v2 requires (the
 * old column is kept, open to nulls).
 */
export function ensureServing(dir: string, version: string): void {
  if (servingVersion() === version) return;
  applyProgram(dir);
}

/** SQL as the stack's own database user, in database `db`, answered as text. */
export function sql(db: string, statement: string): string {
  const brew = '/opt/homebrew/opt/postgresql@17/bin/psql';
  const psql = process.env['ORDO_PSQL'] ?? (existsSync(brew) ? brew : 'psql');
  const s = stack();
  return execFileSync(psql, ['-h', s.pg.host, '-p', s.pg.port, '-U', s.pg.user, '-d', db, '-t', '-A', '-v', 'ON_ERROR_STOP=1', '-c', statement], {
    // CI's Postgres takes a password (ORDO_PG_PASSWORD); stack.sh sets
    // PGPASSWORD for itself, not for the tests.
    env: { ...process.env, PGPASSWORD: process.env['PGPASSWORD'] ?? process.env['ORDO_PG_PASSWORD'] ?? '' },
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  }).trim();
}

/**
 * The version the stack activates; none before the first apply. Read from
 * the database, as `ordo deploys` goes through the door and the harness
 * holds no credential there (`applyProgram`).
 */
export function servingVersion(): string | undefined {
  return sql(stack().pg.db, 'SELECT version FROM "$activations" ORDER BY seq DESC LIMIT 1') || undefined;
}

/** Every version the stack has stored. */
export function storedVersions(): string[] {
  return sql(stack().pg.db, 'SELECT version FROM "$artifacts" WHERE removed_at IS NULL')
    .split('\n').filter(v => /^\d+\.\d+\.\d+$/.test(v));
}

/**
 * The next version on `line` (`0.3`) that the stack has not stored: one
 * past the highest patch stored on that line, and at least `line.min`.
 * A flow that stores versions of its own takes its numbers from here, so
 * it never collides with a flow that ran before it on the same stack,
 * whichever flows ran (PR 133 collided on a fixed 0.3.15). A flow that
 * needs several in a row takes this one and `bump`s it.
 */
export function nextVersion(line: string, min = 0): string {
  const patches = storedVersions()
    .filter((v) => v.startsWith(`${line}.`))
    .map((v) => Number(v.slice(line.length + 1)));
  return `${line}.${Math.max(min, ...patches.map((p) => p + 1))}`;
}

/** `version` with its patch moved on by `by`: `bump('0.3.11', 2)` is `0.3.13`. */
export function bump(version: string, by: number): string {
  const at = version.lastIndexOf('.');
  return `${version.slice(0, at)}.${Number(version.slice(at + 1)) + by}`;
}

/** What a harness `ordo` command run against the stack's database needs. */
export function ordoEnv(): NodeJS.ProcessEnv {
  const s = stack();
  return {
    ...process.env,
    ORDO_PG_HOST: s.pg.host,
    ORDO_PG_PORT: s.pg.port,
    ORDO_PG_USER: s.pg.user,
    ORDO_PG_DB: s.pg.db,
    ORDO_SPACE: 'system',
    ORDO_KEY_PROVIDER: 'local',
    ORDO_MASTER_KEY: 'notes-e2e-master',
    ORDO_DEV_UNSAFE_TEST_KEYS: '1',
    ORDO_TOKEN_KEY: '1'.repeat(64),
    ORDO_PAGE_KEY: '2'.repeat(64),
    // The editions the stack's server knows (stack.sh).
    ORDO_TEST_EDITION_2_SINCE: EDITION_2_SINCE,
  };
}

/**
 * The date edition 2 became current in the stack's debug build (stack.sh
 * sets `ORDO_TEST_EDITION_2_SINCE` to it). Only edition 1 is released, so
 * this is how notes v1, written with no edition line, is an old edition.
 */
export const EDITION_2_SINCE = '2026-11-01';

/**
 * `ordo fix <dir> [--write]` under the stack's editions: the developer's
 * own command, on their machine, with no door and no database.
 */
export function ordoFix(dir: string, write: boolean): string {
  const args = ['fix', dir, ...(write ? ['--write'] : [])];
  return execFileSync(stack().ordo, args, {
    env: { ...process.env, ORDO_TEST_EDITION_2_SINCE: EDITION_2_SINCE },
    encoding: 'utf8',
  });
}
/** Record the page's actual live responses. Install before navigating to it. */
export async function liveEvents(page: Page): Promise<() => Promise<string[]>> {
  await page.addInitScript(() => {
    const observed = window as unknown as { __e2eLiveEvents: string[]; __e2eLiveErrors: string[] };
    observed.__e2eLiveEvents = [];
    observed.__e2eLiveErrors = [];
    const original = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      const response = await original(input, init);
      const url = new URL(input instanceof Request ? input.url : String(input), location.href);
      if (url.searchParams.get('live') === '1' && response.ok && response.body) {
        const reader = response.clone().body!.getReader();
        void (async () => {
          const decoder = new TextDecoder();
          let pending = '';
          try {
            while (true) {
              const { value, done } = await reader.read();
              pending += done ? decoder.decode() : decoder.decode(value, { stream: true });
              const frames = pending.split(/\r?\n\r?\n/);
              pending = frames.pop()!;
              observed.__e2eLiveEvents.push(...frames);
              if (done) break;
            }
          } catch (error) {
            if (!(error instanceof DOMException && error.name === 'AbortError')) {
              observed.__e2eLiveErrors.push(String(error));
            }
          } finally { reader.releaseLock(); }
        })();
      }
      return response;
    };
  });
  return async () => page.evaluate(() => {
    const observed = window as unknown as { __e2eLiveEvents: string[]; __e2eLiveErrors: string[] };
    if (observed.__e2eLiveErrors.length) throw new Error(observed.__e2eLiveErrors.join('\n'));
    return observed.__e2eLiveEvents;
  });
}

/** Read the sealed replica using its origin-local keys, without changing it. */
export async function idbRows(page: Page, store: string): Promise<unknown[]> {
  return page.evaluate(async (name) => {
    // Do not create an empty database and accidentally pass a purge assertion.
    const databases = await indexedDB.databases();
    if (!databases.some(db => db.name === name)) throw new Error(`Device database ${name} does not exist`);
    const db = await new Promise<IDBDatabase>((resolve, reject) => {
      const request = indexedDB.open(name);
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(request.error);
    });
    try {
      const snapshot = await new Promise<{ names: IDBValidKey[]; values: Uint8Array[]; keyNames: IDBValidKey[]; keys: { seal: CryptoKey }[] }>((resolve, reject) => {
        const tx = db.transaction(['records', 'keys'], 'readonly');
        const names = tx.objectStore('records').getAllKeys();
        const values = tx.objectStore('records').getAll();
        const keyNames = tx.objectStore('keys').getAllKeys();
        const keys = tx.objectStore('keys').getAll();
        tx.oncomplete = () => resolve({ names: names.result, values: values.result, keyNames: keyNames.result, keys: keys.result });
        tx.onerror = () => reject(tx.error);
        tx.onabort = () => reject(tx.error);
      });
      return await Promise.all(snapshot.values.map(async (sealed, index) => {
        const namespace = String(snapshot.names[index]).split('/')[0];
        const keys = snapshot.keys[snapshot.keyNames.indexOf(namespace)];
        if (!keys) throw new Error('A device record survived without its key');
        const plain = await crypto.subtle.decrypt(
          { name: 'AES-GCM', iv: new Uint8Array(sealed.slice(0, 12)) },
          keys.seal, new Uint8Array(sealed.slice(12)),
        );
        return JSON.parse(new TextDecoder().decode(plain)) as unknown;
      }));
    } finally { db.close(); }
  }, store);
}

/**
 * A passkey touch in the page, as the SDK's `stepUp` makes it: the door
 * re-mints the session with presence from now. Answers the new token.
 * Export and erasure ask for a touch, and the page has no button for them.
 */
export async function touch(page: Page, token: string): Promise<string> {
  const door = new URL(page.url()).origin.replace(/:\d+$/, `:${new URL(stack().door).port}`);
  return page.evaluate(
    async ({ door, token }) => {
      const b64u = (b: ArrayBuffer) =>
        btoa(String.fromCharCode(...new Uint8Array(b)))
          .replace(/\+/g, '-')
          .replace(/\//g, '_')
          .replace(/=+$/, '');
      const bytes = (s: string) =>
        Uint8Array.from(atob(s.replace(/-/g, '+').replace(/_/g, '/') + '==='.slice((s.length + 3) % 4)), (c) =>
          c.charCodeAt(0),
        );
      const post = async (path: string, body: unknown) => {
        const r = await fetch(`${door}${path}`, {
          method: 'POST',
          headers: { Accept: 'application/json', 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
          credentials: 'include',
          body: body === null ? undefined : JSON.stringify(body),
        });
        if (!r.ok) throw new Error(`${path}: ${r.status} ${await r.text()}`);
        return (await r.json()) as Record<string, unknown>;
      };
      const o = await post('/auth/step-up/begin', null);
      const challenge = String(o['challenge']);
      const pk = (await navigator.credentials.get({
        publicKey: {
          challenge: bytes(challenge),
          rpId: String(o['rp_id']),
          userVerification: String(o['user_verification']) as UserVerificationRequirement,
          allowCredentials: ((o['allow_credentials'] as string[]) ?? []).map((id) => ({
            type: 'public-key' as const,
            id: bytes(id),
          })),
        },
      })) as PublicKeyCredential;
      const a = pk.response as AuthenticatorAssertionResponse;
      const done = await post('/auth/step-up', {
        method: 'passkey',
        kind: 'passkey_assertion',
        challenge,
        credential_id: b64u(pk.rawId),
        client_data_json: b64u(a.clientDataJSON),
        authenticator_data: b64u(a.authenticatorData),
        signature: b64u(a.signature),
      });
      return String(done['token']);
    },
    { door, token },
  );
}
