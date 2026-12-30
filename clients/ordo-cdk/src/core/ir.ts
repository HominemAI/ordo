/**
 * The IR — a TypeScript mirror of `ordo_syntax`'s AST, and nothing more.
 *
 * **This is the skeleton half of the package.** It is hand-written and
 * hand-versioned; the generated half pours vocabulary into it. The boundary
 * is documented in the README, and the rule that draws it is: a *shape* is
 * the skeleton's (that a comparison has a left, an operator and a right);
 * a *word* is the generator's (that the operators are `== != < <= > >=`, and
 * that they are spelled `.eq() .ne() .lt() .le() .gt() .ge()`).
 *
 * Every node here corresponds one-to-one with a variant of `ast.rs` or
 * `decl.rs`. That correspondence is not decoration: `ordo-gen`'s AST→builder
 * emitter matches exhaustively on the Rust side, so a variant with no node
 * here fails the generator's build. The isomorphism corpus then proves the
 * other direction — everything the builder can express parses.
 *
 * Integers are carried as **digit strings**, not JavaScript numbers. Ordo's
 * `int` is an i128 at lex time and its arithmetic is exact decimal; a literal
 * that round-tripped through an IEEE double would be a different number in
 * the synthesized file than in the source, silently, above 2^53.
 */

export type ExprNode =
  | { readonly k: 'int'; readonly v: string }
  | { readonly k: 'dec'; readonly v: string }
  | { readonly k: 'str'; readonly v: string }
  | { readonly k: 'date'; readonly v: string }
  | { readonly k: 'datetime'; readonly v: string }
  | { readonly k: 'dur'; readonly n: string; readonly unit: string }
  | { readonly k: 'bool'; readonly v: boolean }
  | { readonly k: 'null' }
  | { readonly k: 'param'; readonly name: string }
  | { readonly k: 'path'; readonly segments: readonly string[] }
  | { readonly k: 'neg'; readonly e: ExprNode }
  | { readonly k: 'bin'; readonly op: string; readonly l: ExprNode; readonly r: ExprNode }
  | { readonly k: 'call'; readonly name: string; readonly args: readonly ExprNode[] }
  | {
      readonly k: 'cond';
      readonly arms: readonly { readonly c: CondNode; readonly v: ExprNode }[];
      readonly else: ExprNode;
    };

export type CondNode =
  | { readonly k: 'cmp'; readonly op: string; readonly l: ExprNode; readonly r: ExprNode }
  | { readonly k: 'in'; readonly e: ExprNode; readonly list: readonly ExprNode[] }
  | { readonly k: 'text'; readonly op: string; readonly l: ExprNode; readonly r: ExprNode }
  | { readonly k: 'isnull'; readonly e: ExprNode; readonly negated: boolean }
  | { readonly k: 'since'; readonly e: ExprNode; readonly dur: ExprNode }
  | { readonly k: 'under'; readonly e: ExprNode; readonly id: ExprNode }
  | { readonly k: 'above'; readonly e: ExprNode; readonly id: ExprNode }
  | { readonly k: 'bare'; readonly e: ExprNode }
  | { readonly k: 'and'; readonly items: readonly CondNode[] }
  | { readonly k: 'or'; readonly items: readonly CondNode[] }
  | { readonly k: 'not'; readonly inner: CondNode };

// ── shapes ───────────────────────────────────────────────────────────────

/**
 * A scalar type, with the unit `duration` carries in its declaration and
 * the places `money` carries (`money(2)`; omitted means 0).
 */
export interface ScalarType {
  readonly name: string;
  readonly unit?: string;
  readonly places?: number;
}

export type FieldKindNode =
  | { readonly k: 'scalar'; readonly ty: ScalarType }
  | {
      readonly k: 'ref';
      readonly target: string;
      readonly owned: boolean;
      readonly tree: boolean;
    };

