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

import { each, fx, list, op, synth, t } from '../../src/index.js';

const splitInvoice = op('splitInvoice', { invoice: t.id(), split: list({ workItem: t.id(), weight: t.int() }), total: t.money() }, (b, p) =>
  [
    each(p.split, (e) => [
      b.set('invoiceLines', { invoice: p.invoice, workItem: e.workItem, amount: fx.allocate(p.total, e.weight) }),
    ]),
  ]);

const splitFee = op('splitFee', { fee: t.id(), split: list({ party: t.id(), weight: t.int() }), total: t.money() }, (b, p) =>
  [
    each(p.split, (e) => [
      b.set('feeLines', { fee: p.fee, party: e.party, amount: fx.allocate(p.total, e.weight, 'last') }),
    ]),
  ]);

export const ordo: string = synth(
  splitInvoice,
  splitFee,
);
