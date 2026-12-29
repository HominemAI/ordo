/**
 * Spellings where the printed text could read back as another tree: a
 * right operand, a `json` key with a dot, an ascending key that begins
 * with `-`.
 */
import { describe, expect, it } from 'vitest';

import type { SortArg } from '../src/core/build.js';
import { agg, as_, asc, desc, f, lit, op, path, src, synth } from '../src/index.js';

const body = (o: ReturnType<typeof op>): string => synth(o);

describe('a right operand keeps its parentheses', () => {
  const [a, b, c] = [f.a, f.b, f.c];
  it.each([
    ['a + (b + c)', a.add(b.add(c))],
    ['a + (b - c)', a.add(b.sub(c))],
    ['a * (b / c)', a.mul(b.div(c))],
    ['a * (b * c)', a.mul(b.mul(c))],
    ['a + b * c', a.add(b.mul(c))],
    ['a + b + c', a.add(b).add(c)],
  ])('%s', (text, expr) => {
    const o = op('x', {}, (q) => q.source(src('t')).where(expr.gt(lit(0))));
    expect(body(o)).toContain(`| ${text} > 0`);
  });
});

describe('path()', () => {
  const where = (v: ReturnType<typeof path>) =>
    body(op('x', {}, (q) => q.source(src('t')).where(v.isNull())));

  it('splits a lone argument at its dots', () => {
    expect(where(path('unit.name'))).toContain('| unit.name is null');
  });

  it('takes each of several arguments whole, so a json key may hold a dot', () => {
    expect(where(path('tags', 'a.b'))).toContain('| tags["a.b"] is null');
  });

  it('refuses an empty path, as the parser has none', () => {
    expect(() => path()).toThrow(/at least one segment/);
  });
});

describe('sort', () => {
  const sorted = (...keys: SortArg[]) =>
    body(op('x', {}, (q) => q.source(src('t')).sort(...keys)));

  it('parenthesizes an ascending key that begins with `-`', () => {
    expect(sorted(asc(f.n.neg()))).toContain('sort (-(n))');
    expect(sorted(asc(lit(-1)))).toContain('sort (-1)');
  });

  it('leaves a descending key as the mark', () => {
    expect(sorted(desc(f.n))).toContain('sort -n');
  });
});

describe('each output has one name', () => {
  it('refuses two projected fields of one name, with the rename', () => {
    expect(() => src('t').pick('name', 'vendor.name')).toThrow(
      "two outputs are named `name`. Rename one: as_('vendorName', path('vendor', 'name'))",
    );
    expect(() => src('t').pick('name', as_('vendorName', path('vendor', 'name')))).not.toThrow();
  });

  it('refuses two group keys of one name', () => {
    expect(() =>
      op('x', {}, (q) =>
        q.source(src('t')).group([path('a', 'id'), path('b', 'id')], { n: agg.count() }),
      ),
    ).toThrow('two group keys are named `id`');
  });

  it('refuses an aggregate named as a group key', () => {
    expect(() => op('x', {}, (q) => q.source(src('t')).group(f.n, { n: agg.count() }))).toThrow(
      '`n` names both a group key and an aggregate',
    );
  });
});
