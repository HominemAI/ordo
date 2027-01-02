#!/usr/bin/env node
// Which CI jobs a change reaches (owner rulings 2026-11-01, 2026-12-02 and
// 2026-12-05).
//
// A pull request into `bleeding` runs only what its change reaches. A push
// to `bleeding` runs the whole Rust suite, and the other suites by reach
// (the tiers below). A pull request to `main`, the nightly run on `main`
// and a manual run run everything. So does a push or pull request whose
// commits carry the trailer line `ci: full`.
//
//   node scripts/ci-affected.mjs                  in CI (reads the env below)
//   node scripts/ci-affected.mjs --files list.txt one changed path per line
//   node scripts/ci-affected.mjs --diff <base>    diff <base> against HEAD
//
// CI env: EVENT (github.event_name), BEFORE (github.event.before), AFTER
// (github.sha), BASE_REF (github.base_ref, a pull request's base branch) and
// PR_BASE (github.event.pull_request.base.sha). A local run reports the tier
// of EVENT and BASE_REF when they are set. Writes its answer to $GITHUB_OUTPUT when that is set, and
// prints it either way.
//
// How a path is read:
//
// 1. Cargo.lock, the root Cargo.toml, rust-toolchain, .github/, .cargo/
//    config, .config/nextest.toml, .config/ci-test-map.json, docker/,
//    scripts/ci-*, scripts/dep-graph/ and any path it does not know: run
//    everything.
// 2. A path in a workspace crate (from `cargo metadata`): that crate's
//    tests. Outside tests/, benches/, examples/ and e2e/ it is the crate's
//    code, so every crate that depends on it runs too, transitively.
// 3. clients/<pkg>/ and examples/<app>/: that package's job, and the e2e
//    suites and examples that import it.
// 4. Docs (docs/, *.md and other inert files): nothing, unless a crate
//    reads that file.
// 5. Every path: a crate whose sources name it in a string literal reads
//    it (`include_str!`, a fixture path), so that crate's tests run. Found
//    with `git grep` on each prefix of the path of 2 or more parts.
//
// Test in proportion to the change (owner ruling 2026-11-02, board task
// `test-in-proportion-to-the-change` asks 1 and 2):
//
// 6. A test file under crates/<X>/tests/ that is a test target (from
//    `cargo metadata`) runs only that test binary. Another file there (a
//    helper such as tests/fixture/ or tests/mail_support/) runs the test
//    binaries whose source names it; when none does, all of X's test
//    binaries. Either way, X's unit and doc tests do not run.
// 7. A file under crates/ordo-host/src/ runs the ordo-host test binaries
//    .config/ci-test-map.json lists for it, plus ordo-host's unit and doc
//    tests. A file mapped to "all", or not in the map, runs every one.
//    Crates that depend on ordo-host run whole, as in rule 2.
//
// The narrowing goes out as `test_filter`, a nextest filterset that
// scripts/ci-test-shard.sh joins to each tier's own. Empty means every
// test.
//
// When unsure it runs. The pull request to `main` runs everything anyway.
//
// The load and stress tests (`perf`, owner ruling 2026-11-02, board task
// `time-sensitive-tests-fail-when-other-tests` ask 1) run on a pull
// request to `main`, the nightly run, a manual run and a push or pull
// request carrying `ci: full`. A run that covers everything because of the
// paths it changed (rule 1) does not run them.
//
// The tiers (owner rulings 2026-12-02). A unit of work goes through without
// e2e; e2e is found on `bleeding` after the merge and fixed forward.
//
// - A pull request into `bleeding`: what the branch reaches, diffed against
//   its merge-base with the base branch. No perf, no e2e (`e2e=none`), and
//   none of the ordo-host tests that boot a whole example app (`e2e_tier`
//   in .config/ci-test-map.json: left out of test_filter).
// - A push to `bleeding` (2026-12-05): the whole Rust suite on the merged
//   result. Every crate, every ordo-host test program (no `test_filter`),
//   the upgrade and authz jobs (pushNet). A narrowed push run that a newer
//   push cancelled left its change untested after the merge: on 2026-12-04,
//   160 of 289 pushes. The rest goes by reach as before: no perf, clients
//   and examples by reach, and of the e2e suites only the notes evolution
//   path (upgrade, v2, evolve, v3), when the push reaches the notes e2e
//   (`e2e=evolution`), and the federation e2e when the push touches peers
//   (PEER_PATHS, 2026-12-07), and the marketing site's routine-run tests
//   (`marketing_runs_e2e`) when the push reaches that suite.
// - A pull request into `main`, nightly, a manual run: everything, perf and
//   every e2e suite (`e2e=full`).
// - `ci: full` in any commit of a push or pull request: everything.
//
// Pushes to `bleeding` that change only PUSH_PATHS_IGNORE start no workflow
// at all (each workflow's `paths-ignore`), so they never cancel a code run.
// The next push that does run diffs back over them (pushBase).

import { execFileSync, spawnSync } from 'node:child_process';
import { appendFileSync, readdirSync, readFileSync } from 'node:fs';
import { fileURLToPath, pathToFileURL } from 'node:url';

export const CLIENT_JOBS = ['ordo-sdk', 'ordo-cdk', 'ordo-react'];
export const EXAMPLE_JOBS = ['notes', 'notes-v2', 'note-viewer', 'teamspace', 'shopfront'];

