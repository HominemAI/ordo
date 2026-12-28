/**
 * Backend functions and the secrets they use (`plan-backend-functions.md`
 * §4.1 and §5).
 *
 * **Skeleton half**, like `routine.ts`.
 *
 * ```ts
 * const llmKey = secret('llmKey', ['api.anthropic.com']);
 * const hookKey = secret('hookKey');
 * const suggestTitle = fn('suggestTitle', {
 *   in: 'notes',
 *   call: { text: t.text(20000) },
 *   code: 'fn/suggest-title.js',
 *   egress: ['api.anthropic.com'],
 *   secrets: [llmKey],
 *   uses: [oneNote],
 *   limit: { wall: '30s', memory: '64 mb' },
 * });
 * const nightlyDigest = fn('nightlyDigest', {
 *   in: 'notes',
 *   trigger: daily('07:00Z'),
 *   code: 'fn/digest.js',
 * });
 * synth(domain('notes'), llmKey, hookKey, notes, oneNote, suggestTitle, nightlyDigest);
 * ```
 *
 * The checks below are the parser's (`function_decl`, `secret_decl` and
 * `secret_host` in `ordo-syntax`), plus the schema's checks of an `egress`
 * host's form and of a zero limit, which need nothing but the line itself.
 * What needs the whole program (a secret named but not declared, an op in
 * `uses` that does not exist, a `trigger` that could never fire, a limit
 * over the deployment's ceiling) is left to `ordo check`.
 */

import { paramNode, type Op, type TypeSpec } from './build.js';
import type { FunctionLimitsNode, FunctionNode, SecretNode } from './ir.js';
import type { RoutineTrigger } from './routine.js';

/**
 * The builder's name, in one place: `fn(...)` (owner, 2026-12-26). The
 * expression functions are the `fx` namespace.
 */
export const FUNCTION_BUILDER = 'fn';

const IDENT = /^[A-Za-z_][A-Za-z0-9_]*$/;

const ACCEPTED_FORMS =
  'write an exact host (`api.example.com`), `*.example.com` for every name under it at ' +
  'any depth, or `*` for any host';

function labelOk(l: string): boolean {
  return (
    l.length > 0 &&
    l.length <= 63 &&
    !l.startsWith('-') &&
    !l.endsWith('-') &&
    /^[A-Za-z0-9-]+$/.test(l)
  );
}

/** `ordo_hostpattern`'s `name_ok`: letters, digits and inner hyphens, at most 253 bytes. */
function nameOk(h: string): boolean {
  return h.length > 0 && h.length <= 253 && h.split('.').every(labelOk);
}

/**
 * `HostPattern::parse`: `*`, `*.name` or an exact name, lowercased, one
 * trailing dot dropped. `null` when the text is none of them.
 */
function hostPattern(raw: string): { k: 'any' | 'sub' | 'exact'; text: string } | null {
  const t = raw.trim();
  if (t === '*') return { k: 'any', text: '*' };
  const normal = (h: string): string => (h.endsWith('.') ? h.slice(0, -1) : h).toLowerCase();
  if (t.startsWith('*.')) {
    const s = normal(t.slice(2));
    if (s.includes('*') || !nameOk(s)) return null;
    const last = s.split('.').pop() ?? '';
    if (/^[0-9]+$/.test(last)) return null;
    return { k: 'sub', text: `*.${s}` };
  }
  const h = normal(t);
  if (h.includes('*') || !nameOk(h)) return null;
  return { k: 'exact', text: h };
}

/**
 * One host a secret is bound to, as `secret_host` reads it, with its
 * refusals. Returns the host lowercased.
 */
function secretHost(name: string, text: string): string {
  const refuse = (why: string): never => {
    throw new Error(`invalid_secret_host: secret \`${name}\`: \`${text}\` ${why}`);
  };
  if (text.includes('://') || text.includes('/')) {
    refuse('is a URL; a secret is bound to a host name such as `api.example.com`');
  }
  if (text.includes(':')) {
    refuse('names a port; a secret is bound to a host name, on any port');
  }
  if (text.includes('*')) {
    const p = hostPattern(text);
    if (p === null) refuse(`is not an accepted wildcard: ${ACCEPTED_FORMS}`);
    return p!.text;
  }
  const host = text.toLowerCase();
  const labels = host.split('.');
  if (host.length > 253 || labels.length < 2 || !labels.every(labelOk)) {
    refuse('is not a host name such as `api.example.com`');
  }
  return host;
}

/**
 * `secret llmKey for api.anthropic.com, *.example.com` with hosts, or the
 * bare `secret hookKey`, a signing key sent nowhere. The value is never in
 * the program: the deployment owner sets it with `ordo secret set`.
 */
