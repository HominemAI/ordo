import test from 'node:test';
import assert from 'node:assert/strict';
import { layerRefusals, namedModules, unitCycles, unitRefusals } from './layers.mjs';

const LAYERS = ['foundation', 'service', 'host'];
const pkg = (name, layer, deps = [], extra = {}) => ({
  name,
  metadata: layer === null ? null : { ordo: { layer, ...extra } },
  dependencies: deps.map((d) => (typeof d === 'string' ? { name: d, kind: null } : d)),
});

test('a crate on its own layer or lower ones is fine', () => {
  const r = layerRefusals(LAYERS, [pkg('a', 'foundation'), pkg('b', 'service', ['a']), pkg('c', 'service', ['b'])]);
  assert.deepEqual(r, []);
});

test('a crate with no layer is refused and told the line to add', () => {
  const r = layerRefusals(LAYERS, [pkg('a', null)]);
  assert.equal(r.length, 1);
  assert.match(r[0], /a states no layer/);
  assert.match(r[0], /\[package\.metadata\.ordo\]/);
  assert.match(r[0], /foundation, service, host/);
});

test('an unknown layer is refused', () => {
  const r = layerRefusals(LAYERS, [pkg('a', 'engine')]);
  assert.match(r[0], /states the layer "engine"/);
});

test('reaching up is refused, naming both ways out and the exception', () => {
  const r = layerRefusals(LAYERS, [pkg('low', 'foundation', ['high']), pkg('high', 'host')]);
  assert.equal(r.length, 1);
  assert.match(r[0], /low \(foundation\) depends on high \(host\)/);
  assert.match(r[0], /Move the code down/);
  assert.match(r[0], /up = \{ "high" = "<why>" \}/);
});

test('a test or build dependency may reach up', () => {
  const r = layerRefusals(LAYERS, [
    pkg('low', 'foundation', [{ name: 'high', kind: 'dev' }, { name: 'high', kind: 'build' }]),
    pkg('high', 'host'),
  ]);
  assert.deepEqual(r, []);
});

test('a stated exception with a reason passes; an empty reason does not', () => {
  const high = pkg('high', 'host');
  assert.deepEqual(layerRefusals(LAYERS, [pkg('low', 'foundation', ['high'], { up: { high: 'because' } }), high]), []);
  assert.equal(layerRefusals(LAYERS, [pkg('low', 'foundation', ['high'], { up: { high: ' ' } }), high]).length, 2);
});

test('an exception no longer needed is refused', () => {
  const r = layerRefusals(LAYERS, [pkg('low', 'foundation', [], { up: { high: 'because' } }), pkg('high', 'host')]);
  assert.match(r[0], /no longer needs it/);
});

test('namedModules reads code, not comments', () => {
  const n = namedModules(
    '//! see crate::docs_only\nuse crate::alpha::X; // crate::tail\nlet y = crate::beta::f();\nuse crate::{gamma, delta::Z};\n',
  );
  assert.deepEqual([...n].sort(), ['alpha', 'beta', 'delta', 'gamma']);
});

test('a cycle needs both directions', () => {
  const inside = new Set(['unit', 'versions']);
  const modules = new Map([
    ['both', ['use crate::versions::V;']],
    ['named_only', ['fn f() {}']],
    ['names_unit_only', ['use crate::unit::versions::V;']],
  ]);
  const cycles = unitCycles(modules, inside, ['use crate::both::B; use crate::named_only::N;']);
  assert.deepEqual(cycles, ['both']);
});

test('the list of cycles may only shrink', () => {
  const unit = { crate: 'h', dir: 'src/unit', cycles: ['old', 'gone'] };
  const r = unitRefusals(unit, ['new', 'old']);
  assert.equal(r.length, 2);
  assert.match(r[0], /`new` now name each other, a new cycle/);
  assert.match(r[1], /cycle with `gone` is gone\. Remove "gone"/);
  assert.deepEqual(unitRefusals(unit, ['gone', 'old']), []);
});