// What each e2e suite builds (its `cargo build -p` line).
// The notes e2e runs the identity service too: its developer signs in with
// `ordo login` (tests/evolve).
const NOTES_E2E_BUILDS = ['ordo-host', 'ordo-cli', 'ordo-identity-service'];
const CONSOLE_E2E_BUILDS = ['ordo-console', 'ordo-cli', 'ordo-identity-service', 'ordo-supervisor'];
const IDENTITY_E2E_BUILDS = ['ordo-identity-service'];
// The federation e2e (examples/note-viewer/e2e): two doors, the CLI, and the
// identity service they both sign in through.
const FEDERATION_E2E_BUILDS = ['ordo-host', 'ordo-cli', 'ordo-identity-service'];
// A change that touches peers: the ordo-peer crate, any crate file with
// `peer` in its path, and note_viewer. A push to `bleeding` that changes one
// runs the federation e2e (owner, 2026-12-07,
// `federation-e2e-cannot-start-since-g8`): PR 189 broke that suite and the
// push after its merge passed without running it.
// The named files hold what a peer call runs through without `peer` in
// their path: the door's decision for a call made for a person, the ops a
// person is granted, the seats list, and the identity service's exchange.
// PR 195 changed `engine.rs` alone and its merge ran no federation e2e
// (2026-12-08).
const PEER_PATHS = [
  /^crates\/.*peer/i,
  /^crates\/.*federation/i,
  /^crates\/.*grantee_grants/,
  /^examples\/note-viewer\//,
  /^crates\/ordo-host\/src\/(access|engine|person_seats)\.rs$/,
  /^crates\/ordo-host\/tests\/my_tenants\.rs$/,
  /^crates\/ordo-identity\/src\/access\.rs$/,
  /^crates\/ordo-identity-service\/src\/exchange\.rs$/,
];
/** Whether these paths touch peers. */
export const touchesPeers = (files) => files.some((f) => PEER_PATHS.some((r) => r.test(f)));
// scripts/upgrade-continuity.sh builds these and runs an ordo-host test.
const UPGRADE_BUILDS = ['ordo-host', 'ordo-cli'];

const RUN_EVERYTHING = [
  /^Cargo\.lock$/,
  /^Cargo\.toml$/,
  /^rust-toolchain/,
  /^\.github\//,
  /^\.cargo\/config/,
  // Which tests take turns under cargo-nextest.
  /^\.config\/nextest\.toml$/,
  // Which ordo-host tests each of its source files reaches (rule 7).
  /^\.config\/ci-test-map\.json$/,
  // How the host shards split ordo-host's tests (scripts/ci-shard-plan.mjs).
  /^\.config\/ci-host-timings\.json$/,
  /^docker\//,
  /^scripts\/ci-/,
  // The dependency graph tool and its cycle ratchet (scripts/dep-graph/check.sh).
  /^scripts\/dep-graph\//,
  // The Postgres the suites and e2e stacks start when CI gives none.
  /^scripts\/conformance-pg\.sh$/,
];

// Paths that run nothing of their own. A crate that reads one still runs
// (rule 5).
const INERT = [
  /^docs\//,
  /^review\//,
  /^security\//,
  /^site-animations\//,
  /^editors\//,
  /^bench\//,
  /^\.claude\//,
  /\.md$/,
  /^(LICENSE[^/]*|NOTICE|\.gitignore|clean-build-artifacts\.sh)$/,
  /^scripts\/(board(_test)?\.py|board-agrees\.mjs|pre-push\.sh|ai-guide\.sh|watch-ci\.sh|clean-test-clusters\.sh|reap-test-dbs\.sh|stress-store-pool\.sh|two-instances\.sh|guard-index-bench\.sh|make-secrets-test\.sh|make-secrets\.sh|check-sql-corpus\.py|check-sql-corpus-probes\.txt|build-fn-engine\.sh|build-wasm\.sh)$/,
  /^scripts\/rehearse\//,
];

const TEST_DIRS = /^(tests|benches|examples|e2e)\//;

// The paths a push to `bleeding` may change and start no workflow: every
// workflow that runs on such a push lists exactly these under
// `push: paths-ignore:` (ci-affected.test.mjs checks it). Each is inert
// above; board commits touch nothing else.
export const PUSH_PATHS_IGNORE = [
  'docs/**',
  'review/**',
  'security/**',
  'site-animations/**',
  '.claude/**',
  '*.md',
  'scripts/board.py',
  'scripts/board-agrees.mjs',
];