export interface FieldNode {
  readonly name: string;
  readonly kind: FieldKindNode;
  readonly optional: boolean;
  /** `text(64)`: the length bound in characters, beside the type as the AST keeps it. */
  readonly textMax?: number;
  readonly default: ExprNode | null;
  readonly unique: boolean;
  /** `index` — a plain single-column index, the one-field form of `index (a, b)`. */
  readonly index: boolean;
  readonly sealed: boolean;
  readonly indexed: boolean;
  /** `public` — this field may be served by a public op. */
  readonly public: boolean;
  readonly refinable: boolean;
  /** `blob inline` — the bytes ride the sealed payload, not object storage. */
  readonly inline: boolean;
  /** `blob private` — client-sealed; the platform holds no key. */
  readonly private: boolean;
  readonly normalize: string | null;
  /** `prev(…)`: the field's name(s) in the previous version. */
  readonly prev: readonly string[] | null;
}

/**
 * One `and`-group of guard atoms — a single independent authorization path.
 *
 * The parser distributes parenthesized guards into disjunctive normal form
 * rather than keeping a nested node, because three separate rules are stated
 * over "a disjunct" (at least one must reference `$caller`; a create-exempt
 * write guard needs a reverse step in *every* disjunct; the lowering unions
 * one semi-join per disjunct). This builder distributes too, in
 * `core/guard.ts`, so the two cannot answer differently.
 */
export type GuardAtomNode =
  | {
      readonly k: 'cmp';
      readonly path: readonly string[];
      readonly caller: boolean;
      readonly lit: ExprNode | null;
    }
  | { readonly k: 'bare'; readonly path: readonly string[] }
  | { readonly k: 'step'; readonly path: readonly string[]; readonly inner: GuardExprNode };

export interface GuardExprNode {
  readonly disjuncts: readonly (readonly GuardAtomNode[])[];
}

export type GuardClauseNode =
  | { readonly k: 'walk'; readonly expr: GuardExprNode }
  | { readonly k: 'open' };

export interface EntityNode {
  readonly kind: 'entity';
  readonly name: string;
  readonly key: string | null;
  /** `(prev: old)`: the entity's name in the previous version. */
  readonly prev: string | null;
  readonly fields: readonly FieldNode[];
  readonly accessRead: GuardClauseNode | null;
  readonly accessWrite: GuardClauseNode | null;
  readonly acl: readonly string[] | null;
  /** Entity line: `public` is `'public'`, `public*` is `'cascade'`. */
  readonly public: 'public' | 'cascade' | null;
  readonly uniqueKeys: readonly (readonly string[])[];
  readonly indexes: readonly (readonly string[])[];
  readonly checks: readonly CondNode[];
  /** `std sealed`: the derived std ops include the sealed fields. */
  readonly stdSealed: boolean;
}

/** The key column's base type on an external's `id` line. */
export type ExternalKeyType = 'int' | 'text' | 'uuid';

/** One mapped field of an external: `name: text public <- "full_name"`. */
export interface ExternalFieldNode {
  readonly name: string;
  readonly kind: FieldKindNode;
  readonly optional: boolean;
  readonly public: boolean;
  /** The foreign column, printed quoted and exact. */
  readonly column: string;
}

/** `external customers (key: cust) from crm.customers shared { … }` */
export interface ExternalNode {
  readonly kind: 'external';
  readonly name: string;
  readonly key: string | null;
  /** The schema as written: the peer's nickname when `peer` is set. */
  readonly schema: string;
  /** The `peer` this external reads from, or `null` for a plain schema. */
  readonly peer: string | null;
  readonly table: string;
  readonly keyColumn: string;
  readonly keyType: ExternalKeyType;
  readonly fields: readonly ExternalFieldNode[];
  /** The body line `public`. */
  readonly public: boolean;
  readonly accessRead: GuardClauseNode | null;
}

// ── pipelines ────────────────────────────────────────────────────────────

