# `@hominemai/ordo-cdk`

The typed TypeScript builder for Ordo. Define a domain in code; `synth()`
emits canonical `.ordo` text, and that text is the artifact that is reviewed,
diffed, committed and deployed.

```ts
import { domain, entity, op, synth, t, f, g, agg, lit, src } from '@hominemai/ordo-cdk';

const vendors = entity('vendors', {
  name: t.text(),
  region: t.text(),
  active: t.bool().default(lit(true)),
});

const activeProducts = op('activeProducts', {}, (b) =>
  b.source(src('products').args(f.active.eq(lit(true))).pick('name', 'price')),
).unbounded();

console.log(synth(domain('market', '1.1.0'), vendors, activeProducts));
```

```ordo
domain market @ 1.1.0

entity vendors {
  name: text
  region: text
  active: bool = true
}

op activeProducts unbounded =
  products(active == true)[name, price]
```

**A frontend, never a second semantics.** Everything downstream is unchanged:
same compiler, same manifests, same cost classes, same registry. The platform
never knows which frontend authored a definition. `.ordo` text and this
builder are two doors into one room.

---

## Installing it in an app outside this repository

The package is private, published to GitHub Packages under the HominemAI
organization.

1. Add this line to the app's `.npmrc`:

   ```
   @hominemai:registry=https://npm.pkg.github.com
   ```

2. Create a personal access token (classic) with the `read:packages` scope.
   Keep it out of git: put `//npm.pkg.github.com/:_authToken=<your token>` in
   your user `~/.npmrc`, not the project's.

3. Install:

   ```
   npm install @hominemai/ordo-cdk
   ```

A release is a version bump in `package.json` merged to `main`; the
`Packages` workflow publishes it.

---

## The boundary: skeleton and vocabulary

This package has two halves, and knowing which one you are in is the whole of
using it well.

| | **Skeleton**: `src/core/` | **Vocabulary**: `src/generated/` |
|---|---|---|
| Written by | a person, once, reviewed | `ordo gen ts`, from the parser's own tables |
| Contains | the IR, the chaining shape, the argument order, the guard algebra, the printer | every word: types, operators, functions, aggregates, units, modes, entities, fields |
| Changes when | somebody redesigns the API | the language changes |
| Edited by hand | yes | **never**, the next `ordo gen ts` discards it |

The rule that draws the line: **a shape is the skeleton's, a word is the
generator's.** That a comparison has a left, an operator and a right is a
shape. That the operators are `== != < <= > >=`, and that they are spelled
`.eq() .ne() .lt() .le() .gt() .ge()`, is vocabulary.

It is drawn there because of what each side costs when it drifts. A *word*
that drifts is a builder that can express something the language cannot, or
cannot express something it can. That is caught by the isomorphism corpus
and prevented by generating it from the one table the parser reads. A *shape*
that drifts is an API redesign, which is a human decision and should not
arrive as a diff on a generated file.

Two seams cross the line, both in `src/core/value.ts`:

- `Value` is declared as an interface with **no members**, and
  `src/generated/lang.ts` merges the operators into it. So the skeleton can
  type parameters, field paths, sort keys and write values without naming one
  operator.
- `installValue()` is the run-time half: the generated file hands over its
  `Val` constructor at import time, so a value typed as having `.eq()` really
  has it.

## Three gates a new keyword must pass

`crates/ordo-gen/src/spell.rs` matches `Keyword` (and `ScalarTy`, `CmpOp`,
`TextOp`, `BinOp`, `DurationUnit`, `EventKind`) **exhaustively, with no
wildcard arm**. So:

1. **`cargo build` fails** if a word added to the lexer has no decision here.
   The generator does not compile, so `ordo gen ts` cannot run, so neither
   TypeScript package can be regenerated until somebody writes down what the
   new word is called. (`crates/ordo-gen/tests/ratchet.rs` scans the source so
   the arms stay wildcard-free, and records the three mutations it was
   checked against.)
2. **`npm run check` fails** if a decision has no implementation:
   `src/generated/vocabulary.ts` publishes every word with its spelling or the
   reason it has none, and `test/vocabulary.test.ts` walks that list and
   asserts every offered name resolves on this package's surface.
