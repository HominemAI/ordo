// Tests for scripts/ci-affected.mjs: changed paths in, jobs out.
//
//   node scripts/ci-affected.test.mjs
//
// A small made-up workspace, so the answers do not move when a real
// crate's dependencies do. Then the closure check on the real ordo-host
// test map (.config/ci-test-map.json). CI runs this in the `audit` job.

import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  affected,
  checkMap,
  deferToPullRequest,
  e2eTier,
  touchesPeers,
  everything as runAll,
  globRegex,
  outputs,
  prefixes,
  PUSH_PATHS_IGNORE,
  pushIgnores,
  pushNet,
  testFilter,
  withoutE2eTier,
} from './ci-affected.mjs';
import { GROUPS } from '../examples/notes/e2e/groups.mjs';
import { filterset, listed, parseLog, plan, planFiles, reachedFiles } from './ci-shard-plan.mjs';

const packages = [
  { name: 'ordo-syntax', dir: 'crates/ordo-syntax', deps: [] },
  {
    name: 'ordo-fn',
    dir: 'crates/ordo-fn',
    deps: [{ name: 'ordo-syntax', kind: 'normal' }],
    tests: [
      { name: 'run', path: 'tests/run.rs' },
      { name: 'parse', path: 'tests/parse.rs' },
    ],
  },
  { name: 'ordo-blob', dir: 'crates/ordo-blob', deps: [] },
  { name: 'ordo-gen', dir: 'crates/ordo-gen', deps: [{ name: 'ordo-syntax', kind: 'normal' }] },
  {
    name: 'ordo-cli',
    dir: 'crates/ordo-cli',
    deps: [
      { name: 'ordo-fn', kind: 'normal' },
      { name: 'ordo-gen', kind: 'normal' },
    ],
  },
  {
    name: 'ordo-host',
    dir: 'crates/ordo-host',
    deps: [{ name: 'ordo-fn', kind: 'normal' }],
    tests: ['usage', 'functions', 'notes_app', 'mail_api', 'authz_matrix', 'upgrade_continuity', 'old_name'].map((name) => ({
      name,
      path: `tests/${name}.rs`,
    })),
  },
  // Depends on ordo-host: runs whole whenever ordo-host's code changes.
  { name: 'ordo-console', dir: 'crates/ordo-console', deps: [{ name: 'ordo-host', kind: 'normal' }] },
  { name: 'ordo-identity-service', dir: 'crates/ordo-identity-service', deps: [] },
  // Dev-depends on ordo-host: its tests run when ordo-host's code changes,
  // and nothing follows from it.
  { name: 'ordo-conformance', dir: 'crates/ordo-conformance', deps: [{ name: 'ordo-host', kind: 'dev' }] },
  { name: 'ordo-playground', dir: 'crates/ordo-playground', deps: [{ name: 'ordo-conformance', kind: 'normal' }] },
];

// Who names which path, as `git grep` would find it.
const READERS = {
  'docs/ai-guide.md': [{ file: 'crates/ordo-cli/tests/ai_guide_check.rs', include: false }],
  'skills/ordo/react.md': [{ file: 'crates/ordo-cli/tests/ai_guide_check.rs', include: true }],
  'docs/wire.md': [{ file: 'crates/ordo-fn/src/wire.rs', include: true }],
};
const readersOf = (p) => READERS[p] ?? [];

// The files testBinaries reads.
const FILES = {
  'crates/ordo-fn/tests/run.rs': 'mod support;\n',
  'crates/ordo-fn/tests/parse.rs': '#[test] fn p() {}\n',
  'crates/ordo-fn/tests/support/mod.rs': '',
  'crates/ordo-fn/tests/golden/a.rs': '// named by nobody\n',
  'crates/ordo-host/tests/usage.rs': '',
  'crates/ordo-host/tests/functions.rs': '',
  'crates/ordo-host/tests/notes_app.rs': 'mod mail_support;\n',
  'crates/ordo-host/tests/mail_api.rs': 'mod mail_support;\n',
  'crates/ordo-host/tests/authz_matrix.rs': 'mod authz_support;\n',
  'crates/ordo-host/tests/upgrade_continuity.rs': 'join("tests/upgrade_fixture")\n',
  // Pulls usage.rs in by path.
  'crates/ordo-host/tests/old_name.rs': '#[path = "usage.rs"] mod usage;\n',
  'crates/ordo-host/tests/mail_support/mod.rs': '',
  'crates/ordo-host/tests/authz_support/mod.rs': '#[path = "../mail_support/mod.rs"] mod mail_support;\n',
};
const io = {
  read: (p) => FILES[p] ?? null,
  list: (d) => Object.keys(FILES).filter((f) => f.startsWith(d + '/')).sort(),
};

const P = 'crates/ordo-host/src/';
const hostMap = {
  files: {
    [`${P}lib.rs`]: 'all',
    [`${P}functions.rs`]: ['functions', 'notes_app'],
    [`${P}tickets.rs`]: ['usage'],
  },
};

