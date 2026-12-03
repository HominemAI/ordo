/**
 * A backfill function that fails on one row, on one tenant, through the
 * door, with the page open (plan-backfill-dual-writes.md §6; owner ruling
 * 2026-11-30, board task `backfill-functions-the-10-choices-left`).
 *
 * The new version adds `notes.excerpt`, a required field, filled by the
 * backend function `excerptOf`: each note's title, and a throw on a title
 * that starts with `unexcerptable-`. Its ops answer `title` from
 * `excerpt`, so once Gil's tenant serves it, the v2 page shows a note's
 * title only if its row was filled. After `entity-merge`, production
 * serves 0.3.4 (notes.body sealed, so each row's body reaches the function
 * as a handle); run alone (`--no-deps`), v3 is applied and it serves
 * 0.3.0. The developer, signed in with `ordo login` (tests/developer.ts):
 *
 * 1. Stores 0.3.16 and its step with `--fill notes.excerpt=fn excerptOf`.
 * 2. `ordo evolve --tenant <Gil>` opens a move (build 2; owner ruling
 *    2026-11-30, ask 1): the function fails on one row. That row is listed
 *    and the rest are filled, and the move refuses to switch, naming
 *    `ordo evolve --failures`. Gil is still on the version before.
 * 3. `ordo evolve --failures --tenant <Gil>` shows the one row and why,
 *    never its title.
 * 4. Gil, mid-move and never held, retitles that note and writes a new one
 *    on the page.
 * 5. `ordo evolve --tenant <Gil>` again: the walk and the catch-up fill both
 *    rows Gil wrote, the move switches and soaks. After a reload every note
 *    shows its title, read from `excerpt`, the new one too, and the list is
 *    empty.
 * 6. `--close-soak` ends the move: the fill is verified and `excerpt` is
 *    required.
 *
 * A regression looks like a step that finishes with an empty row, a list
 * that holds a note's title, a note written mid-move with no excerpt on
 * the new version, or a run again that does not finish once the row is
 * fixed.
 *
 * It stores 0.3.16, above `entity-merge`'s 0.3.15 and below `branch`'s
 * 0.5.x, so it runs between them. Chromium only.
 */

import { expect, test } from '@playwright/test';
import { door, developer } from '../developer.js';
import { owner } from '../people.js';
import { addNote, applyProgram, ensureServing, nextVersion, servingVersion, signedIn, stack, unique } from '../support.js';
import { UNEXCERPTABLE, functionExcerpt, holds, openV2, retitle, watchTenant } from './moves.js';

test.describe.configure({ mode: 'serial' });

test('a backfill function that fails on a row lists it, and the run after the fix finishes', async ({
  browser,
}, testInfo) => {
  testInfo.setTimeout(420_000);
  // After `entity-merge`, production serves 0.3.4. Run alone, v3 is applied.
  if (!['0.3.0', '0.3.4'].includes(servingVersion() ?? '')) {
    ensureServing(stack().programV2, '0.2.0');
    applyProgram(stack().programV3);
  }
  const from = servingVersion() ?? '';
  const sealed = from === '0.3.4';
  const to = nextVersion('0.3');
  const gil = await owner('Gil');
  const dev = await developer(browser);
  const ordo = (args: string[]) => {
    const r = dev.ordo([...args, ...door()]);
    expect(r.code, `ordo ${args.join(' ')}\n${r.out}\n${r.err}`).toBe(0);
    return r.out;
  };
  try {
    const page = gil.page;
    const tenant = watchTenant(page);
    await openV2(page);
    const titles = [0, 1, 2].map((i) => unique(`excerpted-${i}-`));
    const broken = unique(UNEXCERPTABLE);
    for (const t of titles) await addNote(page, t, `Written before the fill: ${t}.`);
    await addNote(page, broken, 'Its title has no excerpt.');
    const space = tenant();

    await test.step(`${to} is stored beside ${from}, and its step filled by a function`, () => {
      const stored = ordo(['apply', functionExcerpt(to, sealed), '--no-activate']);
      expect(stored).toContain(to);
      const plan = ordo(['evolve', '--from', from, '--to', to, '--fill', 'notes.excerpt=fn excerptOf']);
      expect(plan).toContain('backfill: notes.excerpt = fn excerptOf');
    });

    await test.step('the function fails on one row: it is listed, and the move does not switch', () => {
      const r = dev.ordo(['evolve', '--tenant', space, '--to', to, ...door()]);
      const said = `${r.out}\n${r.err}`;
      expect(r.code, said).not.toBe(0);
      expect(said).toContain('backfill_rows_listed');
      expect(said).toContain('1 row(s)');
      expect(said).toContain('ordo evolve --failures');
    });

    await test.step('the list names the row and why, never its title', () => {
      const listed = ordo(['evolve', '--failures', '--tenant', space]);
      expect(listed).toContain('1 listed');
      expect(listed).toContain('threw');
      expect(listed).toContain(`tenant ${space}`);
      expect(listed).not.toContain(UNEXCERPTABLE);
    });

    const fixed = unique('fixed-');
    const late = unique('mid-move-');
    await test.step(`Gil, still on ${from} in the move, retitles the note and writes another`, async () => {
      await page.reload();
      await signedIn(page);
      for (const t of titles) await holds(page, t);
      await retitle(page, broken, fixed);
      await addNote(page, late, 'Written while the tenant moves.');
    });

    await test.step('a run again fills both at the catch-up, switches, and pins Gil', () => {
      const ran = ordo(['evolve', '--tenant', space, '--to', to]);
      expect(ran).toContain(`pinned     ${to} (was ${from})`);
      expect(ran).toContain('verified at the catch-up after the switch');
      expect(ran).toContain('soaking');
      expect(ordo(['evolve', '--failures', '--tenant', space])).toContain('no backfill rows listed');
    });

    await test.step(`on ${to}, every title is read from the filled field, the mid-move note too`, async () => {
      await page.reload();
      await signedIn(page);
      for (const t of [...titles, fixed, late]) await holds(page, t);
      await expect(page.getByRole('alert')).toHaveCount(0);
    });

    await test.step('the soak closes: the fill is verified and the field required', async () => {
      const closed = ordo(['evolve', '--tenant', space, '--close-soak']);
      expect(closed).toContain('closed     the soak is over');
      await page.reload();
      await signedIn(page);
      await holds(page, late);
    });
  } finally {
    await dev.close();
    await gil.close();
  }
});
