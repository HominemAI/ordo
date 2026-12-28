/**
 * Backend functions, secrets and `text(n)`. The round trip through the
 * parser is `corpus/fixture-function`; this file checks the refusals, each
 * worded as the parser (or, for an `egress` form and a zero limit, the
 * schema) words it.
 */

import { describe, expect, it } from 'vitest';

import { daily, every, fn, op, secret, synth, t, when } from '../src/index.js';
import type { RoutineTrigger } from '../src/index.js';

const base = { call: {}, code: 'fn/f.js' } as const;

describe('secret', () => {
  it('prints hosts, and the bare signing key', () => {
    expect(
      synth(
        secret('llmKey', ['API.Anthropic.com', 'my-model.example.com', '*.Example.org.', '*']),
        secret('hookKey'),
      ),
    ).toBe(
      [
        'secret llmKey for api.anthropic.com, "my-model.example.com", *.example.org, *',
        '',
        'secret hookKey',
        '',
      ].join('\n'),
    );
  });

  it('keeps the first of a repeated host, as the parser does', () => {
    expect(secret('k', ['a.example.com', 'A.example.com']).hosts).toEqual(['a.example.com']);
  });

  it('refuses what secret_host refuses', () => {
    expect(() => secret('k', ['https://api.example.com'])).toThrow(/is a URL/);
    expect(() => secret('k', ['api.example.com:443'])).toThrow(/names a port/);
    expect(() => secret('k', ['api.*.com'])).toThrow(/not an accepted wildcard/);
    expect(() => secret('k', ['*.123'])).toThrow(/not an accepted wildcard/);
    expect(() => secret('k', ['localhost'])).toThrow(/not a host name/);
    expect(() => secret('k', ['-a.example.com'])).toThrow(/not a host name/);
    expect(() => secret('k', [])).toThrow(/signing key takes no hosts/);
  });
});

describe('fn', () => {
  it('prints every clause in the parser\'s order', () => {
    const one = op('oneNote', {}, (b) => b.source('notes'));
    const suggest = fn('suggest', {
      in: 'notes',
      call: { text: t.text(20000), file: t.blob() },
      code: 'fn/suggest.js',
      egress: ['api.anthropic.com', '*.example.com', '*'],
      secrets: [secret('llmKey', ['api.anthropic.com'])],
      uses: [one, 'retitle'],
      limit: { wall: '30s', cpu: '2s', memory: '64 mb' },
      nopause: true,
    });
    expect(synth(suggest)).toBe(
      [
        'function suggest in notes {',
        '  call($text: text(20000), $file: blob) -> json',
        '  code "fn/suggest.js"',
        '  egress api.anthropic.com, *.example.com, *',
        '  secrets llmKey',
        '  uses oneNote, retitle',
        '  limit wall 30s, cpu 2s, memory 64 mb',
        '  nopause',
        '}',
        '',
      ].join('\n'),
    );
  });

  it('prints `trigger` in place of `call`, and `unguarded` last', () => {
    const text = (trigger: RoutineTrigger, more: { nopause?: boolean; unguarded?: boolean } = {}) =>
      synth(fn('f', { trigger, code: 'fn/f.js', ...more }));
    const body = (...lines: string[]) =>
      ['function f {', ...lines.map((l) => `  ${l}`), '}', ''].join('\n');
    expect(text(every('5m'))).toBe(body('trigger every 5m', 'code "fn/f.js"'));
    expect(text(daily('07:00Z'))).toBe(body('trigger every day 07:00Z', 'code "fn/f.js"'));
    expect(
      text(when('notes.notes.created', { debounce: '90s', coalesce: true }), {
        nopause: true,
        unguarded: true,
      }),
    ).toBe(
      body(
        'trigger when notes.notes.created debounce 90s coalesce',
        'code "fn/f.js"',
        'nopause',
        'unguarded',
      ),
    );
  });

  it('has one wake-up, and `unguarded` only with `trigger`', () => {
    // @ts-expect-error: `call` and `trigger` exclude each other.
    expect(() => fn('f', { ...base, trigger: every('5m') })).toThrow(/has one wake-up/);
    // @ts-expect-error: `unguarded` goes with `trigger`.
    expect(() => fn('f', { ...base, unguarded: true })).toThrow(/called from the page/);
  });

  it('takes a blob in `call`, while an op still refuses one', () => {
    expect(() => fn('f', { ...base, call: { file: t.blob() } })).not.toThrow();
    expect(() => op('o', { file: t.blob() }, (b) => b.source('notes'))).toThrow(
      /not a parameter type/,
    );
  });

  it('refuses an egress host the schema refuses', () => {
    const e = (h: string) => () => fn('f', { ...base, egress: [h] });
    expect(e('api.*.com')).toThrow(/not an accepted wildcard/);
    expect(e('*example.com')).toThrow(/not an accepted wildcard/);
    expect(e('10.0.0.1')).toThrow(/not a host name/);
    expect(e('https://api.example.com')).toThrow(/not a host name/);
    expect(e('localhost')).toThrow(/not a host name/);
    expect(() => fn('f', { ...base, egress: ['*', '*'] })).toThrow(/listed twice/);
  });

  it('refuses limits the parser refuses', () => {
    const l = (limit: object) => () => fn('f', { ...base, limit });
    expect(l({ wall: '30' })).toThrow(/in ms, s, m or h/);
    expect(l({ cpu: '1d' })).toThrow(/in ms, s, m or h/);
    expect(l({ wall: '0s' })).toThrow(/lets nothing run/);
    expect(l({ memory: '64mb' })).toThrow(/write `64 mb`/);
    expect(l({ memory: '64 tb' })).toThrow(/is a size/);
    expect(l({ memory: '0 mb' })).toThrow(/is a size/);
    expect(l({ memory: '99999999999999 gb' })).toThrow(/too large/);
  });

  it('needs a wake-up and `code`', () => {
    expect(() => fn('f', { code: 'fn/f.js' } as never)).toThrow(/no wake-up/);
    expect(() => fn('f', { call: {} } as never)).toThrow(/no `code/);
  });

  it('refuses a secret listed twice', () => {
    expect(() => fn('f', { ...base, secrets: ['k', 'k'] })).toThrow(/listed twice/);
  });
});

describe('text(n)', () => {
  it('refuses a bound that is not a positive integer', () => {
    expect(() => t.text(0)).toThrow(/positive integer/);
    expect(() => t.text(1.5)).toThrow(/positive integer/);
    expect(() => t.text(2 ** 32)).toThrow(/positive integer/);
  });
});
