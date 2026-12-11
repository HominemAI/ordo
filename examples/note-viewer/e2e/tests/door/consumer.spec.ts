/**
 * note_viewer is a consumer of notes v2's door, as a deployment owner
 * makes it one (plan-federation-grants.md §4 and §7, steps G8 and G9).
 *
 * The stack's first apply of the viewer is `--direct`. That checks the
 * `peer notes` block against notes v2's grant and registers no key, so the
 * stack printed the key with `ordo peers key --direct` and the identity
 * service's admin registered it (stack.sh). Here:
 *
 * 1. The viewer's door shows the same key `--direct` printed.
 * 2. The service's admin removes it. A `--direct` apply is then refused,
 *    naming `std.peer.registerKey` and `ordo peers key --direct`.
 * 3. The developer, a member of `viewer` at the identity service,
 *    registers the key with `std.peer.registerKey`, passing their own
 *    token for `viewer`.
 * 4. The viewer's apply through its door checks each op of its `peer
 *    notes` block against notes v2's grant, and shows the version notes v2
 *    serves. notes v2 keeps nothing about the viewer (step G10, ask 29).
 *
 * A regression looks like a door key that differs from the direct one, an
 * apply that passes with no key, a key the service does not take, or an
 * apply that does not show what notes v2 serves.
 */

import { expect, test } from '@playwright/test';
import { fileURLToPath } from 'node:url';
import { developer, door, identityCommand } from '../developer.js';
import { ordoAs, stack } from '../support.js';

const viewerDir = fileURLToPath(new URL('../../..', import.meta.url));

test('the viewer’s key is registered, and its apply is checked against notes v2’s grant', async ({ browser }) => {
  test.setTimeout(240_000);
  const direct = ordoAs('viewer', ['peers', 'key', '--direct']);
  expect(direct.code, `${direct.out}${direct.err}`).toBe(0);
  const key = /public key\s+(\S+)/.exec(direct.out)?.[1];
  expect(key, direct.out).toBeTruthy();
  expect(direct.out).toContain(`ordo-identity-service deployment consumer-key viewer ${key}`);

  const dev = await developer(browser);
  try {
    const shown = dev.ordo('viewer', ['peers', 'key', ...door('viewer')]);
    expect(shown.code, `${shown.out}\n${shown.err}`).toBe(0);
    expect(shown.out).toContain(`public key  ${key}`);

    identityCommand(['deployment', 'consumer-key', 'viewer', '--none']);
    const before = ordoAs('viewer', ['apply', viewerDir, '--as', 'fed-e2e', '--direct']);
    const saidBefore = `${before.out}${before.err}`;
    expect(before.code, saidBefore).not.toBe(0);
    expect(saidBefore).toContain('std.peer.registerKey');
    expect(saidBefore).toContain('ordo peers key --direct');

    const token = dev.token('viewer');
    const res = await fetch(`${stack().viewerDoor}/op/std.peer.registerKey`, {
      method: 'POST',
      headers: {
        authorization: `Bearer ${token}`,
        'content-type': 'application/json',
        'x-ordo-space': 'system',
      },
      body: JSON.stringify({ token }),
    });
    const body = await res.text();
    expect(res.status, body).toBe(200);
    expect(body).toContain('"handle":"viewer"');
    expect(body).toContain(`"consumerKey":"${key}"`);

    const applied = dev.ordo('viewer', ['apply', viewerDir, ...door('viewer')]);
    expect(applied.code, `${applied.out}\n${applied.err}`).toBe(0);
    expect(applied.out).toContain('peer        notes: 3 op(s) granted');
    expect(applied.out).toContain('std.person.tenants (read, grant note_viewer');
    // The granter records nothing; the viewer keeps what it serves (G10).
    expect(applied.out).toContain('peer        notes serves 0.');
  } finally {
    await dev.close();
  }
});