3. **The corpus fails** if an implementation says something the parser
   refuses (see below).

"It is not offered, and here is why" is a legal answer, and it is the one most
declaration keywords get. `vocabulary.ts` carries all of them.

## Isomorphism, and what is actually checked

Track C's bar is that *anything expressible in the builder is expressible in
`.ordo` and vice versa*, as a conformance-tested property. The loop:

| Leg | Runs in | Does |
|---|---|---|
| A | `cargo test` | parses a corpus program, machine-translates its AST into builder calls, compares against `test/corpus/<name>.gen.ts` |
| B | `npm run check` | imports that module, calls `synth()`, compares against `test/corpus/<name>.synth.ordo` |
| C | `cargo test` | parses that `.ordo` and asserts the AST equals the original's |

The translation is **machine-written** (`ordo_gen::emit`) on purpose. A
hand-written set of builder programs would exercise only the nodes whoever
wrote it thought of; a walk that matches every AST enum exhaustively cannot
skip one silently. A node kind with no builder spelling either fails the
build or is reported by name.

**Score: 51 of 51 corpus programs round-trip, with no builder misses.** The
corpus is both conformance fixtures (`market`, `wide`), the `auth` block, a
`release member locked` program, the fixtures in
`crates/ordo-gen/tests/fixtures` (`external`, `grant`, `function`,
`modifiers`, `routine`, `language`) and every fenced block of
`docs/syntax-examples.md` that `parse_program` accepts. `language` holds the
types, guards, pipeline steps, aggregates, expression functions and flags
that no other program writes.

**"Canonical".** The plan says `synth` emits canonical `.ordo` *via
`ordo fmt`*. There is no `ordo fmt` (Track A1 is unbuilt), so the property
checked is **parse-and-reparse equality**: `parse(original)` and
`parse(synth(…))` are the same AST, spans excepted. That is weaker than byte
equality and stronger than nothing, and it is the claim the test makes. When
`ordo fmt` lands it becomes the normalizer on both sides and the claim
tightens to bytes.

## What this builder does not offer, and why

Every exclusion below is also in `src/generated/vocabulary.ts`, machine
readable, with the same reason.

**Because the language does not parse it.** An absent method is the
language's own refusal, arriving one layer earlier. Nothing is owed until the
grammar moves.

- `principal`, `client`, `policy`, `compliance`, `channel`
  : `definition-language.md` §8's *"All illustrative syntax [lean]: concepts
  settled, file format not final"*. A declaration form **is** the file format.
- `app` / `page`: `ui-gen.md` §5, whose block set is explicitly still open.
- `space`: reserved so it cannot head a clause by accident; no declaration
  form uses it.
- Every **event kind** (`created converged deleted written ingested fed
  reverted`) as a word of its own. They are written inside the `when('…')`
  pattern string, `<domain>.<entity>.<kind>`, and the parser checks them
  against its closed set.

**Not part of a `.ordo` file.**

- **`whole`.** It is a standalone read, and no declaration can hold it. The
  builder emits files, so the corpus excludes `whole` blocks by name.

**One form the builder cannot say.** A `group` or `reduce` block with 2
aggregates of the same output name parses. The builder keys aggregates by
that name, so it cannot build one.

**Covered: the small marks.** `edition(2)` prints the `edition` line.
`.index()` marks one open field; `.indexed()` is the blind index of a sealed
one. `.stdSealed()` on an entity prints `std sealed`. `.filled()` on a
parameter prints `$today: date filled`, and the generated client fills it.
A routine takes `notify: { level: 'admin', text: 'A reminder is due' }`.

**Covered: writes.** `set` and `del` are in the op grammar, so they are here:
`b.set(entity, fields)`, `b.del(entity, cond)`, `.where()`, `.subtree()`, and
`.let_()` for naming a created row.

**Covered: external entities.** `external()` declares a table another system
owns. It takes the shape of `entity()`: a name, a record of fields, options.
Fields use the same `t.*` types, `ref()`, `.optional()` and `.public()`. Two
things are new. `.column('name')` maps a field to the foreign column and
comes last. `key.int(col)`, `key.text(col)` and `key.uuid(col)` write the
`id` line.

