/**
 * The routine: a named body of writes that runs on a clock or on a change
 * (checklist 12a).
 *
 * **Skeleton half**, like `release.ts`. A routine's body is a write op's
 * body, so it is built with the same calls: `b.set`, `b.del`, `.where()`,
 * `.let_()`. Only the trigger is new, and it is three small constructors.
 *
 * ```ts
 * routine('staleAlerts', { in: 'estate', trigger: every('15m'), params: { today: t.date() } },
 *   (b, p) => [
 *     b.set('alerts', { status: lit('dismissed') })
 *       .where(f.status.eq(lit('active')), f.raised.lt(p.today.sub(durationLit(30, 'd')))),
 *   ],
 * );
 * routine('motionSeen', { trigger: when('estate.events.created', { debounce: '30s', coalesce: true }) },
 *   (b) => [b.del('events', f.kind.eq(lit('noise')))],
 * ).unguarded().nopause();
 * ```
 *
 * A body that reads first is `each(pipeline, writes)`: the writes run once
 * for each row the pipeline produces, and inside their braces the row's
 * fields are named as the pipeline named them (`f.id`, `path('unit', 'name')`).
 *
 * ```ts
 * routine('expire', { trigger: daily('08:00Z'), params: { today: t.date() } },
 *   (b, p) => each(
 *     b.source(src('leases').where(f.end.lt(p.today)).pick('id')),
 *     [b.set('leases', { id: f.id, status: lit('expired') })],
 *   ),
 * );
 * ```
 *
 * Event kinds (`created`, `written`, …) are written inside the `when`
 * pattern string, `<domain>.<entity>.<kind>`, and the parser checks them
 * against its closed set. The builder carries the string and offers no second
 * list of kinds that could drift from the parser's.
 */

import {
  Body,
  ListEach,
  ListParam,
  paramNode,
  type ParamsOf,
  type Q,
  type TypeSpec,
  type WriteLike,
} from './build.js';
import type { PipelineNode, RoutineNode, RoutineTriggerNode, WriteStmtNode } from './ir.js';
import { makeParams, type Value } from './value.js';

/** A routine's trigger, as the clause body prints it. */
export type RoutineTrigger = RoutineTriggerNode;

/** The duration units the language has (`DurationUnit`), and which a period takes. */
const UNITS = new Set(['ms', 's', 'm', 'h', 'd', 'w', 'mo', 'y']);
const U64_MAX = 18446744073709551615n;

/**
 * A schedule period or a debounce window, refused as the parser refuses it
 * (`trigger.rs`, `duration_secs`): `<number><unit>`, never zero, and only
 * the exact-length units. `ms` is below the clock's resolution; `mo` and
 * `y` are not a fixed number of seconds. `whole` is the clause as printed,
 * which the parser's messages quote.
 */
function period(lit: string, whole: string, who: string): void {
  const m = /^([0-9]+)(.*)$/.exec(lit);
  if (m === null || m[2] === '') {
    throw new Error(`${who}: \`${whole}\`: \`${lit}\` is not \`<number><unit>\``);
  }
  const [, digits, unit] = m as unknown as [string, string, string];
  if (BigInt(digits) > U64_MAX) {
    throw new Error(`${who}: \`${whole}\`: \`${digits}\` is not a whole number`);
  }
  if (BigInt(digits) === 0n) {
    throw new Error(`${who}: \`${whole}\`: a period of zero is not a schedule`);
  }
  if (!UNITS.has(unit)) {
    throw new Error(`${who}: \`${whole}\`: \`${unit}\` is not a duration unit`);
  }
  if (unit === 'ms') {
    throw new Error(
      `${who}: \`${whole}\`: \`ms\` is below the clock's resolution — seconds is the floor`,
    );
  }
  if (unit === 'mo' || unit === 'y') {
    throw new Error(
      `${who}: \`${whole}\`: \`${unit}\` is not a fixed number of seconds, so it cannot be a ` +
        'schedule period. Write the days you mean',
    );
  }
}

/** `trigger every 5m`: a fixed period, `<n>` followed by `s`, `m`, `h`, `d` or `w`. */
export function every(periodText: string): RoutineTrigger {
  const schedule = `every ${periodText}`;
  // One word, as the parser splits the clause on whitespace.
  if (periodText.trim() === '' || /\s/.test(periodText)) {
    throw new Error(
      `every: a schedule is \`every day <HH:MM>Z\` or \`every <duration>\`, got \`${schedule}\``,
    );
  }
  period(periodText, schedule, 'every');
  return { k: 'clock', schedule };
}

