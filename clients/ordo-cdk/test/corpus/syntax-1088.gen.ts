// GENERATED — do not edit; regenerate with `ordo gen ts`.
//
// One corpus program, rebuilt through the builder.
//
// Source of truth: the program's own parsed AST, translated by `ordo_gen::emit`
//
// This file is the GENERATED half of this package. The hand-written
// half is under `src/core/` and is versioned by hand; the boundary
// between them is documented in the package README. An edit here is
// lost the next time the generator runs.

import { entity, g, grant, op, param, synth, t } from '../../src/index.js';

const notes = entity('notes', {
  title: t.text(),
  owner: t.ref('members').optional(),
})
  .accessRead(g.walk(g.any(g.all(g.eq('owner')))))
  .accessWrite(g.walk(g.any(g.all(g.eq('owner')))));

const addNote = op('addNote', { title: t.text() }, (b, p) =>
  [
    b.set('notes', { title: p.title, owner: param('caller') }),
  ]);

const addAdmin = op('addAdmin', { title: t.text() }, (b, p) =>
  [
    b.set('notes', { title: p.title }),
  ]);

const markPaid = op('markPaid', { title: t.text() }, (b, p) =>
  [
    b.set('notes', { title: p.title }),
  ]);

export const ordo: string = synth(
  grant('note_viewer', ['std.notes.list', '/add.*/', '!addAdmin']),
  grant('billing', ['markPaid'], { asItself: true }),
  notes,
  addNote,
  addAdmin,
  markPaid,
);
