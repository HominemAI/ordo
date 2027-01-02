/**
 * An external entity on a table another system owns
 * (docs/definition-language.md, "external: a table another system owns").
 *
 * A CRM keeps `crm.customers` in the shop's database, made by plain SQL.
 * `ordo introspect --external crm.customers` writes the declaration, and the
 * shop applies it with one read op. A signed-in person reads the CRM's rows
 * through that op. A write is refused: an op that sets or deletes the entity
 * does not apply (`external_read_only`), the derived ops are reads alone,
 * and the door refuses a call to `std.customers.create`.
 *
 * A regression looks like a block that does not compile, a row the CRM holds
 * missing from the answer, or a write that applies or reaches the table.
 */

import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect, test } from '@playwright/test';
import { named, signUp, stack } from '../support.js';

/** The environment stack.sh ran the door with. */
function doorEnv(): Record<string, string> {
  const state = process.env['E2E_STATE'] ?? fileURLToPath(new URL('../../.stack', import.meta.url));
  const env: Record<string, string> = {};
  for (const line of readFileSync(`${state}/door.env`, 'utf8').split('\n')) {
    const at = line.indexOf('=');
    if (at > 0) env[line.slice(0, at)] = line.slice(at + 1);
  }
  return env;
}

/** SQL in the shop's database, as another system would run it. */
function sql(statement: string): string {
  const env = doorEnv();
  const brew = '/opt/homebrew/opt/postgresql@17/bin/psql';
  const psql = process.env['ORDO_PSQL'] ?? (existsSync(brew) ? brew : 'psql');
  return execFileSync(
    psql,
    ['-h', env['ORDO_PG_HOST']!, '-p', env['ORDO_PG_PORT']!, '-U', env['ORDO_PG_USER']!, '-d', env['ORDO_PG_DB']!,
      '-t', '-A', '-v', 'ON_ERROR_STOP=1', '-c', statement],
    { env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] },
  ).trim();
}

function ordo(args: string[]): { code: number; text: string } {
  const bin = process.env['ORDO'] ?? fileURLToPath(new URL('../../../../../target/debug/ordo', import.meta.url));
  const r = spawnSync(bin, args, { env: doorEnv(), encoding: 'utf8', timeout: 240_000 });
  return { code: r.status ?? -1, text: `${r.stdout ?? ''}${r.stderr ?? ''}` };
}

/** The shop as it is, as version `version`, with `more` added. */
function shopWith(version: string, more: string): string {
  const shop = readFileSync(fileURLToPath(new URL('../../../shopfront.ordo', import.meta.url)), 'utf8');
  expect(shop).toContain('domain shopfront @ 0.1.0');
  const dir = mkdtempSync(join(tmpdir(), `shop-${version}-`));
  writeFileSync(
    join(dir, 'shopfront.ordo'),
    `${shop.replace('domain shopfront @ 0.1.0', `domain shopfront @ ${version}`)}\n${more}`,
  );
  return dir;
}

test('a table made by plain SQL is introspected, read through an op, and never written', async ({ page, request }) => {
  sql(`CREATE SCHEMA crm;
    CREATE TABLE crm.customers (customer_id int PRIMARY KEY, full_name text NOT NULL, email text);
    INSERT INTO crm.customers VALUES (41, 'Grace Hopper', 'grace@example.org'), (42, 'Alan Turing', NULL)`);

  const generated = ordo(['introspect', '--external', 'crm.customers']);
  expect(generated.code, generated.text).toBe(0);
  expect(generated.text).toContain('external customers from crm.customers shared {');
  expect(generated.text).toContain('id <- "customer_id"');
  expect(generated.text).toContain('fullName: text <- "full_name"');
  expect(generated.text).toContain('email: text? <- email');
  const read = `${generated.text}\nop crmCustomers unbounded =\n  customers[id, fullName, email]\n  sort fullName\n`;

  await test.step('a program that writes the external does not apply', () => {
    for (const write of [
      'op renameCustomer($id: id, $name: text) =\n  set customers { id: $id, fullName: $name }\n',
      'op dropCustomer($id: id) =\n  del customers(id == $id)\n',
    ]) {
      const refused = ordo(['apply', shopWith('0.2.0', `${read}\n${write}`), '--as', 'shopfront-e2e', '--direct']);
      expect(refused.code, refused.text).not.toBe(0);
      expect(refused.text).toContain('external_read_only');
    }
  });

  const checked = ordo(['check', shopWith('0.2.0', read)]);
  expect(checked.code, checked.text).toBe(0);
  expect(checked.text).toContain('std.customers.list');
  expect(checked.text).not.toMatch(/std\.customers\.(create|update|delete)/);

  // Every tenant at once, as the other suites set it: the read below is
  // expected as soon as the apply returns.
  sql(`CREATE TABLE IF NOT EXISTS "$version_settings" ("seq" bigserial PRIMARY KEY, "setting" text NOT NULL,
      "value" text NULL, "actor" text NOT NULL, "reason" text NOT NULL, "at" bigint NOT NULL);
    INSERT INTO "$version_settings" ("setting", "value", "actor", "reason", "at")
      VALUES ('rollout.strategy', 'all', 'shopfront-e2e', 'the test applies at once', extract(epoch from now())::bigint)`);
  const applied = ordo(['apply', shopWith('0.2.0', read), '--as', 'shopfront-e2e', '--direct', '--wait-secs', '240']);
  expect(applied.code, applied.text).toBe(0);

  // A person signs up, and the token their page sends is the one used here.
  let session = { token: '', space: '' };
  page.on('request', (r) => {
    const h = r.headers();
    const auth = h['authorization'] ?? '';
    if (auth.startsWith('Bearer ') && h['x-ordo-space']) session = { token: auth.slice(7), space: h['x-ordo-space'] };
  });
  await signUp(page, named('Reader'), stack().shop);
  await expect.poll(() => session.token).not.toBe('');
  const headers = () => ({
    Authorization: `Bearer ${session.token}`,
    'X-Ordo-Space': session.space,
    Origin: stack().shop,
  });

  await expect(async () => {
    const answer = await request.get(`${stack().door}/op/crmCustomers`, { headers: headers() });
    expect(answer.status(), await answer.text()).toBe(200);
    const { rows } = (await answer.json()) as { rows: { id: string; fullName: string; email: string | null }[] };
    expect(rows.map((r) => [r.fullName, r.email])).toEqual([
      ['Alan Turing', null],
      ['Grace Hopper', 'grace@example.org'],
    ]);
    expect(rows[1]!.id).toMatch(/_41$/);
  }).toPass({ timeout: 60_000 });

  const write = await request.post(`${stack().door}/op/std.customers.create`, {
    headers: { ...headers(), 'Idempotency-Key': named('write') },
    data: { fullName: 'Nobody' },
  });
  expect(write.status(), await write.text()).toBe(403);
  expect(await write.text()).toContain('access_denied');
  expect(sql('SELECT count(*) FROM crm.customers')).toBe('2');
});
