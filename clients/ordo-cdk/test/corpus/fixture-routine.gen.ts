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

import { daily, domain, each, entity, every, f, nul, peer, routine, src, synth, t, when } from '../../src/index.js';

const billing = peer('billing', ['std.invoices.list']);

const reminders = entity('reminders', {
  due: t.datetime(),
  fired: t.datetime().optional(),
  tenant: t.text().optional(),
});

const remind = routine('remind', { in: 'notes', trigger: every('30s'), params: { now: t.datetime() }, notify: { level: 'admin', text: 'A reminder is due' } }, (b, p) => [
    b.set('reminders', { fired: p.now }).where(f.due.le(p.now)),
  ]);

const sync = routine('sync', { trigger: daily('06:30Z'), params: { now: t.datetime() }, notify: { level: 'owner', text: 'Billing "sync" ran' } }, (b, p) =>
  each(b
    .source(src('reminders').args(f.fired.eq(nul())).pick('id', 'tenant')), [
    b.set('reminders', { id: f.id, fired: p.now }),
  ], { peerAt: { billing: 'tenant' } }));

const weekly = routine('weekly', { trigger: every('2w') }, (b) => [
    b.del('reminders', f.fired.isNotNull()),
  ]);

const onChange = routine('onChange', { trigger: when('notes.reminders.created', { debounce: '90s', coalesce: true }) }, (b) => [
    b.del('reminders', f.due.isNull()),
  ]);

export const ordo: string = synth(
  domain('notes'),
  billing,
  reminders,
  remind,
  sync,
  weekly,
  onChange,
);
