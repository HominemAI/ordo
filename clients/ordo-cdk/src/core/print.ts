/**
 * The printer — IR to canonical `.ordo` text.
 *
 * **Skeleton half**, and the one place the package writes Ordo rather than
 * describes it. Every *word* it prints comes from the IR, which came from the
 * generated vocabulary; what is written here is layout: where the line breaks
 * are, where the parentheses go, and in which order an entity's clauses
 * appear.
 *
 * # Canonical, and what that word can honestly mean today
 *
 * `tooling-and-embedding-plan.md` Track C says `synth` emits canonical
 * `.ordo` *via `ordo fmt`*. There is no `ordo fmt` — `ordoc fmt` is Track A1
 * and unbuilt — so "canonical" here means *this printer's* one spelling, and
 * the isomorphism property is stated against the parser instead of against a
 * formatter: `parse(original)` and `parse(synth(...))` must be the same AST.
 * That is a weaker claim than byte equality and a stronger one than nothing,
 * and it is the claim `ordo-gen/tests/isomorphism.rs` actually checks. When
 * `ordo fmt` lands, this printer becomes its input and the claim tightens to
 * bytes.
 *
 * # Parenthesisation
 *
 * The two rules that matter, both from the grammar rather than from taste:
 *
 * - **Boolean mixing is parenthesized** (spec §1.2). `and` and `or` do not
 *   mix without parentheses, so a nested chain of the other connective is
 *   always wrapped. A nested chain of the *same* connective is wrapped too,
 *   because the parser flattens `a and b and c` into one node and would
 *   otherwise read a printed nesting as the flat form — a different tree.
 * - **Arithmetic follows conventional precedence** (`* /` over `+ -`), left
 *   associative, so a right operand of equal precedence needs parentheses
 *   under every operator. `a * (b / c)` without them reads as `(a * b) / c`,
 *   which rounds differently.
 */

import type {
  AggNode,
  AuthNode,
  CondNode,
  Declaration,
  EntityNode,
  ExternalFieldNode,
  ExternalNode,
  ExprNode,
  FieldNode,
  FunctionNode,
  GuardAtomNode,
  GuardClauseNode,
  GuardExprNode,
  OpNode,
  ListParamNode,
  ParamNode,
  RoutineNode,
  RoutineTriggerNode,
  PipelineNode,
  ProjItemNode,
  ReassignTargetNode,
  ReleaseCondNode,
  ReleaseNode,
  ScalarType,
  SecretNode,
  SortKeyNode,
  SourceNode,
  StepNode,
  WriteStmtNode,
} from './ir.js';

/** Ordo string literal: double quotes, with the escapes the lexer resolves. */
export function strLit(s: string): string {
  let out = '"';
  for (const c of s) {
    if (c === '"') out += '\\"';
    else if (c === '\\') out += '\\\\';
    else if (c === '\n') out += '\\n';
    else if (c === '\t') out += '\\t';
    else if (c === '\r') out += '\\r';
    else out += c;
  }
  return out + '"';
}

const NAME = /^[A-Za-z_][A-Za-z0-9_]*$/;
const POSITION = /^(0|[1-9][0-9]*)$/;

/**
 * A path. A segment that is a name is dotted. A segment that is not, which
 * only a key inside a `json` document can be, is bracketed: a position as
 * its digits (`tags[0]`), anything else as a string (`prefs["my key"]`).
 * The parser reads both spellings of a name-shaped key as one segment, so
 * the dotted one is the canonical one.
 */
export function printPath(segments: readonly string[]): string {
  return segments
    .map((s, i) => {
      if (i === 0) return s;
      if (NAME.test(s)) return `.${s}`;
      if (POSITION.test(s)) return `[${s}]`;
      return `[${strLit(s)}]`;
    })
    .join('');
}

const MUL_DIV = new Set(['*', '/']);

function precedence(op: string): number {
  return MUL_DIV.has(op) ? 2 : 1;
}