/**
 * `trigger every day 09:00Z`: once a day at a UTC time. Refused as the
 * parser refuses it (`trigger.rs`, `daily`): the `Z` is required, and the
 * time is two-digit `HH:MM` in 24-hour UTC.
 */
export function daily(time: string): RoutineTrigger {
  const schedule = `every day ${time}`;
  if (!time.endsWith('Z')) {
    throw new Error(
      `daily: \`${schedule}\`: a schedule time must carry the \`Z\` suffix ` +
        '(`every day 08:00Z`). UTC is explicit at the keyboard, never silently implied ' +
        '(definition-language.md §7)',
    );
  }
  const hhmm = time.slice(0, -1);
  if (!hhmm.includes(':')) {
    throw new Error(`daily: \`${schedule}\`: a schedule time is \`HH:MM\` before the \`Z\``);
  }
  const m = /^([0-9]{2}):([0-9]{2})$/.exec(hhmm);
  if (m === null || Number(m[1]) > 23 || Number(m[2]) > 59) {
    throw new Error(
      `daily: \`${schedule}\`: a schedule time is two-digit \`HH:MM\` in 24-hour UTC`,
    );
  }
  return { k: 'clock', schedule };
}

export interface WhenOptions {
  /** `debounce 60s`: wait for the burst to end. */
  readonly debounce?: string;
  /** `coalesce`: at most one pending run. */
  readonly coalesce?: boolean;
}

/** `trigger when shop.orders.created debounce 60s coalesce`: a change in the data. */
export function when(pattern: string, options: WhenOptions = {}): RoutineTrigger {
  const parts: string[] = [];
  if (options.debounce !== undefined) parts.push(`debounce ${options.debounce}`);
  if (options.coalesce) parts.push('coalesce');
  const modifiers = parts.join(' ');
  if (options.debounce !== undefined) {
    if (/\s/.test(options.debounce) || options.debounce === '') {
      throw new Error(`when: \`${modifiers}\`: \`debounce\` takes a duration`);
    }
    // The same rule as a clock period (`Modifiers::parse` calls `duration_secs`).
    period(options.debounce, modifiers, 'when');
  }
  return { k: 'change', pattern, modifiers };
}

export interface RoutineOptions<P extends Record<string, TypeSpec>> {
  /** `routine name in domain`. */
  readonly in?: string;
  readonly trigger: RoutineTrigger;
  /** The `run(…)` parameters, declared exactly as an op's. */
  readonly params?: P;
  /**
   * `notify admin "A reminder is due"`: after a run commits, each person
   * who holds `level` on a row it wrote is told `text` by email. The text
   * is a literal, so no row's detail is in the message.
   */
  readonly notify?: { readonly level: string; readonly text: string };
}

/**
 * The `notify` line, refused as `notify_clause` refuses it: the level is
 * a name, and the text is the message.
 */
function notifyNode(n: RoutineOptions<never>['notify']): RoutineNode['notify'] {
  if (n === undefined) return null;
  if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(n.level)) {
    throw new Error(
      `notify: expected the acl level whose holders are told, as in ` +
        `\`notify admin "A reminder is due"\`, found \`${n.level}\``,
    );
  }
  if (typeof n.text !== 'string') {
    throw new Error(
      `notify: \`notify ${n.level}\` takes the message as a quoted text, as in ` +
        `\`notify ${n.level} "A reminder is due"\``,
    );
  }
  return { level: n.level, text: n.text };
}

/** `<pipeline> each -> <writes>`: a body that reads, then writes per row. */
export class Each {
  readonly pipeline: PipelineNode;
  readonly statements: readonly WriteStmtNode[];
  readonly peerAt: RoutineNode['peerAt'];

  constructor(
    pipeline: PipelineNode,
    statements: readonly WriteStmtNode[],
    peerAt: RoutineNode['peerAt'] = [],
  ) {
    this.pipeline = pipeline;
    this.statements = statements;
    this.peerAt = peerAt;
  }
}

export interface EachOptions {
  /**
   * `each -> peer <name> at <field>`: by peer name, the row's field that
   * holds the id of the tenant each row calls at that peer. A peer not
   * named is called in its default space.
   */
  readonly peerAt?: Readonly<Record<string, string>>;
}

/**
 * `each ->`: run `writes` once for each row `q` produces. Inside the writes'
 * braces, and in an addressed delete's `id`, the names are the row's fields.
 *
 * Over an op's {@link ListParam}, `writes` is a function of the element:
 * `each(p.shares, (s) => [b.set('shares', { member: s.member })])` prints
 * `$shares each ->` and the element's field as `$shares.member`.
 */
