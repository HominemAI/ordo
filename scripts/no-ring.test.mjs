import test from 'node:test';
import assert from 'node:assert/strict';
import { ringRefusal } from './no-ring.mjs';

test('an empty tree is fine', () => {
  assert.equal(ringRefusal({ status: 0, stdout: '', stderr: 'warning: nothing to print.\n' }), null);
});

test('a lock file without ring is fine', () => {
  const stderr = 'error: package ID specification `ring` did not match any packages\n';
  assert.equal(ringRefusal({ status: 101, stdout: '', stderr }), null);
});

test('a tree is refused, with who brings it in and what to do', () => {
  const r = ringRefusal({ status: 0, stdout: 'ring v0.17.14\n└── rustls v0.23.49\n', stderr: '' });
  assert.match(r, /rustls v0\.23\.49/);
  assert.match(r, /default-features = false/);
});

test('a cargo that fails is a refusal, never a pass', () => {
  const r = ringRefusal({ status: 101, stdout: '', stderr: 'error: the lock file needs to be updated' });
  assert.match(r, /nothing was checked/);
});