export type SourceArgNode =
  | { readonly k: 'named'; readonly name: string; readonly value: ExprNode }
  | { readonly k: 'cond'; readonly cond: CondNode };

export type ProjItemNode =
  | { readonly k: 'star' }
  | { readonly k: 'exclude'; readonly name: string }
  | { readonly k: 'field'; readonly path: readonly string[] }
  | { readonly k: 'named'; readonly out: string; readonly value: ExprNode };

export interface SourceNode {
  readonly name: string;
  readonly args: readonly SourceArgNode[];
  /** `null` is "no brackets written", which is not the same as `[]`. */
  readonly projection: readonly ProjItemNode[] | null;
}

export interface SortKeyNode {
  readonly expr: ExprNode;
  readonly desc: boolean;
}

export interface AggNode {
  readonly out: string;
  readonly func: string;
  readonly arg: ExprNode | null;
  readonly arg2: ExprNode | null;
  readonly cond: CondNode | null;
}

export type MatchKindNode =
  | { readonly k: 'any'; readonly source: SourceNode }
  | { readonly k: 'none'; readonly source: SourceNode }
  | { readonly k: 'ref'; readonly path: readonly string[] }
  | { readonly k: 'on'; readonly col: string };

export type TakeCountNode =
  | { readonly k: 'lit'; readonly n: string }
  | { readonly k: 'param'; readonly name: string };

export type StepNode =
  | { readonly k: 'filter'; readonly cond: CondNode }
  | { readonly k: 'sort'; readonly keys: readonly SortKeyNode[] }
  | { readonly k: 'take'; readonly keys: readonly ExprNode[]; readonly n: TakeCountNode }
  | { readonly k: 'group'; readonly keys: readonly ExprNode[]; readonly aggs: readonly AggNode[] }
  | { readonly k: 'reduce'; readonly aggs: readonly AggNode[] }
  | { readonly k: 'distinct' }
  | { readonly k: 'match'; readonly kind: MatchKindNode }
  | { readonly k: 'append'; readonly source: SourceNode };

export interface LetNode {
  readonly name: string;
  readonly pipeline: PipelineNode;
}

export interface PipelineNode {
  readonly lets: readonly LetNode[];
  readonly sources: readonly SourceNode[];
  readonly steps: readonly StepNode[];
}

// ── writes and ops ───────────────────────────────────────────────────────

export type WriteStmtNode =
  | {
      readonly k: 'set';
      readonly binding: string | null;
      readonly entity: string;
      readonly cond: CondNode | null;
      readonly fields: readonly (readonly [string, ExprNode])[];
    }
  | {
      readonly k: 'del';
      readonly entity: string;
      readonly cond: CondNode;
      readonly subtree: boolean;
    };

export interface ParamNode {
  readonly name: string;
  readonly ty: ScalarType;
  readonly max: ExprNode | null;
  /** `$t: text(64)`: the length bound in characters. */
  readonly textMax?: number;
  /** `$today: date filled`: the generated client fills it when the caller does not. */
  readonly filled?: boolean;
  readonly default: ExprNode | null;
}

/** `$shares: list of { member: id, weight: int <= 1000 = 1 } <= 100`. */
export interface ListParamNode {
  readonly name: string;
  /** The element's fields, each spelled as a parameter is. */
  readonly fields: readonly ParamNode[];
  /** `<= 100`: the op's own limit on the number of elements. */
  readonly max: number | null;
}

/** `$shares each ->`, and the writes that run once for each element. */
export interface ListEachNode {
  readonly list: string;
  readonly statements: readonly WriteStmtNode[];
}

export interface OpFlagsNode {
  readonly unbounded: boolean;
  readonly unguarded: boolean;
  readonly reproducible: boolean;
  /** `nopause`: the op keeps answering while its tenant is paused (27ar). */
  readonly nopause: boolean;
  /** `public`: the op runs on the public path. */
  readonly public: boolean;
  /** `download`: the op's rows go into a person's own download (`GET /download`). */
  readonly download?: boolean;
}

