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

import { domain, edition, entity, f, lit, op, src, synth, t } from '../../src/index.js';

const clients = entity('clients', {
  name: t.text(),
  region: t.text().index(),
});

const customers = entity('customers', {
  fullName: t.text().prev('name'),
  label: t.text().prev('firstName', 'lastName'),
  shippingNote: t.text().optional().prev('orders.note'),
  email: t.text().sealed().indexed(),
  code: t.text().unique().index(),
}, { key: 'cust', prev: 'clients' })
  .stdSealed();

const orders = entity('orders', {
  customer: t.ref('customers').owned(),
  placed: t.date().index(),
  total: t.int(),
  seenAt: t.datetime().optional(),
}, { prev: 'purchases' });

const dueToday = op('dueToday', { today: t.date().filled(), limit: t.int().max(lit(50)) }, (b, p) =>
  b
    .source(src('orders').args(f.placed.eq(p.today)).pick('id', 'total'))
    .take(p.limit));

const seenBy = op('seenBy', { now: t.datetime().filled() }, (b, p) =>
  b
    .source(src('orders').args(f.seenAt.le(p.now)).pick('id', 'placed')));

export const ordo: string = synth(
  domain('shop'),
  edition(2),
  clients,
  customers,
  orders,
  dueToday,
  seenBy,
);