const run = (...files) => outputs(affected({ files, packages, readersOf, io, hostMap }));

const cases = [
  {
    name: 'marketing site and shared stack changes run the public path suite',
    files: ['examples/marketing-site/site.ordo', 'examples/e2e-common/stack-lib.sh'],
    want: { marketing_site_e2e: 'true', notes_e2e: 'false' },
  },
  {
    name: 'host changes run the marketing site suite',
    files: ['crates/ordo-host/src/lib.rs'],
    want: { marketing_site_e2e: 'true' },
  },
  {
    name: 'docs only: nothing runs',
    files: ['docs/howto-e2e.md', 'AGENTS.md', 'docs/board.jsonl'],
    want: { full: 'false', crates: '', rest: 'false', host: 'false', clients: '', notes_e2e: 'false' },
  },
  {
    name: 'a doc a test reads: that crate alone',
    files: ['docs/ai-guide.md'],
    want: { crates: ' ordo-cli ', rest: 'true', host: 'false', upgrade: 'false', notes_e2e: 'false' },
  },
  {
    name: 'a doc compiled into a crate: its dependents too',
    files: ['docs/wire.md'],
    want: { crates: ' ordo-cli ordo-conformance ordo-console ordo-fn ordo-host ', host: 'true', notes_e2e: 'true' },
  },
  {
    name: 'a skill file: the skill examples and the ai guide test',
    files: ['skills/ordo/react.md'],
    want: { crates: ' ordo-cli ', clients: ' ordo-react ' },
  },
  {
    name: 'ordo-fn code: it and every dependent, dev-dependents once',
    files: ['crates/ordo-fn/src/lib.rs'],
    want: {
      crates: ' ordo-cli ordo-conformance ordo-console ordo-fn ordo-host ',
      host: 'true',
      upgrade: 'true',
      authz: 'true',
      notes_e2e: 'true',
      console_e2e: 'true',
      identity_e2e: 'false',
      federation_e2e: 'true',
    },
  },
  {
    name: "a crate's test file: that crate alone",
    files: ['crates/ordo-fn/tests/run.rs'],
    want: { crates: ' ordo-fn ', host: 'false', notes_e2e: 'false', upgrade: 'false' },
  },
  {
    name: 'ordo-blob: the S3 contract',
    files: ['crates/ordo-blob/src/s3.rs'],
    want: { crates: ' ordo-blob ', s3: 'true', host: 'false' },
  },
  {
    name: 'ordo-gen: every client, for the generated halves',
    files: ['crates/ordo-gen/src/ts.rs'],
    want: { crates: ' ordo-cli ordo-gen ', clients: ' ordo-cdk ordo-react ordo-sdk ' },
  },
  {
    name: 'clients/ordo-sdk: the SDK, ordo-react, every example, notes e2e',
    files: ['clients/ordo-sdk/src/index.ts'],
    want: {
      crates: ' ordo-host ',
      clients: ' ordo-react ordo-sdk ',
      examples: ' note-viewer notes notes-v2 shopfront teamspace ',
      notes_e2e: 'true',
      console_e2e: 'false',
      audit: 'false',
    },
  },
  {
    name: 'clients/ordo-cdk: that client alone',
    files: ['clients/ordo-cdk/src/synth.ts'],
    want: { crates: '', clients: ' ordo-cdk ', examples: '', notes_e2e: 'false' },
  },
  {
    name: 'the console page: console e2e',
    files: ['clients/ordo-console-web/src/app.ts'],
    want: { console_e2e: 'true', clients: '', crates: '' },
  },
  {
    name: 'an example: its job and its e2e',
    files: ['examples/notes-v2/web/src/App.tsx'],
    want: { examples: ' notes-v2 ', notes_e2e: 'true', federation_e2e: 'true', crates: '' },
  },
  {
    name: 'notes v3: no job of its own, both e2e suites apply it',
    files: ['examples/notes-v3/notes.ordo'],
    want: { examples: '', notes_e2e: 'true', federation_e2e: 'true', crates: '' },
  },
  {
    name: 'note_viewer: its job and the federation e2e, not the notes e2e',
    files: ['examples/note-viewer/e2e/stack.sh'],
    want: { examples: ' note-viewer ', notes_e2e: 'false', federation_e2e: 'true', crates: '' },
  },
  {
    name: 'the Firefox passkey harness: the identity e2e, which runs it',
    files: ['examples/e2e-webdriver/harness.ts'],
    want: { identity_e2e: 'true', notes_e2e: 'false', examples: '', crates: '' },
  },
  {
    name: 'the identity service: its e2e, the federation e2e and the notes e2e',
    files: ['crates/ordo-identity-service/src/oidc.rs'],
    want: { identity_e2e: 'true', federation_e2e: 'true', notes_e2e: 'true' },
  },
  {
    name: 'teamspace: its job and its own e2e',
    files: ['examples/teamspace/teamspace.ordo'],
    want: { examples: ' teamspace ', notes_e2e: 'false', federation_e2e: 'false', teamspace_e2e: 'true', shopfront_e2e: 'false' },
  },
  {
    name: 'shopfront: its job and its own e2e',
    files: ['examples/shopfront/web/src/ShopPage.tsx'],
    want: { examples: ' shopfront ', notes_e2e: 'false', teamspace_e2e: 'false', shopfront_e2e: 'true' },
  },
  {
    name: 'a lockfile: the audit',
    files: ['clients/ordo-cdk/package-lock.json'],
    want: { audit: 'true', clients: ' ordo-cdk ' },
  },
  {
    name: 'the identity e2e folder',
    files: ['crates/ordo-identity-service/e2e/tests/signin.spec.ts'],
    want: { identity_e2e: 'true', crates: ' ordo-identity-service ', console_e2e: 'false' },
  },
  {
    name: 'the script that writes the examples\' clients again',
    files: ['scripts/examples-generated.sh'],
    want: { generated: 'true', rest: 'false', examples: '' },
  },
  {
    name: 'an example\'s program: its generated client',
    files: ['examples/shopfront/shopfront.ordo'],
    want: { generated: 'true', examples: ' shopfront ' },
  },
  {
    name: 'the upgrade script',
    files: ['scripts/upgrade-continuity.sh'],
    want: { upgrade: 'true', rest: 'false' },
  },

  // Rule 6: a test file runs only its binary.
  {
    name: 'one ordo-host test file: that binary alone, no unit or doc tests',
    files: ['crates/ordo-host/tests/functions.rs'],
    want: {
      crates: ' ordo-host ',
      test_filter: 'binary_id(ordo-host::functions)',
      tests_only: ' ordo-host ',
      host: 'true',
      upgrade: 'false',
      authz: 'false',
      notes_e2e: 'false',
    },
  },
  {
    name: 'a test file another pulls in by #[path]: both binaries',
    files: ['crates/ordo-host/tests/usage.rs'],
    want: { test_filter: 'binary_id(ordo-host::old_name) | binary_id(ordo-host::usage)' },
  },
  {
    name: 'another crate: its test file alone',
    files: ['crates/ordo-fn/tests/parse.rs'],
    want: { crates: ' ordo-fn ', test_filter: 'binary_id(ordo-fn::parse)', tests_only: ' ordo-fn ', host: 'false' },
  },
  {
    name: 'a helper: the binaries that name it, through other helpers too',
    files: ['crates/ordo-host/tests/mail_support/mod.rs'],
    want: {
      test_filter: 'binary_id(ordo-host::authz_matrix) | binary_id(ordo-host::mail_api) | binary_id(ordo-host::notes_app)',
      authz: 'true',
      upgrade: 'false',
    },
  },
  {
    name: 'a fixture directory a test names: that test, and the upgrade job',
    files: ['crates/ordo-host/tests/upgrade_fixture/v1.ordo'],
    want: { test_filter: 'binary_id(ordo-host::upgrade_continuity)', upgrade: 'true' },
  },
  {
    name: 'a helper no test names: every test binary of the crate',
    files: ['crates/ordo-fn/tests/golden/a.rs'],
    want: { crates: ' ordo-fn ', test_filter: '(package(ordo-fn) & kind(test))', tests_only: ' ordo-fn ' },
  },
  {
    name: 'two test files and a helper of one crate: the union',
    files: ['crates/ordo-fn/tests/parse.rs', 'crates/ordo-fn/tests/support/mod.rs'],
    want: { test_filter: 'binary_id(ordo-fn::parse) | binary_id(ordo-fn::run)' },
  },
  {
    name: "a test file and the crate's code: the whole crate",
    files: ['crates/ordo-fn/tests/parse.rs', 'crates/ordo-fn/src/lib.rs'],
    want: { test_filter: 'package(ordo-cli) | package(ordo-conformance) | package(ordo-console) | package(ordo-fn) | package(ordo-host)', tests_only: '' },
  },

  // Rule 7: ordo-host's code, through the map.
  {
    name: 'a mapped ordo-host file: its binaries and the unit tests; dependents whole',
    files: [`${P}functions.rs`],
    want: {
      crates: ' ordo-conformance ordo-console ordo-host ',
      test_filter: 'package(ordo-conformance) | package(ordo-console) | (package(ordo-host) & (kind(lib) | kind(bin))) | binary_id(ordo-host::functions) | binary_id(ordo-host::notes_app)',
      tests_only: '',
      upgrade: 'true',
      authz: 'false',
      notes_e2e: 'true',
    },
  },
  {
    name: 'a mapped file and a test file: the union',
    files: [`${P}tickets.rs`, 'crates/ordo-host/tests/functions.rs'],
    want: { test_filter: 'package(ordo-conformance) | package(ordo-console) | (package(ordo-host) & (kind(lib) | kind(bin))) | binary_id(ordo-host::functions) | binary_id(ordo-host::usage)' },
  },
  {
    name: 'a file mapped to "all": every ordo-host test',
    files: [`${P}lib.rs`],
    want: { test_filter: 'package(ordo-conformance) | package(ordo-console) | package(ordo-host)', authz: 'true' },
  },
  {
    name: 'an unmapped ordo-host file: every ordo-host test',
    files: [`${P}runtime.rs`],
    want: { test_filter: 'package(ordo-conformance) | package(ordo-console) | package(ordo-host)' },
  },
  {
    name: 'a mapped file beside an unmapped one: every ordo-host test',
    files: [`${P}functions.rs`, `${P}runtime.rs`],
    want: { test_filter: 'package(ordo-conformance) | package(ordo-console) | package(ordo-host)' },
  },
  {
    name: 'a mapped file and a helper no test names: every ordo-host test binary',
    files: [`${P}functions.rs`, 'crates/ordo-host/tests/nobody/x.rs'],
    want: { test_filter: 'package(ordo-conformance) | package(ordo-console) | (package(ordo-host) & (kind(lib) | kind(bin))) | (package(ordo-host) & kind(test))' },
  },
  {
    name: 'ordo-host reached through a dependency: whole, the map aside',
    files: [`${P}functions.rs`, 'crates/ordo-fn/src/lib.rs'],
    want: { test_filter: 'package(ordo-cli) | package(ordo-conformance) | package(ordo-console) | package(ordo-fn) | package(ordo-host)' },
  },
  {
    name: 'ordo-host build files: every ordo-host test',
    files: ['crates/ordo-host/build.rs'],
    want: { test_filter: 'package(ordo-conformance) | package(ordo-console) | package(ordo-host)' },
  },
  {
    name: 'other crates keep the crate rule',
    files: ['crates/ordo-fn/src/lib.rs'],
    want: { test_filter: 'package(ordo-cli) | package(ordo-conformance) | package(ordo-console) | package(ordo-fn) | package(ordo-host)', tests_only: '' },
  },
  {
    name: 'docs only: a filter that matches nothing',
    files: ['docs/howto-e2e.md'],
    want: { test_filter: 'none()', unit: 'false' },
  },
];

