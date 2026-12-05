/**
 * A split-off part that declares `acl` of its own starts with the grants of
 * its whole (plan-versions.md increment 15c; owner, 2026-11-29: "It would
 * make sense for the new entity to have the same permissions granted and
 * recorded on the log"). The same split as `entity-split`, `starred` moved
 * into `stars (prev: notes)`, but `stars` declares `acl (read, write, admin)`
 * and so is guarded by `starsAccess` rows, not by its link to the note.
 * The developer, signed in with `ordo login`:
 *
 * 1. Stores 2 versions whose ladder is not the whole's: one lacks `write`,
 *    one puts `read` at another place. Each step is refused as
 *    `split_acl_level`, naming the level or the place to declare.
 * 2. Stores the version with the same ladder and gives the rule.
 * 3. Moves Uma's tenant. She holds one `starsAccess` row per note, the
 *    same member at the same level as her `notesAccess` rows, and the star
 *    set before the move still reads: the part is guarded by those rows,
 *    so a star she could not read would mean the copy lost her grant.
 * 4. Reverts in the soak and moves again: the grants are made again, and
 *    the close leaves 3 of them and every star.
 *
 * A regression looks like a refused step that names no level, a part with
 * no access rows (every star unreadable, an empty `starGrants`), grants of
 * another level or member, or a grant missing after the second move.
 *
 * It stores 3 versions from `nextVersion`, so it runs after `fill-fn`
 * in the `merge` group. Chromium only.
 */

import { cpSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, test, type APIRequestContext, type Page } from '@playwright/test';
import { door, developer } from '../developer.js';
import { owner } from '../people.js';
import { addNote, applyProgram, bump, ensureServing, nextVersion, servingVersion, signedIn, stack } from '../support.js';
import { holds, openV2 } from '../evolve/moves.js';

test.describe.configure({ mode: 'serial' });

// The 3 versions this flow stores, in a row from nextVersion, set as it runs.
let SHORT = '';
let SHIFTED = '';
let TO = '';

/** Notes v3 at `version` with `starred` split off into `stars`, which declares `acl (ladder)`. */
function splitStarsAcl(version: string, ladder: string, sealed: boolean): string {
  const v3 = readFileSync(join(stack().programV3, 'notes.ordo'), 'utf8');
  const swaps: [string, string][] = [
    ['domain notes @ 0.3.0', `domain notes @ ${version}`],
    ['reader note_viewer reads notes, notesAccess', 'reader note_viewer reads notesAccess'],
    ['  starred: bool = false\n', ''],
    [
      'entity attachments {',
      `entity stars (key: star, prev: notes) {\n  note -> notes owned unique\n  starred: bool = false\n  acl (${ladder})\n}\n\nentity attachments {`,
    ],
    [
      'op starNote($id: id, $rev: int, $starred: bool) =\n  set notes { id: $id, rev: $rev, starred: $starred }',
      'op starNote($id: id, $starred: bool) =\n  set stars { note: $id, starred: $starred }',
    ],
    [
      '  notes(starred == true)[id, rev, title, created]\n  sort -created',
      '  stars(starred == true)[id, note]',
    ],
  ];
  if (sealed) swaps.push(['  body:  text = ""\n', '  body:  text sealed\n']);
  let source = v3;
  for (const [from, to] of swaps) {
    expect(source, `notes v3 still holds \`${from}\``).toContain(from);
    source = source.split(from).join(to);
  }
  // Who holds what on each star, which the person reads as her own grants.
  source += '\nop starGrants unbounded =\n  starsAccess[id, star, member, level]\n';
  const dir = mkdtempSync(join(tmpdir(), `notes-${version}-`));
  writeFileSync(join(dir, 'notes.ordo'), source);
  cpSync(join(stack().programV3, 'fn'), join(dir, 'fn'), { recursive: true });
  return dir;
}

type Who = { token: string; space: string };

/** The token and tenant the page sends to its door, as last seen. */
function watchSession(page: Page): () => Who {
  let seen = { token: '', space: '' };
  page.on('request', (r) => {
    const h = r.headers();
    const auth = h['authorization'] ?? '';
    const space = h['x-ordo-space'] ?? '';
    const toDoor = new URL(r.url()).port === new URL(stack().door).port;
    if (toDoor && auth.startsWith('Bearer ') && space && space !== 'system') {
      seen = { token: auth.slice('Bearer '.length), space };
    }
  });
  return () => {
    expect(seen.token, 'the page has called its door').not.toBe('');
    return seen;
  };
}