export type OpBodyNode =
  | { readonly k: 'read'; readonly pipeline: PipelineNode }
  | {
      readonly k: 'write';
      /** The writes that run once, before any block. */
      readonly statements: readonly WriteStmtNode[];
      readonly each?: readonly ListEachNode[];
    };

export interface OpNode {
  readonly kind: 'op';
  readonly name: string;
  readonly params: readonly (ParamNode | ListParamNode)[];
  readonly flags: OpFlagsNode;
  readonly body: OpBodyNode;
}

export interface DomainNode {
  readonly kind: 'domain';
  readonly name: string;
  readonly version: string | null;
}

/** `edition 2`: the language edition the source is written in. Absent is edition 1. */
export interface EditionNode {
  readonly kind: 'edition';
  readonly number: number;
}

/**
 * `[not] entity(inner)`: one condition of a release rule. `inner` is a guard
 * walk whose subject is the seat being released, printed `$member`.
 */
export interface ReleaseAtomNode {
  readonly negated: boolean;
  readonly entity: string;
  readonly inner: GuardExprNode;
}

/** Release conditions in disjunctive normal form, as the parser keeps them. */
export interface ReleaseCondNode {
  readonly disjuncts: readonly (readonly ReleaseAtomNode[])[];
}

export type ReassignTargetNode =
  | { readonly k: 'owner' }
  | {
      readonly k: 'lookup';
      readonly entity: string;
      readonly inner: GuardExprNode;
      readonly field: string;
    };

export type ReleaseEffectNode =
  | { readonly k: 'remove'; readonly entity: string; readonly field: string }
  | {
      readonly k: 'reassign';
      readonly entity: string;
      readonly field: string;
      readonly to: readonly ReassignTargetNode[];
    };

/** `release member open | locked | when …` (checklist 27aq). */
export interface ReleaseNode {
  readonly kind: 'release';
  readonly subject: 'member';
  readonly mode: 'open' | 'locked' | 'when';
  readonly guard: ReleaseCondNode | null;
  readonly effects: readonly ReleaseEffectNode[];
}

/**
 * What starts a routine. The text is the canonical clause body: `every 5m`,
 * `every day 09:00Z`, or `when shop.orders.created debounce 60s coalesce`.
 * Event kinds live inside the pattern, so the closed set stays the parser's.
 */
export type RoutineTriggerNode =
  | { readonly k: 'clock'; readonly schedule: string }
  | { readonly k: 'change'; readonly pattern: string; readonly modifiers: string };

/**
 * `routine name in domain { trigger …  run(…) flags: writes }` (checklist 12a),
 * or `run(…): <pipeline> each -> writes` when `each` is set: the writes run
 * once for each row the pipeline produces.
 */
export interface RoutineNode {
  readonly kind: 'routine';
  readonly name: string;
  readonly domain: string | null;
  readonly trigger: RoutineTriggerNode;
  readonly params: readonly ParamNode[];
  readonly flags: OpFlagsNode;
  readonly each: PipelineNode | null;
  /**
   * `each -> peer <name> at <field>`: per peer, the row's field that holds
   * the id of the tenant each row calls there. Empty: the default space.
   */
  readonly peerAt: readonly { readonly peer: string; readonly field: string }[];
  readonly statements: readonly WriteStmtNode[];
  /**
   * `notify admin "A reminder is due"`, between the trigger and `run`: after
   * a run commits, the holders of `level` on each row it wrote get `text`
   * by email. `null` is no line.
   */
  readonly notify: { readonly level: string; readonly text: string } | null;
}

/** `provider <name> preset <p>` or `kind <k>`, `[, label "…"]`. */
export type AuthProviderNode =
  | { readonly name: string; readonly preset: string; readonly label: string | null }
  | { readonly name: string; readonly kind: string; readonly label: string | null };