const everything = ['.config/ci-test-map.json', 'Cargo.lock', 'Cargo.toml', '.github/workflows/ci.yml', 'scripts/ci-test-shard.sh', 'scripts/dep-graph/cycles.py', 'scripts/dep-graph/check.sh', '.config/nextest.toml', 'docker/Dockerfile', 'rust-toolchain.toml', 'crates/ordo-wasm/src/lib.rs', 'clients/ordo-new/x.ts', 'a-new-top-level-thing/x'];

let failed = 0;
const check = (name, got, want) => {
  for (const [k, v] of Object.entries(want)) {
    if (got[k] !== v) {
      failed++;
      console.log(`FAIL ${name}: ${k} is ${JSON.stringify(got[k])}, want ${JSON.stringify(v)}`);
      return;
    }
  }
  console.log(`ok   ${name}`);
};

for (const c of cases) check(c.name, run(...c.files), c.want);
for (const f of everything) {
  check(`${f}: everything`, run('docs/x.md', f), {
    full: 'true',
    test_filter: '',
    tests_only: '',
    unit: 'true',
    crates: 'all',
    host: 'true',
    console_e2e: 'true',
    identity_e2e: 'true',
    federation_e2e: 'true',
    examples: ' note-viewer notes notes-v2 shopfront teamspace ',
  });
}