export function printExpr(e: ExprNode): string {
  switch (e.k) {
    case 'int':
      return e.v;
    case 'dec':
      return e.v;
    case 'str':
      return strLit(e.v);
    case 'date':
      return e.v;
    case 'datetime':
      return e.v;
    case 'dur':
      return `${e.n}${e.unit}`;
    case 'bool':
      return e.v ? 'true' : 'false';
    case 'null':
      return 'null';
    case 'param':
      return `$${e.name}`;
    case 'path':
      return printPath(e.segments);
    case 'neg':
      // `-1050` is one token to the lexer only when the operand is a bare
      // literal; anything else takes parentheses so `-a * b` cannot be
      // reparsed as `-(a * b)`.
      return e.e.k === 'int' || e.e.k === 'dec'
        ? `-${printExpr(e.e)}`
        : `-(${printExpr(e.e)})`;
    case 'bin': {
      const p = precedence(e.op);
      const l = e.l.k === 'bin' && precedence(e.l.op) < p ? `(${printExpr(e.l)})` : printExpr(e.l);
      const rNeedsParens = e.r.k === 'bin' && precedence(e.r.op) <= p;
      const r = rNeedsParens ? `(${printExpr(e.r)})` : printExpr(e.r);
      return `${l} ${e.op} ${r}`;
    }
    case 'call':
      return `${e.name}(${e.args.map(printExpr).join(', ')})`;
    case 'cond': {
      const arms = e.arms.map((a) => `${printCond(a.c)} -> ${printExpr(a.v)}`);
      return `cond(${[...arms, printExpr(e.else)].join(', ')})`;
    }
  }
}

/** Does this condition need wrapping when it sits inside a chain? */
function chainAtom(c: CondNode): string {
  if (c.k === 'and' || c.k === 'or') return `(${printCond(c)})`;
  return printCond(c);
}

export function printCond(c: CondNode): string {
  switch (c.k) {
    case 'cmp':
      return `${printExpr(c.l)} ${c.op} ${printExpr(c.r)}`;
    case 'in':
      return `${printExpr(c.e)} in (${c.list.map(printExpr).join(', ')})`;
    case 'text':
      return `${printExpr(c.l)} ${c.op} ${printExpr(c.r)}`;
    case 'isnull':
      return `${printExpr(c.e)} is ${c.negated ? 'not null' : 'null'}`;
    case 'since':
      return `${printExpr(c.e)} since ${printExpr(c.dur)}`;
    case 'under':
      return `${printExpr(c.e)} under ${printExpr(c.id)}`;
    case 'above':
      return `${printExpr(c.e)} above ${printExpr(c.id)}`;
    case 'bare':
      return printExpr(c.e);
    case 'and':
      return c.items.map(chainAtom).join(' and ');
    case 'or':
      return c.items.map(chainAtom).join(' or ');
    case 'not':
      // `not` binds to the following comparison or parenthesized group, so
      // anything with an operator of its own is wrapped.
      return c.inner.k === 'bare' ? `not ${printCond(c.inner)}` : `not (${printCond(c.inner)})`;
  }
}

// ── shapes ───────────────────────────────────────────────────────────────

/**
 * A declared type as source spells it: `duration(ms)` with its unit,
 * `money(2)` with its places, the bare word otherwise.
 */
function printType(ty: ScalarType, textMax?: number): string {
  if (textMax !== undefined) return `${ty.name}(${textMax})`;
  if (ty.unit) return `${ty.name}(${ty.unit})`;
  if (ty.places !== undefined) return `${ty.name}(${ty.places})`;
  return ty.name;
}

function printField(f: FieldNode): string {
  let s: string;
  if (f.kind.k === 'ref') {
    s = `${f.name} -> ${f.kind.target}${f.optional ? '?' : ''}`;
    if (f.kind.owned) s += ' owned';
    if (f.kind.tree) s += ' tree';
  } else {
    s = `${f.name}: ${printType(f.kind.ty, f.textMax)}${f.optional ? '?' : ''}`;
  }
  if (f.unique) s += ' unique';
  if (f.index) s += ' index';
  if (f.sealed) s += ' sealed';
  if (f.indexed) s += ' indexed';
  if (f.public) s += ' public';
  if (f.refinable) s += ' refinable';
  if (f.inline) s += ' inline';
  if (f.private) s += ' private';
  if (f.normalize) s += ` normalize(${f.normalize})`;
  if (f.prev) s += ` prev(${f.prev.join(', ')})`;
  if (f.default) s += ` = ${printExpr(f.default)}`;
  return s;
}