```ts
const accounts = external('accounts', {
  id: key.uuid('ref'),
  label: t.text().column('label'),
}, { schema: 'crm', table: 'accounts', key: 'acct', shared: true });

const customers = external('customers', {
  id: key.int('customer_id'),
  name: t.text().public().column('full_name'),
  email: t.text().optional().column('email'),
  account: ref(accounts).optional().column('account_id'),
}, { schema: 'crm', table: 'customers', shared: true })
  .public()
  .accessRead(g.OPEN);
```

`synth(accounts, customers)` prints `external customers from crm.customers
shared { … }` with the key line first, `name: text public <- "full_name"`,
`account -> accounts? <- "account_id"`, then `public` and `access read open`.
Column names are always quoted, keep their case and are never inferred from
the field name. `schema` and `table` are separate strings.

What the types refuse:

- A field with no `.column()`. `entity()` refuses a mapped field too.
- `shared: false` or no `shared`. It is the literal `true`.
- `public` or `optional` on a key helper.
- `publicAll()`, `acl()`, `unique()`, `index()`, `check()` and `accessWrite()`
  on an external. They do not exist on it.

What runs and throws, naming the parser's class: `.column()` on a field that
is `sealed` or `indexed` (`external_sealed`), `owned` (`external_owned`),
`unique`, `tree`, `normalize`, `prev`, has a `default` or is a `blob`
(`external_unsupported`). `synth` refuses a ref from an external to an
entity, or to a name no external in the call declares (`external_ref_to_native`).

**Covered: peers.** `peer('journal', ['std.notes.list'])` names another Ordo
deployment and the ops of it this one calls, through its door. An external
reads one of its tables with `{ peer: journal, table: 'notes', shared: true }`
in place of `schema`: each read calls `std.notes.list`, or the op of the list
named like the table. Pass the peer to `synth` before the externals that read
it:

```ts
const journal = peer('journal', ['std.notes.list']);
const entries = external('entries', {
  id: key.text('id'),
  title: t.text().column('title'),
  owner: t.text().column('owner'),
}, { peer: journal, table: 'notes', shared: true });

synth(journal, entries);
```

This prints `peer journal { std.notes.list }` and `external entries from
journal.notes shared { … }`. The door's address is never in the file: the
deployment owner sets `ORDO_PEER_JOURNAL_URL`. `synth` refuses an external
whose peer it was not handed first (`peer_undeclared`) and a peer passed twice
(`peer_name`). `peer()` refuses a name that is not lowercase letters and
digits (`peer_name`), and no ops, an op twice or a pattern (`peer_block`).
The one-line `peer('journal')` and `reader()` were the shared-database path,
removed in G8 (`plan-federation-grants.md` §8).

**Covered: grants** (built at G1, checked on the door since G3).
`grant('note_viewer', ['std.notes.get', '/add.*/', '!addAdmin'])` prints a
`grant note_viewer { … }` block, one line each. `{ asItself: true }` adds
`as itself`, and `grantProvider('hominem', [...])` prints
`grant provider hominem { … }`. The grantee's id is never in the file: the
deployment owner sets `ORDO_GRANTEE_NOTE_VIEWER_CLIENT`. What each line
matches is decided at apply. `grant()` refuses a bad name, an empty list and a
line that is not an op name, `/regex/` or `*`; `synth` refuses a grant passed
twice (`grant_block`).

A write op that takes many rows declares a `list` and runs over it with
`each`. The function is handed the element, and `l.qty` prints `$lines.qty`:

```ts
op('receive', { lines: list({ product: t.id(), qty: t.int().max(lit(1000)) }, { max: 100 }) }, (b, p) =>
  each(p.lines, (l) => [
    b.set('products', { id: l.product, stock: f.stock.add(l.qty) }),
  ]),
);
```

Writes that run once go in the same array, before the first `each`.

And the routine (12a). Its body is a write op's body, built with the same
calls. The trigger is `every('15m')`, `daily('09:00Z')` or
`when('estate.events.created', { debounce: '30s', coalesce: true })`, and the
flags chain after it as on an op:

```ts
routine('staleAlerts', { in: 'estate', trigger: every('15m'), params: { today: t.date() } }, (b, p) => [
  b.set('alerts', { status: lit('dismissed') }).where(f.raised.lt(p.today.sub(durationLit(30, 'd')))),
]).unguarded();
```

