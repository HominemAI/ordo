/**
 * The builders — **the skeleton**, and the whole of the hand-designed
 * surface.
 *
 * What lives here is the *chaining shape and the argument order*: that a
 * pipeline is `b.source(…)` followed by steps, that `group` takes keys and
 * then an aggregate object, that a write body returns statements, that an
 * entity's clauses are chained after its fields. Not one word of Ordo's
 * vocabulary is written here — no operator, no function, no aggregate, no
 * scalar type. Those are generated (`src/generated/`), and this file is what
 * they are poured into.
 *
 * The line matters because of what each side costs when it drifts. A word
 * that drifts is a builder that can express something the language cannot (or
 * cannot express something it can) — caught by isomorphism, and prevented by
 * generating it. A *shape* that drifts is an API redesign, which is a human
 * decision and should not be a `git diff` on a generated file.
 */

import type {
  AggNode,
  CondNode,
  Declaration,
  DomainNode,
  EditionNode,
  EntityNode,
  ExprNode,
  ExternalFieldNode,
  ExternalKeyType,
  ExternalNode,
  PeerNode,
  GrantNode,
  FieldKindNode,
  FieldNode,
  GuardClauseNode,
  LetNode,
  ListEachNode,
  ListParamNode,
  OpBodyNode,
  OpNode,
  ParamNode,
  PipelineNode,
  ProjItemNode,
  ScalarType,
  SortKeyNode,
  SourceArgNode,
  SourceNode,
  StepNode,
  TakeCountNode,
  WriteStmtNode,
} from './ir.js';
import { printDeclaration } from './print.js';
import { Routine } from './routine.js';
import { Cond, intDigits, makeParams, param, ValueBase, type Value } from './value.js';

// ── declared types ───────────────────────────────────────────────────────

/**
 * A declared type, plus every modifier the declaration grammar admits.
 *
 * One class for fields and parameters, with a **refusal at the seam** rather
 * than two near-identical classes: a `max` on an entity field and a `sealed`
 * on a parameter are both nonsense, and `entity()`/`op()` say so by name. Two
 * classes would have made `t.money()` need to know which it was about to be,
 * which is a decision the author has not made yet at the moment they write
 * it.
 */
export class TypeSpec {
  readonly kind: FieldKindNode;
  optionalFlag = false;
  uniqueFlag = false;
  indexFlag = false;
  sealedFlag = false;
  indexedFlag = false;
  publicFlag = false;
  refinableFlag = false;
  inlineFlag = false;
  privateFlag = false;
  filledFlag = false;
  normalizeName: string | null = null;
  prevNames: string[] | null = null;
  defaultValue: ExprNode | null = null;
  maxValue: ExprNode | null = null;
  /** `text(64)`: the length bound in characters, from `t.text(64)`. */
  readonly textMax: number | null;

  /**
   * `textMax` is the bound `t.text(n)` passes. The parser takes a positive
   * integer literal that fits a u32 (`scalar_ty`), and only on `text`.
   */
  constructor(kind: FieldKindNode, textMax?: number) {
    this.kind = kind;
    if (textMax !== undefined) {
      if (kind.k !== 'scalar' || kind.ty.name !== 'text') {
        throw new Error('only `text(<n>)` declares a length bound');
      }
      if (!Number.isInteger(textMax) || textMax <= 0 || textMax > 4294967295) {
        throw new Error(
          '`text(<n>)` bounds the length in characters, so `<n>` is a positive integer ' +
            `literal, found \`${String(textMax)}\``,
        );
      }
    }
    this.textMax = textMax ?? null;
  }

  /** `?` — the field admits null, or the parameter is not required. */
  optional(): this {
    this.optionalFlag = true;
    return this;
  }

  unique(): this {
    this.uniqueFlag = true;
    return this;
  }

  /**
   * `index` — a plain single-column index on an open field, the one-field
   * form of the entity clause `index (a, b)`. A sealed field's index is the
   * blind index, `indexed`.
   */
  index(): this {
    this.indexFlag = true;
    return this;
  }

  sealed(): this {
    this.sealedFlag = true;
    return this;
  }

  indexed(): this {
    this.indexedFlag = true;
    return this;
  }

  /** `public` — this field may be served by a public op (field tail). */
  public(): this {
    this.publicFlag = true;
    return this;
  }

  refinable(): this {
    this.refinableFlag = true;
    return this;
  }

  /**
   * `blob inline` — the bytes live in the sealed payload store rather than
   * in the space's object store (DL §2, pin 2).
   *
   * A **storage-tier** modifier, orthogonal to the custody ones, which is
   * why it is a method on the spec rather than an argument to `t.blob()`:
   * DL says the custody tiers and `inline` compose orthogonally, and a
   * constructor argument would make one of them a parameter of the other.
   */
  inline(): this {
    if (this.kind.k !== 'ref' && this.kind.ty.name !== 'blob') {
      throw new Error(
        '`inline` chooses where a blob\'s BYTES are stored, so it is only meaningful ' +
          'on a `blob` field',
      );
    }
    this.inlineFlag = true;
    return this;
  }

  /**
   * `blob private` — client-sealed custody (DL §2): the client encrypts
   * before upload with a passkey-PRF-derived key, and the platform holds
   * no key.
   *
   * Declarable, and refused at every runtime path that cannot serve it —
   * F7 Phase 6 owns the key ceremony and the presigned upload. The builder
   * emits it because a program that cannot SAY `private` cannot be told
   * `private` is not built yet.
   */
  private(): this {
    if (this.kind.k !== 'ref' && this.kind.ty.name !== 'blob') {
      throw new Error(
        '`private` is client-sealed custody over a blob\'s bytes, so it is only ' +
          'meaningful on a `blob` field',
      );
    }
    if (this.sealedFlag) {
      throw new Error(
        '`sealed` seals under the space key and `private` under a key the platform ' +
          'never holds — pick one; together they name two custody positions, not a ' +
          'stronger one',
      );
    }
    this.privateFlag = true;
    return this;
  }

  normalize(name: string): this {
    this.normalizeName = name;
    return this;
  }

  /**
   * `prev(old)` or `prev(first, last)` — the name(s) this field had in the
   * previous version. `entity.field` names a field that moved from another
   * entity. Two names are a merge.
   */
  prev(...names: string[]): this {
    if (names.length === 0) throw new Error('`prev` needs at least one previous field name');
    for (const n of names) {
      if (!/^[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)?$/.test(n)) {
        throw new Error(`\`prev('${n}')\`: a previous name is \`field\` or \`entity.field\``);
      }
    }
    this.prevNames = names;
    return this;
  }

