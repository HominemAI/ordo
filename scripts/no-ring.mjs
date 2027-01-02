#!/usr/bin/env node
// One cryptographic library is compiled: `aws-lc-rs`. `ring` is not.
//
// Two would mean two sets of algorithms to keep current, and rustls with
// both built in no longer knows which to use by default. `Cargo.lock` still
// lists `ring`, as an optional dependency of `rustls-webpki`, so the lock
// file cannot answer. `cargo tree` can: it resolves features.
//
// With every feature of every workspace crate on, so one that is off by
// default is checked too. Compiles nothing, about half a second.
//
//   node scripts/no-ring.mjs     check, exit 1 on a refusal

import { spawnSync } from 'node:child_process';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

/// What to refuse, from one run of `cargo tree -i ring`: null when `ring`
/// is not compiled.
export function ringRefusal({ status, stdout, stderr }) {
  if (status !== 0) {
    // Nothing in the lock file is called `ring` any more.
    if (/did not match any packages/.test(stderr)) return null;
    return `cargo tree failed, so nothing was checked. If Cargo.lock is out of date, run\n` +
      `\`cargo metadata --format-version 1 >/dev/null\` and commit it.\n${stderr.trim()}`;
  }
  const tree = stdout.trim();
  if (tree === '') return null;
  return (
    '`ring` is compiled again. Ordo uses `aws-lc-rs` only.\n' +
    'The crates below bring it in, nearest first. In the Cargo.toml of the workspace crate\n' +
    'at the end of a branch, turn off the feature that asks for it (often\n' +
    '`default-features = false`) and choose `aws-lc-rs` or `aws_lc_rs` instead.\n' +
    'If a crate offers only `ring`, use another crate.\n\n' +
    tree.split('\n').slice(0, 40).join('\n')
  );
}

function main() {
  const run = spawnSync(
    'cargo',
    ['tree', '-i', 'ring', '--workspace', '--all-features', '--locked', '-e', 'features,all', '--target', 'all'],
    { cwd: join(dirname(fileURLToPath(import.meta.url)), '..'), encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 },
  );
  if (run.error) throw run.error;
  const refusal = ringRefusal(run);
  if (refusal !== null) {
    console.error(`no-ring: ${refusal}`);
    process.exit(1);
  }
  console.log('`ring` is not compiled, 0 refusals');
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main();