export function secret(name: string, hosts?: readonly string[]): SecretNode {
  if (!IDENT.test(name)) throw new Error(`secret: \`${name}\` is not a secret name`);
  if (hosts === undefined) return { kind: 'secret', name, hosts: [] };
  if (hosts.length === 0) {
    throw new Error(
      `secret \`${name}\`: expected a host name, such as \`api.example.com\`. ` +
        `A signing key takes no hosts: \`secret('${name}')\``,
    );
  }
  const out: string[] = [];
  for (const h of hosts) {
    const host = secretHost(name, h);
    // The parser keeps the first of a repeated host and drops the rest.
    if (!out.includes(host)) out.push(host);
  }
  return { kind: 'secret', name, hosts: out };
}

/** Two or more labels, and a last label that is not all digits (`is_dns_name`). */
function isDnsName(h: string): boolean {
  const labels = h.split('.');
  if (labels.length < 2 || h.length > 253) return false;
  const ok = labels.every(
    (l) =>
      l.length > 0 &&
      l.length <= 63 &&
      !l.startsWith('-') &&
      !l.endsWith('-') &&
      /^[a-z0-9-]+$/.test(l),
  );
  return ok && !/^[0-9]+$/.test(labels[labels.length - 1]!);
}

/** One `egress` entry, lowercased, with `check_egress`'s refusals. */
function egressHost(fn: string, raw: string): string {
  const lower = raw.toLowerCase();
  const p = hostPattern(lower);
  if (p === null && lower.includes('*')) {
    throw new Error(`function \`${fn}\`: \`${lower}\` is not an accepted wildcard: ${ACCEPTED_FORMS}`);
  }
  if (p === null || (p.k === 'exact' && !isDnsName(p.text))) {
    throw new Error(
      `function \`${fn}\`: \`${lower}\` is not a host name: write a DNS name such as ` +
        '`api.openai.com`, `*.example.com` or `*` (an address or a scheme is refused)',
    );
  }
  return p.text;
}

const LIMIT_DURATION = /^([0-9]+)(ms|s|m|h)$/;
const LIMIT_SIZE = /^([0-9]+) (kb|mb|gb)$/;

function limitDuration(fn: string, which: 'wall' | 'cpu', v: string): string {
  const m = LIMIT_DURATION.exec(v);
  if (m === null) {
    throw new Error(
      `function \`${fn}\`: a \`${which}\` limit is in ms, s, m or h, such as \`${which} 30s\`; ` +
        `found \`${v}\``,
    );
  }
  if (/^0+$/.test(m[1]!)) throw new Error(`a \`${which}\` limit of 0 lets nothing run`);
  return v;
}

function limitSize(fn: string, v: string): string {
  const m = LIMIT_SIZE.exec(v);
  if (m === null) {
    const glued = /^([0-9]+)(kb|mb|gb)$/.exec(v);
    throw new Error(
      `function \`${fn}\`: a \`memory\` limit is a size, such as \`memory 64 mb\`; ` +
        (glued ? `write \`${glued[1]} ${glued[2]}\`` : `found \`${v}\``),
    );
  }
  if (/^0+$/.test(m[1]!)) {
    throw new Error(
      `function \`${fn}\`: a \`memory\` limit is a size, such as \`memory 64 mb\`; found \`${v}\``,
    );
  }
  const mult = { kb: 1n << 10n, mb: 1n << 20n, gb: 1n << 30n }[m[2] as 'kb' | 'mb' | 'gb'];
  if (BigInt(m[1]!) * mult > (1n << 64n) - 1n) {
    throw new Error(`function \`${fn}\`: that memory limit is too large`);
  }
  return v;
}

/** `limit wall 30s, cpu 2s, memory 64 mb`. Each is optional. */
export interface FunctionLimits {
  /** Wall-clock time: `<n>` and `ms`, `s`, `m` or `h`, such as `'30s'`. */
  readonly wall?: string;
  /** CPU time, in the same units. */
  readonly cpu?: string;
  /** `'64 mb'`: a number, a space, then `kb`, `mb` or `gb`. */
  readonly memory?: string;
}

/** The clauses every function may have, whatever wakes it. */
export interface FunctionClauses {
  /** `function name in domain`. */
  readonly in?: string;
  /** `code "fn/x.js"`: the bundled module, relative to the program's root. */
  readonly code: string;
  /** `egress`: exact hosts, `*.example.com` or `*`. */
  readonly egress?: readonly string[];
  /** `secrets`: by name, or the `secret(...)` declarations themselves. */
  readonly secrets?: readonly (string | SecretNode)[];
  /** `uses`: the program's ops it may call, by name or as `op(...)` builders. */
  readonly uses?: readonly (string | Op)[];
  readonly limit?: FunctionLimits;
  /** `nopause`: runs in a paused tenant. */
  readonly nopause?: boolean;
}