type Row = { id: string; rev?: number; title?: string; note?: string; star?: string; member?: string; level?: string };

/**
 * One op in her tenant, as the page would call it: a read with no body, or a
 * write.
 *
 * `server_busy` is honoured, as a client does: nothing ran, and the answer
 * carries a `Retry-After`. After a move the node opens the tenant's
 * connection again and rebuilds its door, and until then a call is busy
 * (`firstCall` in `evolve/entity-merge.spec.ts` waits the same way). On the
 * instrumented coverage build that window outlasted one call, twice
 * (2026-12-05: `starGrants`, "every database connection ... is in use").
 * Any other refusal fails at once.
 */
async function op(request: APIRequestContext, who: Who, name: string, body?: object): Promise<Row[]> {
  const headers = { 'X-Ordo-Space': who.space, Authorization: `Bearer ${who.token}`, Origin: stack().page };
  const until = Date.now() + 90_000;
  for (;;) {
    const r =
      body === undefined
        ? await request.get(`${stack().door}/op/${name}`, { headers })
        : await request.post(`${stack().door}/op/${name}`, {
            data: body,
            headers: { ...headers, 'Idempotency-Key': `e2e-${Date.now()}-${Math.random()}` },
          });
    const text = await r.text();
    if (r.status() === 200) return body === undefined ? ((JSON.parse(text) as { rows: Row[] }).rows ?? []) : [];
    expect(r.status(), `${name}: ${text}`).toBe(503);
    expect(text, name).toContain('server_busy');
    expect(Date.now(), `${name}: still busy after 90 seconds: ${text}`).toBeLessThan(until);
    const wait = Math.min(Math.max(Number(r.headers()['retry-after'] ?? '1'), 1), 5);
    await new Promise((done) => setTimeout(done, wait * 1_000));
  }
}

/** The ids of the notes `starredNotes` answers. */
async function starred(request: APIRequestContext, who: Who): Promise<string[]> {
  return (await op(request, who, 'starredNotes')).map((r) => r.note ?? r.id).sort();
}