/** A GitHub `paths` glob as a regular expression: `**` any depth, `*` one part. */
export function globRegex(glob) {
  const s = glob
    .split('**')
    .map((part) => part.split('*').map((x) => x.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('[^/]*'))
    .join('.*');
  return new RegExp(`^${s}$`);
}
const IGNORED_ON_PUSH = PUSH_PATHS_IGNORE.map(globRegex);
/** Whether a push of these paths alone starts no workflow. */
export const pushIgnores = (files) => files.length > 0 && files.every((f) => IGNORED_ON_PUSH.some((r) => r.test(f)));

// The e2e tiers. `full`: every suite. `evolution`: the notes e2e's
// evolution path alone. `none`: no e2e suite.
const E2E_FLAGS = ['notesE2e', 'consoleE2e', 'identityE2e', 'federationE2e', 'marketingSiteE2e', 'teamspaceE2e', 'shopfrontE2e'];
export const E2E_NOTE = {
  none: 'No e2e on a pull request into bleeding (owner ruling 2026-12-02), and none of the whole-app ordo-host tests (e2e_tier in .config/ci-test-map.json). The push to bleeding runs the notes evolution path and the whole-app tests it reaches; the pull request to main and the nightly run every e2e suite.',
  evolution: 'A push to bleeding runs the notes evolution path (upgrade, v2, evolve, v3) when the push reaches it (owner ruling 2026-12-02), and the federation e2e when the push touches peers (owner, 2026-12-07), and the marketing site\'s routine-run tests when it reaches that suite. Every e2e suite runs on the pull request to main and nightly.',
  full: '',
};

/** The e2e tier for a run: event, the pull request's base branch, `ci: full`. */
export function e2eTier({ event, baseRef, ciFull }) {
  if (ciFull) return 'full';
  if (event === 'pull_request' && baseRef === 'bleeding') return 'none';
  if (event === 'push') return 'evolution';
  return 'full';
}

/**
 * The answer for a run that covers everything. `perf`: the load and stress
 * tests run too, which only a pull request, nightly, manual or `ci: full`
 * run asks for.
 */
export function everything(reason, packages, { perf = false } = {}) {
  return {
    full: true,
    perf,
    reason,
    crates: new Set(packages.map((p) => p.name)),
    clients: new Set(CLIENT_JOBS),
    examples: new Set(EXAMPLE_JOBS),
    upgrade: true,
    generated: true,
    audit: true,
    notesE2e: true,
    authz: true,
    consoleE2e: true,
    identityE2e: true,
    federationE2e: true,
    marketingSiteE2e: true,
    teamspaceE2e: true,
    shopfrontE2e: true,
  };
}

/** The crate a path belongs to: the longest package dir that holds it. */
function owner(path, packages) {
  let best = null;
  for (const p of packages) {
    if (path.startsWith(p.dir + '/') && (!best || p.dir.length > best.dir.length)) best = p;
  }
  return best;
}

export const HOST = 'ordo-host';
const HOST_SRC = /^crates\/ordo-host\/src\/.+\.rs$/;
const word = (k) => new RegExp(`\\b${k.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}\\b`);

/**
 * The test binaries of crate `p` that a changed file under its tests/ can
 * reach (rule 6), or null for all of them.
 *
 * p.tests: [{ name, path }], its test targets, path relative to p.dir.
 * io.read(path): a file's text, or null. io.list(dir): the .rs files under
 * a directory, relative to the repository root.
 */
export function testBinaries(p, rest, io) {
  const roots = p.tests ?? [];
  const root = roots.find((t) => t.path === rest);
  const stem = rest.split('/')[1].replace(/\.rs$/, '');
  const text = (t) => io.read(`${p.dir}/${t.path}`);
  if (root) {
    // A root another root pulls in with #[path = "..."] reaches that one too.
    const out = new Set([root.name]);
    for (const t of roots) {
      const s = text(t);
      if (s === null) return null;
      if (t !== root && s.includes(`${stem}.rs"`)) out.add(t.name);
    }
    return [...out].sort();
  }
  // A helper: named by its first part under tests/, a directory or a file.
  // A helper that names it (authz_support names mail_support) passes it on.
  const rootPaths = new Set(roots.map((t) => `${p.dir}/${t.path}`));
  const helpers = io.list(`${p.dir}/tests`).filter((f) => !rootPaths.has(f));
  const keyOf = (f) => f.slice(p.dir.length + 'tests/'.length + 1).split('/')[0].replace(/\.rs$/, '');
  const keys = new Set([stem]);
  for (let grew = true; grew; ) {
    grew = false;
    for (const h of helpers) {
      const k = keyOf(h);
      if (keys.has(k)) continue;
      const s = io.read(h);
      if (s !== null && [...keys].some((x) => word(x).test(s))) {
        keys.add(k);
        grew = true;
      }
    }
  }
  const out = [];
  for (const t of roots) {
    const s = text(t);
    if (s === null) return null;
    if ([...keys].some((x) => word(x).test(s))) out.push(t.name);
  }
  return out.length ? out.sort() : null;
}

/**
 * What is wrong with the ordo-host test map, as messages that say how to
 * fix it. srcFiles: every crates/ordo-host/src/**.rs; binaries: every
 * ordo-host test binary.
 */
export function checkMap(map, srcFiles, binaries) {
  const problems = [];
  const files = map?.files;
  if (!files || typeof files !== 'object') {
    return ['.config/ci-test-map.json has no "files" object. Restore it from git.'];
  }
  const bins = new Set(binaries);
  const tier = map.e2e_tier ?? [];
  if (!Array.isArray(tier)) problems.push('.config/ci-test-map.json: "e2e_tier" must be a list of ordo-host test binaries.');
  else {
    for (const b of tier) {
      if (!bins.has(b)) {
        problems.push(
          `.config/ci-test-map.json: e2e_tier names test binary ${b}, which does not exist ` +
            `(no crates/ordo-host/tests/${b}.rs). Fix the name or remove it.`,
        );
      }
    }
  }
  for (const f of srcFiles) {
    if (!(f in files)) {
      problems.push(
        `${f} is not in .config/ci-test-map.json. Add "${f}": "all" under "files", ` +
          'or the list of ordo-host test binaries it reaches. "all" is always safe.',
      );
    }
  }
  const src = new Set(srcFiles);
  for (const [f, v] of Object.entries(files)) {
    if (!src.has(f)) {
      problems.push(`.config/ci-test-map.json names ${f}, which does not exist. Remove it, or rename it to the file's new path.`);
      continue;
    }
    if (v === 'all') continue;
    if (!Array.isArray(v) || v.length === 0) {
      problems.push(`.config/ci-test-map.json: ${f} must be "all" or a list of test binaries that is not empty. "all" is always safe.`);
      continue;
    }
    for (const b of v) {
      if (!bins.has(b)) {
        problems.push(
          `.config/ci-test-map.json: ${f} names test binary ${b}, which does not exist ` +
            `(no crates/ordo-host/tests/${b}.rs). Fix the name or remove it; "all" is always safe.`,
        );
      }
    }
  }
  return problems;
}

/** Each prefix of 2 or more parts, longest first, also without `crates/`. */
export function prefixes(path) {
  const parts = path.split('/');
  const out = [];
  for (let i = parts.length; i >= 2; i--) out.push(parts.slice(0, i).join('/'));
  if (parts[0] === 'crates') {
    for (let i = parts.length; i >= 3; i--) out.push(parts.slice(1, i).join('/'));
  }
  return out;
}

/**
 * Work out what a list of changed paths reaches.
 *
 * packages: [{ name, dir, deps: [{ name, kind }] }], dir relative to the
 * repository root. readersOf(path): [{ file, include }], each source
 * file under crates/ that names the path, and whether it compiles the
 * file in (include_str!, include_bytes!, include!).
 *
 * Rules 6 and 7: packages[].tests lists each crate's test targets; io
 * reads the files they name (testBinaries); hostMap is
 * .config/ci-test-map.json. Without them every test of a reached crate
 * runs, as before.
 */
export function affected(input) {
  // Whether the change touches peers is said on every answer, a run of
  // everything included: PR 192's merge changed Cargo.lock, was answered
  // by `everything`, and lost the mark (2026-12-07).
  const r = reach(input);
  r.peers = touchesPeers(input.files);
  if (r.peers) r.federationE2e = true;
  return r;
}

function reach({ files, packages, readersOf = () => [], io = { read: () => null, list: () => [] }, hostMap = null }) {
  const code = new Set(); // crates whose code changed: they and their dependents
  const tests = new Set(); // crates whose tests run whole, unit and doc tests too
  const bins = new Map(); // crate -> Set of test binaries, or null for all of them
  const hostSrc = new Set(); // ordo-host binaries its mapped source files reach
  let hostAll = false; // an ordo-host code change the map does not narrow
  const clients = new Set();
  const examples = new Set();
  const flags = {
    upgrade: false,
    generated: false,
    audit: false,
    notesE2e: false,
    authz: false,
    consoleE2e: false,
    identityE2e: false,
    federationE2e: false,
    marketingSiteE2e: false,
    teamspaceE2e: false,
    shopfrontE2e: false,
  };

  // A file under a crate's tests/: the test binaries it reaches (rule 6).
  const testFile = (p, rest) => {
    const found = testBinaries(p, rest, io);
    const had = bins.get(p.name);
    if (had === null) return;
    if (found === null) bins.set(p.name, null);
    else bins.set(p.name, new Set([...(had ?? []), ...found]));
  };

  const reader = (path) => {
    for (const { file, include } of readersOf(path)) {
      const p = owner(file, packages);
      if (!p) continue;
      // Compiled into the crate (include_str! in its code): the crate's
      // code changed. Read at run time or by a test: its tests alone.
      const rest = file.slice(p.dir.length + 1);
      if (include && !TEST_DIRS.test(rest)) {
        code.add(p.name);
        if (p.name === HOST) hostAll = true;
      } else if (rest.startsWith('tests/')) testFile(p, rest);
      else tests.add(p.name);
    }
  };

  for (const f of files) {
    if (RUN_EVERYTHING.some((r) => r.test(f))) return everything(`${f} changed`, packages);
    if (/(^|\/)package(-lock)?\.json$/.test(f) || f === '.cargo/audit.toml') flags.audit = true;

    if (f.startsWith('crates/')) {
      const p = owner(f, packages);
      if (!p) return everything(`${f} is in no workspace crate`, packages);
      const rest = f.slice(p.dir.length + 1);
      if (rest === 'Cargo.toml') flags.audit = true;
      // A crate's own .md reaches its code only through include_str!,
      // which rule 5 finds; otherwise it is the crate's doc tests at most.
      if (rest.startsWith('tests/')) testFile(p, rest);
      else if (TEST_DIRS.test(rest) || rest.endsWith('.md')) tests.add(p.name);
      else {
        code.add(p.name);
        if (p.name === HOST) {
          const mapped = HOST_SRC.test(f) ? hostMap?.files?.[f] : undefined;
          if (Array.isArray(mapped) && mapped.length) mapped.forEach((b) => hostSrc.add(b));
          else hostAll = true;
        }
      }
      if (p.name === 'ordo-identity-service' && rest.startsWith('e2e/')) flags.identityE2e = true;
      if (p.name === 'ordo-console' && rest.startsWith('examples/')) flags.consoleE2e = true;
      reader(f);
      continue;
    }

    let m;
    if ((m = f.match(/^clients\/([^/]+)\//))) {
      const pkg = m[1];
      if (pkg === 'ordo-console-web') flags.consoleE2e = true;
      else if (CLIENT_JOBS.includes(pkg)) {
        clients.add(pkg);
        // ordo-react imports ordo-sdk; the example pages and the notes e2e
        // import both from clients/*/src.
        if (pkg === 'ordo-sdk') clients.add('ordo-react');
        // ordo-host's notes_app test runs the notes page's vitest.
        if (pkg === 'ordo-sdk' || pkg === 'ordo-react') {
          EXAMPLE_JOBS.forEach((x) => examples.add(x));
          flags.notesE2e = true;
          flags.federationE2e = true;
          flags.teamspaceE2e = true;
          flags.shopfrontE2e = true;
          tests.add('ordo-host');
        }
      } else return everything(`${f} is in a client CI does not know`, packages);
      reader(f);
      continue;
    }

    if ((m = f.match(/^examples\/([^/]+)\//))) {
      const app = m[1];
      if (app === 'marketing-site' || app === 'e2e-common') flags.marketingSiteE2e = true;
      if (EXAMPLE_JOBS.includes(app)) {
        examples.add(app);
        flags.generated = true;
      }
      // notes v3 has no page and no job of its own: both e2e suites apply it
      // over a running notes v2 (plan-versions.md, increment 7a).
      if (app === 'notes' || app === 'notes-v2' || app === 'notes-v3') flags.notesE2e = true;
      // The federation e2e runs notes v2 beside note_viewer.
      if (app === 'notes-v2' || app === 'notes-v3' || app === 'note-viewer') flags.federationE2e = true;
      if (app === 'teamspace' || app === 'e2e-common') flags.teamspaceE2e = true;
      if (app === 'shopfront' || app === 'e2e-common') flags.shopfrontE2e = true;
      // The developer's sign-in and the passkey device, shared by the suites.
      if (app === 'e2e-shared') {
        flags.notesE2e = flags.federationE2e = flags.consoleE2e = true;
        flags.identityE2e = flags.marketingSiteE2e = flags.shopfrontE2e = true;
      }
      // The identity service's passkeys in a stock Firefox (identity-e2e.yml).
      if (app === 'e2e-webdriver') flags.identityE2e = true;
      reader(f);
      continue;
    }

    if (f.startsWith('skills/')) {
      // scripts/check-skill-examples.mjs, in the clients (ordo-react) job.
      clients.add('ordo-react');
      reader(f);
      continue;
    }

    if (f === 'scripts/check-skill-examples.mjs') {
      clients.add('ordo-react');
      continue;
    }
    if (f === 'scripts/upgrade-continuity.sh') {
      flags.upgrade = true;
      continue;
    }
    if (f === 'scripts/examples-generated.sh' || f === 'scripts/examples-generated.test.mjs') {
      flags.generated = true;
      continue;
    }
    if (f === 'scripts/authz-matrix.sh') {
      flags.authz = true;
      continue;
    }
    if (f === 'scripts/pg-snapshot.sh') {
      flags.notesE2e = true;
      flags.consoleE2e = true;
      continue;
    }

    if (INERT.some((r) => r.test(f))) {
      reader(f);
      continue;
    }

    return everything(`${f} is a path this filter does not know`, packages);
  }

  // Dependents: normal and build dependencies carry a change on, so they
  // are followed transitively. A dev-dependency changes only that crate's
  // tests, so its dependents are added once and not followed.
  const closure = (start) => {
    const built = new Set(start);
    for (let grew = true; grew; ) {
      grew = false;
      for (const p of packages) {
        if (built.has(p.name)) continue;
        if (p.deps.some((d) => d.kind !== 'dev' && built.has(d.name))) {
          built.add(p.name);
          grew = true;
        }
      }
    }
    const devs = packages.filter((p) => p.deps.some((d) => d.kind === 'dev' && built.has(d.name))).map((p) => p.name);
    return { built, devs };
  };
  const { built, devs } = closure(code);
  // Crates whose every test runs: changed code, its dependents, its
  // dev-dependents once, and crates whose tests run whole.
  const whole = new Set([...built, ...devs, ...tests]);
  // ordo-host narrows by the map only when its own mapped files are all
  // that reach it (rule 7).
  if (code.has(HOST) && !hostAll && !tests.has(HOST)) {
    const others = closure([...code].filter((c) => c !== HOST));
    if (!others.built.has(HOST) && !others.devs.includes(HOST)) {
      whole.delete(HOST);
      const had = bins.get(HOST);
      if (had !== null) bins.set(HOST, new Set([...(had ?? []), ...hostSrc]));
    }
  }
  const crates = new Set([...whole, ...bins.keys()]);

  // Per crate: null when every test runs, else { unit, bins } with bins
  // null for every test binary.
  const scope = new Map();
  for (const c of crates) {
    if (whole.has(c)) scope.set(c, null);
    else scope.set(c, { unit: code.has(c), bins: bins.get(c) });
  }
  // Whether crate c's test binary b runs.
  const runs = (c, b) => crates.has(c) && (scope.get(c) === null || scope.get(c).bins === null || scope.get(c).bins.has(b));

  const any = (set, names) => names.some((n) => set.has(n));
  // The upgrade job builds both and runs an ordo-host test file.
  if (any(built, UPGRADE_BUILDS) || runs(HOST, 'upgrade_continuity')) flags.upgrade = true;
  // scripts/examples-generated.sh runs `ordo gen ts` for each example.
  if (built.has('ordo-cli')) flags.generated = true;
  // scripts/authz-matrix.sh runs ordo-host's authz_matrix.
  if (runs(HOST, 'authz_matrix')) flags.authz = true;
  if (any(built, NOTES_E2E_BUILDS)) { flags.notesE2e = true; flags.marketingSiteE2e = true; }
  if (any(built, NOTES_E2E_BUILDS)) { flags.notesE2e = true; flags.teamspaceE2e = true; flags.shopfrontE2e = true; }
  if (any(built, CONSOLE_E2E_BUILDS)) flags.consoleE2e = true;
  if (any(built, IDENTITY_E2E_BUILDS)) flags.identityE2e = true;
  if (any(built, FEDERATION_E2E_BUILDS)) flags.federationE2e = true;
  // ordo-gen writes the clients' generated halves.
  if (built.has('ordo-gen')) CLIENT_JOBS.forEach((c) => clients.add(c));

  return { full: false, reason: `${files.length} changed paths`, crates, scope, clients, examples, ...flags };
}

/**
 * The nextest filterset for the tests a change reaches, '' for every test.
 * scripts/ci-test-shard.sh joins it to each tier's own filter.
 */
export function testFilter(r) {
  if (r.full) return '';
  if (r.crates.size === 0) return 'none()';
  const parts = [];
  for (const c of [...r.crates].sort()) {
    const s = r.scope?.get(c) ?? null;
    if (s === null) {
      parts.push(`package(${c})`);
      continue;
    }
    if (s.unit) parts.push(`(package(${c}) & (kind(lib) | kind(bin)))`);
    if (s.bins === null || s.bins === undefined) parts.push(`(package(${c}) & kind(test))`);
    else for (const b of [...s.bins].sort()) parts.push(`binary_id(${c}::${b})`);
  }
  return parts.join(' | ');
}

/**
 * test_filter on the `none` tier (a pull request into bleeding): the
 * whole-app ordo-host tests (e2e_tier in .config/ci-test-map.json) left
 * out. They run on a push to bleeding that reaches them and on the
 * release path (owner ask 2026-12-02).
 */
export function withoutE2eTier(filter, bins) {
  if (!bins?.length || filter === 'none()') return filter;
  const off = bins.map((b) => `binary_id(${HOST}::${b})`).join(' | ');
  return filter ? `(${filter}) & not (${off})` : `not (${off})`;
}

/**
 * A push to `bleeding` (2026-12-05): the whole Rust suite, whatever the
 * push reaches. Every crate whole, so no `test_filter`, and the upgrade and
 * authz jobs, which run ordo-host test programs of their own. Clients,
 * examples, the audit and the e2e flags stay as the reach set them. `full`
 * stays false: it is not a run of everything (no perf, e2e by reach).
 *
 * A push of PUSH_PATHS_IGNORE alone starts no run, so it runs nothing. Any
 * other push runs the whole suite even when it reaches no crate: its run
 * may have replaced a pending run of an earlier push, whose change it holds.
 */
export function pushNet(r, packages) {
  if (r.full) return r;
  return {
    ...r,
    rustAll: true,
    reason: `${r.reason}; a push to bleeding runs the whole Rust suite (2026-12-05)`,
    crates: new Set(packages.map((p) => p.name)),
    scope: new Map(),
    upgrade: true,
    authz: true,
  };
}

/** The workflow outputs. Lists are space-padded so `contains` matches whole names. */
export function outputs(r) {
  const list = (s) => (s.size ? ` ${[...s].sort().join(' ')} ` : '');
  const b = (x) => (x ? 'true' : 'false');
  // The tier keeps the e2e suites it allows and turns the rest off.
  const tier = r.e2e ?? 'full';
  // The marketing site's routine-run tests alone, on a push that reaches the
  // suite. On the `full` tier they run inside the suite itself.
  const routineRuns = tier === 'evolution' && r.marketingSiteE2e;
  if (tier !== 'full') {
    r = { ...r };
    // A push keeps the notes evolution path, and the federation e2e when
    // it touches peers.
    const kept = (k) => tier === 'evolution' && (k === 'notesE2e' || (k === 'federationE2e' && r.peers));
    for (const k of E2E_FLAGS) if (!kept(k)) r[k] = false;
  }
  // Every Rust test: a run of everything, or a push to bleeding (pushNet).
  const rust = r.full || r.rustAll;
  // Crates whose code did not change: their doc tests stay out.
  const testsOnly = rust ? new Set() : new Set([...r.crates].filter((c) => r.scope?.get(c) && !r.scope.get(c).unit));
  const filter = rust ? '' : testFilter(r);
  return {
    full: b(r.full),
    perf: b(r.perf),
    reason: r.reason,
    crates: rust ? 'all' : list(r.crates),
    test_filter: tier === 'none' ? withoutE2eTier(filter, r.e2eTierTests) : filter,
    tests_only: list(testsOnly),
    unit: b(rust || r.crates.size > 0),
    rest: b(rust || r.crates.size > 0),
    host: b(rust || r.crates.has('ordo-host')),
    s3: b(rust || r.crates.has('ordo-blob')),
    upgrade: b(r.upgrade),
    generated: b(r.generated),
    clients: list(r.clients),
    examples: list(r.examples),
    audit: b(r.audit),
    notes_e2e: b(r.notesE2e),
    authz: b(r.authz),
    console_e2e: b(r.consoleE2e),
    identity_e2e: b(r.identityE2e),
    federation_e2e: b(r.federationE2e),
    marketing_site_e2e: b(r.marketingSiteE2e),
    marketing_runs_e2e: b(routineRuns),
    teamspace_e2e: b(r.teamspaceE2e),
    shopfront_e2e: b(r.shopfrontE2e),
    e2e: tier,
    e2e_note: E2E_NOTE[tier],
  };
}

// ---- reading the repository ----

const git = (args) => execFileSync('git', args, { encoding: 'utf8' }).trim();
const gitOk = (args) => spawnSync('git', args, { stdio: 'ignore' }).status === 0;

function workspacePackages() {
  const m = JSON.parse(
    execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], {
      encoding: 'utf8',
      maxBuffer: 64 << 20,
    }),
  );
  const root = m.workspace_root + '/';
  repoRoot = root;
  return m.packages.map((p) => {
    const dir = p.manifest_path.slice(root.length).replace(/\/Cargo\.toml$/, '');
    return {
      name: p.name,
      dir,
      deps: p.dependencies.filter((d) => d.path).map((d) => ({ name: d.name, kind: d.kind ?? 'normal' })),
      // Its test targets (rule 6), path relative to dir.
      tests: p.targets
        .filter((t) => t.kind.includes('test'))
        .map((t) => ({ name: t.name, path: t.src_path.slice(root.length + dir.length + 1) })),
    };
  });
}

let repoRoot = '';

/** Reading files for testBinaries, relative to the repository root. */
export const fsIo = (base) => ({
  read: (path) => {
    try {
      return readFileSync(base + path, 'utf8');
    } catch {
      return null;
    }
  },
  list: (dir) => {
    const out = [];
    const walk = (d) => {
      let names;
      try {
        names = readdirSync(base + d, { withFileTypes: true });
      } catch {
        return;
      }
      for (const e of names) {
        if (e.isDirectory()) walk(`${d}/${e.name}`);
        else if (e.name.endsWith('.rs')) out.push(`${d}/${e.name}`);
      }
    };
    walk(dir);
    return out.sort();
  },
});

/** .config/ci-test-map.json, or null when it cannot be read (rule 7 then narrows nothing). */
function hostMapAt(base) {
  try {
    return JSON.parse(readFileSync(base + '.config/ci-test-map.json', 'utf8'));
  } catch {
    return null;
  }
}

const escape = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

function gitReaders(path) {
  const args = ['grep', '-nE'];
  // The literal ends at the prefix (a path or a directory that holds it),
  // or goes on as a pattern ("ordo-host/tests/{test}", "tests/*"). A
  // literal that goes on to some other file under the prefix
  // ("crates/ordo-host/src/blob.rs" for a test file) does not read it.
  for (const p of prefixes(path)) args.push('-e', `"[^"]*${escape(p)}(/?"|/[{*])`);
  args.push('--', 'crates/*.rs');
  const r = spawnSync('git', args, { encoding: 'utf8', maxBuffer: 64 << 20 });
  if (r.status !== 0) return [];
  const found = new Map();
  for (const line of r.stdout.split('\n')) {
    const m = line.match(/^([^:]+):\d+:(.*)$/);
    if (!m) continue;
    // A line that is only the literal is a macro argument on its own
    // line, as rustfmt writes a long include_str!.
    const include = /include(_str|_bytes)?!/.test(m[2]) || /^\s*(concat!\()?"[^"]*"\)?,?\s*$/.test(m[2]);
    found.set(m[1], (found.get(m[1]) ?? false) || include);
  }
  return [...found].map(([file, include]) => ({ file, include }));
}

/**
 * Walk back from `base` over commits that change only PUSH_PATHS_IGNORE.
 * Their pushes started no workflow, so this run covers them: a doc a crate
 * reads (rule 5) still gets its tests. At most 100 commits.
 */
function overIgnoredPushes(base) {
  for (let i = 0; i < 100; i++) {
    if (!gitOk(['rev-parse', '--verify', '-q', `${base}^1`])) return base;
    let files;
    try {
      files = git(['diff', '--name-only', `${base}^1`, base]).split('\n').filter(Boolean);
    } catch {
      return base;
    }
    if (!pushIgnores(files)) return base;
    base = git(['rev-parse', `${base}^1`]);
  }
  return base;
}

/** The base to diff against, or null when there is none to trust. */
function pushBase(before, after) {
  if (before && !/^0+$/.test(before) && gitOk(['cat-file', '-e', `${before}^{commit}`])) {
    if (gitOk(['merge-base', '--is-ancestor', before, after])) return overIgnoredPushes(before);
  }
  // A force-push or a new branch: what the branch holds beyond main.
  if (gitOk(['rev-parse', '--verify', '-q', 'origin/main'])) {
    try {
      return git(['merge-base', 'origin/main', after]);
    } catch {
      return null;
    }
  }
  return null;
}

/** A pull request into `bleeding`: its merge-base with the base branch. */
function pullRequestBase(baseSha, after) {
  for (const b of [baseSha, 'origin/bleeding']) {
    if (!b) continue;
    try {
      return git(['merge-base', b, after]);
    } catch {
      // try the next
    }
  }
  return null;
}

function decide(argv, env) {
  const local = argv.includes('--files') || argv.includes('--diff');
  const intoBleeding = env.EVENT === 'pull_request' && env.BASE_REF === 'bleeding';
  // The tier a local run reports: EVENT and BASE_REF when set, else full.
  const tier = (ciFull) => e2eTier({ event: env.EVENT, baseRef: env.BASE_REF, ciFull });
  // The whole-app ordo-host tests the `none` tier leaves out (outputs).
  const e2eTierTests = hostMapAt(fileURLToPath(new URL('../', import.meta.url)))?.e2e_tier ?? [];
  let packages = [];
  // A push to bleeding runs the whole Rust suite (pushNet).
  const net = (r) => (env.EVENT === 'push' ? pushNet(r, packages) : r);
  const tiered = (r, ciFull = false) => Object.assign(net(r), { e2e: tier(ciFull), e2eTierTests });
  if (!local && env.EVENT !== 'push' && !intoBleeding) {
    // Needs neither git history nor cargo.
    return tiered(everything(`a ${env.EVENT || 'local'} run runs everything`, [], { perf: true }));
  }
  try {
    packages = workspacePackages();
  } catch (e) {
    return tiered(everything(`cargo metadata failed (${e.message.split('\n')[0]})`, []));
  }
  const i = argv.indexOf('--files');
  if (i >= 0) {
    const files = readFileSync(argv[i + 1], 'utf8').split('\n').map((s) => s.trim()).filter(Boolean);
    return tiered(affected({ files, packages, readersOf: gitReaders, io: fsIo(repoRoot), hostMap: hostMapAt(repoRoot) }));
  }
  const d = argv.indexOf('--diff');
  let base;
  const after = env.AFTER || 'HEAD';
  if (d >= 0) {
    base = argv[d + 1];
  } else {
    base = intoBleeding ? pullRequestBase(env.PR_BASE, after) : pushBase(env.BEFORE, after);
    if (!base) return tiered(everything('no base commit to diff against', packages));
    const messages = git(['log', '--format=%B', `${base}..${after}`]);
    if (/^ci: full\s*$/m.test(messages)) return tiered(everything('a commit asks for it (ci: full)', packages, { perf: true }), true);
  }
  let files;
  try {
    files = git(['diff', '--name-only', base, after]).split('\n').filter(Boolean);
  } catch {
    return tiered(everything(`git diff ${base} failed`, packages));
  }
  const r = affected({ files, packages, readersOf: gitReaders, io: fsIo(repoRoot), hostMap: hostMapAt(repoRoot) });
  if (!r.full) r.reason = `${files.length} changed paths since ${base.slice(0, 12)}`;
  return tiered(r);
}

/**
 * A push that would run everything while a pull request from `bleeding` to
 * `main` is open runs the unit tier alone: the pull request runs everything
 * on the same commits (owner ruling 2026-11-02, board task
 * `time-sensitive-tests-fail-when-other-tests` ask 2). Two full runs on one
 * node at once failed timing tests that pass alone.
 */
export function deferToPullRequest(out) {
  const off = ['perf', 'rest', 'host', 's3', 'upgrade', 'generated', 'audit', 'notes_e2e', 'authz', 'console_e2e', 'identity_e2e', 'federation_e2e', 'marketing_site_e2e', 'marketing_runs_e2e', 'teamspace_e2e', 'shopfront_e2e'];
  const d = { ...out, reason: `a pull request to main is open and runs everything (${out.reason})` };
  for (const k of off) d[k] = 'false';
  d.clients = '';
  d.examples = '';
  d.unit = 'true';
  return d;
}

/** Whether a pull request from `bleeding` to `main` is open. Unsure means no. */
async function pullRequestOpen(env) {
  if (!env.GH_TOKEN || !env.GITHUB_REPOSITORY) return false;
  const owner = env.GITHUB_REPOSITORY.split('/')[0];
  const url = `https://api.github.com/repos/${env.GITHUB_REPOSITORY}/pulls?state=open&base=main&head=${owner}:bleeding`;
  try {
    const res = await fetch(url, {
      headers: { authorization: `Bearer ${env.GH_TOKEN}`, accept: 'application/vnd.github+json' },
      signal: AbortSignal.timeout(10_000),
    });
    if (!res.ok) return false;
    return (await res.json()).length > 0;
  } catch {
    return false;
  }
}

async function main() {
  let r;
  try {
    r = decide(process.argv.slice(2), process.env);
  } catch (e) {
    // A filter that cannot decide runs everything rather than nothing.
    const env = process.env;
    const intoBleeding = env.EVENT === 'pull_request' && env.BASE_REF === 'bleeding';
    r = everything(`the filter failed (${String(e.message).split('\n')[0]})`, [], { perf: env.EVENT !== 'push' && !intoBleeding });
    r.e2e = e2eTier({ event: env.EVENT, baseRef: env.BASE_REF, ciFull: false });
  }
  let out = outputs(r);
  if (process.env.EVENT === 'push' && r.full && (await pullRequestOpen(process.env))) {
    out = deferToPullRequest(out);
  }
  const text = Object.entries(out)
    .map(([k, v]) => `${k}=${v}`)
    .join('\n');
  console.log(text);
  if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, text + '\n');
  if (process.env.GITHUB_STEP_SUMMARY) {
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, `### What this change reaches\n\n\`\`\`\n${text}\n\`\`\`\n`);
  }
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) main();
