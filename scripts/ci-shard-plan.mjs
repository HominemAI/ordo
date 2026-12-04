#!/usr/bin/env node
// Split ordo-host's integration tests over the `host` shards, and the
// other crates' tests over the `rest` shards, by measured time (owner asks
// 2026-12-02). `--partition slice` took every 4th test: on 2026-12-01 host
// shard 1 ran 598s and shard 3 299s, because a few long tests fell on one
// shard.
//
//   cargo nextest list ... --message-format json | node scripts/ci-shard-plan.mjs plan K N
//       prints the nextest filterset of shard K of N (1-based)
//   node scripts/ci-shard-plan.mjs files K N <test file name>...
//       prints the ordo-host test files of shard K of N, one per line
//   node scripts/ci-shard-plan.mjs refresh <run-id> [<run-id>...]
//       rewrites .config/ci-host-timings.json from the `test (host K N)`
//       and `test (rest ...)` logs of those CI runs (`gh` must be signed in)
//
// The plan: every test the shard's filter matches and does not ignore,
// longest first, each onto the shard with the least time so far (ties go
// to the lowest shard, then by name). A test with no timing counts as the
// median. Every shard computes the same plan from the same list, so each
// test runs on exactly one.
//
// A test that sends a sample unless the release path asks for all of it
// (refine_audit, ORDO_REFINE_AUDIT_FULL) is listed under `sampled` with the
// share it runs: its time is divided by that unless ORDO_REFINE_AUDIT_FULL=1.
// A refresh keeps the larger of its old and new time, since a run that sent
// a sample measured the sample.
//
// Refresh after a run of the whole suite (a pull request to main, nightly
// or `ci: full`), when the shards' times drift apart. A run that narrowed
// the suite measures only part of it; refresh merges into the old file, so
// tests it did not run keep their old time.

import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const TIMINGS = join(dirname(fileURLToPath(import.meta.url)), '..', '.config', 'ci-host-timings.json');

/** [{ binary, test }] from `cargo nextest list --message-format json`. */
export function listed(json) {
  const out = [];
  for (const [binary, suite] of Object.entries(json['rust-suites'] ?? {})) {
    for (const [test, t] of Object.entries(suite.testcases ?? {})) {
      if (t['filter-match']?.status === 'matches' && !t.ignored) out.push({ binary, test });
    }
  }
  return out;
}

/**
 * Seconds a test costs beyond its own measured time: nextest starts a
 * process per test. Measured 2026-12-04 on the `rest` shards, planned at
 * 785 s of test time each: the one with 1,424 tests ran 364 s, the one
 * with 519 ran 224 s, on 4 threads. That is about 0.6 s per test that the
 * timings do not show. Without it, a shard of many short tests runs long.
 */
export const PER_TEST_OVERHEAD = 0.5;

/** Shard index (0-based) for each test, longest first onto the least loaded. */
export function plan(tests, timings, n) {
  const known = tests.map((t) => timings[`${t.binary} ${t.test}`]).filter((x) => typeof x === 'number').sort((a, b) => a - b);
  const median = known.length ? known[Math.floor(known.length / 2)] : 1;
  const time = (t) => (timings[`${t.binary} ${t.test}`] ?? median) + PER_TEST_OVERHEAD;
  const order = [...tests].sort((a, b) => time(b) - time(a) || `${a.binary} ${a.test}`.localeCompare(`${b.binary} ${b.test}`));
  const load = Array(n).fill(0);
  const shards = Array.from({ length: n }, () => []);
  for (const t of order) {
    let k = 0;
    for (let i = 1; i < n; i++) if (load[i] < load[k]) k = i;
    load[k] += time(t);
    shards[k].push(t);
  }
  return { shards, load };
}

/**
 * Shard index (0-based) for each test FILE of a package: a file's time is
 * the sum of its tests' times, longest file first onto the least loaded.
 * A file with no timing counts as the median file. Splitting by file lets
 * a shard build only the files it runs: split by test, every shard built
 * all 200 of ordo-host's test programs and ran a quarter of the tests
 * (3m19s of each shard's 9m38s, 2026-12-04).
 */
