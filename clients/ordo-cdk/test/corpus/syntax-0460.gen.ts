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

import { each, f, list, nul, op, synth, t } from '../../src/index.js';

const openWorkOrder = op('openWorkOrder', { location: t.id(), opened: t.date(), descr: t.text(), items: list({ descr: t.text(), cost: t.money().default(nul()) }, { max: 200 }) }, (b, p) =>
  [
    b.set('workOrders', { location: p.location, opened: p.opened, descr: p.descr }).let_('job'),
    each(p.items, (e) => [
      b.set('workItems', { workOrder: f.job.id, descr: e.descr, cost: e.cost }),
    ]),
  ]);

export const ordo: string = synth(
  openWorkOrder,
);