test('a split part with acl of its own starts with its whole grants, and a ladder that differs is refused', async ({
  browser,
  request,
}, testInfo) => {
  testInfo.setTimeout(420_000);
  // After `fill-fn`, production serves 0.3.4. Run alone, v3 is applied.
  if (!['0.3.0', '0.3.4'].includes(servingVersion() ?? '')) {
    ensureServing(stack().programV2, '0.2.0');
    applyProgram(stack().programV3);
  }
  const from = servingVersion() ?? '';
  SHORT = nextVersion('0.3');
  SHIFTED = bump(SHORT, 1);
  TO = bump(SHORT, 2);
  const sealed = from === '0.3.4';
  // The developer joins first: her sign-up waits on the identity service, and
  // Uma's tenant being made at the same moment slows it past the page's wait.
  const dev = await developer(browser);
  const uma = await owner('Uma');
  try {
    const page = uma.page;
    const session = watchSession(page);
    await openV2(page);
    const titles = ['Starred: the trip', 'Plain: groceries', 'Plain: the plan'];
    for (const t of titles) await addNote(page, t, `Written before the split: ${t}.`);
    const who = session();
    const notes = await op(request, who, 'allNotes');
    const byTitle = (t: string) => {
      const n = notes.find((x) => x.title === t);
      expect(n, `${t} is listed`).toBeTruthy();
      return n as Row;
    };
    const first = byTitle(titles[0]);
    const second = byTitle(titles[1]);
    await op(request, who, 'starNote', { id: first.id, rev: first.rev, starred: true });

    await test.step('a part that lacks a level of its whole is refused, naming it', () => {
      const stored = dev.ordo(['apply', splitStarsAcl(SHORT, 'read, admin', sealed), '--no-activate', ...door()]);
      expect(stored.code, `${stored.out}\n${stored.err}`).toBe(0);
      const refused = dev.ordo(['evolve', '--from', from, '--to', SHORT, '--correspond', 'stars.note', ...door()]);
      expect(refused.code, refused.out).not.toBe(0);
      expect(refused.err).toContain('split_acl_level');
      expect(refused.err).toContain('no level `write`');
      expect(refused.err).toContain('acl (read, write, admin)');
    });

    await test.step('a part that holds a level at another place is refused, naming it', () => {
      const stored = dev.ordo([
        'apply',
        splitStarsAcl(SHIFTED, 'view, read, write, admin', sealed),
        '--no-activate',
        ...door(),
      ]);
      expect(stored.code, `${stored.out}\n${stored.err}`).toBe(0);
      const refused = dev.ordo(['evolve', '--from', from, '--to', SHIFTED, '--correspond', 'stars.note', ...door()]);
      expect(refused.code, refused.out).not.toBe(0);
      expect(refused.err).toContain('split_acl_level');
      expect(refused.err).toContain('`read` reads on `notes` and writes on `stars`');
    });

    await test.step(`${TO} holds the same ladder, and its step is stored with the rule`, () => {
      const stored = dev.ordo(['apply', splitStarsAcl(TO, 'read, write, admin', sealed), '--no-activate', ...door()]);
      expect(stored.code, `${stored.out}\n${stored.err}`).toBe(0);
      const plan = dev.ordo(['evolve', '--from', from, '--to', TO, '--correspond', 'stars.note', ...door()]);
      expect(plan.code, `${plan.out}\n${plan.err}`).toBe(0);
      expect(plan.out).toMatch(/entity `notes` is split: `stars` takes `notes\.starred`/);
    });

    await test.step(`Uma's tenant moves to ${TO}`, () => {
      const ran = dev.ordo(['evolve', '--tenant', who.space, '--to', TO, ...door()]);
      expect(ran.code, `${ran.out}\n${ran.err}`).toBe(0);
      expect(ran.out).toContain(`pinned     ${TO} (was ${from})`);
    });

    const grantsOf = async (count: number) => {
      const grants = await op(request, who, 'starGrants');
      expect(grants, JSON.stringify(grants)).toHaveLength(count);
      // Hers: one member, at her level on the notes, on each part row.
      expect(new Set(grants.map((g) => g.member)).size).toBe(1);
      expect(new Set(grants.map((g) => g.level))).toEqual(new Set(['admin']));
      expect(new Set(grants.map((g) => g.star)).size).toBe(count);
    };

    await test.step('every note has a star row she holds at admin, and the star set before the move reads', async () => {
      await page.reload();
      await signedIn(page);
      for (const t of titles) await holds(page, t);
      await grantsOf(3);
      // The part is guarded by its own rows: a copy that lost them hides this star.
      expect(await starred(request, who)).toEqual([first.id]);
      await op(request, who, 'starNote', { id: second.id, starred: true });
      expect(await starred(request, who)).toEqual([first.id, second.id].sort());
      await grantsOf(3);
    });

    await test.step('reverted in the soak, both stars read on the version before', async () => {
      const back = dev.ordo(['evolve', '--tenant', who.space, '--revert', ...door()]);
      expect(back.code, `${back.out}\n${back.err}`).toBe(0);
      expect(back.out).toContain(`pinned     ${from} (was ${TO})`);
      await page.reload();
      await signedIn(page);
      for (const t of titles) await holds(page, t);
      expect(await starred(request, who)).toEqual([first.id, second.id].sort());
    });

    await test.step('moved again and closed: her grants are made again, and every star reads', async () => {
      const again = dev.ordo(['evolve', '--tenant', who.space, '--to', TO, ...door()]);
      expect(again.code, `${again.out}\n${again.err}`).toBe(0);
      const closed = dev.ordo(['evolve', '--tenant', who.space, '--close-soak', ...door()]);
      expect(closed.code, `${closed.out}\n${closed.err}`).toBe(0);
      expect(closed.out).toContain('orphaned: notes.starred');
      await page.reload();
      await signedIn(page);
      for (const t of titles) await holds(page, t);
      await grantsOf(3);
      expect(await starred(request, who)).toEqual([first.id, second.id].sort());
    });
  } finally {
    await dev.close();
    await uma.close();
  }
});