export function planFiles(files, timings, n, pkg = 'ordo-host') {
  const total = new Map();
  for (const [key, secs] of Object.entries(timings)) {
    if (typeof secs !== 'number') continue;
    const binary = key.slice(0, key.indexOf(' '));
    if (binary.startsWith(`${pkg}::`)) total.set(binary.slice(pkg.length + 2), (total.get(binary.slice(pkg.length + 2)) ?? 0) + secs + PER_TEST_OVERHEAD);
  }
  const known = files.map((f) => total.get(f)).filter((x) => typeof x === 'number').sort((a, b) => a - b);
  const median = known.length ? known[Math.floor(known.length / 2)] : 1;
  const time = (f) => total.get(f) ?? median;
  const order = [...new Set(files)].sort((a, b) => time(b) - time(a) || a.localeCompare(b));
  const load = Array(n).fill(0);
  const shards = Array.from({ length: n }, () => []);
  for (const f of order) {
    let k = 0;
    for (let i = 1; i < n; i++) if (load[i] < load[k]) k = i;
    load[k] += time(f);
    shards[k].push(f);
  }
  return { shards: shards.map((s) => s.sort()), load };
}

/**
 * The test files of `pkg` that a change's filter (ORDO_CI_FILTER, built by
 * scripts/ci-affected.mjs `testFilter` and `withoutE2eTier`) can reach.
 * The plan is made over these alone: planned over every file, a pull
 * request's shards came out at 630 to 1,274 s of test time, because the
 * whole-app files a pull request leaves out (notes_app is 290 s) were
 * counted on the shard that would have run them (2026-12-04).
 *
 * It reads the shapes ci-affected writes: parts joined by ` | `, each
 * `package(c)`, `(package(c) & ...)` or `binary_id(c::file)`, with an
 * optional `not (binary_id(..) | ..)`. Any other shape reaches every
 * file, which costs a build and never drops a test.
 */
export function reachedFiles(files, filter, pkg = 'ordo-host') {
  let f = (filter ?? '').trim();
  if (f === '') return [...files];
  if (f === 'none()') return [];
  const ids = (text) => [...text.matchAll(/binary_id\(([^:()]+)::([^()]+)\)/g)].filter((m) => m[1] === pkg).map((m) => m[2]);
  const only = (text) => /^\s*binary_id\([^()]+\)(\s*\|\s*binary_id\([^()]+\))*\s*$/.test(text);
  let off = [];
  const not = f.match(/^(?:\((.*)\) & )?not \(([^]*)\)$/);
  if (not) {
    if (!only(not[2])) return [...files];
    off = ids(not[2]);
    f = (not[1] ?? '').trim();
  }
  let kept = [...files];
  if (f !== '') {
    // `(kind(lib) | kind(bin))` holds a ` | ` of its own: name it before the split.
    const parts = f.replaceAll('(kind(lib) | kind(bin))', 'UNIT').split(' | ');
    const known = (p) => /^package\([^()]+\)$/.test(p) || /^\(package\([^()]+\) & (kind\(test\)|UNIT)\)$/.test(p) || /^binary_id\([^()]+\)$/.test(p);
    if (!parts.every(known)) return [...files];
    const whole = parts.some((p) => p === `package(${pkg})` || p === `(package(${pkg}) & kind(test))`);
    if (!whole) {
      const named = new Set(ids(f));
      kept = kept.filter((x) => named.has(x));
    }
  }
  const out = new Set(off);
  return kept.filter((x) => !out.has(x));
}

/** A nextest filterset for these tests: whole binaries where it can. */
export function filterset(mine, all) {
  if (mine.length === 0) return 'none()';
  const per = (list) => list.reduce((m, t) => m.set(t.binary, (m.get(t.binary) ?? 0) + 1), new Map());
  const total = per(all);
  const have = per(mine);
  const parts = [];
  for (const [binary, count] of [...have].sort(([a], [b]) => a.localeCompare(b))) {
    if (count === total.get(binary)) parts.push(`binary_id(${binary})`);
    else {
      const names = mine.filter((t) => t.binary === binary).map((t) => `test(=${t.test})`).sort();
      parts.push(`(binary_id(${binary}) & (${names.join(' | ')}))`);
    }
  }
  return parts.join(' | ');
}

