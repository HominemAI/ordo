/**
 * `members.principal` in the four places a bare word heads a path. The
 * Rust side parses and binds the same spellings
 * (`crates/ordo-sema/tests/principal_path.rs`).
 */
import { describe, expect, it } from 'vitest';

import { as_, f, op, src, synth, t } from '../src/index.js';

describe('bare principal', () => {
  it('prints in a projection, a predicate, a sort key and a named value', () => {
    const projected = op('q', {}, (q) => q.source(src('members').pick('id', 'principal')));
    expect(synth(projected)).toContain('members[id, principal]');

    const compared = op('q', { x: t.text() }, (q, p) =>
      q.source(src('members').where(f.principal.eq(p.x)).pick('id')),
    );
    expect(synth(compared)).toContain('members(principal == $x)[id]');

    const sorted = op('q', {}, (q) => q.source(src('members').pick('id')).sort(f.principal));
    expect(synth(sorted)).toContain('sort principal');

    const named = op('q', {}, (q) => q.source(src('members').pick(as_('p', f.principal))));
    expect(synth(named)).toContain('members[p: principal]');
  });
});
