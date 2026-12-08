/**
 * A call names the space at the other deployment (owner, 2026-12-06, asks
 * 34 and 35; plan-federation-grants.md §8, G11).
 *
 * notes v2's developer makes 3 tenant spaces there: Ada owns red and blue,
 * someone else owns gray. Ada writes a note in red and one in blue. On
 * note_viewer's page she sees her spaces at notes v2 listed (through notes
 * v2's `std.person.tenants`), picks red and sees red's note, then picks
 * blue and sees blue's. A link naming gray, a space she is not in, shows
 * notes v2's refusal by name in the list's place. Spaces are not shared
 * across deployments: each read is made in a space of notes v2, for Ada.
 *
 * A regression looks like a space missing from the list, one space's note
 * shown in another, the default space's notes shown when a tenant is
 * picked, or gray's notes shown at all.
 */

import { randomUUID } from 'node:crypto';
import { expect, test, type APIRequestContext, type Page } from '@playwright/test';
import { developer, door } from '../developer.js';
import {
  joinNotes,
  list,
  makeAccount,
  person,
  refusal,
  signInToViewer,
  sqlAs,
  stack,
  unique,
} from '../support.js';

test.describe.configure({ mode: 'serial' });

/** Ada's token at notes v2, renewed through the page's own cookie. */
async function notesToken(page: Page): Promise<string> {
  const token = await page.evaluate(async (notesDoor) => {
    const r = await fetch(`${notesDoor}/auth/refresh`, {
      method: 'POST',
      headers: { Accept: 'application/json' },
      credentials: 'include',
    });
    const body = (await r.json()) as { token?: string };
    return body.token ?? `refresh answered ${r.status}`;
  }, stack().notesDoor);
  expect(token.startsWith('refresh answered'), token).toBe(false);
  return token;
}

/** A note in one of notes v2's spaces, written by the token's person. */
async function noteIn(request: APIRequestContext, token: string, space: string, title: string): Promise<void> {
  const r = await request.post(`${stack().notesDoor}/op/createNote`, {
    headers: {
      Authorization: `Bearer ${token}`,
      'X-Ordo-Space': space,
      'Idempotency-Key': randomUUID(),
      Origin: stack().notesPage,
    },
    data: { title, body: `Written in ${space}.`, tags: [], created: new Date().toISOString().replace(/\.\d{3}Z$/, 'Z') },
  });
  expect(r.status(), await r.text()).toBe(200);
}

/** A tenant of notes v2, made by its developer, held by `owner`. */
function tenant(dev: Awaited<ReturnType<typeof developer>>, name: string, owner: string): string {
  const made = dev.ordo('notes', ['space', 'create', '--name', name, '--owner', owner, ...door('notes')]);
  expect(made.code, `${made.out}\n${made.err}`).toBe(0);
  const id = /^space\s+(\S+)$/m.exec(made.out)?.[1];
  expect(id, made.out).toBeTruthy();
  return id!;
}

test('a person picks one of their spaces at notes v2, sees its notes, and is refused one they are not in', async ({
  browser,
  request,
}) => {
  test.setTimeout(300_000);
  const name = unique('Ada');
  const ada = await person(browser);
  const dev = await developer(browser);
  try {
    await joinNotes(ada.page, name);
    const adaAtNotes = sqlAs(
      'notes_app',
      `SELECT principal FROM notes.members WHERE "$space" = 'system' AND "displayName" = '${name}'`,
    );
    expect(adaAtNotes, 'Ada is a member of notes v2').not.toBe('');
    // Gray's owner is someone who is not Ada. Who they are does not matter
    // here, only that Ada holds no seat in it. An owner id is a member id,
    // so letters, digits, `_` and `-`.
    const someoneElse = `usr_gray_${randomUUID().replaceAll('-', '')}`;

    const red = tenant(dev, `Red ${name}`, adaAtNotes);
    const blue = tenant(dev, `Blue ${name}`, adaAtNotes);
    const gray = tenant(dev, `Gray ${name}`, someoneElse);

    const token = await notesToken(ada.page);
    const inRed = unique('Red note');
    const inBlue = unique('Blue note');
    await noteIn(request, token, red, inRed);
    await noteIn(request, token, blue, inBlue);

    await signInToViewer(ada.page);
    const page = ada.page;
    const spaces = page.getByRole('group', { name: 'Read your notes in' });
    await expect(spaces.getByRole('radio')).toHaveCount(3, { timeout: 30_000 });
    await expect(spaces.getByRole('radio', { name: /notes v2’s own space/ })).toBeChecked();

    await spaces.getByRole('radio', { name: new RegExp(`^Red ${name}`) }).check();
    await expect(list(page, 'Your notes').getByRole('heading', { name: inRed })).toBeVisible();
    await expect(page.getByText(inBlue)).toHaveCount(0);
    expect(new URL(page.url()).searchParams.get('notesSpace')).toBe(red);

    await spaces.getByRole('radio', { name: new RegExp(`^Blue ${name}`) }).check();
    await expect(list(page, 'Your notes').getByRole('heading', { name: inBlue })).toBeVisible();
    await expect(page.getByText(inRed)).toHaveCount(0);

    // A reload keeps the choice.
    await page.reload();
    await expect(list(page, 'Your notes').getByRole('heading', { name: inBlue })).toBeVisible({ timeout: 30_000 });

    // Gray is not Ada's: notes v2 answers as for a stranger, and the page
    // shows that by name, with what to do.
    await page.goto(`${stack().viewerPage}/?notesSpace=${gray}`);
    const said = refusal(page, 'Your notes');
    await expect(said).toBeVisible({ timeout: 30_000 });
    await expect(said).toContainText('peer_refused');
    await expect(said).toContainText(`space \`${gray}\` at peer \`notes\``);
    await expect(said).toContainText('std.person.tenants');
    await expect(page.getByText(inRed)).toHaveCount(0);
    await expect(page.getByText(inBlue)).toHaveCount(0);
  } finally {
    await ada.context.close();
    await dev.close();
  }
});