/** { "binary test": seconds } from nextest's PASS/FAIL lines in a log. */
export function parseLog(text) {
  const out = {};
  for (const raw of text.split('\n')) {
    const line = raw.replace(/\x1b\[[0-9;]*m/g, '');
    const m = line.match(/\s(PASS|FAIL)\s+\[\s*([\d.]+)s\]\s+(?:\(\s*\d+\/\s*\d+\)\s+)?(\S+)\s+(\S+)\s*$/);
    if (m) out[`${m[3]} ${m[4]}`] = Math.round(Number(m[2]) * 10) / 10;
  }
  return out;
}

function refresh(runs) {
  let old = {};
  let sampled = {};
  try {
    const prev = JSON.parse(readFileSync(TIMINGS, 'utf8'));
    old = prev.seconds ?? {};
    sampled = prev.sampled ?? {};
  } catch {
    // a first refresh
  }
  const seconds = { ...old };
  let n = 0;
  for (const run of runs) {
    const jobs = JSON.parse(execFileSync('gh', ['run', 'view', run, '--json', 'jobs'], { encoding: 'utf8' })).jobs;
    for (const job of jobs.filter((j) => /^test \((host \d+ \d+|rest( \d+)?)\)$/.test(j.name))) {
      const repo = execFileSync('gh', ['repo', 'view', '--json', 'nameWithOwner', '-q', '.nameWithOwner'], { encoding: 'utf8' }).trim();
      const log = execFileSync('gh', ['api', `repos/${repo}/actions/jobs/${job.databaseId}/logs`], { encoding: 'utf8', maxBuffer: 256 << 20 });
      const got = parseLog(log);
      for (const key of Object.keys(sampled)) {
        if (key in got && typeof seconds[key] === 'number') got[key] = Math.max(got[key], seconds[key]);
      }
      Object.assign(seconds, got);
      n += Object.keys(got).length;
    }
  }
  const sorted = Object.fromEntries(Object.entries(seconds).sort(([a], [b]) => a.localeCompare(b)));
  const file = {
    about: 'Seconds per test of the host and rest shards, from CI logs. scripts/ci-shard-plan.mjs splits those shards by these. Refresh: node scripts/ci-shard-plan.mjs refresh <run-id>.',
    runs: runs.map(String),
    sampled,
    seconds: sorted,
  };
  writeFileSync(TIMINGS, JSON.stringify(file, null, 1) + '\n');
  console.log(`${n} timings read from ${runs.length} run(s); ${Object.keys(sorted).length} in ${TIMINGS}.`);
}

function main(argv) {
  const [mode, ...rest] = argv;
  const readTimings = () => {
    let timings = {};
    try {
      const file = JSON.parse(readFileSync(TIMINGS, 'utf8'));
      timings = { ...(file.seconds ?? {}) };
      if (process.env.ORDO_REFINE_AUDIT_FULL !== '1') {
        for (const [key, divisor] of Object.entries(file.sampled ?? {})) {
          if (typeof timings[key] === 'number') timings[key] /= divisor;
        }
      }
    } catch {
      // no timings: every test counts the same
    }
    return timings;
  };
  if (mode === 'files') {
    // files K N <file>...: the test files of shard K of N, one per line.
    const k = Number(rest[0]);
    const n = Number(rest[1]);
    const files = rest.slice(2);
    if (!(n >= 1 && k >= 1 && k <= n) || !files.length) throw new Error('usage: ci-shard-plan.mjs files K N <test file name>...');
    const reached = reachedFiles(files, process.env.ORDO_CI_FILTER);
    const { shards, load } = planFiles(reached, readTimings(), n);
    console.error(`shard ${k}/${n}: ${shards[k - 1].length} of the ${reached.length} test files this change reaches (${files.length} in all), about ${Math.round(load[k - 1])}s of test time (shards: ${load.map((x) => Math.round(x)).join(', ')}s)`);
    console.log(shards[k - 1].join('\n'));
  } else if (mode === 'plan') {
    const k = Number(rest[0]);
    const n = Number(rest[1]);
    if (!(n >= 1 && k >= 1 && k <= n)) throw new Error('usage: ci-shard-plan.mjs plan K N < nextest-list.json');
    const tests = listed(JSON.parse(readFileSync(0, 'utf8')));
    const timings = readTimings();
    const { shards, load } = plan(tests, timings, n);
    console.error(`shard ${k}/${n}: ${shards[k - 1].length} of ${tests.length} tests, about ${Math.round(load[k - 1])}s of test time (shards: ${load.map((x) => Math.round(x)).join(', ')}s)`);
    console.log(filterset(shards[k - 1], tests));
  } else if (mode === 'refresh') {
    if (!rest.length) throw new Error('usage: ci-shard-plan.mjs refresh <run-id> [<run-id>...]');
    refresh(rest);
  } else throw new Error('usage: ci-shard-plan.mjs plan K N | files K N <file>... | refresh <run-id>...');
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    main(process.argv.slice(2));
  } catch (e) {
    console.error(e.message);
    process.exit(1);
  }
}
