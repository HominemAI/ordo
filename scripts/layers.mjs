#!/usr/bin/env node
// The layer check (AGENTS.md rule 12; owner, 2026-12-03).
//
// 1. Every workspace crate states its layer in its own Cargo.toml:
//
//      [package.metadata.ordo]
//      layer = "service"
//
//    The layers, lowest first, are `workspace.metadata.ordo.layers` in the
//    root Cargo.toml. A crate may depend on its own layer and on lower ones.
//    Cargo already refuses a loop; this refuses a low crate reaching up.
//    Only normal dependencies count: tests and build scripts may reach up.
//
//    An exception is stated beside the layer, with its reason:
//
//      up = { "ordo-host" = "why this cannot be an interface or a move" }
//
// 2. A unit being taken out of a crate (`workspace.metadata.ordo.units`)
//    lists the modules it still has a cycle with: the unit names the module
//    and the module names the unit. The list may only shrink. A cycle not
//    on it is refused, and so is a listed one that is gone.
//
// Reads `cargo metadata --no-deps` and source text. Compiles nothing.
//
//   node scripts/layers.mjs          check, exit 1 on a refusal
//   node scripts/layers.mjs --list   print each layer's crates

import { execFileSync } from 'node:child_process';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

/// Refusals for the crate layers. `packages` is cargo metadata's list.
export function layerRefusals(layers, packages) {
  const out = [];
  const rank = new Map(layers.map((l, i) => [l, i]));
  const of = new Map();
  for (const p of packages) {
    const layer = p.metadata?.ordo?.layer;
    if (layer === undefined) {
      out.push(
        `${p.name} states no layer. Add to its Cargo.toml:\n` +
          `    [package.metadata.ordo]\n    layer = "<one of: ${layers.join(', ')}>"`,
      );
    } else if (!rank.has(layer)) {
      out.push(`${p.name} states the layer "${layer}". The layers are: ${layers.join(', ')} (root Cargo.toml, workspace.metadata.ordo.layers).`);
    } else {
      of.set(p.name, layer);
    }
  }
  for (const p of packages) {
    if (!of.has(p.name)) continue;
    const up = p.metadata?.ordo?.up ?? {};
    const used = new Set();
    for (const d of p.dependencies) {
      if (d.kind !== null && d.kind !== undefined && d.kind !== 'normal') continue;
      if (!of.has(d.name)) continue;
      if (rank.get(of.get(d.name)) <= rank.get(of.get(p.name))) continue;
      if (typeof up[d.name] === 'string' && up[d.name].trim() !== '') {
        used.add(d.name);
        continue;
      }
      out.push(
        `${p.name} (${of.get(p.name)}) depends on ${d.name} (${of.get(d.name)}), a higher layer. ` +
          `Move the code down, or have ${p.name} define an interface that ${d.name} implements. ` +
          `If neither can work, state why in ${p.name}'s Cargo.toml: ` +
          `[package.metadata.ordo] up = { "${d.name}" = "<why>" }`,
      );
    }
    for (const name of Object.keys(up)) {
      if (!used.has(name)) {
        out.push(`${p.name} lists the exception up."${name}" and no longer needs it. Remove it from its Cargo.toml.`);
      }
    }
  }
  return out;
}

/// The `crate::` modules a source text names in code. Comment lines and
/// the tails of lines after `//` are not code.
export function namedModules(text) {
  const names = new Set();
  for (const raw of text.split('\n')) {
    const line = raw.replace(/\/\/.*$/, '');
    for (const m of line.matchAll(/\bcrate::([a-z_][a-z0-9_]*)/g)) names.add(m[1]);
    for (const m of line.matchAll(/\bcrate::\{([^}]*)/g)) {
      for (const part of m[1].split(',')) {
        const id = part.trim().match(/^([a-z_][a-z0-9_]*)/);
        if (id) names.add(id[1]);
      }
    }
  }
  return names;
}

