/**
 * A version that drops a `public` field stops serving it at once on the
 * public path (plan-versions.md §2.7, §1.14, owner 2026-11-29: ask 5 of
 * `versions-remainders-the-build-left-with`, "ok", nothing to build).
 *
 * 0.7.0 is notes as the stack serves it plus `notices { headline, internal }`
 * with both fields `public` and a public op `noticeBoard`. The deployment's
 * own space holds one notice. A visitor with no token reads it, and a second
 * read is a cache hit. 0.7.1 stops declaring `internal`. Straight after the
 * apply, the same visitor:
 *
 * 1. gets the notice with its headline and without `internal`, and
 * 2. gets a cache miss, not the answer 0.7.0 cached.
 *
 * The column and the value stay in the database as an orphan; the public
 * path answers through the new version's ops, and the swap drops its cache
 * (`public::after_deploy`).
 *
 * A regression looks like `internal` still in the answer after the apply,
 * or a hit on an answer of the old shape.
 *
 * Every version number rises, and `tenant-build` stores 0.6.x, so it runs
 * after `tenant-build`, last. Locally, `--project=public-drop --no-deps`
 * applies v3 and runs alone. Chromium only.
 */

import { execFileSync } from 'node:child_process';
import { cpSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, test } from '@playwright/test';
import { applyProgram, ensureServing, servingVersion, stack } from '../support.js';

test.describe.configure({ mode: 'serial' });

const NOTICES_WITH_INTERNAL = `
# Only these versions have it (the public-drop test).
entity notices {
  headline: text public
  internal: text public
}

op noticeBoard public =
  notices[headline, internal]
  sort headline
  take 50
`;

const NOTICES_WITHOUT_INTERNAL = `
# Only these versions have it (the public-drop test).
entity notices {
  headline: text public
}

op noticeBoard public =
  notices[headline]
  sort headline
  take 50
`;

/**
 * Notes as the stack served it (`served`), renamed to `version`, with the notices
 * block. After `seal` and `rehearsal` that is 0.3.4 (body sealed, notes off
 * the reader line), and `tenant-build` leaves `mainNotes` in it. Run alone,
 * it is plain v3.
 */
function servedWith(served: string, version: string, notices: string): string {
  let src = readFileSync(join(stack().programV3, 'notes.ordo'), 'utf8');
  const swap = (a: string, b: string) => {
    expect(src, `notes v3 still holds ${a}`).toContain(a);
    src = src.replace(a, b);
  };
  swap('domain notes @ 0.3.0', `domain notes @ ${version}`);
  if (served !== '0.3.0') {
    swap('  body:  text = ""\n', '  body:  text sealed\n');
    swap('reader note_viewer reads notes, notesAccess', 'reader note_viewer reads notesAccess');
    src += '\nop mainNotes unbounded =\n  notes[id, title]\n  sort -title\n';
  }
  src += notices;
  const dir = mkdtempSync(join(tmpdir(), `notes-${version}-`));
  writeFileSync(join(dir, 'notes.ordo'), src);
  cpSync(join(stack().programV3, 'fn'), join(dir, 'fn'), { recursive: true });
  return dir;
}

/** `psql -c` against the stack's Postgres, as the stack's own user. */
function psql(db: string, sql: string): string {
  const s = stack();
  const bin = process.env['ORDO_PSQL'] ?? 'psql';
  return execFileSync(bin, ['-h', s.pg.host, '-p', s.pg.port, '-U', s.pg.user, '-d', db, '-qAtc', sql], {
    encoding: 'utf8',
    env: { ...process.env, PGPASSWORD: process.env['ORDO_PG_PASSWORD'] ?? process.env['PGPASSWORD'] ?? '' },
  }).trim();
}

test('a version that drops a public field stops the public path serving it, straight after the apply', async ({
  request,
}, testInfo) => {
  testInfo.setTimeout(420_000);
  // After `tenant-build`, production serves 0.6.1. Run alone, v3 is applied here.
  if (!['0.3.0', '0.6.1'].includes(servingVersion() ?? '')) {
    ensureServing(stack().programV2, '0.2.0');
    applyProgram(stack().programV3);
  }
  const served = servingVersion() ?? '';
  const headline = `public-drop-${Date.now()}`;
  const secret = `internal-${Date.now()}`;
  const visit = () => request.get(`${stack().door}/op/noticeBoard`);

  await test.step('0.7.0 serves headline and internal to a visitor with no token, and caches it', async () => {
    const applied = applyProgram(servedWith(served, '0.7.0', NOTICES_WITH_INTERNAL));
    expect(applied).toContain('0.7.0');
    // The deployment's own space holds public data. A notice there, as the
    // deployment's owner would write it.
    psql(
      stack().pg.db,
      `INSERT INTO "notices" ("$space", "id", "rev", "headline", "internal") ` +
        `VALUES ('system', 'ntc_${Date.now()}', 1, '${headline}', '${secret}')`,
    );
    const first = await visit();
    const text = await first.text();
    expect(first.status(), text).toBe(200);
    expect(text).toContain(headline);
    expect(text).toContain(secret);
    expect(first.headers()['x-ordo-cache']).toBe('miss');
    const second = await visit();
    expect(second.headers()['x-ordo-cache'], 'the answer is cached').toBe('hit');
  });

  await test.step('0.7.1 drops internal: the next read has no internal, and is not the cached answer', async () => {
    const applied = applyProgram(servedWith(served, '0.7.1', NOTICES_WITHOUT_INTERNAL));
    expect(applied).toContain('orphaned    `notices.internal`');
    const after = await visit();
    const text = await after.text();
    expect(after.status(), text).toBe(200);
    expect(text, 'the headline is still served').toContain(headline);
    expect(text, 'the dropped public field is not served').not.toContain(secret);
    expect(text).not.toContain('internal');
    expect(after.headers()['x-ordo-cache'], 'the old answer was dropped with the swap').toBe('miss');
  });
});