/**
 * `subject` is the parameter a guard's own comparison is spelled with:
 * `$caller` in an `access` clause, `$member` inside a release rule. The IR
 * is the same either way; the position decides the word, as the parser's does.
 */
function printGuardAtom(a: GuardAtomNode, subject = '$caller'): string {
  switch (a.k) {
    case 'cmp': {
      const rhs = a.caller ? subject : a.lit ? printExpr(a.lit) : subject;
      return `${a.path.join('.')} == ${rhs}`;
    }
    case 'bare':
      return a.path.join('.');
    case 'step':
      return `${a.path.join('.')}(${printGuardExpr(a.inner, subject)})`;
  }
}

function printGuardExpr(g: GuardExprNode, subject = '$caller'): string {
  // Boolean mixing is parenthesized, and a guard walk is the one place where
  // a whole clause can be a mix: the builder distributes into disjunctive
  // normal form (as the parser does), so a two-disjunct walk whose disjuncts
  // have more than one atom each is exactly `(a and b) or (c and d)` — which
  // does not parse without the parentheses.
  //
  // Found by the isomorphism corpus, in `syntax-examples.md`'s property
  // manager: `access write unit.property.propertiesAccess(member == $caller
  // and level == "write" or member == $caller and level == "admin")`. The
  // printer emitted the flattened form and the parser refused its own guard
  // back — the builder saying something `.ordo` cannot, caught in the
  // direction that matters most.
  const wrap = g.disjuncts.length > 1;
  return g.disjuncts
    .map((d) => {
      const conj = d.map((a) => printGuardAtom(a, subject)).join(' and ');
      return wrap && d.length > 1 ? `(${conj})` : conj;
    })
    .join(' or ');
}

function printGuardClause(g: GuardClauseNode): string {
  return g.k === 'open' ? 'open' : printGuardExpr(g.expr);
}

function printEntity(e: EntityNode): string {
  const opts = [e.key ? `key: ${e.key}` : null, e.prev ? `prev: ${e.prev}` : null].filter(Boolean);
  const head = `entity ${e.name}${opts.length ? ` (${opts.join(', ')})` : ''} {`;
  const lines: string[] = [head];
  for (const f of e.fields) lines.push(`  ${printField(f)}`);
  // Clause order is this printer's, and it is safe to fix because the AST
  // does not record how the author interleaved clauses with fields: `fields`,
  // `unique_keys`, `indexes` and `checks` are separate vectors, so any order
  // reparses to the same tree.
  for (const u of e.uniqueKeys) lines.push(`  unique (${u.join(', ')})`);
  for (const i of e.indexes) lines.push(`  index (${i.join(', ')})`);
  for (const c of e.checks) lines.push(`  check ${printCond(c)}`);
  if (e.stdSealed) lines.push('  std sealed');
  if (e.acl) lines.push(`  acl (${e.acl.join(', ')})`);
  if (e.public) lines.push(e.public === 'cascade' ? '  public*' : '  public');
  if (e.accessRead) lines.push(`  access read ${printGuardClause(e.accessRead)}`);
  if (e.accessWrite) lines.push(`  access write ${printGuardClause(e.accessWrite)}`);
  lines.push('}');
  return lines.join('\n');
}

/** A foreign schema or table: bare when the lexer takes it, quoted otherwise. */
function foreignName(n: string): string {
  return /^[a-z][A-Za-z0-9]*$/.test(n) ? n : strLit(n);
}

function printExternalField(f: ExternalFieldNode): string {
  let s: string;
  if (f.kind.k === 'ref') {
    s = `${f.name} -> ${f.kind.target}${f.optional ? '?' : ''}`;
  } else {
    s = `${f.name}: ${printType(f.kind.ty)}${f.optional ? '?' : ''}`;
  }
  if (f.public) s += ' public';
  return `${s} <- ${strLit(f.column)}`;
}

