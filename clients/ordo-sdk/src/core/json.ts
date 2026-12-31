/**
 * A JSON value: what a `json` field holds and how it travels (checklist 28b).
 *
 * A document goes to the door as JSON and comes back as JSON, never as a
 * string holding JSON. This type is that set exactly, so a caller cannot
 * hand the client a `Date`, a `Map`, a function or `undefined`, each of
 * which `JSON.stringify` would quietly change or drop.
 */
export type JsonValue = null | boolean | number | string | readonly JsonValue[] | { readonly [key: string]: JsonValue };

/**
 * Is `v` a JSON value that survives the wire unchanged?
 *
 * Finite numbers only (`NaN` and `Infinity` serialize as `null`), plain
 * objects and arrays only, and no `undefined` anywhere. Iterative, so a
 * deep document cannot exhaust the stack proving it is fine. The door's
 * size and depth limits are the deployment's and are checked there.
 */
export function isJsonValue(v: unknown): v is JsonValue {
  const stack: unknown[] = [v];
  while (stack.length > 0) {
    const x = stack.pop();
    if (x === null || typeof x === 'boolean' || typeof x === 'string') continue;
    if (typeof x === 'number') {
      if (!Number.isFinite(x)) return false;
      continue;
    }
    if (Array.isArray(x)) {
      for (const i of x) stack.push(i);
      continue;
    }
    if (typeof x === 'object') {
      const proto = Object.getPrototypeOf(x) as unknown;
      if (proto !== Object.prototype && proto !== null) return false;
      for (const i of Object.values(x as Record<string, unknown>)) stack.push(i);
      continue;
    }
    return false;
  }
  return true;
}

/**
 * A parameter's value as a query string carries it. A list or a document is
 * its JSON text, which the door parses by the parameter's type; everything
 * else is its own text.
 */
export function queryText(v: unknown): string {
  return typeof v === 'object' && v !== null ? JSON.stringify(v) : String(v);
}

/** Where a call's parameters go: after the path, and in the body. */
export interface SentParams {
  /** `?a=1`, or empty. */
  readonly query: string;
  readonly body?: string;
}

/**
 * How a call sends its parameters. `POST` sends a JSON body and `GET` a query
 * string. `DELETE` sends a query string, and a body as soon as one value is a
 * list or a document: 100 ids do not fit in a URL, and a proxy logs it.
 *
 * `refine` is the `$refine` envelope as JSON, `null` for none.
 */
export function sentParams(
  method: string,
  params: Readonly<Record<string, unknown>>,
  refine: string | null = null,
): SentParams {
  const structured = Object.values(params).some((v) => typeof v === 'object' && v !== null);
  if (method === 'POST' || (method === 'DELETE' && structured)) {
    const sent = refine === null ? params : { ...params, $refine: JSON.parse(refine) as unknown };
    return { query: '', body: JSON.stringify(sent) };
  }
  const q = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v === null || v === undefined) continue;
    q.set(k, queryText(v));
  }
  // The router's GET form (`ordo-api/src/router.rs`): `$refine` is one query
  // key whose value is the envelope as JSON, URL-encoded.
  if (refine !== null) q.set('$refine', refine);
  const text = q.toString();
  return { query: text ? `?${text}` : '' };
}
