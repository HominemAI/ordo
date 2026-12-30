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

import { agg, and, as_, asc, bare, cond, dateLit, datetimeLit, decLit, desc, domain, durationLit, each, entity, every, f, fx, g, list, lit, minus, newid, not, now, nul, op, or, path, rel, release, routine, src, star, synth, t, today } from '../../src/index.js';

const members = entity('members', {
  name: t.text(),
  handle: t.text().unique(),
});

const teams = entity('teams', {
  name: t.text(),
  parent: t.ref('teams').optional().tree(),
})
  .publicAll();

const teamMembers = entity('teamMembers', {
  team: t.ref('teams').owned(),
  member: t.ref('members'),
});

const samples = entity('samples', {
  team: t.ref('teams'),
  owner: t.ref('members'),
  label: t.text().refinable(),
  price: t.money(2),
  rate: t.decimal(4).default(decLit('0.0500')),
  weight: t.decimal(3).optional(),
  count: t.int().default(lit(1).neg()),
  cost: t.money().default(lit(0)),
  home: t.uri().optional(),
  taken: t.datetime().default(datetimeLit('2026-01-02T03:04:05Z')),
  day: t.date().optional(),
  wait: t.duration('w').default(durationLit(2, 'w')),
  note: t.text().optional().default(lit('a "quoted" \\ line')),
  flag: t.bool().default(lit(false)),
  tags: t.json().default(lit('[]')),
  extra: t.json().optional().default(nul()),
  meta: t.json().default(lit('{}')),
  due: t.date().default(today()),
  seen: t.datetime().default(now()),
  code: t.id().default(newid()),
  opened: t.date().sealed().default(today()),
})
  .accessRead(g.walk(g.any(g.all(g.bare('team')))))
  .accessWrite(g.walk(g.any(g.all(g.step('team.teamMembers', g.any(g.all(g.eq('member'))))), g.all(g.bare('owner')))));

const words = entity('words', {
  eq: t.int(),
  neg: t.int(),
  node: t.int(),
  add: t.int(),
  value: t.text(),
});

const filters = op('filters', { id: t.id(), cap: t.money(2).max(decLit('10.50')), from: t.date().max(dateLit('2030-01-01')), q: t.text(10) }, (b, p) =>
  b
    .source(src('samples').args(and(f.price.lt(p.cap), f.day.since(durationLit(90, 'd')))).pick('id', 'label'))
    .where(f.label.matches(lit('a.*')))
    .where(or(f.team.under(p.id), f.team.above(p.id)))
    .where(f.label.in(lit('x'), lit('y'), p.q))
    .where(not(or(f.flag.eq(lit(true)), f.count.lt(p.cap.neg()))))
    .where(f.taken.ge(datetimeLit('2026-03-04T05:06:07Z')))
    .where(and(f.wait.lt(durationLit(3, 'mo')), f.wait.gt(durationLit(10, 'ms')), f.wait.ne(durationLit(1, 'y'))))
    .distinct()
    .sort(desc(f.price), asc(f.label))
    .take(5))
  .reproducible();

const exported = op('exported', {}, (b) =>
  b
    .source(src('samples').pick(star(), minus('note'))))
  .download();

const computed = op('computed', {}, (b) =>
  b
    .source(src('samples').pick('team.name', as_('span', f.price.add(f.cost).mul(lit(2)).sub(f.price.div(f.count.sub(lit(1))))), as_('low', f.count.neg()), as_('a', fx.year(f.day).add(fx.month(f.day)).add(fx.week(f.day)).add(fx.day(f.day)).add(fx.hour(f.taken)).add(fx.dow(f.day))), as_('b', fx.abs(f.count).add(fx.round(f.rate)).add(fx.round(f.rate, lit(2))).add(fx.floor(f.rate)).add(fx.ceil(f.rate))), as_('c', fx.mod(f.count, lit(2)).add(fx.least(f.count, lit(2))).add(fx.greatest(f.count, lit(2))).add(fx.hash(f.label))), as_('d', fx.coalesce(f.note, lit('')).add(fx.lower(f.label)).add(fx.trim(f.label))), as_('e', fx.length(f.label)), as_('f', fx.before(f.label, lit('-')).add(fx.after(f.label, lit('-'))).add(fx.text(f.count))), as_('g', fx.int(f.label)), as_('h', fx.bool(f.label)), as_('i', fx.date(f.label)), as_('j', fx.date(f.label, lit('DD/MM/YYYY'))), as_('k', fx.datetime(f.label)))));

const totals = op('totals', {}, (b) =>
  b
    .source(src('samples'))
    .group([f.team, f.owner], { n: agg.count(), flagged: agg.count(f.flag.eq(lit(true))), total: agg.sum(f.price), mean: agg.avg(f.price), low: agg.min(f.price), high: agg.max(f.price), mid: agg.median(f.price), owners: agg.distinct(f.owner), tail: agg.percentile(f.price, '0.95'), names: agg.joined(f.label, ', ') })
    .take([f.team], 3));

const split = op('split', { total: t.money(2) }, (b, p) =>
  b
    .source(src('samples').pick('id', as_('share', fx.allocate(p.total, f.price)), as_('first', fx.allocate(p.total, f.price, 'first')), as_('last', fx.allocate(p.total, f.price, 'last')), as_('big', fx.allocate(p.total, f.price, 'largestShare')))));

const joinedBack = op('joinedBack', {}, (b) =>
  b
    .source(src('samples').pick('id', 'team'))
    .matchOn('team'));

const byRef = op('byRef', {}, (b) =>
  b
    .source(src('samples').pick('id'))
    .matchRef('team.parent'));