/// The cycles between a unit and the rest of its crate. `modules` maps a
/// top-level module name to its source texts; `inside` is the set of names
/// that belong to the unit (its own name and each module in it).
export function unitCycles(modules, inside, unitTexts) {
  const unitNames = new Set();
  for (const t of unitTexts) for (const n of namedModules(t)) unitNames.add(n);
  const cycles = [];
  for (const [name, texts] of modules) {
    if (inside.has(name) || !unitNames.has(name)) continue;
    const back = texts.some((t) => [...namedModules(t)].some((n) => inside.has(n)));
    if (back) cycles.push(name);
  }
  return cycles.sort();
}

/// Refusals for one unit, given the cycles found and the list it states.
export function unitRefusals(unit, found) {
  const out = [];
  const stated = new Set(unit.cycles ?? []);
  const where = `root Cargo.toml, workspace.metadata.ordo.units, ${unit.crate} ${unit.dir}`;
  for (const name of found) {
    if (!stated.has(name)) {
      out.push(
        `${unit.crate}: ${unit.dir} and the module \`${name}\` now name each other, a new cycle. ` +
          `Move the shared code into the unit or below it, or pass it in. The list of cycles (${where}) may only shrink.`,
      );
    }
  }
  for (const name of stated) {
    if (!found.includes(name)) {
      out.push(`${unit.crate}: the cycle with \`${name}\` is gone. Remove "${name}" from cycles (${where}).`);
    }
  }
  return out;
}

function rustFiles(dir) {
  const out = [];
  for (const e of readdirSync(dir)) {
    const p = join(dir, e);
    if (statSync(p).isDirectory()) out.push(...rustFiles(p));
    else if (e.endsWith('.rs')) out.push(p);
  }
  return out;
}

function readUnit(root, unit, packages) {
  const pkg = packages.find((p) => p.name === unit.crate);
  if (!pkg) return { error: `workspace.metadata.ordo.units names the crate ${unit.crate}, which is not in the workspace.` };
  const src = join(dirname(pkg.manifest_path), 'src');
  const unitDir = join(dirname(pkg.manifest_path), unit.dir);
  const unitName = relative(src, unitDir).split('/')[0];
  const inside = new Set([unitName]);
  const unitTexts = [];
  for (const f of rustFiles(unitDir)) {
    unitTexts.push(readFileSync(f, 'utf8'));
    const rel = relative(unitDir, f).split('/')[0].replace(/\.rs$/, '');
    if (rel !== 'mod') inside.add(rel);
  }
  const modules = new Map();
  for (const f of rustFiles(src)) {
    const top = relative(src, f).split('/')[0].replace(/\.rs$/, '');
    // lib.rs and main.rs wire the crate together: they name every module.
    if (top === 'lib' || top === 'main' || top === 'bin' || top === unitName) continue;
    if (!modules.has(top)) modules.set(top, []);
    modules.get(top).push(readFileSync(f, 'utf8'));
  }
  return { cycles: unitCycles(modules, inside, unitTexts) };
}

function main() {
  const root = join(dirname(fileURLToPath(import.meta.url)), '..');
  const meta = JSON.parse(
    execFileSync('cargo', ['metadata', '--format-version', '1', '--no-deps', '--offline'], {
      cwd: root,
      maxBuffer: 64 * 1024 * 1024,
    }),
  );
  const ordo = meta.metadata?.ordo ?? {};
  const layers = ordo.layers ?? [];
  if (layers.length === 0) {
    console.error('layers: the root Cargo.toml states no workspace.metadata.ordo.layers.');
    process.exit(1);
  }
  if (process.argv.includes('--list')) {
    for (const l of layers) {
      const names = meta.packages.filter((p) => p.metadata?.ordo?.layer === l).map((p) => p.name).sort();
      console.log(`${l}: ${names.join(' ')}`);
    }
    return;
  }
  const refusals = layerRefusals(layers, meta.packages);
  let cycles = 0;
  for (const unit of ordo.units ?? []) {
    const read = readUnit(root, unit, meta.packages);
    if (read.error) {
      refusals.push(read.error);
      continue;
    }
    cycles += read.cycles.length;
    refusals.push(...unitRefusals(unit, read.cycles));
  }
  if (refusals.length > 0) {
    for (const r of refusals) console.error(`layers: ${r}\n`);
    process.exit(1);
  }
  console.log(`${meta.packages.length} crates in ${layers.length} layers, ${cycles} unit cycles left, 0 refusals`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main();