  default(v: Value): this {
    this.defaultValue = v.node;
    return this;
  }

  /**
   * `$today: date filled` — a parameter the generated client fills when
   * the caller leaves it out. It is not a default: the value is never in the
   * artifact, and the door still requires it. A parameter marker only.
   */
  filled(): this {
    this.filledFlag = true;
    return this;
  }

  /**
   * `$n: int <= 200`. Upper bound only — the language has no `>=` and no
   * range form, so neither does this.
   */
  max(v: Value): this {
    this.maxValue = v.node;
    return this;
  }

  /**
   * `<- "column"`: map this field to a column of a foreign table. Only an
   * `external()` takes the result; `entity()` refuses it at the type level.
   *
   * The column is written exactly as the other system spells it and is never
   * inferred from the field name. An external reads a table another system
   * owns, so the words that mean Ordo owns the column are refused here, each
   * with the parser's class.
   */
  column(name: string): MappedSpec {
    const refuse = (cls: string, word: string, why: string): never => {
      throw new Error(`${cls}: \`${word}\` cannot map a foreign column: ${why}`);
    };
    if (this.sealedFlag) refuse('external_sealed', 'sealed', 'Ordo never wrote the value');
    if (this.indexedFlag) refuse('external_sealed', 'indexed', 'the other system owns the index');
    if (this.kind.k === 'ref' && this.kind.owned) {
      refuse('external_owned', 'owned', 'the other system owns the rows');
    }
    if (this.uniqueFlag) refuse('external_unsupported', 'unique', 'the other system owns it');
    if (this.indexFlag) refuse('external_unsupported', 'index', 'the other system owns it');
    if (this.kind.k === 'ref' && this.kind.tree) {
      refuse('external_unsupported', 'tree', 'the other system owns it');
    }
    if (this.normalizeName !== null) {
      refuse('external_unsupported', 'normalize', 'the other system owns the column');
    }
    if (this.prevNames !== null) {
      refuse(
        'external_unsupported',
        'prev',
        'a translation is re-imported on every apply; to follow a renamed column, change the column name',
      );
    }
    if (this.defaultValue !== null) {
      refuse('external_unsupported', 'default', 'Ordo never writes the row');
    }
    if (this.kind.k === 'scalar' && this.kind.ty.name === 'blob') {
      refuse('external_unsupported', 'blob', 'a blob is a handle into Ordo\'s own store; map the column as text or uri');
    }
    for (const [flag, word] of [
      [this.refinableFlag, 'refinable'],
      [this.inlineFlag, 'inline'],
      [this.privateFlag, 'private'],
      [this.maxValue !== null, 'max'],
      [this.filledFlag, 'filled'],
    ] as const) {
      if (flag) refuse('external_unsupported', word, 'an external field takes no such word');
    }
    if (name === '') throw new Error('`column` needs the foreign column\'s name');
    return new MappedSpec(this.kind, this.optionalFlag, this.publicFlag, name);
  }

  /** `owned` — the ownership edge. A ref modifier; a scalar refuses it. */
  owned(): this {
    if (this.kind.k !== 'ref') throw new Error('`owned` marks a ref, not a scalar field');
    (this.kind as { owned: boolean }).owned = true;
    return this;
  }

  /** `tree` — the self-edge that carries the implicit `depth`. */
  tree(): this {
    if (this.kind.k !== 'ref') throw new Error('`tree` marks a ref, not a scalar field');
    (this.kind as { tree: boolean }).tree = true;
    return this;
  }
}

/**
 * A field already mapped to a foreign column, by `.column()`. A different
 * class from {@link TypeSpec} on purpose: `external()` takes only these, so a
 * forgotten column is a type error, and `entity()` takes none of them.
 */
export class MappedSpec {
  readonly #brand = 'mapped' as const;
  readonly kind: FieldKindNode;
  readonly optional: boolean;
  readonly public: boolean;
  readonly column: string;

  constructor(kind: FieldKindNode, optional: boolean, isPublic: boolean, column: string) {
    this.kind = kind;
    this.optional = optional;
    this.public = isPublic;
    this.column = column;
    void this.#brand;
  }
}

/** An external's `id` line, from {@link key}. It takes no `optional` and no `public`. */
export class KeySpec {
  readonly #brand = 'key' as const;
  readonly type: ExternalKeyType;
  readonly column: string;

  constructor(type: ExternalKeyType, column: string) {
    if (column === '') throw new Error('a key needs the foreign column\'s name');
    this.type = type;
    this.column = column;
    void this.#brand;
  }
}

/** `key.int('customer_id')`, `key.text(col)`, `key.uuid(col)`: an external's `id` line. */
export const key = {
  int: (column: string): KeySpec => new KeySpec('int', column),
  text: (column: string): KeySpec => new KeySpec('text', column),
  uuid: (column: string): KeySpec => new KeySpec('uuid', column),
} as const;

function fieldNode(name: string, s: TypeSpec): FieldNode {
  if (s.maxValue !== null) {
    throw new Error(
      `\`${name}\`: \`max\` is a parameter bound, not a field modifier — a field's ` +
        'limit is `check`, which is a row invariant the schema can prove',
    );
  }
  if (s.filledFlag) {
    throw new Error(
      `\`${name}\`: \`filled\` marks a parameter the generated client fills, not a field`,
    );
  }
  return {
    name,
    kind: s.kind,
    optional: s.optionalFlag,
    ...(s.textMax !== null ? { textMax: s.textMax } : {}),
    default: s.defaultValue,
    unique: s.uniqueFlag,
    index: s.indexFlag,
    sealed: s.sealedFlag,
    indexed: s.indexedFlag,
    public: s.publicFlag,
    refinable: s.refinableFlag,
    inline: s.inlineFlag,
    private: s.privateFlag,
    normalize: s.normalizeName,
    prev: s.prevNames,
  };
}

/**
 * One parameter, for an op or a routine. A backend function's `call` takes
 * a `blob` too, so it passes `{ blob: true }`; nothing else does.
 */