assert.deepEqual(prefixes('crates/ordo-host/tests/x.rs'), [
  'crates/ordo-host/tests/x.rs',
  'crates/ordo-host/tests',
  'crates/ordo-host',
  'ordo-host/tests/x.rs',
  'ordo-host/tests',
]);
assert.deepEqual(prefixes('docs/x.md'), ['docs/x.md']);
console.log('ok   prefixes');

assert.equal(testFilter({ full: true }), '');
console.log('ok   testFilter');

// checkMap itself.
{
  const p = checkMap({ files: { 'a.rs': ['x'], 'gone.rs': 'all', 'b.rs': ['nope'], 'c.rs': [] } }, ['a.rs', 'b.rs', 'c.rs', 'new.rs'], ['x']);
  assert.equal(p.length, 4);
  assert.match(p.find((m) => m.includes('new.rs')), /Add "new\.rs": "all"/);
  assert.match(p.find((m) => m.includes('gone.rs')), /does not exist/);
  assert.match(p.find((m) => m.includes('nope')), /test binary nope, which does not exist/);
  assert.match(p.find((m) => m.includes('c.rs')), /not empty/);
  assert.deepEqual(checkMap({ files: { 'a.rs': 'all' } }, ['a.rs'], []), []);
  console.log('ok   checkMap');
}