A routine that reads rows and writes once per row wraps its query and
writes in `each`, exported from the package. Inside the writes, row fields are
`f.id` and `path('unit', 'name')`:

```ts
routine('expire', { in: 'shop', trigger: daily('08:00Z'), params: { today: t.date() } }, (b, p) =>
  each(b.source(src('leases').where(f.end.lt(p.today)).pick('id')), [
    b.set('leases', { id: f.id, status: lit('expired') }),
  ]),
);
```

And the release rule (27aq): `release.member.open()`, `.locked()` and
`.when(rel.none('invoices', g.eq('owner', MEMBER)), [rel.remove('drafts.author')])`.
Inside a release rule the guard's subject prints as `$member`; `MEMBER` and
`CALLER` are the same node, and the position decides the word.

And the sign-in block (`plan-configuration-in-the-file.md` §2). A method
that is not built in must be a key of `providers`, or the call does not
typecheck. A clause left out takes the compiler's secure default:

```ts
const signIn = auth({
  methods: ['passkey', 'email', 'google'],
  providers: { google: { preset: 'google' } },
  provisioning: { domains: ['example.com'] },
  guest: { on: true, keep: '7d' },
  secondFactor: 'optional',
  session: { token: '1h', max: '12h' },
});
synth(domain('hal', '1.0.0'), signIn, ...rest);
```

**Covered: backend functions and secrets** (`plan-backend-functions.md` §4.1
and §5). `secret(name, hosts)` prints `secret name for host, …`.
`secret(name)` with no hosts prints the bare `secret name`, a signing key that
is sent nowhere. `fn(name, options)` prints the `function` block. The
expression functions are a separate namespace, `fx`: `fx.month(f.issued)`.

```ts
const llmKey = secret('llmKey', ['api.anthropic.com', '*.example.com']);
const suggestTitle = fn('suggestTitle', {
  in: 'notes',
  call: { text: t.text(20000), file: t.blob() },
  code: 'fn/suggest-title.js',
  egress: ['api.anthropic.com', '*.example.com'],
  secrets: [llmKey],
  uses: [oneNote, 'retitleNote'],
  limit: { wall: '30s', cpu: '2s', memory: '64 mb' },
  nopause: true,
});
const nightlyDigest = fn('nightlyDigest', {
  in: 'notes',
  trigger: daily('07:00Z'),
  code: 'fn/digest.js',
});
synth(domain('notes'), llmKey, notes, oneNote, suggestTitle, nightlyDigest);
```

- A function has one wake-up: `call` or `trigger`. `trigger` takes what a
  routine's does: `every('5m')`, `daily('07:00Z')` or
  `when('notes.notes.created', { debounce: '90s', coalesce: true })`.
- `unguarded: true` goes with `trigger` only. On a change run it lets the
  function's ops reach every row, and not only the changed rows and the rows
  one ref away.
- `call` takes parameters as an op does, and a `blob` too. An op still
  refuses a `blob` parameter.
- It answers `json` and is called by a signed-in member. Those are the only
  forms built, so they are not options.
- A host is an exact name, `*.example.com` (every name under it) or `*`. A
  host with a hyphen prints in quotes. Both read back the same.
- `wall` and `cpu` take `ms`, `s`, `m` or `h`. `memory` takes a number, a
  space, then `kb`, `mb` or `gb`.
- The refusals are the parser's and the schema's line checks, worded the
  same: a URL, a port or a bad wildcard on a secret, a bad or repeated
  `egress` host, a bad unit, a zero limit, no wake-up or 2, `unguarded` on a
  function the page calls, a missing `code`.
- What needs the whole program is left to `ordo check`: a secret that is not
  declared, an op in `uses` that does not exist, a limit over the
  deployment's ceiling.
- `webhook` is not in the language yet, so it is not here.

`t.text(64)` prints `text(64)`, on a field or a parameter. The bound is a
positive whole number. On an external field the parser drops the bound, so
`.column()` drops it too.

## Divergences from the demo page's sketch