export function paramNode(
  name: string,
  s: TypeSpec,
  allow: { readonly blob?: boolean } = {},
): ParamNode {
  if (s.kind.k !== 'scalar') {
    throw new Error(`\`$${name}\`: a parameter takes a scalar type, never a ref`);
  }
  for (const [flag, word] of [
    [s.uniqueFlag, 'unique'],
    [s.indexFlag, 'index'],
    [s.sealedFlag, 'sealed'],
    [s.indexedFlag, 'indexed'],
    [s.publicFlag, 'public'],
    [s.refinableFlag, 'refinable'],
    [s.inlineFlag, 'inline'],
    [s.privateFlag, 'private'],
    [s.normalizeName !== null, 'normalize'],
    [s.prevNames !== null, 'prev'],
  ] as const) {
    if (flag) throw new Error(`\`$${name}\`: \`${word}\` is a field modifier, not a parameter one`);
  }
  const ty: ScalarType = s.kind.ty;
  // The compiler refuses `$f: blob` with class `blob_parameter`, so a
  // builder that emitted one would emit a program that does not deploy.
  // Refusing here means the author is told at the line they wrote rather
  // than by a registration gate reading generated source.
  if (ty.name === 'blob' && allow.blob !== true) {
    throw new Error(
      `\`$${name}\`: bytes are not a JSON wire value, so \`blob\` is not a parameter ` +
        'type — upload through the blob door, which mints the handle',
    );
  }
  // The parser's refusal, word for word (`param_decl`).
  if (s.filledFlag && s.defaultValue !== null) {
    throw new Error(
      `\`$${name}\` is \`filled\` and has a default — \`filled\` says the generated client ` +
        'produces the value when the caller does not, so a default would never be ' +
        'taken; drop one of them',
    );
  }
  return {
    name,
    ty,
    max: s.maxValue,
    ...(s.textMax !== null ? { textMax: s.textMax } : {}),
    ...(s.filledFlag ? { filled: true } : {}),
    default: s.defaultValue,
  };
}

/** The most a list may declare (`<= N`), and the setting's own cap. */
const LIST_MAX_ELEMENTS_CAP = 10_000;

/** A list parameter's declaration, as {@link list} makes it. */
export class ListSpec<F extends Record<string, TypeSpec> = Record<string, TypeSpec>> {
  constructor(
    readonly fields: F,
    readonly max: number | null,
  ) {}
}

/**
 * `$shares: list of { member: id, weight: int = 1 } <= 100`: a write op's
 * parameter that carries many rows. `max` is the op's own limit on the
 * number of elements; the deployment's setting applies as well, and the
 * smaller wins. The op runs over it with {@link each}.
 */
export function list<F extends Record<string, TypeSpec>>(
  fields: F,
  options: { readonly max?: number } = {},
): ListSpec<F> {
  const max = options.max ?? null;
  if (Object.keys(fields).length === 0) {
    throw new Error('list: `list of { … }` needs at least one field');
  }
  if (max !== null && (!Number.isInteger(max) || max < 1 || max > LIST_MAX_ELEMENTS_CAP)) {
    throw new Error(
      `list: \`max\` is a whole number of elements from 1 to ${LIST_MAX_ELEMENTS_CAP}, not ${max}`,
    );
  }
  return new ListSpec(fields, max);
}

/** A list parameter inside an op body: what {@link each} runs over. */
export class ListParam<F extends Record<string, TypeSpec> = Record<string, TypeSpec>> {
  constructor(
    readonly name: string,
    readonly fields: F,
  ) {}

  /** A list is not a value; read here, it was written where one goes. */
  get node(): never {
    throw new Error(
      `\`$${this.name}\` is a list; write its fields inside ` +
        `\`each(p.${this.name}, (element) => …)\``,
    );
  }

  /** The element's fields, each printed `$shares.member`. */
  element(): { readonly [K in keyof F]: Value } {
    const out = Object.create(null) as Record<string, Value>;
    for (const f of Object.keys(this.fields)) out[f] = param(`${this.name}.${f}`);
    return out as { readonly [K in keyof F]: Value };
  }
}

/** `$shares each -> <writes>`, in an op's body. */
export class ListEach {
  constructor(
    readonly list: string,
    readonly statements: readonly WriteStmtNode[],
  ) {}
}

function listNode(name: string, s: ListSpec): ListParamNode {
  const fields = Object.entries(s.fields).map(([f, spec]) => {
    const node = paramNode(`${name}.${f}`, spec);
    if (node.ty.name === 'json') {
      throw new Error(`\`$${name}.${f}\`: an element's field takes a scalar type, not \`json\``);
    }
    if (node.filled) {
      throw new Error(`\`$${name}.${f}\`: \`filled\` marks a parameter, not an element's field`);
    }
    return { ...node, name: f };
  });
  return { name, fields, max: s.max };
}

// ── sources ──────────────────────────────────────────────────────────────

/** `named('cap', p.cap)` — one `$cap: <expr>` binding in a source's parens. */
export function named(name: string, value: Value): SourceArgNode {
  return { k: 'named', name, value: value.node };
}

/** `[*]` */
export function star(): ProjItemNode {
  return { k: 'star' };
}

/** `[*, -memo]` — everything-minus. */
export function minus(name: string): ProjItemNode {
  return { k: 'exclude', name };
}

/** `[label: name]` and `[sale: price - 500]` — rename, or compute. */
export function as_(out: string, value: Value): ProjItemNode {
  return { k: 'named', out, value: value.node };
}

/** What `.pick(…)` accepts: a dotted field name, or one of the items above. */
export type PickItem = string | ProjItemNode;

function pickItem(p: PickItem): ProjItemNode {
  return typeof p === 'string' ? { k: 'field', path: p.split('.') } : p;
}

/** The name a walked path or a call takes as an output. */
function outputName(e: ExprNode): string | undefined {
  return e.k === 'path' ? e.segments.at(-1) : e.k === 'call' ? e.name : undefined;
}

/** `group.displayName` gives `groupDisplayName`. */
function joinedName(words: readonly string[]): string {
  return words.map((w, i) => (i === 0 ? w : w.charAt(0).toUpperCase() + w.slice(1))).join('');
}

/** One output name, one column: a row is read by name (the language refuses the same). */
function checkProjection(items: readonly ProjItemNode[]): void {
  const excluded = new Set(items.flatMap((i) => (i.k === 'exclude' ? [i.name] : [])));
  const seen = new Map<string, readonly string[]>();
  for (const item of items) {
    if (item.k !== 'field' && item.k !== 'named') continue;
    const name = item.k === 'field' ? item.path.at(-1)! : item.out;
    const path = item.k === 'field' ? item.path : item.value.k === 'path' ? item.value.segments : [];
    const first = seen.get(name);
    if (first !== undefined && !excluded.has(name)) {
      const walked = first.length > path.length ? first : path;
      const fix =
        walked.length > 1
          ? `Rename one: as_('${joinedName(walked)}', path('${walked.join("', '")}'))`
          : 'Give one of them another name with as_';
      throw new Error(`two outputs are named \`${name}\`. ${fix}`);
    }
    seen.set(name, path);
  }
}

/** Anything usable as a source: an entity, an op, or a bare name. */
export interface Sourceable {
  sourceName(): string;
}