/**
 * `auth { … }` (`plan-configuration-in-the-file.md` §2.2). `null` is a
 * clause not written; the compiler fills it with its secure default.
 * Durations are kept as written, `'7d'`.
 */
export interface AuthNode {
  readonly kind: 'auth';
  readonly methods: readonly string[];
  readonly providers: readonly AuthProviderNode[];
  readonly passkeyName: string | null;
  readonly provisioning: {
    readonly mode: 'invite-only' | 'open' | 'domains';
    readonly domains: readonly string[];
  } | null;
  readonly selfServe: boolean | null;
  readonly guest: { readonly on: boolean; readonly keep: string | null } | null;
  readonly linking: { readonly on: boolean; readonly window: string | null } | null;
  readonly secondFactor: string | null;
  readonly userVerification: string | null;
  readonly session: {
    readonly token: string;
    readonly max: string | null;
    readonly tenants: readonly [string, string] | null;
  } | null;
  readonly remember: {
    readonly on: boolean;
    readonly idle: string | null;
    readonly max: string | null;
  } | null;
}

/**
 * `peer notes { std.notes.list }`: a local nickname for another Ordo
 * deployment, and the granter's ops this deployment calls through the
 * granter's door.
 */
export interface PeerNode {
  readonly kind: 'peer';
  readonly name: string;
  readonly uses: readonly string[];
}

/**
 * `grant note_viewer { std.notes.get  /add.*\/  !addAdmin }`: the ops another
 * Ordo deployment may call through this one's door. Each line is an exact op
 * name, a `/regex/` matching whole names, or `*`, optionally after `!`; the
 * last line that matches an op decides. Expanded at apply.
 */
export interface GrantNode {
  readonly kind: 'grant';
  readonly name: string;
  /** `grant provider <name>`: every deployment registered at that identity service. */
  readonly provider: boolean;
  /** `as itself`: calls with no person are allowed too. */
  readonly asItself: boolean;
  readonly lines: readonly string[];
}

/**
 * `secret llmKey for api.anthropic.com, *.example.com`: an app secret the
 * deployment owner sets, and the hosts it may be sent to. No hosts is a
 * signing key (`secret hookKey`), sent nowhere. Hosts are lowercased.
 */
export interface SecretNode {
  readonly kind: 'secret';
  readonly name: string;
  readonly hosts: readonly string[];
}

/**
 * `limit wall 30s, cpu 2s, memory 64 mb`, kept as written. `null` is a
 * limit not written: the deployment's default.
 */
export interface FunctionLimitsNode {
  readonly wall: string | null;
  readonly cpu: string | null;
  readonly memory: string | null;
}

/**
 * `function name [in domain] { call(...) -> json  code "fn/x.js" … }`, or
 * `trigger …` in place of `call` (`plan-backend-functions.md` §4.1). A call
 * answers `json` and is made by a member, the only forms built.
 */
export interface FunctionNode {
  readonly kind: 'function';
  readonly name: string;
  readonly domain: string | null;
  /** What wakes it. `null` is `call(...)`, from the page. */
  readonly trigger: RoutineTriggerNode | null;
  /** The `call(...)` parameters. A triggered function has none. */
  readonly params: readonly ParamNode[];
  readonly code: string;
  /** Exact hosts, `*.example.com` or `*`, lowercased. */
  readonly egress: readonly string[];
  readonly secrets: readonly string[];
  readonly uses: readonly string[];
  readonly limits: FunctionLimitsNode;
  readonly nopause: boolean;
  /** Lifts a change run's bound to the changed rows. */
  readonly unguarded: boolean;
}

/** Anything `synth()` accepts, in written order. */
export type Declaration =
  | DomainNode
  | EditionNode
  | PeerNode
  | GrantNode
  | EntityNode
  | ExternalNode
  | OpNode
  | RoutineNode
  | ReleaseNode
  | AuthNode
  | SecretNode
  | FunctionNode;