`site-animations/process-flow.html` shows a "planned" pane, and
`tooling-and-embedding-plan.md` Track C shows a different one. Where they
disagreed with each other or with the grammar, this is what was built and why.
The demo page should be corrected to match.

| Sketch | Built | Why |
|---|---|---|
| `q.from(plants, ['name'])` / `q.source(vendors.pick("name"))` | `b.source(src('plants').pick('name'))` | Both sketches, reconciled. The grammar's word is *source*, and a source list is one line of them. |
| `.bar(f.billed.gt(0))` | `.where(cond)` | `.bar` named the `\|` character and not what the step does. The other sketch already used `.where`. |
| `.where('at <= $today - everyDays or at is null')`, a **string** | `.where(or(f.at.le(…), f.at.isNull()))` | A string predicate is a second parser. The closed combinator set leaves no escape into an arbitrary predicate, because there could not be one that compiled. |
| `.sort('-waterings.at')` | `.sort(desc(f.waterings.at))`, and `.sort('-waterings.at')` also works | The string form is kept as sugar; the emitter uses the explicit one. |
| `.take('plants.id', 1)` | `.take([f.plants.id], 1)` | Keys are expressions, not strings, and the grammar writes `take[keys] n`, keys first. |
| `t.duration('ms').default('7d')` | `t.duration('ms').default(durationLit(7, 'd'))` | A default is an expression, and `'7d'` as a string literal is a different Ordo value than a duration literal. |
| (none) | `t.date().default(today())`, `t.datetime().default(now())`, `t.id().default(newid())` | The 3 default words, worked out when the row is created. Defaults of an entity's field only. |
| `alerts.upsert({ … })` | absent | There is no `upsert` in the language. Create-or-converge is derived from the write's identity fields, never spelled. |
| `each $list` | `list({ … }, { max })` and `each(p.lines, (l) => [...])` | Built. A list is a write op's parameter only. The builder refuses an empty block, a list used as a value, and a write that runs once after a block. |
| `routine(…)` | `routine(name, { in, trigger, params }, (b, p) => [...])` | Built (12a). The trigger is one of `every`, `daily`, `when`. A body of `each(query, writes)` runs the writes per row. |
| `route(…)` | absent | See the exclusions above. |
| `entity('x', { … })` then `w.set(alerts, { key: 'thirsty:$plant' })` | `w.set(alerts, { key: … })` with a real expression | `'$plant'` inside a string is not interpolation in Ordo; a parameter reference is `p.plant`. |
| `q.join(waterings, ['at'])` | `.matchAny/.matchNone/.matchRef/.matchOn` | The language has no `join`. A source list is the join; `match` is the four disambiguating forms. |

## Regenerating

```
cargo run -p ordo-cli --bin ordo -- gen ts <dir|file.ordo>
```

Writes `src/generated/` in both this package and `clients/ordo-sdk`. The
language layer (`vocabulary.ts`, `lang.ts`) is the same bytes for every
deployment; the schema layer (`schema.ts`) is this deployment's entities, ops
and field accessors.

```
npm run check        # tsc + vitest
npm run gen:corpus   # re-synthesize the isomorphism fixtures (needs node)
```

`crates/ordo-gen/tests/generated_files.rs` asserts the checked-in generated
half is byte-identical to a fresh run, so a table change that nobody
regenerated fails `cargo test`.

## Known sharp edges

- **`f.total.eq` is the operator, not a field called `eq`.** The collision is
  only ever on a second path segment: the top-level `f` carries no
  operators, so `f.eq` really is a field. Where a nested field name collides,
  `path('total', 'eq')` is the escape.
- **`path('a.b')` with 1 argument splits at the dot.** With 2 or more, each
  is one segment: `path('prefs', 'a.b')` prints `prefs["a.b"]`.
- **Ref-following in `f`'s types is capped at the schema graph's own edges**
  and does not chase a tree self-edge forever. Anything the descriptor does
  not describe still resolves, and the compiler is the authority either way.
- **`noUncheckedIndexedAccess` is off in this package**, and on everywhere
  else. `f` is a total proxy (every access answers, by construction) and an
  index signature is the only way TypeScript can say that; with the flag on,
  every field reference in every program written with this package would carry
  a `!`. A blanket non-null assertion is strictly worse than the flag being
  off here.