// The closure check on the real map: every ordo-host source file is in
// it, and everything it names exists. Read from disk, so it needs no cargo.
{
  const repo = join(dirname(fileURLToPath(import.meta.url)), '..');
  const host = join(repo, 'crates/ordo-host');
  const walk = (d) =>
    readdirSync(join(host, d), { withFileTypes: true }).flatMap((e) =>
      e.isDirectory() ? walk(`${d}/${e.name}`) : e.name.endsWith('.rs') ? [`crates/ordo-host/${d}/${e.name}`] : [],
    );
  const src = walk('src');
  // ordo-host declares no [[test]] targets: each tests/*.rs and
  // tests/*/main.rs is one binary.
  assert.doesNotMatch(
    readFileSync(join(host, 'Cargo.toml'), 'utf8'),
    /^\[\[test\]\]|^autotests/m,
    'ordo-host now declares its test targets: read them here',
  );
  const bins = readdirSync(join(host, 'tests'), { withFileTypes: true }).flatMap((e) => {
    if (e.isFile() && e.name.endsWith('.rs')) return [e.name.slice(0, -3)];
    if (e.isDirectory() && readdirSync(join(host, 'tests', e.name)).includes('main.rs')) return [e.name];
    return [];
  });
  const map = JSON.parse(readFileSync(join(repo, '.config/ci-test-map.json'), 'utf8'));
  const problems = checkMap(map, src, bins);
  if (problems.length) {
    failed += problems.length;
    for (const m of problems) console.log(`FAIL test map: ${m}`);
  } else console.log(`ok   test map: ${src.length} ordo-host source files, ${bins.length} test binaries`);
}

// A push that would run everything, with a pull request to main open,
// runs the unit tier alone.
{
  const d = deferToPullRequest(outputs(runAll('.github/ changed', packages)));
  const want = { unit: 'true', perf: 'false', rest: 'false', host: 'false', upgrade: 'false', notes_e2e: 'false', console_e2e: 'false', identity_e2e: 'false', federation_e2e: 'false', authz: 'false', clients: '', examples: '' };
  const bad = Object.entries(want).filter(([k, v]) => d[k] !== v);
  if (bad.length) {
    failed += 1;
    console.log(`FAIL deferToPullRequest: ${bad.map(([k]) => `${k}=${d[k]}`).join(' ')}`);
  } else console.log('ok   deferToPullRequest: an open pull request leaves the unit tier alone');
}

// The load and stress tests run only when asked for: a pull request,
// nightly, manual or `ci: full` run. A push that runs everything because
// of its paths, or a narrowed push, does not run them.
{
  const got = {
    asked: outputs(runAll('a pull_request run', packages, { perf: true })).perf,
    byPath: outputs(runAll('.github/ changed', packages)).perf,
    narrowed: run('crates/ordo-host/src/auth.rs').perf,
    deferred: deferToPullRequest(outputs(runAll('ci: full', packages, { perf: true }))).perf,
  };
  const want = { asked: 'true', byPath: 'false', narrowed: 'false', deferred: 'false' };
  const bad = Object.keys(want).filter((k) => got[k] !== want[k]);
  if (bad.length) {
    failed += 1;
    console.log(`FAIL perf: ${bad.map((k) => `${k}=${got[k]}`).join(' ')}`);
  } else console.log('ok   perf: only a pull request, nightly, manual or ci: full run runs the perf tests');
}

