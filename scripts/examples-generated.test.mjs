// Tests for scripts/examples-generated.sh: a client that is not what its
// program gives makes it fail. A small repository of its own, whose `ordo` is
// a script that writes the program out, so nothing is built.
//
//   node --test scripts/examples-generated.test.mjs

import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const SCRIPT = join(dirname(fileURLToPath(import.meta.url)), 'examples-generated.sh');
const OPS = 'examples/shop/web/src/generated/ops.ts';

/** A repository with 2 examples whose committed clients are current. */
function repository(t) {
  const root = mkdtempSync(join(tmpdir(), 'ordo-generated-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const git = (...args) =>
    execFileSync(
      'git',
      ['-c', 'user.name=t', '-c', 'user.email=t@example.com', '-c', 'commit.gpgsign=false', ...args],
      { cwd: root },
    );
  const write = (path, text) => {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  };
  write('ordo', '#!/bin/sh\nmkdir -p src/generated\ncat ../app.ordo > src/generated/ops.ts\ncat ../app.ordo > src/interface.json\n');
  chmodSync(join(root, 'ordo'), 0o755);
  for (const app of ['shop', 'notes']) {
    write(`examples/${app}/app.ordo`, `${app} 1\n`);
    write(`examples/${app}/web/gen.sh`, 'set -eu\ncd "$(dirname "$0")"\n"$ORDO"\n');
    write(`examples/${app}/web/src/generated/ops.ts`, `${app} 1\n`);
    write(`examples/${app}/web/src/interface.json`, `${app} 1\n`);
  }
  git('init', '-q');
  const commit = () => {
    git('add', '-A');
    git('commit', '-q', '-m', 'x');
  };
  commit();
  const run = () => {
    const r = spawnSync('bash', [SCRIPT], { cwd: root, env: { ...process.env, ORDO: join(root, 'ordo') }, encoding: 'utf8' });
    return { status: r.status, said: r.stdout + r.stderr };
  };
  return { root, git, write, commit, run };
}

test('current clients pass', (t) => {
  const { status, said } = repository(t).run();
  assert.equal(status, 0, said);
});

test('a program changed without its client fails, names it and says what to run', (t) => {
  const r = repository(t);
  r.write('examples/shop/app.ordo', 'shop 2\n');
  r.commit();
  const { status, said } = r.run();
  assert.equal(status, 1, said);
  assert.match(said, /FAIL: .*examples\/shop\/web$/m);
  assert.doesNotMatch(said, /FAIL: .*examples\/notes\/web/);
  assert.match(said, /Run scripts\/examples-generated\.sh/);
  // What it wrote is the fix.
  assert.equal(readFileSync(join(r.root, OPS), 'utf8'), 'shop 2\n');
  r.commit();
  assert.equal(r.run().status, 0);
});

test('a client edited by hand fails', (t) => {
  const r = repository(t);
  r.write(OPS, 'edited\n');
  r.commit();
  assert.equal(r.run().status, 1);
});

test('a generated file that was never committed fails', (t) => {
  const r = repository(t);
  r.git('rm', '-q', '--cached', OPS);
  r.git('commit', '-q', '-m', 'x');
  const { status, said } = r.run();
  assert.equal(status, 1, said);
  assert.match(said, /\?\? examples\/shop\/web\/src\/generated\/ops\.ts/);
});

test('a generator that fails is not a pass', (t) => {
  const r = repository(t);
  r.write('ordo', '#!/bin/sh\nexit 3\n');
  assert.notEqual(r.run().status, 0);
});