function printExternal(e: ExternalNode): string {
  const key = e.key ? ` (key: ${e.key})` : '';
  const lines: string[] = [
    `external ${e.name}${key} from ${foreignName(e.schema)}.${foreignName(e.table)} shared {`,
  ];
  // The key line comes first whatever the record order. `int` is the default
  // and is not written.
  lines.push(
    e.keyType === 'int'
      ? `  id <- ${strLit(e.keyColumn)}`
      : `  id: ${e.keyType} <- ${strLit(e.keyColumn)}`,
  );
  for (const f of e.fields) lines.push(`  ${printExternalField(f)}`);
  if (e.public) lines.push('  public');
  if (e.accessRead) lines.push(`  access read ${printGuardClause(e.accessRead)}`);
  lines.push('}');
  return lines.join('\n');
}

// ── pipelines ────────────────────────────────────────────────────────────

function printProjItem(p: ProjItemNode): string {
  switch (p.k) {
    case 'star':
      return '*';
    case 'exclude':
      return `-${p.name}`;
    case 'field':
      return p.path.join('.');
    case 'named':
      return `${p.out}: ${printExpr(p.value)}`;
  }
}

function printSource(s: SourceNode): string {
  let out = s.name;
  if (s.args.length > 0) {
    const args = s.args.map((a) =>
      a.k === 'named' ? `$${a.name}: ${printExpr(a.value)}` : printCond(a.cond),
    );
    out += `(${args.join(', ')})`;
  }
  if (s.projection !== null) {
    out += `[${s.projection.map(printProjItem).join(', ')}]`;
  }
  return out;
}

function printAgg(a: AggNode): string {
  if (a.cond) return `${a.out}: ${a.func}(${printCond(a.cond)})`;
  if (a.arg && a.arg2) return `${a.out}: ${a.func}(${printExpr(a.arg)}, ${printExpr(a.arg2)})`;
  if (a.arg) return `${a.out}: ${a.func} ${printExpr(a.arg)}`;
  return `${a.out}: ${a.func}`;
}

/**
 * A leading `-` is the descending mark, so an ascending key that begins with
 * one is parenthesized.
 */
function printSortKey(k: SortKeyNode): string {
  const e = printExpr(k.expr);
  if (k.desc) return `-${e}`;
  return e.startsWith('-') ? `(${e})` : e;
}

function printStep(s: StepNode): string {
  switch (s.k) {
    case 'filter':
      return `| ${printCond(s.cond)}`;
    case 'sort':
      return `sort ${s.keys.map(printSortKey).join(', ')}`;
    case 'take': {
      const keys = s.keys.length > 0 ? `[${s.keys.map(printExpr).join(', ')}]` : '';
      const n = s.n.k === 'lit' ? s.n.n : `$${s.n.name}`;
      return `take${keys} ${n}`;
    }
    case 'group':
      return `group ${s.keys.map(printExpr).join(', ')} { ${s.aggs.map(printAgg).join(', ')} }`;
    case 'reduce':
      return `reduce { ${s.aggs.map(printAgg).join(', ')} }`;
    case 'distinct':
      return 'distinct';
    case 'match':
      switch (s.kind.k) {
        case 'any':
          return `match any ${printSource(s.kind.source)}`;
        case 'none':
          return `match none ${printSource(s.kind.source)}`;
        case 'ref':
          return `match ${s.kind.path.join('.')}`;
        case 'on':
          return `match on ${s.kind.col}`;
      }
    // eslint-disable-next-line no-fallthrough -- every `match` arm returns
    case 'append':
      return `append ${printSource(s.source)}`;
  }
}

function printPipelineBody(p: PipelineNode, indent: string): string[] {
  const lines = [indent + p.sources.map(printSource).join('  ')];
  for (const s of p.steps) lines.push(indent + '  ' + printStep(s));
  return lines;
}

export function printPipeline(p: PipelineNode, indent: string): string[] {
  const lines: string[] = [];
  for (const l of p.lets) {
    lines.push(`${indent}let ${l.name} =`);
    lines.push(...printPipelineBody(l.pipeline, indent + '  '));
  }
  lines.push(...printPipelineBody(p, indent));
  return lines;
}

// ── writes and ops ───────────────────────────────────────────────────────

