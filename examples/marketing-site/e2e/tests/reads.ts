import { execFile, spawn } from 'node:child_process';
import { promisify } from 'node:util';
import { expect } from '@playwright/test';
import { stack } from './support.js';
const exec = promisify(execFile);

const connection = ({ pg }: ReturnType<typeof stack>, db = pg.db) => ['-X', '-q', '-A', '-t', '-v', 'ON_ERROR_STOP=1',
  '-h', pg.host, '-p', pg.port, '-U', pg.user, '-d', db];
const environment = () => ({ ...process.env, PGPASSWORD: process.env['ORDO_PG_PASSWORD'] ?? process.env['PGPASSWORD'] ?? '' });
function identifier(name: string): string {
  if (!/^[a-z][a-z0-9_]*$/.test(name)) throw new Error('Invalid entity table or field name');
  return `"${name}"`;
}

/**
 * One statement on `db`, the stack's own database unless named, over a new
 * connection. Answers the rows, each as its columns.
 */
export async function sql(statement: string, db?: string, s = stack()): Promise<string[][]> {
  const { stdout } = await exec(s.psql, [...connection(s, db), '-c', statement], { env: environment(), timeout: 10_000 });
  return stdout.split('\n').filter(line => line !== '').map(line => line.split('|'));
}

/**
 * Run `body` while no one else can read or write `table`: a transaction of
 * our own holds it ACCESS EXCLUSIVE, so a statement that touches it waits.
 *
 * What answers inside `body` did not read the table. A scan counter cannot
 * say that: Ordo's own background work reads the entity tables too
 * (`usage.rollup` counts each one), and the counters do not say who read.
 */
export async function withTableLocked<T>(table: string, body: () => Promise<T>, s = stack()): Promise<T> {
  const psql = spawn(s.psql, connection(s), { env: environment(), stdio: ['pipe', 'pipe', 'pipe'] });
  let errors = '';
  psql.stderr.on('data', chunk => { errors += chunk; });
  psql.stdin.on('error', () => {}); // psql ended early: `closed` says why.
  const closed = new Promise<void>((resolve, reject) => {
    psql.on('error', reject);
    psql.on('close', code => code === 0 ? resolve() : reject(new Error(`The lock on ${table} ended (${code}): ${errors}`)));
  });
  closed.catch(() => {}); // Awaited below, after `body`.
  const locked = new Promise<void>(resolve => {
    let out = '';
    psql.stdout.on('data', chunk => { out += chunk; if (out.includes('locked')) resolve(); });
  });
  try {
    psql.stdin.write(`BEGIN; SET LOCAL lock_timeout = '10s'; LOCK TABLE ${identifier(table)} IN ACCESS EXCLUSIVE MODE; SELECT 'locked';\n`);
    await Promise.race([locked, closed]);
    return await body();
  } finally {
    psql.stdin.end('ROLLBACK;\n');
    await closed;
  }
}

/**
 * The statements waiting for `table` that name `column`. The column tells an
 * op's read from the usage count, which names no field.
 */
export async function waitingReads(table: string, column: string): Promise<string[]> {
  identifier(column);
  const waiting = await sql(`SELECT regexp_replace(a.query, '\\s+', ' ', 'g') FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
    WHERE NOT l.granted AND a.datname = current_database() AND l.relation = '${identifier(table)}'::regclass AND strpos(a.query, '${column}') > 0`);
  return waiting.map(row => row.join('|'));
}

/** Answer `send`, having seen it wait for `table`: it reads the database. */
export async function readsTable<T>(table: string, column: string, send: () => Promise<T>): Promise<T> {
  let answer!: Promise<T>;
  await withTableLocked(table, async () => {
    answer = send();
    answer.catch(() => {}); // Awaited below, once the lock is gone.
    await expect.poll(() => waitingReads(table, column), { intervals: [50], message: `A read of ${table} waits for it` }).not.toEqual([]);
  });
  return answer;
}
