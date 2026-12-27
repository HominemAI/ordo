#!/usr/bin/env node
// The settings reader check (AGENTS.md rule 9).
//
// A deployment's setting is read by `crates/ordo-env`: a number through an
// `ordo_env::Number`, on/off through `ordo_env::switch`, a secret through
// `ordo_env::secret`. This refuses `env::var`, `env::var_os` and `env::vars`
// anywhere else in a crate's source.
//
// The files that still read the environment themselves are counted in
// .config/settings-reader.json. The list may only shrink: a file over its
// count is refused, and so is one under it, until the count is lowered.
// Comment lines and `#[cfg(test)] mod` blocks are not counted.
//
//   node scripts/settings-reader.mjs          check, exit 1 on a refusal
//   node scripts/settings-reader.mjs --list   print each file and its count

import { readFileSync, readdirSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

/// How many times `source` reads the environment.
export function reads(source) {
  let n = 0;
  let test = false;
  let cfgTest = false;
  for (const line of source.split('\n')) {
    if (test) {
      // rustfmt closes a top-level module at column 0.
      if (line === '}') test = false;
      continue;
    }
    if (cfgTest && /^(pub(\(\w+\))? )?mod \w+ \{$/.test(line)) {
      test = true;
      cfgTest = false;
      continue;
    }
    if (line.startsWith('#[cfg(test)]')) cfgTest = true;
    else if (!line.startsWith('#[')) cfgTest = false;
    if (/^\s*\/\//.test(line)) continue;
    n += (line.match(/\benv::(var|var_os|vars|vars_os)\s*\(/g) ?? []).length;
  }
  return n;
}

/// Refusals: `found` and `listed` map a path to its count.
export function refusals(found, listed) {
  const out = [];
  for (const [file, n] of Object.entries(found)) {
    const allowed = listed[file] ?? 0;
    if (n > allowed) {
      out.push(
        `${file} reads the environment ${n} times, ${allowed} listed. Read a setting through ordo_env: ` +
          'declare a number as an ordo_env::Number and list it in crates/ordo-host/src/settings_declared.rs, ' +
          'or use ordo_env::switch or ordo_env::secret.',
      );
    }
  }
  for (const [file, allowed] of Object.entries(listed)) {
    const n = found[file] ?? 0;
    if (n < allowed) {
      out.push(`${file} reads the environment ${n} times, ${allowed} listed. The list only shrinks: ${n === 0 ? 'remove the file' : `write ${n}`} in .config/settings-reader.json.`);
    }
  }
  return out;
}

function rustFiles(dir, out = []) {
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, e.name);
    if (e.isDirectory()) rustFiles(p, out);
    else if (e.name.endsWith('.rs')) out.push(p);
  }
  return out;
}

function main() {
  const root = join(dirname(fileURLToPath(import.meta.url)), '..');
  const found = {};
  for (const c of readdirSync(join(root, 'crates'), { withFileTypes: true })) {
    if (!c.isDirectory() || c.name === 'ordo-env') continue;
    let files;
    try {
      files = rustFiles(join(root, 'crates', c.name, 'src'));
    } catch (e) {
      if (e.code === 'ENOENT') continue;
      throw e;
    }
    for (const f of files) {
      const n = reads(readFileSync(f, 'utf8'));
      if (n > 0) found[relative(root, f)] = n;
    }
  }
  if (process.argv.includes('--list')) {
    console.log(JSON.stringify(Object.fromEntries(Object.entries(found).sort(([a], [b]) => (a < b ? -1 : 1))), null, 2));
    return;
  }
  const listed = JSON.parse(readFileSync(join(root, '.config/settings-reader.json'), 'utf8')).files;
  const out = refusals(found, listed);
  for (const r of out) console.error(`refused: ${r}`);
  const total = Object.values(found).reduce((a, b) => a + b, 0);
  console.log(`settings-reader: ${total} reads outside ordo-env in ${Object.keys(found).length} files, ${out.length} refusals`);
  if (out.length > 0) process.exit(1);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main();