/**
 * The addressed-delete spelling, when the condition is exactly `id == <expr>`.
 *
 * The parser lowers `del E { id: $id }` into that condition — "one
 * representation is one behaviour, two could drift" — so the brace form is
 * *unrecoverable from the tree*, and printing the parenthesized form is
 * ordinarily correct: the spec calls both spellings addressed with identical
 * semantics.
 *
 * `subtree` is the exception, and it is not cosmetic. Rule 6 refuses
 * `subtree` after a ranged delete, and "ranged" is decided by which SPELLING
 * was written, not by what the condition happens to say — many anchors mean
 * overlapping subtrees with no coherent order over them. So a subtree delete
 * has to be printed back in the braces, or the parser refuses text the
 * builder produced from a program the parser accepted.
 *
 * Found by the isomorphism corpus (`fixture-market`, `syntax-0476`).
 */
function addressed(w: Extract<WriteStmtNode, { k: 'del' }>): string | null {
  const c = w.cond;
  if (c.k !== 'cmp' || c.op !== '==') return null;
  if (c.l.k !== 'path' || c.l.segments.length !== 1 || c.l.segments[0] !== 'id') return null;
  return `del ${w.entity} { id: ${printExpr(c.r)} }`;
}

function printWrite(w: WriteStmtNode): string {
  if (w.k === 'del') {
    if (w.subtree) {
      const brace = addressed(w);
      if (brace === null) {
        throw new Error(
          `del ${w.entity}: \`subtree\` cascades from ONE anchor, so it is legal only ` +
            'on an addressed delete (`del E { id: $id } subtree`). This condition ' +
            'addresses a range, and the parser refuses the pair — building it here ' +
            'would synthesize text that does not parse.',
        );
      }
      return `${brace} subtree`;
    }
    return `del ${w.entity}(${printCond(w.cond)})`;
  }
  const head = w.binding ? `let ${w.binding} = set ${w.entity}` : `set ${w.entity}`;
  const cond = w.cond ? `(${printCond(w.cond)})` : '';
  const fields = w.fields.map(([k, v]) => `${k}: ${printExpr(v)}`).join(', ');
  return `${head}${cond} { ${fields} }`;
}

/** `name: int <= 5 = 1`, a parameter's own spelling after its `$`. */
function printParam(p: ParamNode): string {
  let s = `${p.name}: ${printType(p.ty, p.textMax)}`;
  if (p.max) s += ` <= ${printExpr(p.max)}`;
  // After the bound and before a default, as `param_decl` reads it.
  if (p.filled) s += ' filled';
  if (p.default) s += ` = ${printExpr(p.default)}`;
  return s;
}

function printParams(params: readonly (ParamNode | ListParamNode)[]): string {
  if (params.length === 0) return '';
  const list = params
    .map((p) => {
      if (!('fields' in p)) return `$${printParam(p)}`;
      const limit = p.max === null ? '' : ` <= ${p.max}`;
      return `$${p.name}: list of { ${p.fields.map(printParam).join(', ')} }${limit}`;
    })
    .join(', ');
  return `(${list})`;
}

// Flag order is the parser's loop order, which accepts any order; this one
// is `OpFlags`' declaration order so two programs that differ only in how
// the author typed them print the same.
function printFlags(flags: OpNode['flags']): string {
  let s = '';
  if (flags.unbounded) s += ' unbounded';
  if (flags.unguarded) s += ' unguarded';
  if (flags.reproducible) s += ' reproducible';
  if (flags.nopause) s += ' nopause';
  if (flags.public) s += ' public';
  if (flags.download) s += ' download';
  return s;
}

/**
 * A write inside `each ->`. An addressed delete prints in its braces there:
 * `del e { id: id }` reads the row's `id`, where `del e(id == id)` reads as
 * a condition on `e` that every row meets. The parser takes both to the
 * same tree.
 */
function printEmission(w: WriteStmtNode): string {
  if (w.k === 'del' && !w.subtree) return addressed(w) ?? printWrite(w);
  return printWrite(w);
}

/** The `trigger` clause, a routine's or a function's. */
function printTrigger(t: RoutineTriggerNode): string {
  if (t.k === 'clock') return `trigger ${t.schedule}`;
  return `trigger when ${t.pattern}${t.modifiers ? ` ${t.modifiers}` : ''}`;
}

