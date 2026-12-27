import assert from 'node:assert/strict';
import { test } from 'node:test';
import { reads, refusals } from './settings-reader.mjs';

test('a read is counted, a comment and a test module are not', () => {
  const source = [
    'fn a() { std::env::var("ORDO_A"); }',
    '// std::env::var("ORDO_B")',
    'let env = |k: &str| std::env::var(k).ok();',
    '#[cfg(test)]',
    'mod tests {',
    '    fn t() { std::env::var("ORDO_C"); }',
    '}',
    'fn b() { std::env::vars(); std::env::args(); }',
  ].join('\n');
  assert.equal(reads(source), 3);
});

test('a new read is refused, naming the reader', () => {
  const [r] = refusals({ 'crates/x/src/a.rs': 1 }, {});
  assert.match(r, /crates\/x\/src\/a\.rs reads the environment 1 times, 0 listed/);
  assert.match(r, /ordo_env::Number/);
});

test('the list only shrinks', () => {
  assert.match(refusals({ a: 1 }, { a: 2 })[0], /write 1/);
  assert.match(refusals({}, { a: 2 })[0], /remove the file/);
  assert.deepEqual(refusals({ a: 2 }, { a: 2 }), []);
});
