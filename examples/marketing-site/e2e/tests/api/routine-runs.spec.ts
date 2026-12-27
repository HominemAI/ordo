/**
 * Change-triggered routine runs on 2 replicas of 1 database.
 *
 * The fixture is `stampPageEdits` in site.ordo: each new page edit wakes it,
 * and it adds 1 to that edit's `stamps`. So the trail shows what ran: 1 is one
 * run, 2 is a change that ran twice, 0 is a change that was lost. Routines do
 * not run in `system`, so each test makes a tenant of its own. Each test also
 * boots its own stack, because it sets the trigger workers' timings.
 */
import { execFile, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { closeSync, openSync } from 'node:fs';
import { cp, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { expect, test, type APIRequestContext, type TestInfo } from '@playwright/test';
import { withDeployment } from '../deployment.js';
import { sql } from '../reads.js';
import { owner, rows, stack, state } from '../support.js';

const exec = promisify(execFile);
const LISTENER = 'stampPageEdits:marketing.pageEdits.created';
const isolated = `${state}-deploy`;
/** The advisory lock a test holds to keep every run of the routine waiting. */
const HOLD = '424242, 1';

type Site = {
  s: ReturnType<typeof stack>;
  /** The deployment owner, in `system`. */
  admin: Record<string, string>;
  /** The same person, in the test's own tenant. */
  member: Record<string, string>;
  /** The tenant. Its database has the same name. */
  space: string;
  doors: string[];
  request: APIRequestContext;
};

async function withSite(request: APIRequestContext, info: TestInfo, env: Record<string, string>, use: (site: Site) => Promise<void>) {
  await withDeployment(request, info, async s => {
    const admin = await owner(request, 'owner', { state: isolated, door: s.door, page: s.page });
    const site = await tenant({ s, admin, member: admin, space: 'system', doors: [s.door, s.doorB], request });
    await ticks(site, 2);
    await use(site);
  }, { E2E_NO_BROWSER: '1', ...env });
}

/** A new tenant, served by both replicas. */
async function tenant(site: Site): Promise<Site> {
  const principal = (await readFile(`${isolated}/owner-principal`, 'utf8')).trim();
  const space = (await rows(await site.request.post(`${site.s.door}/op/std.space.create`, {
    headers: { ...site.admin, 'Idempotency-Key': randomUUID() }, data: { name: `Runs ${randomUUID()}`, owner: principal },
  })))[0]!.space as string;
  const made = { ...site, space, member: { ...site.admin, 'X-Ordo-Space': space } };
  for (const door of made.doors) {
    await expect.poll(async () => (await made.request.get(`${door}/op/pageEditList`, { headers: made.member })).status()).toBe(200);
  }
  return made;
}

/** `count` page edits, 8 at a time, through `doors` in turn. Answers their ids. */
async function edits(site: Site, count: number, doors = site.doors): Promise<string[]> {
  const ids: string[] = [];
  for (let from = 0; from < count; from += 8) {
    ids.push(...await Promise.all(Array.from({ length: Math.min(8, count - from) }, async (_, i) =>
      (await rows(await site.request.post(`${doors[(from + i) % doors.length]}/op/logPageEdit`, {
        headers: { ...site.member, 'Idempotency-Key': randomUUID() }, data: { path: `/page/${from + i}` },
      })))[0]!.created as string)));
  }
  return ids;
}

async function stamps(site: Site): Promise<Record<string, number>> {
  const found = await sql('SELECT "id", "stamps" FROM "pageEdits"', site.space, site.s);
  return Object.fromEntries(found.map(([id, n]) => [id!, Number(n)]));
}
const once = (ids: string[]) => Object.fromEntries(ids.map(id => [id, 1]));
const unstamped = async (site: Site) => Object.values(await stamps(site)).filter(n => n === 0).length;

/** The queued runs of the routine in this tenant. */
const queued = (site: Site) => sql(
  `SELECT "run_key", "claimed_by", "attempts" FROM "$triggerruns" WHERE "space" = '${site.space}' AND "listener" = '${LISTENER}'`,
  undefined, site.s);

/** The listener has read the whole log, and no batch or run of it waits. */
async function drained(site: Site) {
  await expect.poll(async () => {
    const [[position]] = await sql(`SELECT coalesce(min("position"), -1) FROM "$logconsumers" WHERE "consumer" = '${LISTENER}'`, site.space, site.s) as [[string]];
    const [[head]] = await sql('SELECT coalesce(max("idx"), -1) + 1 FROM "$commandlog"', site.space, site.s) as [[string]];
    const [[batches]] = await sql(`SELECT count(*) FROM "$triggerbatches" WHERE "space" = '${site.space}'`, undefined, site.s) as [[string]];
    return { unread: Number(head) - Number(position), batches: Number(batches), runs: (await queued(site)).length };
  }, { timeout: 60_000, message: 'the listener reads to the head of the log and its runs end' })
    .toEqual({ unread: 0, batches: 0, runs: 0 });
}

async function deep(site: Site, door: string) {
  const response = await site.request.get(`${door}/health/deep`, { headers: site.admin });
  expect(response.status(), await response.text()).toBe(200);
  return response.json();
}

/** Wait until each replica's trigger workers have each run `count` more times. */
async function ticks(site: Site, count: number) {
  const names = ['triggers.drain', 'triggers.batch', 'triggers.runner'];
  const read = async () => (await Promise.all(site.doors.map(async door => {
    const { workers } = await deep(site, door);
    return names.map(name => workers[name].runs as number);
  }))).flat();
  const before = await read();
  await expect.poll(async () => (await read()).every((n, i) => n >= before[i]! + count), {
    timeout: 60_000, message: `both replicas run their trigger workers ${count} more times`,
  }).toBe(true);
}

/**
 * Nothing failed quietly. No run was dead-lettered, lost or executed twice
 * (`ordo_trigger_repeats_refused_total` counts a second execution of 1 run,
 * which no test here should cause: the only run that is executed again never
 * committed the first time). No listener waits and no worker is quarantined.
 */
async function healthy(site: Site) {
  await expect.poll(async () => (await sql('SELECT count(*) FROM "$triggerruns"', undefined, site.s))[0]![0]).toBe('0');
  expect(await sql('SELECT "run_key", "reason" FROM "$deadletters"', undefined, site.s)).toEqual([]);
  for (const door of site.doors) {
    const metrics = await site.request.get(`${door}/metrics`, { headers: site.admin });
    expect(metrics.status()).toBe(200);
    const lines = (await metrics.text()).split('\n');
    expect(lines.filter(l => l.startsWith('ordo_worker_runs_total') && l.includes('triggers.drain')), 'the metrics are this replica\'s').not.toHaveLength(0);
    expect(lines.filter(l => /^ordo_trigger_(deadletters|repeats_refused|lost_claims)_total\b/.test(l) && !l.endsWith(' 0'))).toEqual([]);
    const report = await deep(site, door);
    for (const name of ['triggers.drain', 'triggers.batch', 'triggers.runner', 'triggers.renew']) {
      expect(report.workers[name], `${name} on ${door}`).toMatchObject({ enabled: true, quarantined: false });
    }
    expect(report.workers['triggers.drain'].waits_on_newer_entry).toBeUndefined();
    expect(report.supervisor.orphaned_listeners).toEqual([]);
    expect(report.supervisor.dead_letters.total).toBe(0);
    expect((await site.request.get(`${door}/health/ready`)).status()).toBe(200);
  }
}

/**
 * Make every update of `table` in this tenant wait for a lock the test holds,
 * with a trigger of the test's own. On `pageEdits` it keeps a run inside its
 * write. That run also keeps later writes of the same tenant waiting, so a
 * test that goes on writing does it in another tenant. On `$logconsumers` it
 * keeps a drain from moving its listener's cursor. A statement waits at most
 * 30 s, so release well before that.
 */
async function holdUpdates(site: Site, table: 'pageEdits' | '$logconsumers') {
  await sql(`CREATE OR REPLACE FUNCTION e2e_hold() RETURNS trigger LANGUAGE plpgsql AS
    'BEGIN PERFORM pg_advisory_xact_lock_shared(${HOLD}); RETURN NEW; END'`, site.space, site.s);
  await sql(`CREATE OR REPLACE TRIGGER e2e_hold BEFORE UPDATE ON "${table}" FOR EACH ROW EXECUTE FUNCTION e2e_hold()`, site.space, site.s);
  const { pg, psql } = site.s;
  const holder = spawn(psql, ['-X', '-q', '-h', pg.host, '-p', pg.port, '-U', pg.user, '-d', site.space], {
    stdio: ['pipe', 'ignore', 'inherit'],
    env: { ...process.env, PGPASSWORD: process.env['ORDO_PG_PASSWORD'] ?? process.env['PGPASSWORD'] ?? '' },
  });
  const exited = new Promise<void>(resolve => holder.once('exit', () => resolve()));
  holder.stdin.write(`SELECT pg_advisory_lock(${HOLD});\n`);
  await expect.poll(async () => (await sql(
    `SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND (classid, objid) = (${HOLD}) AND granted
      AND database = (SELECT oid FROM pg_database WHERE datname = current_database())`,
    site.space, site.s)).length).toBe(1);
  return {
    /**
     * The sessions of this tenant's database that wait: on the held lock, or
     * on a row behind the one that does.
     */
    waiting: async () => (await sql(
      `SELECT pid FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'`,
      site.space, site.s)).map(row => row[0]!),
    release: async () => { holder.stdin.end(); await exited; },
  };
}

/** The host processes: stack.sh writes the bootstrap host, then replica A, then B. */
async function hosts(): Promise<[number, number, number]> {
  const pids = (await readFile(`${isolated}/host-pids`, 'utf8')).trim().split('\n').map(Number);
  expect(pids).toHaveLength(3);
  return pids as [number, number, number];
}

// Before the fix (`open_window`, table `$triggerdrains`), 2 replicas that read
// the same cursor could each batch the same change and start a run for it.
//
// First the case as it happens: 200 edits with both replicas draining, their
// ticks at 20 ms so both visit the tenant at the start of the same second.
// That is a race. With the fix taken out it failed 4 times in 10.
//
// Then the same case made certain. The cursor is kept from moving, so replica A
// batches a first window and waits, with B paused. Once that window has run, B
// reads the same cursor. With the fix taken out B runs A's changes again.
test('one change starts one run while 2 replicas drain together', async ({ request }, info) => {
  test.setTimeout(300_000);
  await withSite(request, info, { ORDO_WORKER_TRIGGERS_DRAIN_TICK_MS: '20', ORDO_WORKER_TRIGGERS_BATCH_TICK_MS: '20' }, async site => {
    const ids = await edits(site, 200);
    await expect.poll(() => unstamped(site), { timeout: 60_000 }).toBe(0);
    await drained(site);
    // A change through each door after the burst, then several more ticks:
    // a late second run of an earlier change would have shown by then.
    for (const door of site.doors) ids.push(...await edits(site, 1, [door]));
    await drained(site);
    await ticks(site, 5);
    await drained(site);
    expect(await stamps(site)).toEqual(once(ids));

    const [, , b] = await hosts();
    let paused = false;
    let hold: Awaited<ReturnType<typeof holdUpdates>> | undefined;
    try {
      hold = await holdUpdates(site, '$logconsumers');
      process.kill(b, 'SIGSTOP');
      paused = true;
      const later = await edits(site, 20, [site.s.door]);
      ids.push(...later);
      await expect.poll(async () => (await hold!.waiting()).length, { message: 'replica A has batched and waits to move the cursor' }).toBe(1);
      await expect.poll(async () => ({ ran: later.length > await unstamped(site), queued: (await queued(site)).length }))
        .toEqual({ ran: true, queued: 0 });
      process.kill(b, 'SIGCONT');
      paused = false;
      await expect.poll(async () => (await hold!.waiting()).length, { message: 'replica B read the same cursor, and waits to move it' }).toBe(2);
      await expect.poll(async () => ({ unstamped: await unstamped(site), queued: (await queued(site)).length }))
        .toEqual({ unstamped: 0, queued: 0 });
    } finally {
      if (paused) process.kill(b, 'SIGCONT');
      await hold?.release();
    }
    await drained(site);
    await ticks(site, 5);
    await drained(site);
    expect(await stamps(site)).toEqual(once(ids));
    await healthy(site);
  });
});

// Before the fix, a batch was named by its listener and the second it opened.
// 2 batches opened in 1 second had 1 run key, and the second was dropped while
// the first run was queued. Both replicas' runners are first held on a run of
// another tenant, so the runs of the tested one stay queued, and each second
// with 2 batches is a loss on the old code. A second gets 2 batches when the
// replicas' drains fall at different moments in it: a drain tick of 700 ms
// moves them about, and edits are written 1 at a time until 3 such seconds are
// seen, for at most 15 s and 300 edits a round. The bound matters: a held run is an
// open serializable transaction, so Postgres keeps the predicate locks of
// every write made beside it, and enough of them end in "out of shared
// memory". The test asserts that it saw at least 1, so it cannot pass
// without having tried the case.
test('changes batched in the same second each get their run', async ({ request }, info) => {
  test.setTimeout(300_000);
  await withSite(request, info, { ORDO_WORKER_TRIGGERS_DRAIN_TICK_MS: '700', ORDO_WORKER_TRIGGERS_BATCH_TICK_MS: '20' }, async site => {
    const blockers = [await tenant(site), await tenant(site)];
    const ids: string[] = [];
    const held: [Site, string][] = [];
    let shared = 0;
    // The replicas' phases can stay close for a whole round, so a round that
    // saw no shared second is run again, at most twice.
    for (let round = 0; round < 3 && shared === 0; round++) {
      const holds: Awaited<ReturnType<typeof holdUpdates>>[] = [];
      try {
        for (const blocker of blockers) {
          const hold = await holdUpdates(blocker, 'pageEdits');
          holds.push(hold);
          held.push([blocker, (await edits(blocker, 1))[0]!]);
          await expect.poll(async () => (await hold.waiting()).length, { message: 'a runner is held' }).toBe(1);
        }
        const until = Date.now() + 15_000;
        const from = ids.length;
        while (shared < 3 && ids.length < from + 300 && Date.now() < until) {
          ids.push(...await edits(site, 1, [site.doors[ids.length % 2]!]));
          const seconds = (await queued(site)).map(([key]) => /-(\d{10})-[0-9a-f-]{36}:/.exec(key!)?.[1] ?? key!);
          shared = seconds.length - new Set(seconds).size;
        }
      } finally {
        for (const hold of holds) await hold.release();
      }
      await drained(site);
      for (const blocker of blockers) await drained(blocker);
    }
    info.annotations.push({ type: 'same-second', description: `${ids.length} edits, ${shared} batches shared their second` });
    console.log(`same-second: ${ids.length} edits, ${shared} batches shared their second`);
    expect(await stamps(site)).toEqual(once(ids));
    expect(shared, 'no 2 batches opened in the same second, so the case was not tried').toBeGreaterThan(0);
    for (const blocker of blockers) {
      expect(await stamps(blocker)).toEqual(once(held.filter(([of]) => of === blocker).map(([, id]) => id)));
    }
    await healthy(site);
  });
});

// Before leases, a run claimed by a replica that then stopped was never tried
// again. The second replica is paused while the change is made, so the first
// one holds the run, then is killed inside the run's write.
test('a run held by a replica that is killed is finished by the other, once', async ({ request }, info) => {
  test.setTimeout(300_000);
  await withSite(request, info, { ORDO_TRIGGERS_LEASE_SECS: '15' }, async site => {
    const [first, a, b] = await hosts();
    let restarted: ReturnType<typeof spawn> | undefined;
    let ended: Promise<void> | undefined;
    let paused = false;
    let hold: Awaited<ReturnType<typeof holdUpdates>> | undefined;
    try {
      hold = await holdUpdates(site, 'pageEdits');
      process.kill(b, 'SIGSTOP');
      paused = true;
      const ids = await edits(site, 1, [site.s.door]);
      await expect.poll(async () => (await hold!.waiting()).length, { message: 'replica A is inside the run\'s write' }).toBe(1);
      const [[runKey, claimant, attempts]] = await queued(site) as [[string, string, string]];
      expect(claimant).toBeTruthy();
      expect(attempts).toBe('1');
      const [session] = await hold.waiting();

      process.kill(a, 'SIGKILL');
      await expect.poll(() => request.get(`${site.s.door}/health/live`, { timeout: 2000 }).then(() => 'up', () => 'down')).toBe('down');
      // The killed replica's session would end by itself once the lock is free.
      await sql(`SELECT pg_terminate_backend(${Number(session)})`, undefined, site.s);
      await expect.poll(async () => (await hold!.waiting()).length).toBe(0);
      expect(await stamps(site)).toEqual({ [ids[0]!]: 0 });
      process.kill(b, 'SIGCONT');
      paused = false;

      // The other replica takes the run when its lease ends, as attempt 2.
      await expect.poll(async () => {
        const [run] = await queued(site);
        return run && { key: run[0], attempt: run[2], other: run[1] !== claimant };
      }, { timeout: 25_000, message: 'replica B claims the run after the lease' }).toEqual({ key: runKey, attempt: '2', other: true });
      await expect.poll(async () => (await hold!.waiting()).length).toBe(1);
      await hold.release();
      hold = undefined;
      await expect.poll(() => stamps(site)).toEqual(once(ids));

      const hostEnv = JSON.parse(await readFile(`${isolated}/host-env.json`, 'utf8')) as Record<string, string>;
      const shown = await exec(site.s.ordo, ['triggers', 'show', '--space', site.space, '--run', runKey], { env: { ...process.env, ...hostEnv } });
      expect(shown.stdout).toContain('COMMITTED');
      expect(shown.stdout).toContain('stampPageEdits@');

      // The killed replica comes back and does not run the change again.
      const fd = openSync(`${isolated}/door-a-restarted.log`, 'w');
      restarted = spawn(process.env['ORDO_HOST_BIN'] ?? fileURLToPath(new URL('../../../../../target/debug/ordo-host', import.meta.url)), [], {
        stdio: ['ignore', fd, fd],
        env: { ...process.env, ...hostEnv, ORDO_HOST_ADDR: new URL(site.s.door).host.replace('localhost', '127.0.0.1'), ORDO_REPLICA_ID: 'marketing-a' },
      });
      closeSync(fd);
      ended = new Promise<void>(resolve => restarted!.once('exit', () => resolve()));
      await expect.poll(() => request.get(`${site.s.door}/health/ready`, { timeout: 2000 }).then(r => r.status(), () => 0), { timeout: 60_000 }).toBe(200);
      for (const door of site.doors) ids.push(...await edits(site, 1, [door]));
      await drained(site);
      await ticks(site, 5);
      await drained(site);
      expect(await stamps(site)).toEqual(once(ids));
      await healthy(site);
    } finally {
      if (paused) process.kill(b, 'SIGCONT');
      await hold?.release();
      if (restarted) {
        restarted.kill('SIGTERM');
        await ended;
        const log = await readFile(`${isolated}/door-a-restarted.log`).catch(() => undefined);
        if (log) await info.attach('isolated-door-a-restarted', { body: log, contentType: 'text/plain' });
      }
      // A killed host writes no coverage profile, so it is not listed for one.
      await writeFile(`${isolated}/host-pids`, [first, b, ...(restarted?.pid ? [restarted.pid] : [])].join('\n') + '\n');
    }
  });
});

// Before the fix, a listener of a pruned log skipped entries or read old ones
// again. The horizon is set to its floor, 60 s, so this test waits that long
// for its own edits to age past it, then prunes them away.
test('after a prune, a change runs once and nothing is run again', async ({ request }, info) => {
  test.setTimeout(300_000);
  const env = { ORDO_LOG_UNDO_HORIZON_SECS: '60', ORDO_CHECKPOINT_KEY: '3'.repeat(64), ORDO_CHECKPOINT_KEY_ID: 'e2e' };
  await withSite(request, info, env, async site => {
    const hostEnv = JSON.parse(await readFile(`${isolated}/host-env.json`, 'utf8')) as Record<string, string>;
    const ordo = async (...args: string[]) => (await exec(site.s.ordo, args, { env: { ...process.env, ...hostEnv }, timeout: 240_000 })).stdout;
    const ids = await edits(site, 20);
    await expect.poll(() => unstamped(site), { timeout: 60_000 }).toBe(0);
    await drained(site);

    const signed = await ordo('checkpoint', '--space', site.space, '--db', site.space, '--control-db', site.s.pg.db);
    const upto = Number(/checkpoint upto (\d+)/.exec(signed)![1]);
    const publicKey = /publish this to receivers: ([0-9a-f]{64})/.exec(signed)![1]!;
    // A prune never removes the last entry, so the log goes on past the checkpoint.
    ids.push(...await edits(site, 2));
    await expect.poll(() => unstamped(site), { timeout: 60_000 }).toBe(0);
    await drained(site);
    const prune = ['prune', '--space', site.space, '--db', site.space, '--key-id', 'e2e', '--public-key', publicKey];
    await expect.poll(async () => Number(/horizon at position (\d+)/.exec(await ordo(...prune, '--dry-run'))![1]), {
      timeout: 90_000, intervals: [2000], message: 'the checkpointed entries pass the 60 s horizon',
    }).toBeGreaterThanOrEqual(upto);
    const pruned = await ordo(...prune);
    expect(pruned).toContain('undoHorizon 60s');
    expect(Number(/PRUNED\s+(\d+) entr/.exec(pruned)?.[1]), pruned).toBeGreaterThan(0);
    const [[lowest]] = await sql('SELECT coalesce(min("idx"), -1) FROM "$commandlog"', site.space, site.s) as [[string]];
    expect(Number(lowest), 'the oldest entries are gone').not.toBe(0);

    // A new version with a second change routine on the same rows.
    // Not under the example's folder: the next stack applies that folder with
    // everything in it, and would read this program too.
    const folder = await mkdtemp(join(tmpdir(), 'ordo-runs-program-'));
    const source = await readFile(site.s.program, 'utf8');
    const changed = source.replace(/(\n {2}stamps: int = 0\n)/, '$1  echoes: int = 0\n');
    expect(changed).not.toBe(source);
    try {
      await writeFile(join(folder, 'site.ordo'), `${changed}
routine echoPageEdits in marketing {
  trigger when marketing.pageEdits.created
  run:
    set pageEdits(echoes >= 0) { echoes: echoes + 1 }
}
`);
      await cp(join(dirname(site.s.program), 'fn'), join(folder, 'fn'), { recursive: true });
      // By default tenants move to a new version a few at a time; move all at once.
      await rows(await site.request.post(`${site.s.door}/op/std.deployment.setVersionSetting`, {
        headers: { ...site.admin, 'Idempotency-Key': randomUUID() },
        data: { setting: 'rollout.strategy', value: 'all', reason: 'e2e: every tenant takes the new version now' },
      }));
      await ordo('apply', folder, '--bump', '--direct', '--as', 'marketing-e2e', '--wait-secs', '200');
    } finally {
      await rm(folder, { recursive: true, force: true });
    }
    const echo = 'echoPageEdits:marketing.pageEdits.created';
    await expect.poll(async () => (await sql(
      `SELECT "position" FROM "$logconsumers" WHERE "consumer" = '${echo}'`, site.space, site.s)).length,
    { timeout: 60_000, message: 'the new listener is registered' }).toBe(1);

    const [after] = await edits(site, 1);
    const trail = async () => Object.fromEntries((await sql('SELECT "id", "stamps", "echoes" FROM "pageEdits"', site.space, site.s))
      .map(([id, stamped, echoed]) => [id!, [Number(stamped), Number(echoed)]]));
    // The new routine runs for the new change only; the old one not again.
    const expected = Object.fromEntries([...ids.map(id => [id, [1, 0]]), [after!, [1, 1]]]);
    await expect.poll(trail, { timeout: 60_000 }).toEqual(expected);
    await drained(site);
    await ticks(site, 5);
    await drained(site);
    expect(await trail()).toEqual(expected);
    await healthy(site);
  });
});