function sourceName(s: Sourceable | string): string {
  return typeof s === 'string' ? s : s.sourceName();
}

/**
 * One source in a source list, with its call arguments and its projection.
 *
 * The *ordered* `args` method is the honest one: the grammar mixes named
 * bindings and conditions in one comma list, and their order is part of the
 * tree. `where` and `bind` are sugar that appends, for the common case where
 * order is the order they were written.
 */
export class Src implements Sourceable {
  #name: string;
  #args: SourceArgNode[] = [];
  #projection: ProjItemNode[] | null = null;

  constructor(name: string) {
    this.#name = name;
  }

  sourceName(): string {
    return this.#name;
  }

  /** The full argument list, in order. */
  args(...items: (SourceArgNode | Cond)[]): Src {
    const next = this.#clone();
    for (const i of items) {
      next.#args.push(i instanceof Cond ? { k: 'cond', cond: i.node } : i);
    }
    return next;
  }

  /** Append conditions: the entity filter form, and call-form refinement. */
  where(...conds: Cond[]): Src {
    return this.args(...conds);
  }

  /** Append a named binding: `$cap: <expr>`. */
  bind(name: string, value: Value): Src {
    return this.args(named(name, value));
  }

  /**
   * `[…]`. Calling it with nothing is `[]`, which the grammar admits and
   * which is NOT the same as writing no brackets at all.
   */
  pick(...items: PickItem[]): Src {
    const next = this.#clone();
    next.#projection = items.map(pickItem);
    checkProjection(next.#projection);
    return next;
  }

  node(): SourceNode {
    return { name: this.#name, args: [...this.#args], projection: this.#projection };
  }

  #clone(): Src {
    const c = new Src(this.#name);
    c.#args = [...this.#args];
    c.#projection = this.#projection === null ? null : [...this.#projection];
    return c;
  }
}

/** `src('orders')` — a source named by string, for a name with no binding. */
export function src(s: Sourceable | string): Src {
  return new Src(sourceName(s));
}

function toSource(s: Sourceable | string | Src): SourceNode {
  if (s instanceof Src) return s.node();
  return new Src(sourceName(s)).node();
}

// ── sort keys ────────────────────────────────────────────────────────────

/** `sort -total` */
export function desc(v: Value): SortKeyNode {
  return { expr: v.node, desc: true };
}

/** `sort placed` — explicit, for symmetry with {@link desc}. */
export function asc(v: Value): SortKeyNode {
  return { expr: v.node, desc: false };
}

export type SortArg = SortKeyNode | Value | string;

function sortKey(k: SortArg): SortKeyNode {
  if (typeof k === 'string') {
    const descending = k.startsWith('-');
    const name = descending ? k.slice(1) : k;
    return { expr: { k: 'path', segments: name.split('.') }, desc: descending };
  }
  return k instanceof ValueBase ? { expr: k.node, desc: false } : k;
}

// ── the pipeline builder ─────────────────────────────────────────────────

/** A read pipeline under construction. Immutable: every step returns a new one. */
export class Q {
  #lets: LetNode[];
  #sources: SourceNode[];
  #steps: StepNode[];

  constructor(lets: LetNode[], sources: SourceNode[], steps: StepNode[] = []) {
    this.#lets = lets;
    this.#sources = sources;
    this.#steps = steps;
  }

  #with(step: StepNode): Q {
    return new Q(this.#lets, this.#sources, [...this.#steps, step]);
  }

  /** `| <condition>` — the post-source filter stage. */
  where(cond: Cond): Q {
    return this.#with({ k: 'filter', cond: cond.node });
  }

  sort(...keys: SortArg[]): Q {
    return this.#with({ k: 'sort', keys: keys.map(sortKey) });
  }

  /**
   * `take 3`, `take $n`, and `take[plants.id] 1`.
   *
   * Two shapes because the grammar has two: with keys the count follows the
   * bracket list, so the keys come first here too.
   */
  take(n: number | bigint | string | Value): Q;
  take(keys: Value[], n: number | bigint | string | Value): Q;
  take(a: unknown, b?: unknown): Q {
    const keys = Array.isArray(a) ? (a as Value[]).map((k) => k.node) : [];
    const count = (Array.isArray(a) ? b : a) as number | bigint | string | Value;
    let node: TakeCountNode;
    if (count instanceof ValueBase) {
      if (count.node.k !== 'param') {
        throw new Error('`take` takes a literal count or a `$parameter`, nothing else');
      }
      node = { k: 'param', name: count.node.name };
    } else {
      node = { k: 'lit', n: intDigits(count) };
    }
    return this.#with({ k: 'take', keys, n: node });
  }

  /** `group customer { spent: sum total, n: count }` */
  group(keys: Value | Value[], aggs: Record<string, AggNode>): Q {
    const ks = (Array.isArray(keys) ? keys : [keys]).map((k) => k.node);
    if (ks.length === 0) throw new Error('`group` needs keys — a keyless aggregation is `reduce`');
    // Object keys keep the aggregates apart; a key's name can still collide.
    const seen = new Set<string>();
    for (const k of ks) {
      const name = outputName(k);
      if (name !== undefined && seen.has(name)) {
        throw new Error(
          `two group keys are named \`${name}\`. Rename one in a pick before the group`,
        );
      }
      if (name !== undefined) seen.add(name);
      if (name !== undefined && Object.hasOwn(aggs, name)) {
        throw new Error(`\`${name}\` names both a group key and an aggregate. Rename the aggregate`);
      }
    }
    return this.#with({ k: 'group', keys: ks, aggs: namedAggs(aggs) });
  }

  /** `reduce { … }` — a group with no keys: exactly one row. */
  reduce(aggs: Record<string, AggNode>): Q {
    return this.#with({ k: 'reduce', aggs: namedAggs(aggs) });
  }

  distinct(): Q {
    return this.#with({ k: 'distinct' });
  }

  /** `match any <source>` — a semi-join, never a preservation marker. */
  matchAny(s: Sourceable | string | Src): Q {
    return this.#with({ k: 'match', kind: { k: 'any', source: toSource(s) } });
  }

  /** `match none <source>` — an anti-join. */
  matchNone(s: Sourceable | string | Src): Q {
    return this.#with({ k: 'match', kind: { k: 'none', source: toSource(s) } });
  }

  /** `match payee` / `match order.customer` — the duplicate-ref choice. */
  matchRef(...path: string[]): Q {
    const segs = path.flatMap((p) => p.split('.'));
    if (segs.length === 0) throw new Error('`match` needs a ref path');
    return this.#with({ k: 'match', kind: { k: 'ref', path: segs } });
  }

  /** `match on <col>` — the let-key choice. */
  matchOn(col: string): Q {
    return this.#with({ k: 'match', kind: { k: 'on', col } });
  }

  /** `append <source>` — one source form per arm (G8). */
  append(s: Sourceable | string | Src): Q {
    return this.#with({ k: 'append', source: toSource(s) });
  }

  node(): PipelineNode {
    return { lets: [...this.#lets], sources: [...this.#sources], steps: [...this.#steps] };
  }
}

function namedAggs(aggs: Record<string, AggNode>): AggNode[] {
  return Object.entries(aggs).map(([out, a]) => ({ ...a, out }));
}

// ── the write builders ───────────────────────────────────────────────────

export class SetStmt {
  #binding: string | null = null;
  #entity: string;
  #cond: CondNode | null = null;
  #fields: [string, ExprNode][] = [];

  constructor(entity: string, fields?: Record<string, Value>) {
    this.#entity = entity;
    if (fields) this.fields(fields);
  }

  /** `set entity(cond) { … }` — the bulk converge. */
  where(cond: Cond): this {
    this.#cond = cond.node;
    return this;
  }

  fields(fields: Record<string, Value>): this {
    this.#fields = Object.entries(fields).map(([k, v]) => [k, v.node]);
    return this;
  }

  /**
   * `let x = set E { … }` — name this statement's row for later statements
   * in the same group. Only a CREATE may be named, which is derived rather
   * than syntactic, so the refusal is the registration gate's
   * (`unbindable_write`) and not this builder's.
   */
  let_(name: string): this {
    this.#binding = name;
    return this;
  }

  node(): WriteStmtNode {
    return {
      k: 'set',
      binding: this.#binding,
      entity: this.#entity,
      cond: this.#cond,
      fields: this.#fields.map(([a, b]) => [a, b] as const),
    };
  }
}

export class DelStmt {
  #entity: string;
  #cond: CondNode;
  #subtree = false;

  constructor(entity: string, cond: Cond) {
    this.#entity = entity;
    this.#cond = cond.node;
  }

  /** Cascade to every descendant of the anchor. */
  subtree(): this {
    this.#subtree = true;
    return this;
  }

  node(): WriteStmtNode {
    return { k: 'del', entity: this.#entity, cond: this.#cond, subtree: this.#subtree };
  }
}

// ── the op body builder ──────────────────────────────────────────────────

/**
 * What an op's callback is handed. A read body returns a {@link Q}; a write
 * body returns statements. Which one it was decides the op's kind, exactly
 * as the first word of the body does in the language.
 */
export class Body {
  #lets: LetNode[] = [];

  /** `let name = <pipeline>` — a named intermediate, lowered as a CTE. */
  let_(name: string, build: (b: Body) => Q): Body {
    const inner = build(new Body());
    const next = new Body();
    next.#lets = [...this.#lets, { name, pipeline: inner.node() }];
    return next;
  }

  /** The source line: one source, or several joined on one line. */
  source(...sources: (Sourceable | string | Src)[]): Q {
    if (sources.length === 0) throw new Error('a pipeline needs at least one source');
    return new Q([...this.#lets], sources.map(toSource));
  }

  set(entity: Sourceable | string, fields?: Record<string, Value>): SetStmt {
    return new SetStmt(sourceName(entity), fields);
  }

  /**
   * `del entity(cond)`. There is no bare `del entity`: rule 5 settles that a
   * delete without a stated target does not parse, and delete-everything is
   * spelled `del entity(true)` — visible to a reader and to grep. The
   * required `cond` parameter is that rule, in TypeScript.
   */
  del(entity: Sourceable | string, cond: Cond): DelStmt {
    return new DelStmt(sourceName(entity), cond);
  }
}

/** A write statement, or something that can produce one. */
export type WriteLike = SetStmt | DelStmt;

// ── declarations ─────────────────────────────────────────────────────────

/** `domain market @ 1.1.0` */
export function domain(name: string, version?: string): DomainNode {
  return { kind: 'domain', name, version: version ?? null };
}

/**
 * `edition 2`: the language edition the source is written in
 * (`plan-versions.md` §2.6). A source with no edition line is edition 1.
 */
export function edition(n: number): EditionNode {
  if (!Number.isInteger(n) || n < 1 || n > 4294967295) {
    throw new Error(
      `expected an edition number after \`edition\`, found \`${String(n)}\`; write ` +
        '`edition 1`, `edition 2`, ... (a source with no edition line is edition 1)',
    );
  }
  return { kind: 'edition', number: n };
}

export interface EntityOptions {
  /** `entity projects (key: proj)` — the typed-id prefix override. */
  readonly key?: string;
  /** `entity customers (prev: clients)` — the entity's name in the previous version. */
  readonly prev?: string;
}

/** An entity declaration, usable as a source wherever one is wanted. */
export class Entity implements Sourceable {
  readonly kind = 'entity' as const;
  readonly name: string;
  readonly key: string | null;
  readonly prev: string | null;
  readonly fields: FieldNode[];
  accessReadClause: GuardClauseNode | null = null;
  accessWriteClause: GuardClauseNode | null = null;
  aclLevels: string[] | null = null;
  publicMark: 'public' | 'cascade' | null = null;
  uniqueKeys: string[][] = [];
  indexes: string[][] = [];
  checks: CondNode[] = [];
  stdSealedFlag = false;

  constructor(name: string, fields: Record<string, TypeSpec>, options?: EntityOptions) {
    this.name = name;
    this.key = options?.key ?? null;
    if (options?.prev !== undefined && !/^[A-Za-z_][A-Za-z0-9_]*$/.test(options.prev)) {
      throw new Error(`\`${name}\`: \`prev\` is the previous entity name, one bare name`);
    }
    this.prev = options?.prev ?? null;
    this.fields = Object.entries(fields).map(([n, s]) => fieldNode(n, s));
  }

  sourceName(): string {
    return this.name;
  }

  /** Sugar so an entity reads as a source: `products.where(f.active)`. */
  where(...conds: Cond[]): Src {
    return new Src(this.name).where(...conds);
  }

  bind(name: string, value: Value): Src {
    return new Src(this.name).bind(name, value);
  }

  pick(...items: PickItem[]): Src {
    return new Src(this.name).pick(...items);
  }

  args(...items: (SourceArgNode | Cond)[]): Src {
    return new Src(this.name).args(...items);
  }

  /** `unique (a, b)` — the composite spelling only; one column is a modifier. */
  unique(...columns: string[]): this {
    if (columns.length < 2) {
      throw new Error(
        '`unique (a)` is refused: the single-column form is a field modifier ' +
          '(`email: text unique`), and two spellings of one claim could drift',
      );
    }
    this.uniqueKeys.push(columns);
    return this;
  }

  index(...columns: string[]): this {
    this.indexes.push(columns);
    return this;
  }

  check(cond: Cond): this {
    this.checks.push(cond.node);
    return this;
  }

  /** `acl (read, write, admin)` — levels in declaration order, which IS the ordering. */
  acl(...levels: string[]): this {
    this.aclLevels = levels;
    return this;
  }

  /**
   * `std sealed`: the one line that opts this entity's derived std ops into
   * the sealed fields. Without it they derive over the open fields only, so
   * granting the std family cannot disclose a sealed value.
   */
  stdSealed(): this {
    this.stdSealedFlag = true;
    return this;
  }

  /** Entity line `public`: every field of this entity is public. */
  public(): this {
    this.publicMark = 'public';
    return this;
  }

  /** Entity line `public*`: `public`, and every entity owned by this one, transitively. */
  publicAll(): this {
    this.publicMark = 'cascade';
    return this;
  }

  /** `access read <walk>` — G9: one verb without the other is the schema's refusal. */
  accessRead(clause: GuardClauseNode): this {
    this.accessReadClause = clause;
    return this;
  }

  /** `access write <walk>` */
  accessWrite(clause: GuardClauseNode): this {
    this.accessWriteClause = clause;
    return this;
  }

  node(): EntityNode {
    return {
      kind: 'entity',
      name: this.name,
      key: this.key,
      prev: this.prev,
      fields: this.fields,
      accessRead: this.accessReadClause,
      accessWrite: this.accessWriteClause,
      acl: this.aclLevels,
      public: this.publicMark,
      uniqueKeys: this.uniqueKeys,
      indexes: this.indexes,
      checks: this.checks,
      stdSealed: this.stdSealedFlag,
    };
  }
}

export function entity(
  name: string,
  fields: Record<string, TypeSpec>,
  options?: EntityOptions,
): Entity {
  return new Entity(name, fields, options);
}

/**
 * `peer('notes', ['std.notes.list', 'addComment'])`: a local nickname for
 * another Ordo deployment, and the granter's ops this deployment calls
 * through the granter's door (`plan-federation-grants.md` §4). An external
 * with `{ peer: notes, table: 'notes' }` reads the granter's `std.notes.list`,
 * or the op of `uses` named like the table, and `$caller` on it is decided
 * by the granter. The granter's address is the setting `ORDO_PEER_<NAME>_URL`,
 * never the file. Pass the peer to `synth` before the externals that read it.
 */
export class Peer {
  readonly kind = 'peer' as const;
  readonly name: string;
  readonly uses: readonly string[];

  constructor(name: string, uses: readonly string[]) {
    if (!/^[a-z][a-z0-9]*$/.test(name)) {
      throw new Error(
        `peer_name: \`peer ${name}\`: a peer name is lowercase letters and digits, ` +
          'starting with a letter. It is upper-cased into ORDO_PEER_<NAME>_URL',
      );
    }
    this.name = name;
    if (uses === undefined || uses.length === 0) {
      throw new Error(
        `peer_block: \`peer ${name} { }\` names no op. List the granter's ops this ` +
          `deployment calls: peer('${name}', ['std.notes.list'])`,
      );
    }
    const seen = new Set<string>();
    for (const op of uses) {
      if (!/^[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)*$/.test(op)) {
        throw new Error(
          `peer_block: \`peer ${name}\`: \`${op}\` is not an op name. A line is one exact ` +
            "op name of the granter; patterns belong in the granter's grant",
        );
      }
      if (seen.has(op)) {
        throw new Error(`peer_block: \`peer ${name}\` names \`${op}\` twice; keep one`);
      }
      seen.add(op);
    }
    this.uses = [...uses];
  }

  node(): PeerNode {
    return { kind: 'peer', name: this.name, uses: this.uses };
  }
}

/** `peer('notes', ['std.notes.list'])`: see {@link Peer}. */
export function peer(name: string, uses: readonly string[]): Peer {
  return new Peer(name, uses);
}

/** What `grant()` and `grantProvider()` take beside the lines. */
export interface GrantOptions {
  /** `as itself`: calls carrying no person are allowed too. */
  readonly asItself?: boolean;
}

/** One line of a grant: an op name, `'/regex/'`, `'*'`, each optionally after `!`. */
function grantLine(header: string, line: string | Op): string {
  const text = typeof line === 'string' ? line.trim() : line.name;
  const body = text.startsWith('!') ? text.slice(1) : text;
  const ok =
    body === '*' ||
    (body.length > 2 && body.startsWith('/') && body.endsWith('/')) ||
    /^[a-z][A-Za-z0-9]*(\.[A-Za-z][A-Za-z0-9]*)*$/.test(body);
  if (!ok) {
    throw new Error(
      `grant_block: \`${header}\`: \`${text}\` is not a line. A line is an op name ` +
        "('std.notes.get'), a pattern matching whole names ('/add.*/') or every op ('*'), " +
        "and '!' before it takes ops away",
    );
  }
  return text;
}

function grantNode(
  name: string,
  provider: boolean,
  asItself: boolean,
  lines: readonly (string | Op)[],
): GrantNode {
  const header = provider
    ? `grant provider ${name}`
    : asItself
      ? `grant ${name} as itself`
      : `grant ${name}`;
  if (!/^[a-z][a-z0-9_]*$/.test(name)) {
    throw new Error(
      `grant_block: \`${header}\`: a grant name is lowercase letters, digits and underscores, ` +
        'starting with a letter. It is upper-cased into ORDO_GRANTEE_<NAME>_CLIENT',
    );
  }
  if (lines.length === 0) {
    throw new Error(
      `grant_block: \`${header}\` has no line, so it grants nothing. Name the ops it opens`,
    );
  }
  return { kind: 'grant', name, provider, asItself, lines: lines.map((l) => grantLine(header, l)) };
}

/**
 * `grant note_viewer { … }`: the ops the grantee `note_viewer` may call
 * through this deployment's door, on behalf of a person (or as itself with
 * `{ asItself: true }`). The grantee's id is the setting
 * `ORDO_GRANTEE_NOTE_VIEWER_CLIENT`, never the file. Each line is an op (or
 * its name), `'/regex/'`, or `'*'`, optionally after `'!'`; the last line
 * that matches an op decides. Expanded against the ops at apply, and
 * checked by the door on every call from another deployment.
 */
export function grant(
  name: string,
  lines: readonly (string | Op)[],
  options: GrantOptions = {},
): GrantNode {
  return grantNode(name, false, options.asItself === true, lines);
}

/**
 * `grant provider hominem { … }`: every deployment registered at the identity
 * service the sign-in connection `hominem` reaches, on behalf of a person only.
 */
export function grantProvider(name: string, lines: readonly (string | Op)[]): GrantNode {
  return grantNode(name, true, false, lines);
}

/** Where an external's table lives: a schema written out, or a {@link Peer}. */
type ExternalWhere =
  | {
      /** The Postgres schema the foreign table lives in. Never split from `table` on a dot. */
      readonly schema: string;
      readonly peer?: never;
    }
  | {
      /** The other Ordo deployment the table belongs to. */
      readonly peer: Peer;
      readonly schema?: never;
    };

export type ExternalOptions = ExternalWhere & {
  /** `external projects (key: proj)`: the typed-id prefix override. */
  readonly key?: string;
  /** Refused: an external's name follows the other system's table. */
  readonly prev?: never;
  readonly table: string;
  /** Required, and only ever `true`: every space reads every row. */
  readonly shared: true;
};

/** The fields of an external: the key line, and mapped fields. */
export type ExternalFields = { readonly id: KeySpec } & {
  readonly [field: string]: MappedSpec | KeySpec;
};

/** An external declaration: a table another system owns. Read-only, usable as a source. */
export class External implements Sourceable {
  readonly kind = 'external' as const;
  readonly name: string;
  readonly key: string | null;
  readonly schema: string;
  readonly peer: string | null;
  readonly table: string;
  readonly keySpec: KeySpec;
  readonly fields: ExternalFieldNode[];
  publicFlag = false;
  accessReadClause: GuardClauseNode | null = null;

  constructor(name: string, fields: ExternalFields, options: ExternalOptions) {
    if ((options as { shared?: unknown }).shared !== true) {
      throw new Error(`external_not_shared: \`${name}\` needs \`shared: true\``);
    }
    this.name = name;
    if ((options as { prev?: unknown }).prev !== undefined) {
      throw new Error(
        'external_unsupported: `prev` cannot rename an external: a translation is ' +
          're-imported on every apply; to follow a renamed table, change `table`',
      );
    }
    this.key = options.key ?? null;
    if (options.peer !== undefined && options.schema !== undefined) {
      throw new Error(`external ${name}: name a \`schema\` or a \`peer\`, not both`);
    }
    if (options.peer instanceof Peer) {
      this.peer = options.peer.name;
      this.schema = options.peer.name;
    } else if (typeof options.schema === 'string') {
      this.peer = null;
      this.schema = options.schema;
    } else {
      throw new Error(`external ${name}: name a \`schema\` or a \`peer\``);
    }
    this.table = options.table;
    this.keySpec = fields.id;
    if (!(this.keySpec instanceof KeySpec)) {
      throw new Error(`external ${name}: \`id\` is a key line, write \`id: key.int('column')\``);
    }
    this.fields = [];
    for (const [n, spec] of Object.entries(fields)) {
      if (n === 'id') continue;
      if (!(spec instanceof MappedSpec)) {
        throw new Error(
          `external ${name}: \`${n}\` needs \`.column('…')\`; only \`id\` takes a \`key\` helper`,
        );
      }
      this.fields.push({
        name: n,
        kind: spec.kind,
        optional: spec.optional,
        public: spec.public,
        column: spec.column,
      });
    }
  }

  sourceName(): string {
    return this.name;
  }

  where(...conds: Cond[]): Src {
    return new Src(this.name).where(...conds);
  }

  bind(name: string, value: Value): Src {
    return new Src(this.name).bind(name, value);
  }

  pick(...items: PickItem[]): Src {
    return new Src(this.name).pick(...items);
  }

  args(...items: (SourceArgNode | Cond)[]): Src {
    return new Src(this.name).args(...items);
  }

  /** Body line `public`. There is no `publicAll()`: an external owns nothing for the star to reach. */
  public(): this {
    this.publicFlag = true;
    return this;
  }

  /** `access read <walk>`. There is no write: an external is read-only. */
  accessRead(clause: GuardClauseNode): this {
    this.accessReadClause = clause;
    return this;
  }

  node(): ExternalNode {
    return {
      kind: 'external',
      name: this.name,
      key: this.key,
      schema: this.schema,
      peer: this.peer,
      table: this.table,
      keyColumn: this.keySpec.column,
      keyType: this.keySpec.type,
      fields: this.fields,
      public: this.publicFlag,
      accessRead: this.accessReadClause,
    };
  }
}

export function external(
  name: string,
  fields: ExternalFields,
  options: ExternalOptions,
): External {
  return new External(name, fields, options);
}

/** `t.ref(vendors)` / `t.ref('categories')` — the self-reference needs the name. */
export function ref(target: Sourceable | string): TypeSpec {
  return new TypeSpec({ k: 'ref', target: sourceName(target), owned: false, tree: false });
}

/** An op declaration, usable as a composition source. */
export class Op implements Sourceable {
  readonly kind = 'op' as const;
  readonly name: string;
  readonly params: (ParamNode | ListParamNode)[];
  readonly body: OpBodyNode;
  unboundedFlag = false;
  unguardedFlag = false;
  reproducibleFlag = false;
  nopauseFlag = false;
  publicFlag = false;
  downloadFlag = false;

  constructor(name: string, params: (ParamNode | ListParamNode)[], body: OpBodyNode) {
    this.name = name;
    this.params = params;
    this.body = body;
  }

  sourceName(): string {
    return this.name;
  }

  where(...conds: Cond[]): Src {
    return new Src(this.name).where(...conds);
  }

  bind(name: string, value: Value): Src {
    return new Src(this.name).bind(name, value);
  }

  pick(...items: PickItem[]): Src {
    return new Src(this.name).pick(...items);
  }

  args(...items: (SourceArgNode | Cond)[]): Src {
    return new Src(this.name).args(...items);
  }

  unbounded(): this {
    this.unboundedFlag = true;
    return this;
  }

  /** `unguarded` — bypass, which the language makes explicit and greppable. */
  unguarded(): this {
    this.unguardedFlag = true;
    return this;
  }

  reproducible(): this {
    this.reproducibleFlag = true;
    return this;
  }

  /** `nopause`: the op keeps answering while its tenant is paused. */
  nopause(): this {
    this.nopauseFlag = true;
    return this;
  }

  /** `public`: the op runs on the public path (anonymous caller, cached, no guard walk). */
  public(): this {
    this.publicFlag = true;
    return this;
  }

  /**
   * `download`: the op's rows go into a person's own download (`GET /download`).
   * A read over one entity; its fields are the projection, and a blob field brings the files.
   */
  download(): this {
    this.downloadFlag = true;
    return this;
  }

  node(): OpNode {
    return {
      kind: 'op',
      name: this.name,
      params: this.params,
      flags: {
        unbounded: this.unboundedFlag,
        unguarded: this.unguardedFlag,
        reproducible: this.reproducibleFlag,
        nopause: this.nopauseFlag,
        public: this.publicFlag,
        ...(this.downloadFlag ? { download: true } : {}),
      },
      body: this.body,
    };
  }
}

/** The `p.` namespace an op body is handed, typed from its own parameters. */
export type ParamsOf<P> = {
  readonly [K in keyof P]: P[K] extends ListSpec<infer F> ? ListParam<F> : Value;
};

/**
 * `op(name, params, body)`.
 *
 * The body callback is handed the {@link Body} builder and the parameter
 * namespace. It returns a {@link Q} for a read op, or an array of statements
 * for a write group — never both, exactly as the language allows never both.
 *
 * A write group may end in blocks over its list parameters
 * (`each(p.shares, (s) => […])`), after every statement that runs once.
 */
export function op<P extends Record<string, TypeSpec | ListSpec>>(
  name: string,
  params: P,
  build: (b: Body, p: ParamsOf<P>) => Q | WriteLike | ListEach | (WriteLike | ListEach)[],
): Op {
  const paramNodes = Object.entries(params).map(([n, s]) =>
    s instanceof ListSpec ? listNode(n, s) : paramNode(n, s),
  );
  const names: Record<string, Value | ListParam> = makeParams(Object.keys(params));
  for (const [n, s] of Object.entries(params)) {
    if (s instanceof ListSpec) names[n] = new ListParam(n, s.fields);
  }
  const built = build(new Body(), names as ParamsOf<P>);
  if (built instanceof Q) {
    return new Op(name, paramNodes, { k: 'read', pipeline: built.node() });
  }
  const statements: WriteStmtNode[] = [];
  const blocks: ListEachNode[] = [];
  for (const w of Array.isArray(built) ? built : [built]) {
    if (w instanceof ListEach) {
      blocks.push({ list: w.list, statements: w.statements });
    } else if (blocks.length > 0) {
      throw new Error(
        `op ${name}: a write that runs once goes before \`$${blocks[0]?.list} each ->\`, ` +
          'or inside a block to run for each element',
      );
    } else {
      statements.push(w.node());
    }
  }
  if (statements.length === 0 && blocks.length === 0) {
    throw new Error(`op ${name}: a write group needs at least one statement`);
  }
  return new Op(name, paramNodes, {
    k: 'write',
    statements,
    ...(blocks.length > 0 ? { each: blocks } : {}),
  });
}

// ── synth ────────────────────────────────────────────────────────────────

/** Anything `synth` accepts: a declaration, or a builder that produces one. */
export type Synthesizable = Declaration | Peer | Entity | External | Op | Routine;

function declaration(d: Synthesizable): Declaration {
  return d instanceof Peer ||
    d instanceof Entity ||
    d instanceof External ||
    d instanceof Op ||
    d instanceof Routine
    ? d.node()
    : d;
}

/**
 * Emit canonical `.ordo` text.
 *
 * The synthesized file is the artifact that is reviewed, diffed, committed
 * and deployed — builders may loop and abstract, and the output is always the
 * flat readable form. Declarations are printed in the order they are handed
 * over, so the file's layout is the author's.
 */
export function synth(...decls: Synthesizable[]): string {
  const nodes = decls.map(declaration);
  checkExternalRefs(nodes);
  checkPeers(nodes);
  checkGrants(nodes);
  checkEdition(nodes);
  const out = nodes.map(printDeclaration);
  return out.join('\n\n') + '\n';
}

/**
 * Every peer an external reads is passed to `synth`, once, before that
 * external. A block needs no external: it lists the ops it calls. Without
 * its `peer`,
 * `from journal.notes` would read a plain schema named `journal`, so a
 * missing peer is refused here rather than printed.
 */
function checkPeers(nodes: Declaration[]): void {
  const declared = new Set<string>();
  for (const n of nodes) {
    if (n.kind === 'peer') {
      if (declared.has(n.name)) {
        throw new Error(`peer_name: \`peer ${n.name}\` is passed twice; pass it once`);
      }
      declared.add(n.name);
    }
    if (n.kind === 'external' && n.peer !== null) {
      if (!declared.has(n.peer)) {
        throw new Error(
          `peer_undeclared: \`${n.name}\` reads peer \`${n.peer}\`, which is not passed to ` +
            'synth before it. Pass the peer first: synth(journal, entries)',
        );
      }
    }
  }
}

/** One `edition` line at most, as the parser requires (`duplicate_edition`). */
function checkEdition(nodes: Declaration[]): void {
  if (nodes.filter((n) => n.kind === 'edition').length > 1) {
    throw new Error('duplicate_edition: a program has one `edition` line; this is a second');
  }
}

/** Each grant is passed once. What its lines match is decided at apply. */
function checkGrants(nodes: Declaration[]): void {
  const names = new Set<string>();
  for (const n of nodes) {
    if (n.kind !== 'grant') continue;
    const key = `${n.provider ? 'provider ' : ''}${n.name}`;
    if (names.has(key)) {
      throw new Error(
        `grant_block: \`grant ${key}\` is passed twice. Pass one grant with every line`,
      );
    }
    names.add(key);
  }
}

/**
 * An external's ref may name another external of the same file and nothing
 * else: the other system holds no Ordo ids. The parser refuses a ref to a
 * native entity (`external_ref_to_native`); this says so before the text exists.
 */
function checkExternalRefs(nodes: Declaration[]): void {
  const externals = new Set<string>();
  const natives = new Set<string>();
  for (const n of nodes) {
    if (n.kind === 'external') externals.add(n.name);
    else if (n.kind === 'entity') natives.add(n.name);
  }
  for (const n of nodes) {
    if (n.kind !== 'external') continue;
    for (const f of n.fields) {
      if (f.kind.k !== 'ref' || externals.has(f.kind.target)) continue;
      const why = natives.has(f.kind.target)
        ? `\`${f.kind.target}\` is an entity Ordo owns, and the other system holds no Ordo ids`
        : `\`${f.kind.target}\` is not an external declared in this file`;
      throw new Error(
        `external_ref_to_native: \`${n.name}.${f.name}\` refs ${why}. ` +
          'Map the column as a plain field, or declare the target as an external',
      );
    }
  }
}