function printRoutine(r: RoutineNode): string {
  const head = r.domain ? `routine ${r.name} in ${r.domain} {` : `routine ${r.name} {`;
  const trigger = `  ${printTrigger(r.trigger)}`;
  const run = `  run${printParams(r.params)}${printFlags(r.flags)}:`;
  // `notify` sits between the trigger and `run`, the one place it parses.
  const top = r.notify
    ? [head, trigger, `  notify ${r.notify.level} ${strLit(r.notify.text)}`, run]
    : [head, trigger, run];
  if (r.each) {
    return [
      ...top,
      ...printPipeline(r.each, '    '),
      '    each ->' + r.peerAt.map((a) => ` peer ${a.peer} at ${a.field}`).join(''),
      ...r.statements.map((w) => '      ' + printEmission(w)),
      '}',
    ].join('\n');
  }
  return [...top, ...r.statements.map((w) => '    ' + printWrite(w)), '}'].join('\n');
}

function printOp(o: OpNode): string {
  const head = `op ${o.name}${printParams(o.params)}${printFlags(o.flags)} =`;

  if (o.body.k === 'write') {
    return [
      head,
      ...o.body.statements.map((w) => '  ' + printWrite(w)),
      ...(o.body.each ?? []).flatMap((e) => [
        `  $${e.list} each ->`,
        ...e.statements.map((w) => '    ' + printEmission(w)),
      ]),
    ].join('\n');
  }
  return [head, ...printPipeline(o.body.pipeline, '  ')].join('\n');
}

function printReleaseCond(c: ReleaseCondNode): string {
  // Parenthesized when mixing, as a guard is: the parser refuses `a and b or c`.
  const wrap = c.disjuncts.length > 1;
  return c.disjuncts
    .map((d) => {
      const conj = d
        .map(
          (a) =>
            `${a.negated ? 'not ' : ''}${a.entity}(${printGuardExpr(a.inner, '$member')})`,
        )
        .join(' and ');
      return wrap && d.length > 1 ? `(${conj})` : conj;
    })
    .join(' or ');
}

function printReassignTarget(t: ReassignTargetNode): string {
  return t.k === 'owner'
    ? 'owner'
    : `${t.entity}(${printGuardExpr(t.inner, '$member')}).${t.field}`;
}

function printRelease(r: ReleaseNode): string {
  let head = `release ${r.subject} `;
  head += r.mode === 'when' && r.guard ? `when ${printReleaseCond(r.guard)}` : r.mode;
  if (r.effects.length === 0) return head;
  const lines = r.effects.map((e) =>
    e.k === 'remove'
      ? `  remove ${e.entity}.${e.field}`
      : `  reassign ${e.entity}.${e.field} to ${e.to.map(printReassignTarget).join(' or ')}`,
  );
  return [`${head} {`, ...lines, '}'].join('\n');
}

/**
 * A domain the parser reads bare: dotted labels that each start with a
 * letter. Any other is printed in quotes, `"my-co.example"`.
 */
const BARE_HOST = /^[a-z][a-z0-9]*(\.[a-z][a-z0-9]*)+$/;

function onOff(on: boolean): string {
  return on ? 'on' : 'off';
}

/**
 * `auth { … }`, one clause per line in the order of
 * `AUTH_CLAUSES`. Options follow `on` after a comma.
 */
