/**
 * note_viewer rotates its grantee key (docs/howto-rotating-credentials.md,
 * "Grantee key"), with no overlap, as after a breach.
 *
 * The public list is read from notes v2 as note_viewer itself, with a token
 * the identity service gives for the grantee key. The developer runs
 * `ordo peers rotate-key --overlap-secs 0` at the viewer's door. The read
 * still works, with a note written after the rotation. Then the stored key
 * version is put back for one `--direct` apply, which signs with the old key
 * as a node that missed the rotation would: the identity service refuses it.
 *
 * A regression looks like the same key after a rotation, a public list that
 * stops answering, or an apply the old key still passes.
 */

import { expect, test, type APIRequestContext } from '@playwright/test';
import { fileURLToPath } from 'node:url';
import { developer, door } from '../developer.js';
import { ordoAs, sqlAs, stack, unique } from '../support.js';

const viewerDir = fileURLToPath(new URL('../../..', import.meta.url));

/** A note notes v2 holds now shows on the viewer's public list, so the viewer read it through the door. */
async function reads(request: APIRequestContext, title: string): Promise<void> {
  sqlAs(
    'notes_app',
    `INSERT INTO notes.notes ("$space", id, title, tags, created) VALUES
       ('system', '${title}', '${title}', '["public"]', now())`,
  );
  await expect(async () => {
    const res = await request.get(`${stack().viewerDoor}/op/publicNotes`);
    expect(res.status(), await res.text()).toBe(200);
    const titles = ((await res.json()) as { rows: { title: string }[] }).rows.map((r) => r.title);
    expect(titles).toContain(title);
  }).toPass({ timeout: 60_000 });
}

function printedKey(): string {
  const r = ordoAs('viewer', ['peers', 'key', '--direct']);
  expect(r.code, `${r.out}${r.err}`).toBe(0);
  return /public key\s+(\S+)/.exec(r.out)?.[1] ?? '';
}

test('the grantee key is rotated: the read still works and the old key is refused', async ({ browser, request }) => {
  test.setTimeout(240_000);
  await reads(request, unique('note_before'));
  const old = printedKey();
  const record = () => sqlAs('viewer_app', 'SELECT version, registered, registered_at FROM viewer."$granteekey"').split('|');
  const [oldVersion] = record();

  const dev = await developer(browser);
  try {
    const rotated = dev.ordo('viewer', ['peers', 'rotate-key', '--overlap-secs', '0', ...door('viewer')]);
    expect(rotated.code, `${rotated.out}\n${rotated.err}`).toBe(0);
    expect(rotated.out).toContain(`old key     ${old.slice(0, 8)}`);
    const shown = dev.ordo('viewer', ['peers', 'key', ...door('viewer')]);
    expect(shown.code, `${shown.out}\n${shown.err}`).toBe(0);
    const next = /public key\s+(\S+)/.exec(shown.out)?.[1] ?? '';
    expect(next).not.toBe('');
    expect(next).not.toBe(old);
    expect(printedKey()).toBe(next);

    await reads(request, unique('note_after'));

    const [version, registered] = record();
    const put = (v: string, key: string) =>
      sqlAs('viewer_app', `UPDATE viewer."$granteekey" SET version = ${v}, registered = '${key}' WHERE id = 1`);
    try {
      // No row before the rotation means version 1.
      put(oldVersion || '1', old);
      expect(printedKey()).toBe(old);
      const refused = ordoAs('viewer', ['apply', viewerDir, '--as', 'fed-e2e', '--direct']);
      const said = `${refused.out}${refused.err}`;
      console.log(said);
      expect(refused.code, said).not.toBe(0);
      expect(said).toContain('REFUSED');
      expect(said).toMatch(/key/i);
    } finally {
      put(version!, registered!);
    }
    await reads(request, unique('note_restored'));
  } finally {
    await dev.close();
  }
});