/**
 * Owner, 2026-12-08 (board ask 37): notes v2's own space answers any
 * signed-in person's `std.person.tenants`, seat or none. Tia signs up at
 * note_viewer and never at notes v2, so she holds no seat in notes v2's own
 * space. notes v2's developer makes a tenant she owns. note_viewer's picker
 * then lists it, and she reads it; the own space's notes stay refused to
 * her. A regression looks like the picker answering `peer_refused` for her,
 * or an empty picker.
 */
test('a person with no seat in notes v2’s own space sees their tenant spaces in the picker', async ({
  browser,
}) => {
  test.setTimeout(300_000);
  const name = unique('Tia');
  const tia = await person(browser);
  const dev = await developer(browser);
  try {
    const page = tia.page;
    await page.goto(stack().viewerPage);
    await page.getByRole('button', { name: 'Sign in' }).click();
    await makeAccount(page, name);
    await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible({ timeout: 30_000 });
    const spaces = page.getByRole('group', { name: 'Read your notes in' });
    // Her first page asked notes v2 for her spaces, which made her a
    // person there with no seat: an empty list, not a refusal.
    await expect(spaces).toBeVisible({ timeout: 30_000 });
    await expect(spaces.getByRole('radio')).toHaveCount(0);
    expect(
      sqlAs('notes_app', `SELECT count(*) FROM notes.members WHERE "displayName" = '${name}'`),
      'no seat at notes v2',
    ).toBe('0');

    // Her person at notes v2, found by the sign-in both deployments know.
    const atViewer = sqlAs(
      'viewer_app',
      `SELECT a.authenticator FROM viewer."$authenticator" a JOIN viewer.members m ON m.principal = a.principal
        WHERE m."$space" = 'system' AND m."displayName" = '${name}'`,
    );
    expect(atViewer, 'Tia signed in at note_viewer').toMatch(/^oidc:/);
    const atNotes = sqlAs('notes_app', `SELECT principal FROM notes."$authenticator" WHERE authenticator = '${atViewer}'`);
    expect(atNotes, 'notes v2 knows Tia from the call made for her').not.toBe('');
    const teal = tenant(dev, `Teal ${name}`, atNotes);

    await page.reload();
    await expect(spaces.getByRole('radio')).toHaveCount(1, { timeout: 30_000 });
    const mine = spaces.getByRole('radio', { name: new RegExp(`^Teal ${name} \\(owner\\)`) });
    await expect(mine).toBeVisible();
    await expect(page.getByRole('radio', { name: /notes v2’s own space/ })).toHaveCount(0);

    // The own space's notes are still not hers.
    await expect(refusal(page, 'Your notes')).toContainText('peer_refused');

    await mine.check();
    expect(new URL(page.url()).searchParams.get('notesSpace')).toBe(teal);
    await expect(page.getByText('You have no notes in notes v2 yet.')).toBeVisible({ timeout: 30_000 });
  } finally {
    await tia.context.close();
    await dev.close();
  }
});