function printAuth(a: AuthNode): string {
  const lines: string[] = [];
  if (a.methods.length > 0) lines.push(`methods ${a.methods.join(', ')}`);
  for (const p of a.providers) {
    const how = 'preset' in p ? `preset ${p.preset}` : `kind ${p.kind}`;
    lines.push(`provider ${p.name} ${how}${p.label === null ? '' : `, label ${strLit(p.label)}`}`);
  }
  if (a.passkeyName !== null) lines.push(`passkeyName ${strLit(a.passkeyName)}`);
  if (a.provisioning !== null) {
    const p = a.provisioning;
    lines.push(
      p.mode === 'domains'
        ? `provisioning domains ${p.domains.map((d) => (BARE_HOST.test(d) ? d : strLit(d))).join(', ')}`
        : `provisioning ${p.mode}`,
    );
  }
  if (a.selfServe !== null) lines.push(`selfServe ${onOff(a.selfServe)}`);
  if (a.guest !== null) {
    lines.push(`guest ${onOff(a.guest.on)}${a.guest.keep ? `, keep ${a.guest.keep}` : ''}`);
  }
  if (a.linking !== null) {
    lines.push(
      `linking ${onOff(a.linking.on)}${a.linking.window ? `, window ${a.linking.window}` : ''}`,
    );
  }
  if (a.secondFactor !== null) lines.push(`secondFactor ${a.secondFactor}`);
  if (a.userVerification !== null) lines.push(`userVerification ${a.userVerification}`);
  if (a.session !== null) {
    const s = a.session;
    let line = `session token ${s.token}`;
    if (s.max) line += `, max ${s.max}`;
    if (s.tenants) line += `, tenants ${s.tenants[0]} to ${s.tenants[1]}`;
    lines.push(line);
  }
  if (a.remember !== null) {
    const r = a.remember;
    let line = `remember ${onOff(r.on)}`;
    if (r.idle) line += `, idle ${r.idle}`;
    if (r.max) line += `, max ${r.max}`;
    lines.push(line);
  }
  return ['auth {', ...lines.map((l) => `  ${l}`), '}'].join('\n');
}

/**
 * A host, or a `*.` wildcard over one, bare when every label is a word the
 * lexer reads (`BARE_HOST`), in quotes otherwise: `"api-v2.example.com"`.
 * Both read back to the same lowercased host.
 */
function printHost(h: string): string {
  if (h === '*') return h;
  const name = h.startsWith('*.') ? h.slice(2) : h;
  return BARE_HOST.test(name) ? h : strLit(h);
}

/** `secret llmKey for api.anthropic.com, *.example.com`, or `secret hookKey`. */
function printSecret(s: SecretNode): string {
  if (s.hosts.length === 0) return `secret ${s.name}`;
  return `secret ${s.name} for ${s.hosts.map(printHost).join(', ')}`;
}

/**
 * `function name in d { … }`, one clause per line in the order of the
 * parser's clause list. The AST keeps each clause apart, so the order is
 * this printer's.
 */
function printFunction(f: FunctionNode): string {
  const wake = f.trigger ? printTrigger(f.trigger) : `call${printParams(f.params) || '()'} -> json`;
  const lines: string[] = [wake, `code ${strLit(f.code)}`];
  if (f.egress.length > 0) lines.push(`egress ${f.egress.map(printHost).join(', ')}`);
  if (f.secrets.length > 0) lines.push(`secrets ${f.secrets.join(', ')}`);
  if (f.uses.length > 0) lines.push(`uses ${f.uses.join(', ')}`);
  const l = f.limits;
  const limits = [
    l.wall === null ? null : `wall ${l.wall}`,
    l.cpu === null ? null : `cpu ${l.cpu}`,
    l.memory === null ? null : `memory ${l.memory}`,
  ].filter((x) => x !== null);
  if (limits.length > 0) lines.push(`limit ${limits.join(', ')}`);
  if (f.nopause) lines.push('nopause');
  if (f.unguarded) lines.push('unguarded');
  const head = `function ${f.name}${f.domain === null ? '' : ` in ${f.domain}`} {`;
  return [head, ...lines.map((x) => `  ${x}`), '}'].join('\n');
}

/** One declaration, printed. */
export function printDeclaration(d: Declaration): string {
  switch (d.kind) {
    case 'domain':
      return d.version ? `domain ${d.name} @ ${d.version}` : `domain ${d.name}`;
    case 'edition':
      return `edition ${d.number}`;
    case 'peer':
      return [`peer ${d.name} {`, ...d.uses.map((op) => `  ${op}`), '}'].join('\n');
    case 'grant': {
      const head = d.provider
        ? `grant provider ${d.name}`
        : d.asItself
          ? `grant ${d.name} as itself`
          : `grant ${d.name}`;
      return [`${head} {`, ...d.lines.map((l) => `  ${l}`), '}'].join('\n');
    }
    case 'entity':
      return printEntity(d);
    case 'external':
      return printExternal(d);
    case 'op':
      return printOp(d);
    case 'routine':
      return printRoutine(d);
    case 'release':
      return printRelease(d);
    case 'auth':
      return printAuth(d);
    case 'secret':
      return printSecret(d);
    case 'function':
      return printFunction(d);
  }
}
