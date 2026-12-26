/**
 * `edition`, the field `index`, `std sealed` and a `filled` parameter. The
 * round trip through the parser is `corpus/fixture-modifiers`; this file
 * checks the printing in place and the refusals, each worded as the parser
 * words it.
 */

import { describe, expect, it } from 'vitest';

import { domain, edition, entity, external, key, lit, op, synth, t } from '../src/index.js';

describe('edition', () => {
  it('prints one line', () => {
    expect(synth(domain('shop'), edition(2))).toBe('domain shop\n\nedition 2\n');
  });

  it('refuses what edition_decl refuses, and a second line', () => {
    expect(() => edition(0)).toThrow(/expected an edition number after `edition`/);
    expect(() => edition(1.5)).toThrow(/expected an edition number/);
    expect(() => synth(edition(1), edition(2))).toThrow(/duplicate_edition/);
  });
});

describe('field index and std sealed', () => {
  it('prints both', () => {
    const e = entity('people', {
      code: t.text().unique().index(),
      email: t.text().sealed().indexed(),
    }).stdSealed();
    expect(synth(e)).toBe(
      [
        'entity people {',
        '  code: text unique index',
        '  email: text sealed indexed',
        '  std sealed',
        '}',
        '',
      ].join('\n'),
    );
  });

  it('refuses index on a parameter and on an external field', () => {
    expect(() => op('q', { n: t.int().index() }, (b) => b.source('people'))).toThrow(
      /`index` is a field modifier/,
    );
    expect(() =>
      external(
        'crm',
        { id: key.int('id'), code: t.text().index().column('code') },
        { schema: 'crm', table: 'people', shared: true },
      ),
    ).toThrow(/external_unsupported: `index`/);
  });
});

describe('filled', () => {
  it('prints after the bound and before nothing else', () => {
    const o = op('due', { today: t.date().filled(), n: t.int().max(lit(5)).filled() }, (b) =>
      b.source('orders'),
    );
    expect(synth(o)).toBe('op due($today: date filled, $n: int <= 5 filled) =\n  orders\n');
  });

  it('refuses a default beside it, and a field', () => {
    expect(() =>
      op('q', { today: t.date().filled().default(lit('x')) }, (b) => b.source('orders')),
    ).toThrow(/is `filled` and has a default/);
    expect(() => entity('x', { day: t.date().filled() })).toThrow(/marks a parameter/);
  });
});