// The tiers (owner rulings 2026-12-02): which event gets which e2e.
{
  const cases = [
    [{ event: 'pull_request', baseRef: 'bleeding' }, 'none'],
    [{ event: 'pull_request', baseRef: 'bleeding', ciFull: true }, 'full'],
    [{ event: 'pull_request', baseRef: 'main' }, 'full'],
    [{ event: 'push' }, 'evolution'],
    [{ event: 'push', ciFull: true }, 'full'],
    [{ event: 'schedule' }, 'full'],
    [{ event: 'workflow_dispatch' }, 'full'],
  ];
  for (const [env, want] of cases) check(`e2eTier ${JSON.stringify(env)}`, { tier: e2eTier(env) }, { tier: want });

  // An ordo-host change reaches every e2e suite; the tier keeps what it allows.
  const tiered = (e2e, ...files) => outputs({ ...affected({ files, packages, readersOf, io, hostMap }), e2e });
  const off = { console_e2e: 'false', identity_e2e: 'false', federation_e2e: 'false', marketing_site_e2e: 'false', teamspace_e2e: 'false', shopfront_e2e: 'false' };
  check('pull request into bleeding: reach, no e2e', tiered('none', 'crates/ordo-host/src/lib.rs'), {
    full: 'false', host: 'true', perf: 'false', notes_e2e: 'false', authz: 'true', upgrade: 'true', e2e: 'none', ...off,
  });
  // A push to bleeding (2026-12-05): the whole Rust suite, the rest by reach.
  const push = (...files) => outputs({ ...pushNet(affected({ files, packages, readersOf, io, hostMap }), packages), e2e: 'evolution', e2eTierTests: ['notes_app'] });
  const rustAll = { full: 'false', perf: 'false', crates: 'all', test_filter: '', tests_only: '', unit: 'true', rest: 'true', host: 'true', s3: 'true', upgrade: 'true', authz: 'true' };
  check('push to bleeding that reaches the marketing site runs its routine-run tests', push('crates/ordo-exec/src/triggers.rs'), { marketing_runs_e2e: 'true', marketing_site_e2e: 'false' });
  check('push to bleeding that does not reach it: no routine-run tests', push('crates/ordo-blob/src/lib.rs'), { marketing_runs_e2e: 'false' });
  check('the full tier runs them in the suite, not twice', tiered('full', 'examples/marketing-site/site.ordo'), { marketing_runs_e2e: 'false', marketing_site_e2e: 'true' });
  check('pull request into bleeding: no routine-run tests', tiered('none', 'examples/marketing-site/site.ordo'), { marketing_runs_e2e: 'false' });
  check('push to bleeding: the notes evolution path only', push('crates/ordo-host/src/lib.rs'), {
    host: 'true', notes_e2e: 'true', e2e: 'evolution', ...off,
  });
  // A push that touches peers runs the federation e2e too (2026-12-07).
  for (const f of ['crates/ordo-syntax/tests/peer.rs', 'crates/ordo-host/src/peer_door.rs', 'crates/ordo-cli/src/peers.rs', 'examples/note-viewer/web/src/App.tsx']) {
    check(`push to bleeding that touches peers runs the federation e2e: ${f}`, push(f), { federation_e2e: 'true', console_e2e: 'false', identity_e2e: 'false', e2e: 'evolution' });
  }
  assert.equal(touchesPeers(['crates/ordo-peer/src/lib.rs']), true, 'the ordo-peer crate touches peers');
  assert.equal(touchesPeers(['crates/ordo-host/src/router.rs', 'docs/a.md']), false, 'a path without peer in it does not');
  // PR 195's merge: the spaces list op is called by peers and lives in engine.rs.
  for (const f of ['crates/ordo-host/src/engine.rs', 'crates/ordo-host/src/access.rs', 'crates/ordo-host/src/person_seats.rs', 'crates/ordo-host/tests/my_tenants.rs', 'crates/ordo-identity/src/access.rs', 'crates/ordo-identity-service/src/exchange.rs', 'crates/ordo-identity/src/federation.rs', 'crates/ordo-host/tests/grantee_grants.rs']) {
    assert.equal(touchesPeers([f]), true, `a file a peer call runs through touches peers: ${f}`);
  }
  // PR 192's merge: Cargo.lock made it a run of everything and the mark was lost.
  check('push to bleeding that touches peers and changes Cargo.lock runs the federation e2e', push('Cargo.lock', 'crates/ordo-host/src/peer_door.rs'), { federation_e2e: 'true', console_e2e: 'false', e2e: 'evolution' });
  check('push to bleeding that changes Cargo.lock alone: no federation e2e', push('Cargo.lock'), { federation_e2e: 'false' });
  check('pull request into bleeding that touches peers: still no e2e', tiered('none', 'crates/ordo-host/src/peer_door.rs'), { federation_e2e: 'false', notes_e2e: 'false' });
  check('push to bleeding: no e2e when the notes e2e is not reached', push('crates/ordo-blob/src/lib.rs'), {
    notes_e2e: 'false', s3: 'true', ...off,
  });
  check('push to bleeding: one mapped host file runs every crate, no narrowing', push(`${P}functions.rs`), {
    ...rustAll, notes_e2e: 'true', clients: '', examples: '', ...off,
  });
  check('push to bleeding: a test file runs every crate', push('crates/ordo-fn/tests/parse.rs'), {
    ...rustAll, notes_e2e: 'false', clients: '', ...off,
  });
  check('push to bleeding: clients and examples stay by reach', push('clients/ordo-cdk/src/synth.ts'), {
    ...rustAll, clients: ' ordo-cdk ', examples: '', notes_e2e: 'false', ...off,
  });
  check('push to bleeding that runs everything by path: unchanged', outputs({ ...pushNet(runAll('Cargo.lock changed', packages), packages), e2e: 'evolution' }), {
    full: 'true', crates: 'all', perf: 'false', notes_e2e: 'true', reason: 'Cargo.lock changed', ...off,
  });
  // A docs-only push starts no workflow (paths-ignore), so it runs nothing.
  assert.equal(pushIgnores(['docs/howto-e2e.md', 'AGENTS.md', 'docs/board.jsonl']), true, 'a docs-only push starts nothing');
  check('pull request into bleeding: unchanged, what the branch reaches', tiered('none', `${P}functions.rs`), {
    full: 'false',
    crates: ' ordo-conformance ordo-console ordo-host ',
    test_filter: 'package(ordo-conformance) | package(ordo-console) | (package(ordo-host) & (kind(lib) | kind(bin))) | binary_id(ordo-host::functions) | binary_id(ordo-host::notes_app)',
    notes_e2e: 'false',
  });
  check('pull request into bleeding that runs everything by path: still no e2e or perf', tiered('none', '.github/workflows/ci.yml'), {
    full: 'true', crates: 'all', perf: 'false', notes_e2e: 'false', e2e: 'none', ...off,
  });
  check('full tier: every e2e suite', tiered('full', 'crates/ordo-host/src/lib.rs'), {
    notes_e2e: 'true', console_e2e: 'true', federation_e2e: 'true', e2e: 'full', e2e_note: '',
  });
  assert.match(tiered('none', 'docs/x.md').e2e_note, /pull request into bleeding/);
  assert.equal(run('crates/ordo-host/src/lib.rs').e2e, 'full', 'no tier given means full');

  // The whole-app ordo-host tests (e2e_tier in the map) stay out of a pull
  // request into bleeding, and run on a push that reaches them and on the
  // release path (owner ask 2026-12-02).
  const apps = (e2e, ...files) => outputs({ ...affected({ files, packages, readersOf, io, hostMap }), e2e, e2eTierTests: ['notes_app'] });
  const notesOff = 'not (binary_id(ordo-host::notes_app))';
  assert.equal(apps('none', 'crates/ordo-host/src/lib.rs').test_filter, `(${testFilter(affected({ files: ['crates/ordo-host/src/lib.rs'], packages, readersOf, io, hostMap }))}) & ${notesOff}`);
  assert.equal(apps('none', '.github/workflows/ci.yml').test_filter, notesOff, 'a full pull request into bleeding leaves them out too');
  assert.equal(apps('evolution', 'crates/ordo-host/src/lib.rs').test_filter.includes('notes_app'), false, 'the evolution tier does not leave them out');
  assert.equal(push(`${P}tickets.rs`).test_filter, '', 'a push to bleeding runs them with every other test');
  assert.equal(apps('full', '.github/workflows/ci.yml').test_filter, '', 'the release path runs them');
  assert.equal(withoutE2eTier('none()', ['notes_app']), 'none()');
  assert.equal(withoutE2eTier('package(x)', []), 'package(x)');
  console.log('ok   tiers');
}