export function each(q: Q, writes: WriteLike | WriteLike[], options?: EachOptions): Each;
export function each<F extends Record<string, TypeSpec>>(
  list: ListParam<F>,
  writes: (element: { readonly [K in keyof F]: Value }) => WriteLike | WriteLike[],
): ListEach;
export function each(
  over: Q | ListParam,
  writes: WriteLike | WriteLike[] | ((element: Record<string, Value>) => WriteLike | WriteLike[]),
  options: EachOptions = {},
): Each | ListEach {
  const nodes = (w: WriteLike | WriteLike[], what: string): WriteStmtNode[] => {
    const statements = (Array.isArray(w) ? w : [w]).map((s) => s.node());
    if (statements.length === 0) {
      throw new Error(`each: \`each ->\` needs at least one write to run for each ${what}`);
    }
    return statements;
  };
  if (over instanceof ListParam) {
    if (typeof writes !== 'function') {
      throw new Error(`each: over the list \`$${over.name}\`, the writes are a function of its element`);
    }
    return new ListEach(over.name, nodes(writes(over.element()), 'element'));
  }
  if (typeof writes === 'function') {
    throw new Error('each: over a pipeline, name the row\'s fields with `f`, not with a function');
  }
  const q = over;
  const statements = nodes(writes, 'row');
  const peerAt = Object.entries(options.peerAt ?? {}).map(([peer, field]) => ({ peer, field }));
  return new Each(q.node(), statements, peerAt);
}

/** A routine declaration. Flags chain after it, as on an op. */
export class Routine {
  readonly kind = 'routine' as const;
  readonly name: string;
  readonly domain: string | null;
  readonly trigger: RoutineTrigger;
  readonly params: RoutineNode['params'];
  readonly each: RoutineNode['each'];
  readonly peerAt: RoutineNode['peerAt'];
  readonly statements: RoutineNode['statements'];
  readonly notify: RoutineNode['notify'];
  unboundedFlag = false;
  unguardedFlag = false;
  reproducibleFlag = false;
  nopauseFlag = false;

  constructor(
    name: string,
    domain: string | null,
    trigger: RoutineTrigger,
    params: RoutineNode['params'],
    statements: RoutineNode['statements'],
    each: RoutineNode['each'] = null,
    peerAt: RoutineNode['peerAt'] = [],
    notify: RoutineNode['notify'] = null,
  ) {
    this.peerAt = peerAt;
    this.notify = notify;
    this.name = name;
    this.domain = domain;
    this.trigger = trigger;
    this.params = params;
    this.each = each;
    this.statements = statements;
  }

  unbounded(): this {
    this.unboundedFlag = true;
    return this;
  }

  /** `unguarded`: bypass, which the language makes explicit and greppable. */
  unguarded(): this {
    this.unguardedFlag = true;
    return this;
  }

  reproducible(): this {
    this.reproducibleFlag = true;
    return this;
  }

  /** `nopause`: the routine keeps running while its tenant is paused. */
  nopause(): this {
    this.nopauseFlag = true;
    return this;
  }

  node(): RoutineNode {
    return {
      kind: 'routine',
      name: this.name,
      domain: this.domain,
      trigger: this.trigger,
      params: this.params,
      flags: {
        unbounded: this.unboundedFlag,
        unguarded: this.unguardedFlag,
        reproducible: this.reproducibleFlag,
        nopause: this.nopauseFlag,
        public: false,
      },
      each: this.each,
      peerAt: this.peerAt,
      statements: this.statements,
      notify: this.notify,
    };
  }
}

/**
 * `routine(name, options, body)`.
 *
 * The body callback is handed the same {@link Body} builder and parameter
 * namespace as a write op's, and returns one or more write statements, or
 * an {@link each} over a pipeline.
 */
export function routine<P extends Record<string, TypeSpec> = Record<string, never>>(
  name: string,
  options: RoutineOptions<P>,
  build: (b: Body, p: ParamsOf<P>) => WriteLike | WriteLike[] | Each,
): Routine {
  const params = options.params ?? ({} as P);
  const notify = notifyNode(options.notify);
  const paramNodes = Object.entries(params).map(([n, s]) => paramNode(n, s));
  const p = makeParams(Object.keys(params)) as ParamsOf<P>;
  const built = build(new Body(), p);
  if (built instanceof Each) {
    return new Routine(
      name,
      options.in ?? null,
      options.trigger,
      paramNodes,
      built.statements,
      built.pipeline,
      built.peerAt,
      notify,
    );
  }
  const statements = (Array.isArray(built) ? built : [built]).map((w) => w.node());
  if (statements.length === 0) {
    throw new Error(`routine ${name}: the body needs at least one statement`);
  }
  return new Routine(
    name,
    options.in ?? null,
    options.trigger,
    paramNodes,
    statements,
    null,
    [],
    notify,
  );
}
