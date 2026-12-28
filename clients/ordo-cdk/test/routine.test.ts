/**
 * The routine builder prints the text the parser reads (checklist 12a).
 *
 * The corpus covers the clock forms and `debounce`; this file covers what the
 * docs' routines do not: flags, `coalesce`, `let_`, a `del`, an `each` body,
 * and the refusals.
 */

import { describe, expect, it } from 'vitest';

import { daily, each, every, f, lit, path, routine, src, synth, t, when } from '../src/index.js';

describe('routine', () => {
  it('prints a listener routine with flags, coalesce and several writes', () => {
    const r = routine(
      'motionSeen',
      { trigger: when('estate.events.created', { debounce: '30s', coalesce: true }) },
      (b) => [
        b.set('events', { kind: lit('motion-seen') }).where(f.kind.eq(lit('motion'))),
        b.del('events', f.kind.eq(lit('noise'))),
      ],
    )
      .unguarded()
      .nopause();
    expect(synth(r)).toBe(
      [
        'routine motionSeen {',
        '  trigger when estate.events.created debounce 30s coalesce',
        '  run unguarded nopause:',
        '    set events(kind == "motion") { kind: "motion-seen" }',
        '    del events(kind == "noise")',
        '}',
        '',
      ].join('\n'),
    );
  });

  it('prints a daily routine with a domain and a parameter', () => {
    const r = routine(
      'sweep',
      { in: 'estate', trigger: daily('09:00Z'), params: { keep: t.int() } },
      (b) => b.del('alerts', f.status.eq(lit('dismissed'))),
    );
    expect(synth(r)).toBe(
      [
        'routine sweep in estate {',
        '  trigger every day 09:00Z',
        '  run($keep: int):',
        '    del alerts(status == "dismissed")',
        '}',
        '',
      ].join('\n'),
    );
  });

  it('prints an each body: the pipeline, then the writes for each row', () => {
    const r = routine(
      'leaseExpiry',
      { in: 'estate', trigger: daily('08:00Z'), params: { today: t.date() } },
      (b, p) =>
        each(b.source(src('leases').where(f.end.le(p.today)).pick('id', 'unit.name')), [
          b.set('alerts', {
            key: lit('leaseExpiry:').add(f.id),
            title: path('unit', 'name'),
          }),
          b.del('drafts', f.id.eq(f.id)),
        ]),
    );
    expect(synth(r)).toBe(
      [
        'routine leaseExpiry in estate {',
        '  trigger every day 08:00Z',
        '  run($today: date):',
        '    leases(end <= $today)[id, unit.name]',
        '    each ->',
        '      set alerts { key: "leaseExpiry:" + id, title: unit.name }',
        '      del drafts { id: id }',
        '}',
        '',
      ].join('\n'),
    );
  });

  it('prints an each whose rows name their tenant at a peer', () => {
    const r = routine(
      'nightlyUsage',
      { in: 'billing', trigger: daily('02:00Z'), params: { today: t.date() } },
      (b, p) =>
        each(
          b.source(src('accounts').pick('id', 'productTenant', 'meter.total')),
          [b.set('dailyUsage', { account: f.id, day: p.today, total: path('meter', 'total') })],
          { peerAt: { product: 'productTenant' } },
        ),
    );
    expect(synth(r)).toBe(
      [
        'routine nightlyUsage in billing {',
        '  trigger every day 02:00Z',
        '  run($today: date):',
        '    accounts[id, productTenant, meter.total]',
        '    each -> peer product at productTenant',
        '      set dailyUsage { account: id, day: $today, total: meter.total }',
        '}',
        '',
      ].join('\n'),
    );
  });

  it('refuses an each with no writes', () => {
    expect(() =>
      routine('x', { trigger: every('5m') }, (b) => each(b.source('leases'), [])),
    ).toThrow(/at least one write/);
  });

  it('refuses a malformed trigger and an empty body', () => {
    expect(() => every('soon')).toThrow(/is not `<number><unit>`/);
    expect(() => daily('09:00')).toThrow(/UTC/);
    expect(() => routine('x', { trigger: every('5m') }, () => [])).toThrow(/at least one/);
  });

  // Each refusal is the parser's (`trigger.rs`, `duration_secs` and `daily`).
  it('refuses the periods the parser refuses', () => {
    expect(() => every('0m')).toThrow(/a period of zero is not a schedule/);
    expect(() => every('500ms')).toThrow(/below the clock's resolution/);
    expect(() => every('1mo')).toThrow(/not a fixed number of seconds/);
    expect(() => every('1y')).toThrow(/not a fixed number of seconds/);
    expect(() => every('5q')).toThrow(/`q` is not a duration unit/);
    expect(() => every('5')).toThrow(/is not `<number><unit>`/);
    expect(() => every('99999999999999999999s')).toThrow(/is not a whole number/);
    expect(() => every('5 m')).toThrow(/a schedule is/);
    expect(() => when('a.b.created', { debounce: '0s' })).toThrow(/period of zero/);
    expect(() => when('a.b.created', { debounce: '10ms' })).toThrow(/resolution/);
    expect(every('2w')).toEqual({ k: 'clock', schedule: 'every 2w' });
  });

  it('refuses the daily times the parser refuses', () => {
    expect(() => daily('99:99Z')).toThrow(/two-digit `HH:MM` in 24-hour UTC/);
    expect(() => daily('24:00Z')).toThrow(/24-hour UTC/);
    expect(() => daily('23:60Z')).toThrow(/24-hour UTC/);
    expect(() => daily('9:00Z')).toThrow(/two-digit/);
    expect(() => daily('0900Z')).toThrow(/`HH:MM` before the `Z`/);
    expect(daily('23:59Z')).toEqual({ k: 'clock', schedule: 'every day 23:59Z' });
  });

  it('prints a notify line between the trigger and run', () => {
    const r = routine(
      'remind',
      { trigger: every('30s'), notify: { level: 'admin', text: 'A "reminder" is due' } },
      (b) => [b.del('drafts', f.done.eq(lit(true)))],
    );
    expect(synth(r)).toBe(
      [
        'routine remind {',
        '  trigger every 30s',
        '  notify admin "A \\"reminder\\" is due"',
        '  run:',
        '    del drafts(done == true)',
        '}',
        '',
      ].join('\n'),
    );
  });

  it('refuses a notify level that is not a name', () => {
    expect(() =>
      routine(
        'x',
        { trigger: every('5m'), notify: { level: 'site admin', text: 'hi' } },
        (b) => [b.del('drafts', f.done.eq(lit(true)))],
      ),
    ).toThrow(/the acl level whose holders are told/);
  });
});
