/**
 * A routine reads notes v2 with nobody signed in, as note_viewer itself
 * (plan-federation-service-spaces.md, section 2.4 and I7; owner,
 * 2026-12-22, asks 8 to 10, and 2026-12-24).
 *
 * Ada owns 2 tenants at notes v2, green and plum, each with a public note,
 * and a team at note_viewer. On note_viewer's page she picks green, lets
 * her team in (`std.peer.setGrantee`) and pins green's note. The routine
 * `readPins` reads it from green and "Pinned notes" shows its title. She
 * pins plum's note too, and never lets the team in at plum: that row is
 * skipped and green's is still read. Then she turns green off: the next
 * runs read nothing new, and a new title at notes v2 never shows.
 *
 * The routine runs on its own clock (`every 10s`). The test waits for it.
 *
 * A regression looks like a pin read with no let-in, plum's row read or
 * failing the run for green, or green read after it was turned off.
 */

import { randomUUID } from 'node:crypto';
import { expect, test, type APIRequestContext, type Page } from '@playwright/test';
import { developer, door, type App } from '../developer.js';
import { joinNotes, person, signInToViewer, sqlAs, stack, unique } from '../support.js';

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

function headers(token: string, space: string): Record<string, string> {
  return {
    Authorization: `Bearer ${token}`,
    'X-Ordo-Space': space,
    'Idempotency-Key': randomUUID(),
    Origin: stack().notesPage,
  };
}

/** A public note in one of notes v2's spaces, written by the token's person. */
async function publicNote(request: APIRequestContext, token: string, space: string, title: string): Promise<void> {
  const r = await request.post(`${stack().notesDoor}/op/createNote`, {
    headers: headers(token, space),
    data: {
      title,
      body: `Public, in ${space}.`,
      tags: ['public'],
      created: new Date().toISOString().replace(/\.\d{3}Z$/, 'Z'),
    },
  });
  expect(r.status(), await r.text()).toBe(200);
}

/** Give the note titled `from` in `space` the title `to`, at notes v2. */
async function retitle(request: APIRequestContext, token: string, space: string, from: string, to: string) {
  const read = await request.get(`${stack().notesDoor}/op/myNotes`, { headers: headers(token, space) });
  expect(read.status(), await read.text()).toBe(200);
  const { rows } = (await read.json()) as {
    rows: { id: string; rev: number; title: string; body: string; tags: unknown }[];
  };
  const note = rows.find((r) => r.title === from);
  expect(note, `${from} is in ${space}`).toBeTruthy();
  const r = await request.post(`${stack().notesDoor}/op/editNote`, {
    headers: headers(token, space),
    data: { id: note!.id, rev: note!.rev, title: to, body: note!.body, tags: note!.tags },
  });
  expect(r.status(), await r.text()).toBe(200);
}

/** A tenant of one app, made by its developer, held by `owner`. */
function tenant(dev: Awaited<ReturnType<typeof developer>>, app: App, name: string, owner: string): string {
  const made = dev.ordo(app, ['space', 'create', '--name', name, '--owner', owner, ...door(app)]);
  expect(made.code, `${made.out}\n${made.err}`).toBe(0);
  const id = /^space\s+(\S+)$/m.exec(made.out)?.[1];
  expect(id, made.out).toBeTruthy();
  return id!;
}

/** One pinned note on the page, by the tenant it is from. */
function pinFrom(page: Page, space: string) {
  return page.getByRole('list', { name: 'Pinned notes' }).getByRole('listitem').filter({ hasText: space });
}

/** When the routine last read the pin from `space`, as the page shows it. */
async function readAt(page: Page, space: string): Promise<string | null> {
  const time = pinFrom(page, space).locator('time');
  return (await time.count()) === 0 ? null : time.getAttribute('datetime');
}

