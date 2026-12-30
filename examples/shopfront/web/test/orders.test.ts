import { OrdoRefusal, type RefusalClass } from '@hominemai/ordo-sdk/core/refusal.js';
import { describe, expect, it } from 'vitest';
import { lineRefusal } from '../src/errors.js';
import { withLines } from '../src/format.js';

const refused = (cls: RefusalClass, param: string | null) =>
  new OrdoRefusal({ class: cls, message: 'the door said so', op: 'placeOrder', param, status: 422, declared: true });

describe('the line a refusal names', () => {
  it('is read from the place, with or without a field', () => {
    expect(lineRefusal(refused('check_violation', 'lines[1]'), { check_violation: 'Too few.' })).toEqual({
      index: 1,
      text: 'Too few.',
    });
    expect(lineRefusal(refused('bound_violation', 'lines[12].quantity'))?.index).toBe(12);
  });

  it('keeps the page\'s own words for a class the op has none for', () => {
    expect(lineRefusal(refused('access_guard', 'lines[0]'))?.text).toBe('Only the shop staff can do that.');
  });

  it('is none for the whole list, another parameter or no refusal', () => {
    expect(lineRefusal(refused('bound_violation', 'lines'))).toBeNull();
    expect(lineRefusal(refused('invalid_param', 'placed'))).toBeNull();
    expect(lineRefusal(refused('server_busy', null))).toBeNull();
    expect(lineRefusal(null)).toBeNull();
  });
});

describe('orders with their lines', () => {
  it('puts each line under its order and keeps the order they came in', () => {
    const lines = [
      { id: 'l1', order: 'b' },
      { id: 'l2', order: 'a' },
      { id: 'l3', order: 'b' },
      { id: 'l4', order: 'gone' },
    ];
    expect(withLines([{ id: 'b' }, { id: 'a' }, { id: 'c' }], lines)).toEqual([
      { id: 'b', lines: [lines[0], lines[2]] },
      { id: 'a', lines: [lines[1]] },
      { id: 'c', lines: [] },
    ]);
  });
});