const grouped = op('grouped', { a: t.int(), b: t.int(), c: t.int() }, (b, p) =>
  b
    .source(src('samples').pick(as_('p', p.a.add(p.b.add(p.c))), as_('q', p.a.mul(p.b.div(p.c))), as_('r', p.a.add(p.b.sub(p.c))), as_('s', p.a.sub(p.b.sub(p.c))), as_('t', p.a.mul(p.b.mul(p.c))), as_('u', p.a.add(p.b).mul(p.c)), as_('v', p.a.add(p.b).neg()), as_('w', cond([[p.a.gt(lit(0)), lit('it\'s')], [p.a.lt(lit(0)), lit('tab	')]], lit('é'))))));

const chained = op('chained', {}, (b) =>
  b
    .source(src('samples'))
    .where(and(bare(f.flag), and(bare(f.flag), not(bare(f.flag)))))
    .where(and(or(bare(f.flag), or(f.count.gt(lit(0)), f.count.lt(lit(0)))), bare(lit(true)))));

const operators = op('operators', {}, (b) =>
  b
    .source(src('words').args(and(path('eq').eq(lit(1)), path('neg').eq(lit(2)), path('node').eq(lit(3)), path('add').eq(lit(4)), f.value.starts(lit('a')))).pick('eq', 'neg', 'node', 'add')));

const shapes = op('shapes', { id: t.id(), label: t.text() }, (b, p) =>
  [
    b.set('samples', { id: p.id, label: p.label, day: nul() }).let_('made'),
    b.set('samples', { note: f.made.label }).where(f.team.eq(f.made.team)),
    b.del('samples', bare(lit(true))),
  ]);

const inside = op('inside', {}, (b) =>
  b
    .source(src('samples').args(and(f.tags.theme.eq(lit('dark')), path('tags', 'font size').gt(lit(3)), path('tags', '0').eq(lit('x')))))
    .where(and(path('tags', 'a.b').isNull(), path('tags', 'eq').eq(lit(1)), path('tags', 'deep', 'c.d', '2').contains(lit('y')))));

const negated = op('negated', {}, (b) =>
  b
    .source(src('samples').args(f.price.add(f.cost).mul(lit(2)).gt(lit(0))))
    .sort(asc(f.count.neg()), desc(f.cost.neg()), asc(f.count.neg().add(lit(1))), desc(f.count.sub(lit(1)))));

const everyType = op('everyType', { t: t.text().default(lit('x')), i: t.int().max(lit(9)).default(lit(1)), m: t.money(), r: t.decimal(4).max(decLit('1.5')), b: t.bool().default(lit(true)), d: t.date(), at: t.datetime(), w: t.duration('ms'), k: t.id(), u: t.uri(), j: t.json() }, (b, p) =>
  b
    .source(src('samples').args(and(f.label.eq(p.t), f.count.lt(p.i), f.cost.lt(p.m), f.rate.lt(p.r), f.flag.eq(p.b), f.day.eq(p.d), f.taken.gt(p.at), f.wait.gt(p.w), f.id.eq(p.k), f.home.eq(p.u), f.tags.eq(p.j))).pick('id')));

const moved = op('moved', { today: t.date(), now: t.datetime() }, (b, p) =>
  b
    .source(src('samples').args(and(f.day.le(p.today.add(durationLit(1, 'mo'))), f.taken.gt(p.now.sub(durationLit(90, 'm'))), p.today.sub(f.day).le(durationLit(2, 'w')))).pick(as_('a', f.day.add(durationLit(1, 'y'))), as_('b', durationLit(1, 'w').add(f.day)), as_('c', f.day.sub(f.wait)), as_('d', f.day.add(lit(2).mul(durationLit(1, 'mo')))), as_('e', f.taken.add(durationLit(500, 'ms'))), as_('f', f.taken.sub(durationLit(30, 's'))), as_('g', f.taken.add(durationLit(12, 'h'))), as_('h', f.taken.add(durationLit(7, 'd').neg())))))
  .unbounded();

const takeStock = op('takeStock', { team: t.id(), seen: list({ label: t.text(40), count: t.int().max(lit(100)).default(lit(1)), eq: t.bool().default(lit(true)), cost: t.money(), day: t.date().max(dateLit('2030-01-01')), wait: t.duration('ms') }, { max: 200 }), gone: list({ id: t.id() }) }, (b, p) =>
  [
    b.set('samples', { label: lit('stock'), team: p.team }).let_('head'),
    each(p.seen, (e) => [
      b.set('samples', { label: e.label, count: f.count.add(e.count), flag: e.eq, cost: e.cost, day: e.day, wait: e.wait, team: f.head.team }).let_('one'),
      b.set('samples', { flag: lit(false) }).where(f.note.eq(f.one.label)),
    ]),
    each(p.gone, (e) => [
      b.del('samples', f.id.eq(e.id)),
    ]),
  ]);

const retag = op('retag', { rows: list({ id: t.id(), rev: t.int() }) }, (b, p) =>
  [
    each(p.rows, (e) => [
      b.set('samples', { id: e.id, rev: e.rev, flag: lit(true) }),
    ]),
  ]);

const tidy = routine('tidy', { trigger: every('1d') }, (b) => [
    b.del('samples', f.flag.eq(lit(true))),
  ])
  .unbounded()
  .unguarded()
  .reproducible()
  .nopause();

export const ordo: string = synth(
  domain('lab', '2.1'),
  members,
  teams,
  teamMembers,
  samples,
  words,
  filters,
  exported,
  computed,
  totals,
  split,
  joinedBack,
  byRef,
  grouped,
  chained,
  operators,
  shapes,
  inside,
  negated,
  everyType,
  moved,
  takeStock,
  retag,
  tidy,
  release.member.open([rel.remove('teamMembers.member'), rel.reassign('samples.owner', rel.owner)]),
);