// The notes e2e's groups: e2e.yml runs one job per group of
// examples/notes/e2e/groups.mjs, plus two-images, and every chained
// project is in exactly one group.
{
  const repo = join(dirname(fileURLToPath(import.meta.url)), '..');
  const yml = readFileSync(join(repo, '.github/workflows/e2e.yml'), 'utf8');
  const m = yml.match(/^ {8}group: \[([^\]]+)\]$/m);
  const got = m ? m[1].split(',').map((x) => x.trim()) : [];
  const want = [...GROUPS.map((g) => g.name), 'two-images'];
  if (JSON.stringify(got) !== JSON.stringify(want)) {
    failed++;
    console.log(`FAIL e2e.yml groups matrix is ${JSON.stringify(got)}, want ${JSON.stringify(want)} (examples/notes/e2e/groups.mjs)`);
  }
  const config = readFileSync(join(repo, 'examples/notes/e2e/playwright.config.ts'), 'utf8');
  const projects = [...config.matchAll(/name: '([a-z0-9-]+)'/g)].map((x) => x[1]).filter((n) => !n.startsWith('screenshots'));
  const grouped = GROUPS.flatMap((g) => g.projects);
  assert.deepEqual([...grouped].sort(), [...projects].sort(), 'every notes e2e project is in exactly one group');
  console.log(`ok   notes e2e groups: ${GROUPS.length} groups and two-images in e2e.yml`);
}

