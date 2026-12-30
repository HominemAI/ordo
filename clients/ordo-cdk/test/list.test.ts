/**
 * A list parameter and `$list each ->` (`plan-each-list-parameter.md` §6).
 *
 * The corpus proves the text parses back to the same tree
 * (`fixture-language`, `takeStock`). This file covers what a corpus program
 * cannot: the exact spelling, and what the builder refuses to build.
 */

import { describe, expect, it } from 'vitest';

import { each, f, fx, list, lit, op, synth, t } from '../src/index.js';

describe('list and each', () => {
  it('prints placeOrder as the language spells it', () => {
    const placeOrder = op(
      'placeOrder',
      {
        customer: t.id(),
        date: t.date(),
        lines: list({ product: t.id(), qty: t.int().max(lit(1000)).default(lit(1)) }, { max: 100 }),
      },
      (b, p) => [
        b.set('orders', { customer: p.customer, placed: p.date }).let_('head'),
        each(p.lines, (l) => [
          b.set('orderLines', { order: f.head.id, product: l.product, qty: l.qty }),
          b.set('products', { id: l.product, stock: f.stock.sub(l.qty) }),
          b.del('holds', f.id.eq(l.product)),
        ]),
      ],
    );
    expect(synth(placeOrder)).toBe(
      [
        'op placeOrder($customer: id, $date: date, ' +
          '$lines: list of { product: id, qty: int <= 1000 = 1 } <= 100) =',
        '  let head = set orders { customer: $customer, placed: $date }',
        '  $lines each ->',
        '    set orderLines { order: head.id, product: $lines.product, qty: $lines.qty }',
        '    set products { id: $lines.product, stock: stock - $lines.qty }',
        '    del holds { id: $lines.product }',
        '',
      ].join('\n'),
    );
  });

  it('prints splitBill as the language spells it', () => {
    const splitBill = op(
      'splitBill',
      {
        bill: t.id(),
        shares: list({ member: t.id(), weight: t.int() }, { max: 100 }),
        total: t.money(2),
      },
      (b, p) =>
        each(p.shares, (s) => [
          b.set('billShares', {
            bill: p.bill,
            member: s.member,
            amount: fx.allocate(p.total, s.weight),
          }),
        ]),
    );
    expect(synth(splitBill)).toBe(
      'op splitBill($bill: id, $shares: list of { member: id, weight: int } <= 100, ' +
        '$total: money(2)) =\n' +
        '  $shares each ->\n' +
        '    set billShares { bill: $bill, member: $shares.member, ' +
        'amount: allocate($total, $shares.weight) }\n',
    );
  });

  it('takes one block and one write without an array', () => {
    const tag = op('tag', { tags: list({ label: t.text(40) }) }, (b, p) =>
      each(p.tags, (e) => b.set('tags', { label: e.label })),
    );
    expect(synth(tag)).toBe(
      'op tag($tags: list of { label: text(40) }) =\n' +
        '  $tags each ->\n    set tags { label: $tags.label }\n',
    );
  });

  it('refuses what the language has no spelling for', () => {
    const l = { l: list({ n: t.int() }) };
    // A list is not a value.
    expect(() =>
      op('x', l, (b, p) => b.set('e', { n: p.l as unknown as ReturnType<typeof lit> })),
    ).toThrow('`$l` is a list');
    expect(() => op('x', l, (_b, p) => each(p.l, () => []))).toThrow(
      'at least one write to run for each element',
    );
    // What runs once goes first.
    expect(() =>
      op('x', l, (b, p) => [each(p.l, (e) => b.set('e', { n: e.n })), b.set('e', { n: lit(1) })]),
    ).toThrow('goes before `$l each ->`');
    expect(() => list({})).toThrow('at least one field');
    expect(() => list({ n: t.int() }, { max: 0 })).toThrow('from 1 to 10000');
    expect(() => list({ n: t.int() }, { max: 10_001 })).toThrow('from 1 to 10000');
    expect(() =>
      op('x', { l: list({ d: t.json() }) }, (b, p) => each(p.l, (e) => b.set('e', { d: e.d }))),
    ).toThrow('takes a scalar type, not `json`');
    expect(() =>
      op('x', { l: list({ d: t.date().filled() }) }, (b, p) =>
        each(p.l, (e) => b.set('e', { d: e.d })),
      ),
    ).toThrow('`filled` marks a parameter');
  });
});