test('a team reads a tenant of notes v2 that let it in, skips one that did not, and stops when turned off', async ({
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
    const green = tenant(dev, 'notes', `Green ${name}`, adaAtNotes);
    const plum = tenant(dev, 'notes', `Plum ${name}`, adaAtNotes);
    const token = await notesToken(ada.page);
    const inGreen = unique('Green news');
    const inPlum = unique('Plum news');
    await publicNote(request, token, green, inGreen);
    await publicNote(request, token, plum, inPlum);

    // Ada's team at note_viewer: a tenant there she owns.
    await signInToViewer(ada.page);
    const adaAtViewer = sqlAs(
      'viewer_app',
      `SELECT principal FROM viewer.members WHERE "$space" = 'system' AND "displayName" = '${name}'`,
    );
    expect(adaAtViewer, 'Ada is a member of note_viewer').not.toBe('');
    const teamName = `Team ${name}`;
    tenant(dev, 'viewer', teamName, adaAtViewer);

    const page = ada.page;
    await page.reload();
    const pinned = page.getByRole('region', { name: 'Pinned notes' });
    await expect(pinned.getByText('Nothing is pinned yet.')).toBeVisible({ timeout: 30_000 });
    const spaces = page.getByRole('group', { name: 'Read your notes in' });
    const said = page.getByRole('region', { name: 'Your notes' }).getByRole('status');

    // (a) Green: Ada lets her team in and pins its note. The routine reads
    // it from green, and the page shows its title.
    await spaces.getByRole('radio', { name: new RegExp(`^Green ${name}`) }).check();
    await page.getByRole('button', { name: `Let ${teamName} in` }).click();
    await expect(said).toHaveText(`${teamName} may now read the public notes of this space.`);
    await page.getByRole('button', { name: `Pin ${inGreen} for ${teamName}` }).click();
    await expect(said).toHaveText(`Pinned ${inGreen} for ${teamName}.`);
    await expect(pinFrom(page, green).getByRole('heading', { name: inGreen })).toBeVisible({ timeout: 45_000 });
    await expect(pinFrom(page, green)).toContainText(`Public, in ${green}.`);

    // (b) Plum never let the team in. Its row is skipped, and green's row
    // is read again on the same runs.
    await spaces.getByRole('radio', { name: new RegExp(`^Plum ${name}`) }).check();
    await page.getByRole('button', { name: `Pin ${inPlum} for ${teamName}` }).click();
    await expect(said).toHaveText(`Pinned ${inPlum} for ${teamName}.`);
    await expect(pinFrom(page, plum)).toBeVisible({ timeout: 15_000 });
    const before = await readAt(page, green);
    expect(before, 'green was read').not.toBeNull();
    // 2 later runs, both after plum was pinned.
    await expect.poll(() => readAt(page, green), { timeout: 45_000 }).not.toBe(before);
    const again = await readAt(page, green);
    await expect.poll(() => readAt(page, green), { timeout: 45_000 }).not.toBe(again);
    await expect(pinFrom(page, plum)).toContainText('Not read yet.');
    await expect(pinFrom(page, plum).getByRole('heading', { name: 'Not read from notes v2 yet' })).toBeVisible();
    await expect(page.getByRole('list', { name: 'Pinned notes' }).getByText(inPlum)).toHaveCount(0);

    // (c) Ada turns green off. After a run that may already be under way,
    // the pin is never read again: a new title at notes v2 does not show.
    await spaces.getByRole('radio', { name: new RegExp(`^Green ${name}`) }).check();
    await page.getByRole('button', { name: 'Turn it off' }).click();
    await expect(said).toHaveText(`${teamName} no longer reads this space.`);
    await page.waitForTimeout(12_000);
    const last = await readAt(page, green);
    const renamed = unique('Green renamed');
    await retitle(request, token, green, inGreen, renamed);
    await page.waitForTimeout(25_000);
    expect(await readAt(page, green), 'green is not read after it was turned off').toBe(last);
    await expect(pinFrom(page, green).getByRole('heading', { name: inGreen })).toBeVisible();
    await expect(page.getByRole('list', { name: 'Pinned notes' }).getByText(renamed)).toHaveCount(0);
  } finally {
    await ada.context.close();
    await dev.close();
  }
});