// A push of docs alone starts no workflow (paths-ignore), and every
// workflow that runs on a push to bleeding ignores exactly PUSH_PATHS_IGNORE.
{
  assert.equal(pushIgnores(['docs/board.jsonl', 'docs/roadmap-checklist.md', 'AGENTS.md', '.claude/skills/x/SKILL.md']), true);
  for (const f of ['crates/ordo-host/README.md', 'scripts/ci-affected.mjs', 'Cargo.lock','examples/notes/README.md']) {
    assert.equal(pushIgnores(['docs/x.md', f]), false, f);
  }
  assert.equal(pushIgnores([]), false);
  assert.equal(globRegex('*.md').test('a/b.md'), false);
  assert.equal(globRegex('docs/**').test('docs/a/b.json'), true);
  const repo = join(dirname(fileURLToPath(import.meta.url)), '..');
  const dir = join(repo, '.github/workflows');
  let seen = 0;
  for (const name of readdirSync(dir).filter((n) => n.endsWith('.yml'))) {
    const text = readFileSync(join(dir, name), 'utf8');
    const push = text.match(/^on:\n {2}push:\n((?: {4}.*\n|\s*#.*\n)+)/m);
    if (!push || !/branches: \[bleeding\]/.test(push[1])) continue;
    // One that names the files it runs for (rehearse-rotation.yml) ignores
    // every other push already.
    if (/^ {4}paths:$/m.test(push[1])) {
      assert.ok(!/docs\/(board|\*)/.test(push[1]), `${name}: a board push must not start it`);
      continue;
    }
    seen++;
    const block = push[1].match(/ {4}paths-ignore:\n((?: {6}- .*\n)+)/);
    const got = block ? [...block[1].matchAll(/- '([^']+)'/g)].map((m) => m[1]) : [];
    if (JSON.stringify(got) !== JSON.stringify(PUSH_PATHS_IGNORE)) {
      failed++;
      console.log(`FAIL ${name}: push paths-ignore is ${JSON.stringify(got)}, want PUSH_PATHS_IGNORE ${JSON.stringify(PUSH_PATHS_IGNORE)}`);
    }
  }
  assert.ok(seen >= 6, `found ${seen} workflows that run on a push to bleeding`);
  console.log(`ok   paths-ignore: ${seen} workflows ignore the same docs-only pushes`);
}

// The host shards' time-balanced plan (scripts/ci-shard-plan.mjs).
{
  const t = (binary, test) => ({ binary, test });
  const tests = [t('h::a', 'x'), t('h::a', 'y'), t('h::b', 'long'), t('h::c', 'new')];
  const { shards, load } = plan(tests, { 'h::a x': 2, 'h::a y': 3, 'h::b long': 10 }, 2);
  // Longest first onto the least loaded; a test with no timing counts as the median (3).
  assert.deepEqual(shards.map((s) => s.map((x) => `${x.binary} ${x.test}`)), [['h::b long'], ['h::a y', 'h::c new', 'h::a x']]);
  // Each test also counts PER_TEST_OVERHEAD (0.5 s): a process per test.
  assert.deepEqual(load, [10.5, 9.5]);
  // Every test on exactly one shard.
  assert.equal(shards.flat().length, tests.length);
  assert.equal(filterset(shards[0], tests), 'binary_id(h::b)');
  assert.equal(filterset(shards[1], tests), 'binary_id(h::a) | binary_id(h::c)');
  assert.equal(filterset([tests[0]], tests), '(binary_id(h::a) & (test(=x)))');
  assert.equal(filterset([], tests), 'none()');
  const json = { 'rust-suites': { 'h::a': { testcases: { x: { ignored: false, 'filter-match': { status: 'matches' } }, z: { ignored: true, 'filter-match': { status: 'matches' } }, w: { ignored: false, 'filter-match': { status: 'mismatch' } } } } } };
  assert.deepEqual(listed(json), [t('h::a', 'x')]);
  assert.deepEqual(parseLog('2026Z \x1b[32;1m        PASS\x1b[0m [  12.345s] (  3/450) ordo-host::notes_app a_test\n        FAIL [   1.000s] ordo-host::x b\n'), {
    'ordo-host::notes_app a_test': 12.3,
    'ordo-host::x b': 1,
  });
  // By file: a file's time is the sum of its tests; no timing counts as the median file.
  const byFile = planFiles(['a', 'b', 'c', 'd'], { 'ordo-host::a x': 2, 'ordo-host::a y': 3, 'ordo-host::b long': 10, 'ordo-exec::a z': 99 }, 2);
  assert.deepEqual(byFile.shards, [['b', 'd'], ['a', 'c']]);
  assert.deepEqual(byFile.load, [21, 16.5]);
  assert.equal(byFile.shards.flat().length, 4);
  // The plan is over the files the change's filter reaches.
  const all = ['a', 'b', 'notes_app'];
  assert.deepEqual(reachedFiles(all, ''), all);
  assert.deepEqual(reachedFiles(all, 'none()'), []);
  assert.deepEqual(reachedFiles(all, 'not (binary_id(ordo-host::notes_app) | binary_id(ordo-host::x))'), ['a', 'b']);
  assert.deepEqual(reachedFiles(all, 'binary_id(ordo-host::b) | binary_id(ordo-exec::a) | package(ordo-cli)'), ['b']);
  assert.deepEqual(reachedFiles(all, '(package(ordo-host) & (kind(lib) | kind(bin))) | binary_id(ordo-host::a)'), ['a']);
  assert.deepEqual(reachedFiles(all, '(package(ordo-host) & kind(test)) | binary_id(ordo-exec::q)'), all);
  assert.deepEqual(reachedFiles(all, '(package(ordo-host)) & not (binary_id(ordo-host::notes_app))'), ['a', 'b']);
  assert.deepEqual(reachedFiles(all, '(binary_id(ordo-host::a) | binary_id(ordo-host::notes_app)) & not (binary_id(ordo-host::notes_app))'), ['a']);
  // A shape it does not know reaches every file: a build, never a dropped test.
  assert.deepEqual(reachedFiles(all, 'test(/^x/) & package(ordo-host)'), all);
  console.log('ok   host shard plan');
}

if (failed) {
  console.log(`${failed} failed`);
  process.exit(1);
}


// The shared example stack and teamspace source reach its new end-to-end job.
for (const path of ['examples/teamspace/web/src/App.tsx', 'examples/e2e-common/stack-lib.sh', 'crates/ordo-host/src/serve.rs', 'crates/ordo-cli/src/main.rs', 'clients/ordo-sdk/src/core/client.ts']) {
  assert.equal(run(path).teamspace_e2e, 'true', path);
}
assert.equal(run('docs/howto-e2e.md').teamspace_e2e, 'false');
