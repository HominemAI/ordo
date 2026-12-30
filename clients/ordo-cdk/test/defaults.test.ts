/**
 * The default words: `today`, `now` and `newid`. The round trip through the
 * parser is `corpus/fixture-language`; this file checks the printing.
 */

import { describe, expect, it } from 'vitest';

import { entity, newid, now, synth, t, today } from '../src/index.js';

describe('the default words', () => {
  it('print as the language spells them, after the other marks', () => {
    const e = entity('stamps', {
      due: t.date().default(today()),
      seen: t.datetime().default(now()),
      code: t.id().unique().default(newid()),
      day: t.date().sealed().default(today()),
    });
    expect(synth(e)).toBe(
      [
        'entity stamps {',
        '  due: date = today',
        '  seen: datetime = now',
        '  code: id unique = newid',
        '  day: date sealed = today',
        '}',
        '',
      ].join('\n'),
    );
  });
});