/** A function the page calls. */
export interface CalledFunctionOptions extends FunctionClauses {
  /** The `call(...)` parameters, typed like an op's. A `blob` is allowed here. */
  readonly call: Readonly<Record<string, TypeSpec>>;
  readonly trigger?: never;
  readonly unguarded?: never;
}

/** A function a schedule or a change wakes. The page cannot call it. */
export interface TriggeredFunctionOptions extends FunctionClauses {
  /** `every('5m')`, `daily('07:00Z')` or `when('notes.notes.created')`, as on a routine. */
  readonly trigger: RoutineTrigger;
  /**
   * `unguarded`: on a change run, its ops reach every row, and not only the
   * changed rows and the rows one ref away.
   */
  readonly unguarded?: boolean;
  readonly call?: never;
}

/** One wake-up per function: `call` or `trigger`, never both. */
export type FunctionOptions = CalledFunctionOptions | TriggeredFunctionOptions;

function names(fn: string, what: string, items: readonly (string | { name: string })[]): string[] {
  return items.map((i) => {
    const n = typeof i === 'string' ? i : i.name;
    if (!IDENT.test(n)) throw new Error(`function \`${fn}\`: \`${n}\` is not ${what}`);
    return n;
  });
}

/**
 * `function name [in domain] { call(...) -> json  code "..." … }`, or
 * `trigger …` in place of `call`. A call answers `json` and is made by a
 * signed-in member, the only forms built. A `webhook` is not in the language
 * yet.
 */
export function fn(name: string, options: FunctionOptions): FunctionNode {
  if (!IDENT.test(name)) throw new Error(`${FUNCTION_BUILDER}: \`${name}\` is not a function name`);
  if (options.in !== undefined && !IDENT.test(options.in)) {
    throw new Error(`function \`${name}\`: \`in ${options.in}\` does not name a domain`);
  }
  if (options.call !== undefined && options.trigger !== undefined) {
    throw new Error(
      `function \`${name}\` has both \`call(...)\` and \`trigger\`: a function has one ` +
        'wake-up. Keep `call` for the page, or `trigger` for a schedule or a change',
    );
  }
  if (options.call === undefined && options.trigger === undefined) {
    throw new Error(
      `function \`${name}\` has no wake-up: write \`call(...) -> json\` for the page, or ` +
        '`trigger every 5m` or `trigger when <domain>.<entity>.<kind>`',
    );
  }
  if (options.unguarded && options.trigger === undefined) {
    throw new Error(
      `function \`${name}\` is \`unguarded\` and called from the page: it runs as the person ` +
        "calling, and no word lifts their guards. `unguarded` goes with `trigger when ...`, " +
        'where it lifts the bound to the changed rows',
    );
  }
  if (typeof options.code !== 'string') {
    throw new Error(
      `function \`${name}\` has no \`code "fn/....js"\` clause naming its bundled file`,
    );
  }
  const call: Readonly<Record<string, TypeSpec>> = options.call ?? {};
  const params = Object.entries(call).map(([n, s]) => paramNode(n, s, { blob: true }));
  const egress: string[] = [];
  for (const h of options.egress ?? []) {
    const host = egressHost(name, h);
    if (egress.includes(host)) throw new Error(`function \`${name}\`: \`${host}\` is listed twice`);
    egress.push(host);
  }
  const secrets = names(name, 'a secret name', options.secrets ?? []);
  for (const [i, s] of secrets.entries()) {
    if (secrets.indexOf(s) !== i) throw new Error(`secret \`${s}\` is listed twice`);
  }
  const uses = names(name, 'the name of an op the function calls', options.uses ?? []);
  const l = options.limit ?? {};
  const limits: FunctionLimitsNode = {
    wall: l.wall === undefined ? null : limitDuration(name, 'wall', l.wall),
    cpu: l.cpu === undefined ? null : limitDuration(name, 'cpu', l.cpu),
    memory: l.memory === undefined ? null : limitSize(name, l.memory),
  };
  return {
    kind: 'function',
    name,
    domain: options.in ?? null,
    trigger: options.trigger ?? null,
    params,
    code: options.code,
    egress,
    secrets,
    uses,
    limits,
    nopause: options.nopause === true,
    unguarded: options.unguarded === true,
  };
}
