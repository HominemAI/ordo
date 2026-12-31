# Ordo Definition Language

Working spec for Ordo's declarative surface: shapes, queries, writes, triggers, and
platform definition blocks. Ordo preserves the relational data model while defining
stricter, deterministic language **and execution** semantics; everything compiles to
SQL/DDL/commands.

Status markers: **[settled]** agreed in design discussion · **[lean]** current
recommendation, not contested · **[open]** needs a decision.

---

## 1. Design principles [settled]

1. **Closed grammar.** One spelling per concept. No synonyms, no natural-language
   forms, no paraphrases. If a construct can be written two ways, it's designed
   wrong. (Anti-hallucination: the full grammar should fit in a page of system
   prompt; an LLM emitting a "plausible variant" must fail to parse, never parse to
   something else.)
2. **No precedence table.** Mixing different boolean operators without parentheses
   is a parse error. `a and b or c` does not compile; `(a and b) or c` does.
   Same-operator chains need no parens (`a and b and c`).
3. **Schema knows the joins.** Relationships are declared once as refs in shapes;
   queries traverse them (dot-paths, inferred match). Re-stating relationships per
   query (SQL's JOIN…ON ceremony) does not exist.
4. **Position is scope.** A condition's meaning comes from where it sits (source
   parens / pipeline bar / aggregate parens), never from extra keywords (no HAVING).
5. **Defaults or required.** Every field is either defaulted or required, visibly,
   at declaration. No third state.
6. **The server owns mechanics.** Primary keys, FK indexes, join planning, encryption
   placement, migration generation: all derived, never hand-written.
7. **Everything registers.** Queries and writes compile at deploy time into named,
   versioned API operations with declared scopes. No free-form query text at runtime
   (dev/ops mode excepted, behind elevated permission).
8. **One door in.** All writes compile to attributed commands through the gate.
   There is no raw UPDATE path in the language.

---

## 2. Lexical basics

### Typed ids [settled]
Globally unique, self-describing, server-generated. Prefix encodes entity type;
UUIDv7 underneath (time-ordered, index-friendly).

**Built (2026-10-06, 25e):** a deployment mints `<key>_w<ms><prefix>_<count>`,
in lower-case hex: the milliseconds since the epoch (12 digits), a random
64-bit prefix per write log, then a 12-digit count. So ids sort by age to the
millisecond, as a UUIDv7 does. The test suites mint from a plain counter.

```
txn_01J8ZKQ4X7...    acct_01J8ZL2M9P...    spc_01J8ZKXA01...
```

Any reference seen anywhere (command log, audit trail, debug session) is
determinable on sight. Primary keys are never declared and never appear in shapes.

### Literals [settled]
- Dates: bare ISO, such as `2026-07-01` or `2026-07-01T14:30:00Z`. **The date must be a
  real Gregorian date**, leap rule included: `2026-02-31`, `2026-04-31` and
  `2025-02-29` are lexical errors, `2024-02-29` is not. Shape alone was never
  the rule; a literal that cannot occur should not survive the lexer.
- Durations: `<int><unit>`, units exactly: `ms s m h d w mo y`
  (`m` = minutes, `mo` = months; spelling, never context, disambiguates)
- Strings: double quotes `"Amazon"`
- Money: minor-units integer semantics under a `money(p)` type, written in major
  units and converted at the declared places (display formatting is a client
  concern)

### Lexical formalization [settled]

Folds in engine-plan G1–G8 and G13 as spec text.

- **Comments**: `#` starts a comment to end of line, anywhere outside a string
  literal. No block comments (one spelling).
- **Identifiers [settled]**: **one rule for every declared name.** Entities,
  fields, ops, routines, domains, principals, clients, channels, apps, pages,
  and policies all match `[a-z][A-Za-z0-9]*`. That is lowerCamel, no underscores
  (`_` stays reserved for typed-id literals), **no hyphens**. Parameters are
  `$` + the same rule. Max 64 characters. The hyphen is not an identifier
  character anywhere: `lease-expiry` lexes as `lease` minus `expiry`, because
  unary/binary minus is legal in expressions and position cannot rescue it.
  Hyphenated names in older examples are **wrong, not an exception**. Use
  `leaseExpiry`, `spendWatch`, `cameraHub`. The only hyphens that survive are
  inside platform-fixed **attribution strings** (`source:feed-<name>`,
  `system:break-glass/<id>`), which are literals in the command log, not
  identifiers in the grammar.
- **Reserved words**: keywords are reserved and cannot name fields/entities:
  `and or not in is null true false match any none on group reduce sort take
  append let distinct under above since contains starts matches set del
  subtree each op entity routine domain when every trigger check index unique
  sealed indexed owned tree normalize whole acl access app page principal
  client auth policy compliance channel space unguarded unbounded
  reproducible nopause public filled cond`. These are the logic and pipeline words, and every
  word that can begin a declaration, a clause or a field modifier. Everything
  else is **contextual**, legal as a field name and read by position: the
  `access` verbs `read` and `write` and
  the explicit-open spelling `open` (G9; `open` is **not** a boolean literal
  and may not appear inside a guard walk or any expression), the shape line
  `std sealed`, the words inside `routine`, `auth`, `policy`, `app` and `page`
  blocks (`run method methods share rollup live table metric detail route`),
  and every aggregate and function name (`count sum avg min max median
  percentile joined coalesce round …`). Position always disambiguates, which
  keeps the reserved list short. The list is **closed and checked against the
  grammar**: it is `ordo_syntax::token::Keyword` in declaration order, and
  `crates/ordo-syntax/tests/reserved_words.rs` fails when the two differ in
  either direction. The same test holds every entry to a reject case
  (`entity x { access: int }` must fail) and every contextual word named here
  to a pass (`entity x { read: int }` is legal).
  After a dot, a reserved word is a path segment (`groupMembers.group`): nothing
  but a segment can follow a dot, so the position decides there too.
  `principal` also heads a path with no dot (`members[id, principal]`): it
  names `members.principal`, and it still cannot be declared as a field.
- **String literals**: double quotes; escapes exactly `\" \\ \n \t`, a closed
  set. No other escapes, no single quotes, no interpolation (concatenation
  is `+`).
- **Numeric & money literals**: `int` literals are decimal digits. Decimal
  literals (`10.50`) are money/decimal literals: exact decimal, never float.
  Money fields accept decimal literals in **major units** (`10.50`); the
  minor-units integer semantics above are storage, not spelling. The server
  owns those mechanics. Unary minus is legal in expressions (`-1050`, `-(a + b)`);
  after `sort` or projection-`*`, a leading `-` means descending/exclusion.
  Position disambiguates, as with brackets.
- **Line structure**: the grammar is line-oriented (one transform per line). A
  step ends at end-of-line **unless a bracket/paren/brace is open**. Open
  delimiters continue the line (this is what every multi-line `group { … }`
  and `cond(…)` example does). No continuation character. Blank lines and
  comment-only lines are insignificant. Indentation is style, not syntax.
- **Bare boolean fields as conditions**: a bare field of type `bool` is a
  complete condition (`alerts(active)` ≡ `active == true`); any other bare
  expression in condition position is a compile error.
- **`append` arity**: `append <source>` takes exactly one source form (entity
  or registered name, with parens/projection), never a nested pipeline.
  Multiple appends chain (`append a … append b`); a branch needing its own
  steps is a `let` first.
- **`since` anchor precision**: day windows are whole days, and hour windows
  roll.
  - A window of whole days (`since 7d`, `since 1mo`, and `since 48h`) starts at
    midnight UTC, counted back from the execution **date**, on a `date` and on
    a `datetime`.
  - Any other window (`since 2h`, `since 45m`) counts back from the execution
    **instant**, to the second. It needs a `datetime`: on a `date` it is refused
    (`duration_unit_mismatch`).
  - In a routine, now is when it runs, not when it was scheduled. A daily
    routine that reads `since 1d` misses nothing when it runs late, because the
    day starts at midnight. One that reads `since 2h` can miss rows between two
    runs.
  - A public read with an hour window can be stale until the next write: a
    stored public answer has no expiry unless the op reads an external entity,
    and the tick that would work it out again is not built.
- **`since <months>` clamping [settled]**: `since 1mo` means "at or after
  (execution anchor − 1mo)", and the subtraction uses the **same clamping rule
  as all month arithmetic** (see Duration semantics): the day-of-month is
  clamped to the target month's last day. On 2026-03-31, `since 1mo` anchors at
  2026-02-28. `mo`/`y` windows therefore have non-uniform lengths. That is the
  calendar, stated openly. Windows that must be uniform use `d`.

Text collation and the `hash(x)` algorithm are **ruled** (2026-08-30,
[`corpus-rulings.md`](corpus-rulings.md), "P0's last two gaps"); engine-plan
G11/G12 carry the cross-reference and their ⚠ marks are withdrawn. (G10's
duration comparability is ruled below.)

- **Text ordering [settled]** is **Unicode codepoint order over the stored
  NFC form**. It is the language's order, not the engine's, because it is the only
  order that is a function of the value alone, with no collation table
  on somebody else's release cadence. It is emitted as `COLLATE "C"` on every
  text ordering, which for valid UTF-8 is exactly codepoint order. Stated
  because it is user-visible: `Z` sorts before `a`, so Ordo does not sort text
  the way a phone book does. A locale-aware order per sort key is **refused**;
  an author who needs one stores the fold in an ordinary `text` field and
  sorts by that. Text canonicalization below is the other half of this rule:
  the order is codepoint order *over NFC*, and NFC-on-write is what makes the
  bytes deterministic given the text.
- **`hash(x)` [settled]** is the **SHA-256** digest of the value's UTF-8
  bytes, first eight bytes big-endian, top bit cleared (so
  `mod(hash(id), n)` is a bucket in `[0, n)` and not a signed remainder);
  `null` hashes to `null`; the domain is `text` and `id`. Frozen at first
  release and only ever added to. A different digest is a differently-named
  function, never a new meaning for this one, because changing it silently
  reshuffles every cohort and stripe already computed from it.

### Types [settled]

> **Money and decimals, ruled 2026-10-04 (checklist 27ak).** `money` stays
> whole minor units in storage, and each field declares its currency's
> places: `price: money(2)`, `yen: money(0)`. Bare `money` is `money(0)`,
> so a program written before places existed keeps its meaning, and
> `ordo check` warns at each bare `money` that new code should state its
> places (ruled 2026-10-05). The warning never fails the check.
> **12 places is the ceiling** for `money(p)` and `decimal(p)`, and a
> program asking for more fails to parse. It is a fact of the language and
> not a setting: 12 is the scale `/` and `avg` compute at, so a stored value
> widened into an expression is never rounded (ruled 2026-10-05).
> Source writes major units (`29.99`) and the compiler converts, as the
> literal rule below has always said. **Built:** places on fields and
> parameters, the literal conversion in conditions, writes, defaults,
> parameters, bounds and `check`, and `money_places_mismatch` when two
> places meet. A literal finer than a slot's places is `implicit_rounding`;
> in a comparison it is compared exactly. A new storable `decimal(p)` field
> holds rates and unit prices at any precision; it lands in a `money` field
> with as many places, and through an explicit `round` in one with fewer.
> **Built:** `decimal(p)` fields and
> parameters, stored as `numeric(1000, p)`, exact on the wire as a decimal
> string; a decimal with more places than the `money`, `int` or `decimal(p)`
> slot it lands in is `implicit_rounding` without `round`/`floor`/`ceil`
> (ruled 2026-12-31; "No implicit rounding, anywhere" below). The passage below that calls `decimal` an
> expression type only predates the ruling.
>
> How money meets other numbers: an `int` or a literal beside a money is
> in major units (`price > 30` is $30.00). A money times a count is a money.
> A money times a money is a decimal at every places value, `money(0)`
> included, and it is a plain number, not an amount. It lands in no money or
> `int` slot without a `round`, even where its places fit (ruled 2026-10-05):
> `yen * yen` is a `decimal(0)` and needs one, as `price * price` does.
> A money times a decimal, divided by anything, averaged, or passed to
> `round`/`floor`/`ceil` is read in major units (`price * 0.01` at places
> 2), so `round(price * 0.08, 2)` is a tax to the cent and lands in a
> `money(2)` slot. `round(x, n)` lands in `money(p)` when `n <= p`.
> In a write's values and its condition, a `money(p)` parameter, or a list
> element's `money(p)` field, follows the same rules, and its amount means the same however it is
> spelled: `price: $fee * 2` is a money for `10` and for `10.00`. It does
> not mix with money of other places, with one exception: a parameter with
> fewer places than the field fits it, so a bare `money` parameter adds
> whole dollars to a `money(2)` field (`balance + $amount`). A value of the wrong type is refused at
> registration, over a field as over a parameter: `price: price * fee` and
> `price: $a * $b` are `implicit_rounding`, and `yen + $a` with `$a: money(2)`
> is `money_places_mismatch`. Money without places lands in an `int` as its
> whole units (`count: yen * 2`). Money with places does not
> (`param_type_mismatch`): write `round(price, 0)`.
> Each clause of a condition is read on its own, so what stands beside it
> does not change it.
> `mod(a, b)` of an `int` and a money is the remainder in major units,
> whichever comes first. Money and a duration do not add or multiply
> (`argument_type_mismatch`).
> `allocate` splits in the minor units of the total's places: `100.00` at
> places 2 is `33.34 / 33.33 / 33.33`, `100` at places 0 is `34 / 33 / 33`.
> Its one home is `$list each ->` ("Expression functions", §3).

Closed inventory for fields and parameters: `text` (boundable `text(64)`),
`int`, `money` (with its currency places, `money(2)`; bare `money` is
`money(0)`), `decimal(p)` (an exact decimal with `p` places, for rates and
unit prices; `p` runs from 0 to 12 for both), `bool`, `date`, `datetime`, `duration` (unit-classed:
`duration(ms)` is the exact class, bare `duration` the calendar class; see
Duration semantics), `id`, `json` (a JSON document, stored as `jsonb`; see
"JSON documents" below). Durations are
first-class (`everyDays: duration = 7d`).

> **Not built yet [2026-10-04]: bare `duration` does not parse.** This is
> settled and owed by the compiler. The compiler requires `duration(<unit>)`,
> any of the eight units, and stores one unit per field: a whole count of it.
> It has no calendar class, no
> `incomparable_duration` and no `duration_unit_class`. Building bare
> `duration` means building the two-component model in Duration semantics
> below, which replaces the engine's duration type
> (`audit-doc-contradictions.md` F4). `text(64)` is built: the database keeps
> the bound on an open column, the write path on every column, and the door on
> a parameter. Each counts characters. The door answers `bound_violation`; a
> field's bound is a row invariant, so a longer field value is
> `check_violation`.

**`decimal` is an expression type
only [settled]**. It is what `/` and `avg` produce, it has no field
declaration form, and a decimal with more places than the
`money`/`int` field, projection, or write RHS it reaches must be converted by an
explicit `round(x, n)` / `floor(x)` / `ceil(x)` (see Numeric semantics). Date
arithmetic is blessed in
expressions (`date ± duration`, `datetime ± duration`, `int * duration`), pure
and deterministic; the table is in "Date and duration arithmetic" below.
Execution-relative dates are passed as parameters (`$today: date`, SDK-fillable)
and never computed in queries. There is no `now`; `since` remains the only nondeterminism.

**Numeric semantics [settled]:** `int` and `money` are storage types;
**expressions evaluate in exact decimal** (arbitrary precision, no float
anywhere) for `+ - *`.
`avg`/`min`/`max` of an empty set are null (sum stays 0, count stays 0).
Overflow on `int`/`money` is a typed runtime error, never wraparound.

**No implicit rounding, anywhere [settled].** A `decimal` value **landing in a
typed slot** (a projection declared `money`/`int`, a write RHS for a
`money`/`int`/`decimal(p)` field, an aggregate argument that must return one)
with more places than the slot keeps must be
converted by an explicit `round(x, n)`, `floor(x)`, or `ceil(x)`. An unconverted
decimal in such a slot is a **compile error**, class `implicit_rounding`.

**A conversion that rounds nothing is not a rounding** (ruled 2026-12-31). A
decimal with no more places than the slot stores as it is: a `decimal(2)` lands
in a `money(2)` or a `money(3)`, and a `decimal(0)` in an `int`. The types
decide, not the value: a `decimal(4)` that holds 0.50 today does not land in a
`money(2)`, because it may hold 0.0825 tomorrow. A money times a money is the
exception: whatever its places, it needs a `round` to land in a money or an
`int`.

| Step | What happens to the places |
|---|---|
| A product | Keeps every place: `decimal(7) * decimal(7)` has up to 14 |
| A division | Is cut at 12 places, half-up |
| A store | Accepts what fits by its type and refuses what does not |

A sum has the places of its finer side. The refusal is given when the op
registers. A call gives it only where the types cannot decide: `round(x, $n)`
with the places a parameter, or a caller's own value with too many places for a
`decimal(p)` field.

**Comparisons are not typed slots**: `value > total / 3` widens both sides to
decimal and compares exactly at the pinned scale, with no conversion and no
rounding. Nothing is being stored, so nothing needs a mode. This deletes the
earlier rule ("rounding happens at the typed boundary using round-half-even").
Comparisons round nothing, so they need no mode at all.

**`round` is half-up, globally and unconfigurably [settled].** An earlier
version of this passage said the opposite: that half-even is the accounting norm
while half-up is required by several tax authorities, that no correct choice
spans jurisdictions, and that the language must therefore "make the author write
it." That obligation was never spellable. The closed function list offers only
`round(x)` and `round(x, n)`, neither of which contains a mode, and the parser
rejects a third argument. A mandatory author decision with no syntax is worse
than either default, because two conforming implementations may answer
`round(2.5, 0)` differently and nothing in the source distinguishes them
(M4-002).

So the language pins **half-up (away from zero)**, matching the scale-reduction
rule that division already uses, so there is exactly one tie-breaking behaviour
in the whole numeric surface, not two that look alike. Adding
`round(x, n, halfEven|halfUp)` was considered and declined: it reopens the
closed function list, and it puts a mode argument on the hot path of every
money projection to serve a case most applications never hit.

**Where half-even is genuinely required, the application computes it.**
Half-even is expressible from the primitives that exist, and an app whose
jurisdiction demands it writes that once in a `std`-style helper where a
reviewer and an auditor can both find it. That is the honest version of "the
author writes it, once, visibly." It was always going to live in application
code, and pretending the type system carried it hid the gap.

**Division: determinism across venues [settled].** `1/3` has no finite decimal
form, so exactness and venue-independence cannot both be unconditional, and
venue-independence wins: the cost-class system moves stages between SQL and the
host freely, and an expression whose *truth value* depends on where it ran is
not a language.

- **`/` and `avg` produce `decimal` at a fixed FRACTIONAL SCALE of 12**: twelve
  digits after the decimal point, not a significant-digit budget. The scale is
  the same number everywhere and is not configurable. (The previous pin, "38
  significant digits", is **withdrawn as unimplementable**. `NUMERIC(p, s)`
  expresses a fractional scale, not a count of significant digits, so the casts
  that pin prescribed could not have expressed it in either venue.)
- The pin is applied **identically host-side and in SQL**: generated SQL
  evaluates in PostgreSQL's **unconstrained `numeric`** and applies an explicit
  `round(value, 12)` at every division and average, and the host evaluates at
  the same fixed scale. (The earlier spelling, a `NUMERIC(38, 12)` cast, is
  **withdrawn** for the same class of reason as the pin before it, M4-001: a
  fixed typmod bounds *magnitude*, leaving only 26 integer digits, and so
  imposes a limit the arbitrary-precision `+ - *` algebra does not. It admitted
  expressions the host answers and SQL must overflow on. `round(…, 12)` fixes
  the fractional scale, which is the whole of what this pin asserts, without
  bounding magnitude at all.) Same expression, same rows, same answer,
  either side of the sealed boundary. (The alternative, true rationals with a
  forced host-side venue, was declined. It prices arbitrary-precision division
  as a silent `bounded-host`/`unbounded-host` promotion, which is a cost the
  cost-class system had not accounted for.)
- **Scale reduction at the division itself is half-up**, because that is what
  `NUMERIC` division does natively in Postgres and matching it is the only way
  the two venues agree digit-for-digit without reimplementing Postgres's
  arithmetic host-side. This is a **mechanic of the fixed-scale decimal type**,
  not the language rounding a result on the author's behalf: it happens at digit
  13 of an intermediate, it is the same in both venues, and it never decides how
  many cents land in a field. That remains an explicit `round`.
- **Irrationals cannot arise**, so repeating decimals are the entire problem. The
  expression grammar has no `sqrt`, `exp`, `log`, or general `pow`; every
  operator (`+ - * /`, the aggregates, the date parts) is closed over the
  rationals. A fixed fractional scale therefore bounds the *only* value class the
  language can produce that has no finite decimal form.
- The exactness claim is scoped accordingly: **comparisons never round *before*
  the pinned scale.** `value > 3 * baseline.a` is exact: no division, no
  rounding. `value > total / 3` is exact to scale 12 and then compared exactly.
  There is no other rounding step in between.
- **`/ 0` is a typed runtime error**, uniform with `mod(a, 0)`. Division is
  total on its domain and loud off it. There is no null-on-divide-by-zero
  convention.

**Splitting money is `allocate`, not `/` [settled].** Dividing money by a count
is almost never the operation an author means: they mean a split whose parts sum
back to the total, and `/` cannot promise that at any scale. The language
therefore blesses the primitive every ledger system ends up writing by hand,
`allocate(total, weights)` (Expression functions, §3), and leaves `/` to mean
division. `sum(x / 3)` is the sum of three scale-12 thirds and is a *number*, not
a split; `100.00` split three ways is `allocate`, which yields 33.34 / 33.33 /
33.33 and sums to exactly 100.00. The platform still never silently
redistributes remainders, but it no longer forces the author to hand-roll the
redistribution.

**Duration semantics [settled].** A duration is a **two-component value**
`(months, milliseconds)`. `mo`/`y` fill the months component, `ms s m h d w`
fill the milliseconds component. The components never convert into each other,
because no conversion is correct (a month is not 30 days and never was).
Everything else follows:

- **`==` / `!=` are structural component equality**. They are total, defined on every
  pair, with no errors. `1mo != 30d` and that is the whole story; `1y == 12mo` (same
  months, same ms); `7d == 168h` (same ms). This keeps the partition theorem
  (§4): every row is either equal or unequal, and a filter can never abort an op
  on one row's stored value.
- **Ordering is a property of the TYPE, not of a proof [settled].** A `duration`
  field or parameter declares a **unit class** at the declaration site:
  `duration(ms)` is the **exact** class (its values carry a zero months
  component by construction), and bare `duration` is the **calendar** class,
  which may carry months. The class is part of the type, so it is checked where
  it is declared and where values flow, not inferred from what happens to reach a
  comparison.
  - Writing a months-bearing value into a `duration(ms)` field or binding one to
    a `duration(ms)` parameter is a **typed rejection at the door**, class
    `duration_unit_class`. This is the one place the check cannot be static, because the
    value arrives at call time.
  - **`< <= > >=` and `sort` are legal only on the exact class.** Ordering or
    sorting a calendar-class duration is a **compile error** at the point of use,
    class `incomparable_duration`, and so is comparing across classes
    (`1mo < 30d`, where the literal `1mo` is calendar-class). Literals adopt the class
    of the other operand when they can: `30d` is exact-class in an exact-class
    comparison.
  - `==` / `!=` remain total across both classes (structural component
    equality), so the partition theorem is untouched.

  This replaces the earlier "the compiler proves every duration reaching the
  comparison is single-component" rule, which was **not provable and is
  withdrawn**. Any registered op may write `1mo` into a duration *field*, and a
  duration *parameter*'s value exists only at call time, so no static analysis
  over the op set could discharge the obligation. Making it a type property makes
  it decidable, and puts the diagnostic on the declaration the author controls.
  There is still no runtime *comparability* error class. The runtime rejection
  above is about admitting a value into a class, which happens at the door with
  every other bound check. (This answers engine-plan G10's request for a spec
  ruling. It is stronger than G10's "compile error where detectable, typed
  runtime error otherwise" in the place that matters, the comparison, and
  it is honest about the one place a value must be checked when it arrives.)
- **Month arithmetic clamps, and clamping is not associative.** `date + 1mo`
  keeps the day-of-month, clamping to the target month's last day:

  ```
  2026-01-31 + 1mo          -> 2026-02-28      # clamped
  2026-01-31 + 1mo + 1mo    -> 2026-03-28      # clamp, then keep 28
  2026-01-31 + 2mo          -> 2026-03-31      # one clamp-free step
  ```

  So `d + 1mo + 1mo ≠ d + 2mo`, and with `int * duration` blessed,
  `d + 2*(1mo) ≠ (d + 1mo) + 1mo`. This is a property of calendars, not a bug,
  and the language does not hide it: **write the arithmetic in one step when you
  mean one step.** Millisecond-component arithmetic is associative and exact.
- Month clamping is the same rule everywhere it appears: `+`/`-` on dates,
  and `since <months>`.

**Date and duration arithmetic [built 2026-12-29].** One table, for reads,
writes, `check` rules, backfill mappings, routines and a call's constants. A
constant worked out at check time and a value worked out by Postgres are the
same.

| Expression | Gives |
|---|---|
| `date ± duration`, `duration + date` | `date` |
| `date ± int`, `int + date` | `date`, the `int` counting days |
| `datetime ± duration`, `duration + datetime` | `datetime` |
| `date - date` | `duration(d)` |
| `datetime - datetime` | `duration(ms)` |
| `duration ± duration`, one unit | `duration` in that unit |
| `int * duration`, `duration * int` | `duration` in the same unit |

- **`mo` and `y` move the calendar** and clamp to the month's last day.
  `2024-02-29 + 1y` is `2025-02-28`, and `2026-03-31 - 1mo` is `2026-02-28`.
- **Every other unit is an exact length.** On a `datetime`, `1d` is 24 hours in
  UTC, whatever time zone the database session has.
- **A field or a parameter counts in its own unit.** `next + cadence` with
  `cadence: duration(w)` holding 2 moves two weeks.
- **A literal takes the unit beside it when it is exact there**: `7d` beside a
  `duration(ms)` is 604,800,000. This holds in a comparison, an `in` list, the
  arms of a `cond`, a default, a parameter and a written field. `1y` is exact
  in `mo`; `1mo` is exact in no unit but `mo` and `y`.
- **A `date` has no time of day.** A duration written beside one must be whole
  days: `due + 24h` is a day, and `due + 12h` is refused. A duration that
  comes from a field or a parameter is not known at check time. The move then
  starts at midnight UTC and gives the day it lands in, so 36 hours after
  `2026-01-31` is `2026-02-01`, and 36 hours before it is `2026-01-29`.

What has no meaning is refused at check:

| Class | When | Write instead |
|---|---|---|
| `duration_unit_mismatch` | `due + 12h` on a `date` | whole days, or a `datetime` field |
| `duration_unit_mismatch` | two units that do not convert: `1mo + 2d`, `cadence < 1mo` on a `duration(d)` | one unit; to move by both, `due + 1mo + 2d` |
| `argument_type_mismatch` | `due + due`, `due * 2`, `7d - due`, `sent + 3` on a `datetime` | a duration: `sent + 3d` |
| `argument_type_mismatch` | a date compared with a duration: `due <= 7d` | what it counts from: `due <= $today + 7d` |

`due + 1mo + 2d` applies the month first, then the days, because `+` reads left
to right. One duration holding both (`(1mo + 2d)`) waits for bare `duration`.
A `check` rule and a backfill mapping take a duration literal only beside a
date or a datetime.

**Content types [settled]:** `blob` is managed binary content. The row stores a
reference (blob id, mime, size, sealed integrity hash); bytes live in object
storage (R2/S3/GCS per deployment; per-space **BYO bucket** via the same
resolver pattern as BYO-DB). Blobs are immutable **because a blob id is
never reused, not because it is derived from the content** (see "Blob
addressing" below), so serving URLs are permanently cacheable.
Blobs are garbage-collected by reference
(compiler knows every blob field; nightly sweep reclaims unreferenced content),
included in space export, and crypto-erased with the space. `blob private` is
user-sealed custody: the client encrypts before upload with a passkey-PRF-
derived key, and the platform stores ciphertext and holds no key. No server-side
processing (vision, thumbnails, search) is possible, by design. `uri` is an
external pointer, no custody: address + optional integrity hash; no serving,
no GC, no export of bytes (consent page states "referenced, not held").

**Blob addressing [settled]:** a blob id is **128 bits drawn from a
per-space, per-epoch keyed stream**, namely `HMAC(salt("$blob",
"handle.v1:<epoch>"), 32 fresh discarded CSPRNG bytes)[..16]`. It is the same
derivation the sealed-payload handle uses, one domain over. It is **never**
derived from the bytes, the ciphertext, the mime type, the size, the row, or
a counter. Three consequences, each deliberate:

- **No deduplication.** Two uploads of one file store it twice. Dedup *is*
  the equality oracle: two rows naming one object would prove the two
  uploads equal, whatever the ids looked like. The cost is real and the
  shape summary prices it.
- **Integrity is a *sealed* digest** on the reference row, not a plaintext
  one. A plaintext digest column is the content hash by another name, and it
  answers "do these two tenants hold the same file?" to anyone with
  bucket-level read, forever, surviving crypto-erasure, because destroying
  a key does not destroy a hash.
- **Immutability comes from never reusing an id**, which a keyed-random id
  minted per upload and inserted (never upserted) gives exactly.

The earlier phrasing, "new content = new blob id", read as though content
addressing were the mechanism. It is not, and the same ruling was already
made and recorded once for the sealed-payload handle
(`security-logging-design.md` §7), which is why re-making it here rather
than leaving the sentence to be implemented from.

**What a `blob` refuses [settled].** A blob value is opaque, so the compiler
refuses the declarations and expressions that would promise otherwise. Each
is a named class, not a silent ignore:

| Class | Refused | Because |
|---|---|---|
| `blob_not_indexable` | `unique` / `indexed` on a `blob` | A blind index over a keyed-random handle indexes randomness; two uploads of one file compare unequal. Index `f.mime` or `f.size` instead. |
| `blob_default` | `= <literal>` on a `blob` | The only producer of a blob value is an upload; a literal here names an object nobody uploaded. |
| `blob_required` | a `blob` field without `?` | An upload addresses an existing row, so the field is empty between the row's creation and the upload. This is also what keeps the derived `std.E.create` insert-complete while excluding blob fields from its parameters. |
| `blob_not_normalizable` | `normalize(...)` on a `blob` | `normalize` canonicalizes text before equality and the blind index; a blob has neither. |
| `blob_parameter` | `$f: blob` on an op | Bytes are not a JSON wire value. They arrive through the blob door, which is why that door exists. A function may take `$f: blob`; it reads the file as the caller ("Functions and secrets"). |
| `inline_without_blob` | `inline` on a non-`blob` field | `inline` chooses where **bytes** are stored, and nothing else has bytes. |
| `private_without_blob` | `private` on a non-`blob` field | `private` is client-sealed custody over **bytes**. To seal an ordinary field under the space's key, write `sealed`, which is different custody and a different consent page. |
| `conflicting_custody` | `blob sealed private` | `sealed` seals under the space's key (the platform can open it for a caller who passed the door); `private` seals under a key the platform never holds. Together they name two positions, not a stronger one. |

**`blob private` is declarable and not yet servable [settled that it is
declared; the ceremony is F7 Phase 6].** The parser admits `private`, the
schema carries it, the shape summary and the consent page can name the
tier. Every runtime path that would have to touch the plaintext
refuses **by name**, with the reason:

- the blob door refuses an upload, because it seals on the way in and
  skipping the sealer would put whatever the client sent into the bucket
  with nothing having checked it was sealed;
- the blob door refuses a read, because the platform holds no key and
  streaming ciphertext through a path whose contract is "these bytes are
  the file" would hand a caller ciphertext labelled as their document;
- an **open** export of a `private` object exports it **as stored**, which
  is the same honest partial answer `SealedMode::Ciphertext` gives for a
  space whose envelopes the deployment cannot open. It is not a file of nulls.

What is owed is the passkey-PRF derivation, the device wrapping and the
presigned direct-to-bucket upload (`f7-vault-plan.md` Phase 6). The seam is
built: the store never inspects a byte, so a client-sealed object rides the
identical `put`/`get`. Admitting the word and refusing the act is
deliberate. A language that cannot spell the tier cannot refuse it by
name, and "unknown modifier `private`" is a worse answer than "this is
client-sealed custody and the key ceremony has not landed".

> **Not built yet: `blob sealed` and `blob inline` are declarable and not
> servable either.** The blob door refuses an upload and a read of a
> `blob sealed` field, and an upload to a `blob inline` field, so an inline
> field stays empty. Declare `blob?`: its bytes are encrypted before they are
> stored. `ordo check` warns about each of the three by name:
> `blob_private_not_served`, `blob_sealed_not_served` and
> `blob_inline_not_served`.

A blob is also not comparable, not sortable, and not aggregatable except by
`count` (`param_type_mismatch` / `argument_type_mismatch`, which are existing
classes, not new ones; the standing rule is that a new refusal class
is an oracle until argued). `f.mime` and `f.size` are ordinary sealed values
and behave ordinarily: comparable, sortable, indexable.

> **Not built yet [2026-10-04]: `f.mime` and `f.size` do not resolve.** This
> is settled and owed by the compiler, which answers `not_a_ref` for
> `photo.mime`. The two values live in the `$blobref` row as sealed envelopes,
> for every blob field (`ordo-crypto/src/blobref.rs`). Reading one is a join to
> that table plus a host-side open, which the binder and the planner do not
> make. Comparing or sorting one is host work over a filter or a sort key,
> which is refused today for every sealed value. Indexing one needs a blind
> index over that row, which does not exist.

`uri` refuses none of these. It is an address, and an address is a value:
comparable, sortable, uniquable, sealable, blind-indexable, and a legal
parameter type validated at the door for shape (a scheme, a body, no control
characters, at most 2048 bytes) and for nothing else. The platform
references a `uri` and does not fetch it, so it has no opinion about where it
points.

**Blob storage pipeline [settled]:** one straight path from bytes to the sealer (per custody)
to the space's resolved store. The store resolves per space:
platform R2/S3 by default, **BYO bucket** as a first-class resolver target.
Two pins: (1) **attaching or changing a space's BYO bucket (or BYO
database) is itself a granted operation**, with space-owner consent, step-up
gating, and command logging. Storage custody never changes silently, and the
platform's credential for the target lives behind the same resolver pattern
as keys (`KeyProvider`-style, never in definitions). (2) **`blob inline`** is a
per-field developer choice to store the bytes *in the database row* instead
of object storage. The blob lives inside the sealed payload (inherits the
space DEK with zero extra machinery), serves only through the API (no
presigned path), exports and crypto-erases with the row, and is
GC-free (row-owned). Intended for small content (avatars, thumbnails,
attachments under the policy cap, default 256 KB, policy-tunable);
oversize writes are a typed rejection, and the shape summary prices the
choice (inline = DB storage + backup weight; external = the R2/S3 path).
The three custody tiers (`blob` / `blob private` / `uri`) compose with
`inline` orthogonally, except `private inline`. Client-sealed bytes ride
the row's payload identically, so it is legal and means "small,
user-keyed, in-row." Neither is served today (see "Not built yet" above).

**Object storage always holds ciphertext** for sealed content. Who encrypts
differs: space-sealed = the platform seals with the space DEK before the bytes
reach the bucket (a leaked bucket is noise; serving decrypts in the platform
path after access check + key release); `private` = the client sealed it (the
platform streams ciphertext as-is; the client decrypts in a chunked stream format
so progressive/range reads work). Consequences: uploads for space-sealed blobs
proxy through the API (bytes must pass the sealer); `private` uploads may go
**presigned direct-to-bucket** (already ciphertext, so cheap for huge files).
BYO buckets get the BYO-DB custody choice: platform-sealed (their bucket holds
ciphertext they can't read alone) or their own perimeter.

**Share links [settled]:** minting is an op that is access-checked and command-logged
(who shared what, expiring when), with TTL bounded by space policy, revocable (link
ids checked on serve). Distinct from internal URLs (session-authenticated,
immutable-cacheable): share links are bearer, so expiry is mandatory. Delivery:
space-sealed content serves through the platform (decrypt path); `private`
content may serve as a presigned bucket URL with the decryption key in the URL
**fragment** (`…#k=…`, and fragments never reach any server). The platform
enforces availability (expiry, revocation, logging) while key material rides
client-to-client. Server-blind sharing with a countdown.

**Text canonicalization [settled]:** stored text is Unicode-normalized (NFC)
platform-wide. Fields may declare `normalize(lower)`, applied on write, so
equality, uniqueness, and **blind indexes** operate on canonical bytes
(`email: text? sealed indexed unique normalize(lower)` gives auth-grade email
identity; without it, case-variant duplicates are legal).

[lean] `enum("open", "done", "void")` as a field type, for validation, migration
checks, and generated-UI dropdowns.

> **Not built yet [2026-10-04]: the compiler refuses `enum(...)` today**, with
> "the type set is closed". The idiom that compiles for a closed set of words is
> a defaulted `text` plus a `check` listing them
> (`examples/syntax/04-enum-like-values.ordo`).

A write op's parameter may be a list, `$lines: list of { product: id, qty: int }`.
It is a parameter's type only, never a field's. See "`each` over a list
parameter" in §3.

### JSON documents [built 2026-10-08, 28b]

`json` holds one JSON document: an object, an array, a string, a number or a
boolean. It travels on the wire as JSON itself, never as a string holding JSON.
`json?` admits null.

```
entity pages {
  title:    text
  settings: json = {}
  draft:    json?
}

op saveDraft($p: id, $rev: int, $draft: json) =
  set pages { id: $p, rev: $rev, draft: $draft }
```

- **Storage.** Postgres `jsonb`. A `sealed` json field is `bytea`, as a sealed
  `text` is: the compact JSON text, encrypted.
- **Defaults.** `= {}`, `= []`, or `= null` on a `json?` field. Anything else
  is a parse error or `json_default`.
- **Limits.** The door refuses a document over `ORDO_JSON_MAX_BYTES` (default
  262144, measured on the compact form) or `ORDO_JSON_MAX_DEPTH` (default 64;
  `{}` is depth 1) as `bound_violation`. The deployment owner sets both. A NUL
  in a string or key is `invalid_param`, because `jsonb` cannot store it.
- **Filtering inside a document [built 2026-10-08].** A condition can walk
  into a document with a path: `settings.theme == "dark"`. Segments after the
  json field are steps inside it. A key that is not a name goes in brackets,
  `settings["font size"]`, and an array position is its digits, `tags[0]`. A
  path may hop refs first and walk into a document at its end:
  `author.card.role == "admin"`.
- **A path takes its type from the other side.** Compared with text, it is
  read as text. Compared with an `int` or a `decimal`, it is read as an exact
  `numeric`, never a float. Compared with a bool, it is read as a bool. The
  other side may be a literal, a parameter or a typed field. Two paths
  compared with each other, a path compared with `null`, with a whole
  document or with another type, and a path alone as a condition are
  `json_path_type`.
- **The operators.** `== != < <= > >=`, `in (...)`, `starts`, `matches`,
  `contains`, `is null` and `is not null`.
- **A value of the wrong JSON type reads as absent.** `settings.size > 3`
  does not match `"size": "big"`, and raises no error. Since `!=` is
  `not ==`, an absent value is `!=` any value, as a null field is.
- **`is null` is true when the key is missing or holds JSON `null`.**
- **`contains` is settled by the value's JSON type.** An array contains an
  element equal to the other side: `tags contains "red"` matches
  `["red", "blue"]`. A string contains it as a substring. A number or a bool
  on the other side asks only the array question. So the two readings never
  meet on one value. A whole json field takes `contains` the same way.
- **Still opaque.** Sort, group key, aggregate, function and arithmetic refuse
  a document and a path into one, and so does a projection of a path. A
  whole document is compared with nothing but `is null`. The class is
  `json_opaque`. `unique`, `index`, `indexed`, `refinable`, `normalize` and
  `check` refuse a json field too. A path into a `sealed` json field is
  `sealed_unsupported`: the document is ciphertext. A `$refine` condition on
  a json field is `invalid_refinement`. No index serves a path yet, so a
  filter on one reads every row the rest of the condition leaves.
- **No mixing.** A text never lands in a json field, and a document never lands
  in another field: `param_type_mismatch`.
- **Writes.** A write replaces the whole document and converges by `rev`, as
  any field does.
- **"Exact" means the same JSON value.** `jsonb` drops whitespace, orders keys
  its own way and keeps the last of two equal keys. Strings are stored NFC.
- **Schema change.** `text` to `json` applies when every stored value parses,
  and is refused naming the rows otherwise. `json` to `text` always applies.
  Both move `rev` on every row. A sealed field changing between the two is not
  detected yet (open question in the plan).

Design, tests and open questions: `docs/plan-json-field.md`. Example:
`examples/syntax/19-json-documents.ordo`.

### Parameters [settled]
`$name`, always. Parameters are `$`-prefixed and fields never are, so the two can't
collide or be misread. Parameters are declared with type and bounds at operation
registration (wrapper syntax settled, see §13):

```
$min: int <= 100        $since: date        $payee: text(64)
```

Bounds are enforced at the door, before planning. `text(64)` counts
characters, and a longer parameter is `bound_violation`. On a field the same
bound is a row invariant, and a longer value is `check_violation`.

A write op also takes a list, `$shares: list of { member: id, weight: int = 1 } <= 100`.
Its elements are checked one by one, as parameters are. See "`each` over a list
parameter" in §3.

**`filled`, the SDK-supplied marker [settled].** A parameter may be marked
`filled`, meaning the caller *may* supply it and the generated client fills it
when the caller does not:

```
op thirsty($today: date filled) = …
```

It exists because execution-relative values (`today`, the caller's clock) are
banned from op bodies (the only nondeterminism is `since`), so they must
arrive as parameters, and a generated surface (`ui-gen.md`'s app manifest)
must bind every required parameter without a human typing today's date into a
form. `filled` marks exactly those. It is **not** a default (the value is not
in the artifact and does not appear in the command's resolved fields as one),
and it is **not** optional (the parameter is still required; the SDK simply
knows how to produce it). A caller may always override. `filled` marks only
a `date` or a `datetime`: those are the values a client can produce alone,
from its own clock. On any other type it is a compile error (class
`filled_type`, ruled 2026-10-05). Marked `filled` and
also `reproducible` on the same op is a compile error (class
`reproducible_clock`, the same class a `since` under `reproducible` raises):
filling from a clock is the nondeterminism `reproducible` forbids.

**`$caller` [settled]** is the one reserved parameter: the calling principal's
id, bound by the runtime from the session, **never suppliable by the
client** (a request carrying it is rejected). It is legal anywhere an id-typed
parameter is. This is how caller-scoped visibility is *written in the body*:

```
op myExpenses =
  expenses(member == $caller)[date, amount, category.name]
```

Visibility shaping therefore always lives in the op, in its manifest, its
hover, and its catalog entry, never in an invisible policy. `$caller`
conditions are ordinary indexed ref equalities (`sql` cost class).

---

## 3. Shapes (entities)

### Syntax [settled]

```
entity transactions {
  account -> accounts                 # ref: required (no default)
  amount:  money                      # required
  date:    date  = today
  cleared: bool  = false
  notes:   text  = ""        sealed
  payee -> payees?           sealed indexed
  category -> categories?
  index (account, date)
}
```

Field states, all three visible at a glance:

| Form            | Meaning                              |
|-----------------|--------------------------------------|
| `name: type`    | required                             |
| `name: type = v`| defaulted (v from closed default set)|
| `name: type?`   | nullable, sugar for `= null`         |

Closed default expression set: literals plus `today`, `now`, `newid`. No arbitrary
computation in defaults. On insert, resolved values (not "default") are recorded in
the command, so history never depends on knowing what a default used to be.

| Word | Field type | Value |
|---|---|---|
| `today` | `date` | the UTC day of the write |
| `now` | `datetime` | the time of the write, UTC, to the second |
| `newid` | `id` | a fresh id for each row, with the entity's key as its prefix, minted as row ids are |

(Built 2026-12-29.) The rules:

- **Only a create applies a default**, and only for a field the statement does
  not give. A converge and an update never do. An explicit `null` on an
  optional field is a value given.
- **Ordo works the value out, not the database.** The column has no `DEFAULT`.
  The value is in the `INSERT` and in the command.
- **One write has one now.** Every row it creates holds the same instant, and
  its commands are stamped with it. In a routine it is the run's `$now`.
- **A write that runs again** after a conflict works the values out again. The
  row and the log hold the ones of the try that committed.
- **A revert, a restore and an import** write the recorded values back. They
  work nothing out.
- A field that reads another (`until: due`) reads the value the row gets.
- A derived `std` create or put that leaves a parameter out leaves the field
  out. A put that finds the row keeps what the row holds, for a defaulted field
  and for an optional field with no default. On the row it creates, a
  defaulted field takes its default and the optional field is empty. On a
  `put`, a `null` empties a stored value, over the wire as in a call's text. A field of the key cannot be emptied
  (`null_key_address`). On a field that has a default and cannot be
  empty, a `null` is the same as left out. A unique key left out takes its default, and
  that value addresses the row.
- **Rows already there** when such a field is added get no default, and the
  step that adds it does not run until the stored plan says what they hold:
  see **A new required field over rows** under `prev`.
- A renamed field (`prev(old)`) that is required needs a literal default: while
  both versions write, the database fills the column.

Refused at `ordo check`:

- `default_type_mismatch`: a word on another type or on a ref, or a literal
  that is not of the field's type. `int = "3"`, `int = 1.5`,
  `text(8) = "longer than eight"`, `date = "2026-01-31"` and `null` on a
  required field are refused. A sealed field follows the same rule.
- `default_word_on_param`: a word as a parameter's default.
- `default_word_in_op`: a word in an op. Declare `$today: date filled` or
  `$now: datetime filled` and use that.
- `invalid_guard_walk`: a word in a guard, which cannot read the clock. Keep
  the fact in a field that a routine sets, and compare that with a literal.
- `unsupported_default`: anything else in a default, such as `today + 7d`.

### Row invariants: `check` [settled]
A shape may declare row-level invariants, compiled to database CHECK
constraints, so the *system* enforces them inside every write's transaction.
A violation is a typed rejection aborting the whole atomic group:

```
entity teams {
  seats: int
  used:  int = 0
  check used <= seats
}
```

This is the quota/seat-limit answer with no op-level precondition machinery:
the op `set teams { id: $t, used: used + 1 }` + `set members {…}` is one
atomic group: the check fires, the group aborts, and the seat never oversells.
Cross-row rules beyond one row remain rule-tier (maintained counters feeding
row checks). `require`-style op preconditions are thereby unnecessary.

**`check` may walk refs [settled, not built].** `ordo check` refuses this today (`check_beyond_row`); `docs/syntax-examples.md` marks it `# planned:`. An invariant is not always about one
row's own columns: *"the assignee must belong to the customer's
organisation"*, *"a line's currency must match its invoice's"*. These are
facts about a row **and the rows it points at**, and until now the language
had nowhere to put them. Guards answer visibility, and write conditions are
row-scoped. So `check` accepts dot-paths through the row's own refs:

```
entity tickets {
  customer -> customers
  assignee -> members
  check assignee.org == customer.org
}
```

Bounded deliberately: the walk follows **outgoing refs from the row being
written** (many→one, the same direction dot-paths always go), any depth, and
compiles to a constraint the database enforces inside the write's transaction.
A violation is a typed rejection that aborts the whole command group, like
any other `check`.

**Both sides are re-checked [settled].** `check assignee.org == customer.org`
can be falsified two ways: by writing the ticket, and by moving the assignee to
another org (a write to a *different entity* that never mentions tickets). An
invariant that only guards one of its own edges is not an invariant, so a
ref-walking `check` compiles to enforcement on **the declaring write and on
writes to every entity the walk passes through**. The parent-side check is
scoped to the rows that actually reference the changed row, and a violation
there rejects the *parent's* write with the same typed error naming the
invariant and the child rows that would have been broken. The cost is stated
openly: a walking `check` makes writes to referenced entities more
expensive in proportion to how many rows point at them, which is why the walk
is outward-only and why aggregate conditions stay rule-tier. What it cannot do is aggregate, count, or test existence
over a collection; those remain rule-tier, because they are questions about
other rows rather than about this one's neighbours.

> **Not built yet [2026-10-04]: a walking `check` is refused today**
> (`check_beyond_row`). This is settled and owed by the compiler. The
> row-local form is built. The ruling of 2026-09-05 (`corpus-rulings.md`)
> scoped the walking form to triggers: Postgres CHECK admits no subqueries, so
> both halves above are trigger work. One trigger guards the declaring write.
> Others guard writes to every entity the walk passes through, and name the
> child rows a parent-side change would break.
>
> **Today nothing refuses a write that breaks such a rule.** These forms
> do not work:
>
> - In an op's condition,
>   `set tickets(id == $t and customer.org == $o) { … }` is
>   `invalid_binding_expr`: a write condition sees the row's own columns only.
> - Copying the value to `check` it is refused the same way:
>   `set tickets { …, customerOrg: customer.org }`.
> - In a guard, `customer.org == assignee.org` is `invalid_guard_walk`: a
>   guard compares with `$caller` or a literal.
>
> What works is finding the rows afterwards. A read may walk both refs,
> `tickets(customer.org != assignee.org)[id]`, and a routine may run that read
> and repair each row.

### Implicit identity [settled]
**Identity is uniform, so it needs no syntax.** Every entity carries two implicit
system fields, `id` (typed, server-minted) and `rev` (version). They are undeclarable,
always present, and have the same semantics everywhere. There is no primary-key concept in the
language: no `pk` marker, no composite keys, no key-choice decisions. Natural
keys are expressed as `unique` constraints, which are uniqueness claims *about* data,
distinct from identity *of* rows. The whole PK design space (natural vs
surrogate, composite identity, key stability) is deleted from user syntax; one
more instance of "the server owns mechanics."

### Refs [settled]
`field -> entity` declares the relationship once. Derived automatically: FK,
index, dot-path traversal, match inference. Refs point via typed ids.

- **Nullable-ref traversal keeps the row**: dotting through a nullable ref yields
  null fields, never a vanishing inner join.
- **Deletes restrict, except through `owned`**: deleting a row that others
  reference through a plain (association) ref errors, listing referrers.
  Rows that reference it through an `owned` ref are part of it and go with
  it (see Ownership). A tree's own children are the exception with their
  own word, `subtree`.
- **Uniqueness [settled]**: `unique` on a field, `unique (a, b)` composite.
  Violation = typed rejection ("duplicate"), retry-safe for sources. On sealed
  fields uniqueness rides the blind index.
- **Uniqueness is always scoped to the space [settled]**: every generated unique
  index carries the space column as its **leading column**, without exception and
  without syntax: `unique (a, b)` compiles to
  `UNIQUE NULLS NOT DISTINCT (space, a, b)`, and a `sealed indexed unique` field's
  blind index is `UNIQUE (space, hmac)` (the HMAC key is already per-space; the
  column makes the claim structural rather than key-dependent). There is no
  deployment-wide uniqueness and no way to ask for one: a domain cannot claim a
  global name across spaces it does not own. Spaces co-reside in one database by
  default, so this is what keeps two tenants' `externalId`s from colliding, and
  it is **newly load-bearing under `NULLS NOT DISTINCT`** (next bullet). A
  nullable unique field admits at most one null row, so without the space column
  the *first* space to store a null would consume that single slot for every
  other space in the database. **Arbitrary SQL-style conflict
  handling remains unexpressible; unique-key converge-or-create (§6) is the
  sole defined upsert semantics**. Insert-completeness rules out partial-update-
  on-conflict, and the static mode label makes it reviewable.
- **Uniqueness uses language equality [settled]**: the language has **one**
  equality (§4), and `unique` is a claim written in it. Since `null == null` is
  true, a nullable unique field admits **at most one null row**. Concretely:
  - Generated DDL is `UNIQUE NULLS NOT DISTINCT` (composite: any tuple of bound
    values, nulls included, collides with an equal tuple).
  - A `sealed indexed unique` field HMACs a **reserved null sentinel** for null
    values, so the blind index carries the same rule with no special case and
    `HMAC(null)` is never undefined.
  - **A converge-or-create whose addressing unique key has a null bound value is
    a typed rejection, class `null_key_address`**, never a create. Addressing a
    row by a key that is deliberately indistinct from every other unaddressed row
    is not an identity claim, and Postgres's default `NULLS DISTINCT` would
    otherwise silently create duplicates under the one blessed upsert.

  This is the deliberate departure from every SQL system, and it is the *only*
  answer that keeps the language to one equality. The alternative buys familiar
  uniqueness by reintroducing exactly the two-equalities problem §4 deletes.
  Every SQL-native author will expect the other behavior, so it has a `traps.md`
  entry.
- **Every row carries an implicit `rev`** (version, queryable) for
  compare-and-set (see Writes).

### Sealed fields [settled]
`sealed` = lives in the per-space encrypted payload; Postgres holds ciphertext.
Consequences the compiler knows and surfaces:
- not filterable/sortable in SQL: predicates on sealed fields run post-decrypt in
  the host (compiler annotates the op)
- `sealed indexed` = blind index (HMAC of value in an indexed column): **equality**
  lookups at SQL speed with keys never entering Postgres. Leaks only equality
  patterns, salted per-space. Ranges and `contains` on sealed fields remain
  post-decrypt; no order-revealing schemes, ever.
- Skeleton (ids, refs, dates, space links) is plaintext for indexing; everything
  semantic defaults to sealed in finance-grade domains.

**Sealed fields and derived std ops: `std sealed` [settled].** Derived
platform ops (the std family: `get`/`list`/`update`/`whole`/…, specified in
`std-library.md`) are *derived*, and disclosure in this design is structural
everywhere else (guards inline, manifests derive, scope expansion kills grants).
So the language side of the rule is a shape-level marker:

```
entity patients {
  name:      text  sealed
  diagnosis: text  sealed
  admitted:  date
  std sealed                    # opt in: derived std ops see sealed fields too
}
```

- **Default (no marker): an entity containing any sealed field derives its std
  ops over the OPEN SKELETON ONLY.** Sealed fields are absent from those ops'
  manifests, so granting the std family for such an entity cannot disclose a
  sealed value, structurally and not by convention.
- **`std sealed`** is the one greppable word that opts the whole entity's
  derived std ops into the sealed-inclusive manifest. It is a shape line, so it
  shows in source, in the deploy diff, in the shape summary, and in every
  consent page computed from the resulting manifests. Sealed disclosure becomes
  an **authored act**.
- The marker changes only *derived* ops. Hand-written ops project whatever they
  project and have always disclosed it through their own manifests; nothing
  about them changes.
- Cost: generated UI and the data browser render sealed markers for such
  entities until someone opts in. That is the correct default: a blank where a
  value would be is a visible prompt to make a decision, and a value that
  should not have been there is not.

(This is the language-side rule. The derivation itself, the op inventory, and
the profile-template consequences live in `std-library.md`.)

### Expression functions [settled]
Closed list, legal anywhere fields are. No user-defined functions ever
(extensibility lives in routines, not expressions). All pure and deterministic:
`now`/`today` exist only in shape defaults (`default_word_in_op`). Relative time in queries is
exclusively `since` or a parameter, so nondeterminism has one keyword.

- Date parts (bucketing): `year(d) month(d) week(d) day(d) hour(t)`, which are sortable
  scalars (`month(date)` → `2026-07`), plus `dow(d)` → int, ISO numbering
  (1 = Monday … 7 = Sunday)
- Numeric: `+ - * /`, `abs(x)`, `round(x)`, `round(x, n)`, `floor(x)`,
  `ceil(x)` (decimal → int), `mod(a, b)` (integer; truncated division, sign
  follows the dividend; `b == 0` = typed runtime error), `least(a, b)`,
  `greatest(a, b)` (binary, so nest for more; null operands are ignored, both
  null → null), `hash(x)` (stable 64-bit non-cryptographic hash → int, for
  bucketing/rollout striping; **stability across platform versions is a
  compatibility promise**)
- **Allocation: `allocate(total, weights [, mode])` [settled]** is the blessed
  money-split
  primitive, and the answer to "divide this amount among these parties." It
  splits `total` (a `money`) in proportion to `weights` and
  **guarantees the parts sum to exactly `total`**: each part is the floor of its
  exact share, and the remaining minor units are handed out by
  **largest-remainder**, ties broken by weight order (deterministic, so both
  venues agree). `allocate(100.00, (1, 1, 1))` is 33.34 / 33.33 / 33.33, never
  99.99. Division cannot make this promise and is not asked to.
  - **Which party absorbs the odd minor unit is the caller's choice, not this
    document's.** It is a business rule, not a mathematical one, and a
    contract, an accounting policy and a settlement agreement can each name a
    different answer. The optional third argument is a **mode**, one bare name
    from a closed set; omitted, it is `largestRemainder`.

    | mode | the leftover units go to | why you would name it |
    | --- | --- | --- |
    | `largestRemainder` | the largest fractional remainders, ties by weight order | **the default.** What accounting texts and regulators mean by "allocate"; it minimises the largest deviation from an exact share |
    | `first` | the earliest parties with a share, in order | a contract that names a residual party first ("the lead bears rounding") |
    | `last` | the latest parties with a share, in reverse order | the ledger habit: the difference is plugged into the final line |
    | `largestShare` | the parties with the largest shares (by \|weight\|), ties by weight order | puts the rounding where it is proportionally smallest |

    A mode is **not a second algorithm**. Every mode floors every exact share
    and then hands the leftover minor units out **one apiece**; a mode chooses
    only the *order of the queue*. Two properties follow from that and hold for
    every mode: the parts sum to the total exactly, and **no part is more than
    one minor unit from its exact share**. A "mode" that broke either would not
    be a mode. An element whose weight is 0 has no share, and gets 0 under
    every mode.

    **A mode may depend only on `(total, weights)`.** That is the whole
    admission test for a new one. It is why **rotation** (spreading the odd
    penny across successive invoices so it evens out over time) is *not* a
    mode and will not become one. It has to remember what it did last time, and
    that memory is application state. An expression function that answered
    differently on a retry would break the determinism this language and the
    write protocol both rest on. A rotation the application owns, using a stored
    counter it passes in as the weights' order, is the blessed shape, and it is
    visible in the application's own data where an auditor can see it.

    Mode names are lowerCamel because §1 *Identifiers* is one rule for every
    name in this language. An unrecognised mode is a **compile error**, never a
    silent fall back to the default: the third argument position is a mode and
    nothing else, so a misspelling cannot be read as a field.
  - **Where it is legal:** inside `$list each ->`, over a **list parameter**, in
    a value a `set` writes. `weights` is written as the element's field
    (`$shares.weight`); the function reads that field across **all** elements of
    the list and returns **this element's part**. It may sit inside a larger
    value (`allocate($total, $shares.weight) + $shares.tip`), and in a `cond`'s
    values but not its conditions. The whole weight vector is a parameter, fully known at the door
    before planning, so this is arithmetic over bounded input, not inter-row
    computation over query results, which stays declined (§11). Anywhere else it
    is `invalid_allocate`.
  - **What it takes.** `total` is a `money` parameter of the op, or an amount
    written out, which takes its places from the `money` field it is written to.
    The weight is an `int` field of the block's own list. Neither may default to
    `null`. Another shape is `invalid_allocate`. The part is `money` at the
    total's places, and is written to a `money` field with the same places. A
    negative total splits as a positive one does, for a refund.
  - **What a call refuses,** before it writes anything:

    | What is wrong | Class | `param` |
    | --- | --- | --- |
    | a weight below 0 | `invalid_param` | `shares[3].weight` |
    | the weights sum to 0, or the list is empty | `arithmetic_error` | `shares` |

  ```
  op splitBill($bill: id, $shares: list of { member: id, weight: int },
               $total: money) =
    $shares each ->
      set billShares {
        bill:   $bill,
        member: $shares.member,
        amount: allocate($total, $shares.weight)   # this element's part; parts sum to $total
      }

  # …and with the residual party named, because the contract named one:
  op splitFee($fee: id, $shares: list of { party: id, weight: int },
              $total: money) =
    $shares each ->
      set feeShares {
        fee:    $fee,
        party:  $shares.party,
        amount: allocate($total, $shares.weight, last)
      }
  ```

  Stated limitation: splitting by **query-derived** weights (allocate across the
  rows a pipeline produced) is not expressible, for the same reason running
  totals are not: it is neighbor-math over result rows. Those splits go through
  §11's blessed homes (client compute, or rule-materialized state), or the caller
  passes the weights it already fetched.
- Null: `coalesce(a, b)` is the one blessed escape from nullable fields
- **Conditional: `cond(c1 -> v1, c2 -> v2, …, velse)` [settled]** is the only
  conditional construct (no `if`, no CASE/WHEN/ELSE vocabulary). Arms evaluate
  in order, first match wins (each arm implicitly means "…and nothing above
  matched"). The final bare value is the mandatory else, so totality is
  compile-checked and there are no surprise nulls (want null? write it). All arm values one
  type. Arm conditions use the full condition grammar (booleans with
  parens-when-mixing, dot-paths, field-to-field comparisons, durations,
  params) but never existence tests, because conditions see the row, not other rows.
  `->` = "yields", the same arrow as triggers and `each ->`. Legal anywhere
  expressions are: projections, write RHS (per-row values in bulk writes and
  rules), aggregate arguments, sort keys.
- Text: `lower(t)`, `length(t)`, `trim(t)` (strips leading/trailing Unicode
  whitespace), `before(t, sep)` and `after(t, sep)` (the part before or
  after the first `sep`, null when `sep` is not in `t`; built 2026-11-25
  for field splits, legal anywhere), and `+` for concatenation
  (`"lease ends " + end`; non-text operands render canonically, a money in
  its currency's places: `"r" + price` is `r10.50`); matching
  stays in operators
- Conversions (built 2026-11-25 for type casts on a rename, legal
  anywhere): `text(x)`, the value's canonical text; `int(t)`, the whole
  number `t` spells, spaces around it allowed; `bool(t)`, `true` or `false`
  as `t` spells it, in any case. Each is null where the value does not
  convert, never an error. `int` of a `decimal(p)` or a `money(p)` with
  places is `argument_type_mismatch`: write `round(x, 0)`, `floor(x)` or
  `ceil(x)`
- Dates (built 2026-11-25, legal anywhere): `date(t)`, the date `t` spells
  as `YYYY-MM-DD`; `date(t, "DD/MM/YYYY")`, the date in the format named;
  `datetime(t)`, the ISO 8601 instant `t` spells (`2026-11-25T09:30`,
  seconds optional, `T` or a space), at the offset it names or UTC. A
  format is `YYYY`, `MM` and `DD`, each once, joined by `-`, `/`, `.` or a
  space; `MM` and `DD` read 1 or 2 digits. Any other format is refused when
  the program compiles. Each is null where the text spells no date, or a
  day not in the calendar (`2026-02-30`). Read two formats with
  `coalesce(date(t), date(t, "DD/MM/YYYY"))`

### Ownership [settled]

`->` is **mechanics**: "this field holds a reference to a row of
that entity." Its direction is forced by cardinality (a single-valued field can
only live on the many side), so refs always sit on the child pointing at the
one. Parenthood is a separate, opt-in claim: mark the one ref that is
composition with `owned`.

```
entity receiptLines {
  receipt -> receipts  owned      # PART OF its receipt, dies with it
  amount:  money
}
```

- **The existential test**: owned iff the row is *meaningless without exactly
  this parent*. If a second parent is even imaginable, it's association.
- **At most one ordinary `owned` ref per entity** (compile rule). Ownership is
  never inferred, only stated. Two structural exceptions, both
  compiler-checkable:
  1. **Link entities**: exactly two `owned` refs to *different* entities
     (extra scalar fields allowed; no further owned refs; may not itself be an
     ownership target). The link dies with either end. Many-to-many only
     exists this way: refs are many→one by construction, so ambient M2M is
     unrepresentable.
  2. **Tree + root owner**: one ordinary owner plus one nullable self-ref
     marked `tree owned`. Per row, exactly one is effective: root rows
     (null parent) are owned by the ordinary owner; nested rows by their
     parent. (The building/floor/room shape.)
- **No parent-side declaration.** The parent's collection view is *derived* and
  rendered by the compiler's shape summary
  (`receipts: owns receiptLines (via receiptLines.receipt); referenced by: …`),
  so both directions are readable while exactly one is stored. No redundancy,
  nothing to drift.
- **Defaults are conservative**: with no `owned` anywhere, everything is
  association: `whole` embeds shallow, deletes restrict. Adding `owned` later
  is additive.
- Deletes: owned cascades (part-of), association restricts
  (refuse-with-referrers), both derived from the same mark. **[settled,
  owner ruling 2026-09-29, `owned-delete`]** A plain `del` of a row deletes
  every row that references it through an `owned` ref, transitively, and that
  includes the access rows derived for an entity with an `acl` (their refs
  are `owned`). The cascade runs in the same command group, one command per
  row with its own before image, owned rows before their owner, so a revert
  restores all of them. Three consequences:
  - **All or nothing.** The caller must be allowed to delete every row the
    cascade takes, as `subtree` requires. One owned row they may not delete
    refuses the whole statement (`access_guard`, stating how many rows and
    not which). An entity with an `acl` therefore deletes only for a caller
    holding its top level, because the derived access rows need it.
  - **A plain ref into the cascade still refuses.** If a row the cascade
    takes is referenced through a plain ref from a row that is not itself
    going, the whole delete answers `has_referrers`. Cascading does not
    override an association.
  - **`subtree` stays the form for trees.** A plain `del` of a tree node
    with children still refuses (`tree_has_children`), `tree owned` or not.

### `whole` [settled]

`whole entity($id)` returns the member and its composition, **anchored and
directional**:

- **Downward, full**: the anchor plus its owned closure (ownership is a tree:
  one owner max, so no cycles; depth bounded by the modeling itself). Through
  double-owned links: expand into the link rows, then **one shallow hop** to the
  far side (the linked transaction's scalars, never further).
- **Upward, signpost only**: the anchor's own refs (including its owner) embed
  as one-hop shallow summaries, enough to know where you are and navigate.
  Ancestors' bodies are never included; ancestry is a query (`above`).
- **Incoming associations never expand** (an account's `whole` does not contain
  its ten thousand transactions; that's a query, not the account's body).

Asked mid-hierarchy, `whole` is therefore *the subtree from here plus a signpost
up*. Result shape is static, so it registers like any op, with a field-scope manifest,
sealed costing, cost class, and access check.

**The rollup closure is `whole`'s closure MINUS the shallow far-side hop
[settled].** Aggregating derivations over a composition (std's `rollup`, and
anything else that sums a `whole`) use a **strictly smaller** closure than
`whole` does: through a double-owned link, **link rows contribute their own
scalars only**, and the one shallow hop to the far side is excluded. This is not an
optimization. It is what makes the no-double-count property true. `whole`'s
closure is a *display* closure and may show the far side twice (two links from
one anchor to the same transaction, or a far row that also belongs to another
root's closure) without lying about anything, because it is showing, not adding. An
aggregate over that same closure would **double-count within one anchor and
across anchors**, which is precisely the star-aggregation sin the fan-out guard
exists to prevent.

**The no-double-count property is per-anchor, and only per-anchor [settled].**
What holds: with the far-side hop excluded, a rollup anchored at one root visits
each row of that root's owned closure **exactly once**. The closure reached from
a single anchor is a tree: every entity has at most one ordinary `owned` ref, a
`tree owned` row has exactly one effective owner, and a link row is reached from
a given anchor through exactly one of its two owned refs. So there is no second
route by which a row can enter the same rollup. That is the whole claim, and it
is what the excluded far-side hop buys.

The stronger claim previously stated here, "every row is owned by at most one
root", is **false and is withdrawn.** A link entity has two `owned` refs by
construction, so a link row sits in the owned closure of *both* its ends; that is
the definition of a link, not an edge case. The consequence is stated openly: **summing rollups across anchors can legitimately count a link row
once per end**, so a cross-anchor total over a link-bearing closure must be
computed from the link entity directly (one pipeline, one grain) and never by
adding per-anchor rollups. Rollups compare and combine within an anchor.
(`std-library.md` states the same property for the `rollup` derivation it owns;
this document is the normative source, and the false one-owner proof must not
survive there either.)

### Trees [settled]
Free-form recursion is unexpressible. A self-ref marked `tree` makes the platform
do the dangerous parts:

```
entity projects {
  name:   text
  parent -> projects?  tree
}
```

Platform maintains the materialized path inside the command layer, rejects cycles
at write time, enforces a depth cap. Queries get exactly two closed operators:
`under` and `above` (see §5).

Tree entities carry an implicit read-only **`depth` field** (int, root = 0),
maintained with the materialized path, and usable anywhere fields are
(`categories(depth <= 2)`, `sort depth`). Path-string rendering stays a
client/`whole` concern.

**`tree` and `owned` are orthogonal and compose:**
- `parent -> projects? tree owned` gives hierarchy *and* composition: sub-projects
  are part of their parent; `whole` expands the subtree; `del … subtree` is a
  true composition cascade.
- `parent -> folders? tree` (no `owned`) gives hierarchy of *independent* things;
  `whole` does not drag descendants; `under` still queries them; deletes
  refuse-with-children.

**Deleting tree parents [settled]:** refuse by default. Deleting a node with
children errors, stating the count. Subtree deletion must be explicit:
`del projects { id: $id } subtree` (greppable, scope-gated; compiles to
per-row commands, so revertible). Reparenting is not a delete mode. It's
`set projects(parent == $id) { parent: $new }` first.

### `members`, the principal entity [settled]

Guards, `acl`, and every `$caller` comparison hinge on one entity, so it is
declared here rather than assumed.

**`members` is platform-provided, per space, and undeclarable**, with the same
status as the implicit `id` and `rev` fields. A domain may not write
`entity members { … }` (the name is reserved in the entity namespace); it
**refs** the entity like any other (`assignee -> members?`,
`owner -> members`). One row per principal admitted to the space.

Fields (all read-only to domain code, queryable like any field):

| Field | Meaning |
|---|---|
| `id` | `mem_…`, the space-local identity of a principal. **This is what `$caller` binds to.** |
| `principal` | the deployment-wide principal id (`usr_…`, `agt_…`, `svc_…`), `unique` within the space |
| `displayName` | `text`, never null: the human-readable name to render for this member, or the group's name for `kind: group` |
| `kind` | `principal` or `group` (see below) |
| `memberCount` | int, read-only: `1` for a principal, the group's current principal count for a group (see Groups) |
| `role` | the membership role (owner / manager / editor / viewer), or null for guests |
| `status` | `active` / `suspended` / `left` / `deleted`. Suspension is a command, not a delete. `left`: the person left the tenant. `deleted`: a left seat whose person then deleted their account. Neither is a membership |
| `joined` | datetime the row was minted |

**`displayName` and where it comes from [settled]:** every leaderboard, byline,
assignee chip, and progress table needs a name, and before this field there was
nowhere in-language to get one. Domains were inventing shadow name fields or
teaching examples that render a `mem_…` id. It is platform-maintained, like every
other members field, and is set **when the row is minted**, from exactly one
source per minting path: space creation and invitation acceptance take the
identity service's profile name (the OIDC `name` claim, falling back to
`preferred_username`, falling back to a platform-generated handle; never null,
never empty); auto-onboard takes the same; **guest binding takes the name the
guest consented to disclose at accept time**, which is the only cross-space
disclosure and is therefore a consent decision, not a lookup; a `kind: group` row
takes the name given when the group was created. Changes are ordinary attributed
platform commands (a principal renaming themselves updates their members row in
every space they belong to, each as its own logged command). A seat keeps its
`displayName` when its person leaves, unless the app developer sets
`ORDO_MEMBER_LEFT_NAME`. How a left or deleted seat is shown is the app's choice,
read from `status`.

It is **plaintext skeleton, not sealed**. Bylines, `sort displayName`, and
`joined(displayName, ", ")` all have to work in SQL, and a name a space's members
already see is not a confidentiality boundary. It is **read-only to domain
code**: a domain refs `-> members` and reads `assignee.displayName`; it cannot
write it, and it must not copy it into its own entities (a copy drifts the moment
someone renames).

**`$caller` ↔ member reconciliation [settled]:** `$caller` binds to the caller's
**`members.id` in the space the request is bound to**, not the deployment-wide
principal id. That is why `member == $caller` type-checks against a
`-> members` ref with no coercion anywhere: a principal's cross-space identity
is `principal`, its per-space face is the members row, and guards are always
per-space. A principal with no members row in the space binds nothing, and every
guard evaluates false (see anonymous callers below).

**Who creates the row [settled]:** the platform does, as an ordinary attributed
command in the space's chain, at exactly four moments: (i) space creation, for
the creating principal, with role `owner`; (ii) invitation acceptance; (iii)
auto-onboard, where the deployment enables it (role from the space's policy,
never `owner`); (iv) **guest binding**, when an inter-space share is accepted.
A guest gets a members row with a null `role` so acl rows and guards can name
them, and their guest-ness (no role, no profile, external to the space) is
platform state, not a domain concern. There is no domain-authored path to
minting one, and no path at all for `routine:`, `worker:`, `source:`, or
`system:` principals (see "Routines are not callers" in §8).

### `nopause`: answering while the tenant is paused [settled 2026-10-05, built 27ar]

A tenant can be paused. A paused tenant refuses its ops with `space_paused`.
The app developer marks the ops that keep answering with one word on the op:

```
op openInvoices nopause =
  invoices(status == "open")[number, total]
  take 50

op markPaid($number: text) nopause =
  set invoices(number == $number) { status: "paid" }
```

- The word sits between the name and `=`, beside `unguarded` and `unbounded`,
  in any order. It is reserved, so nothing can be named `nopause`.
- It may mark a read or a write. A write marked `nopause` changes a paused
  tenant's rows, so mark only what a paused tenant truly needs.
- The manifest carries `flags.nopause: true`, and `ordo check` prints
  `(nopause: answers while the tenant is paused)` beside the op.
- Derived `std.*` ops carry no flag and are refused while paused.
- Platform ops follow their own list: export, delete, resume, the member
  commands and the chain proof answer; sharing, invitations, buckets,
  attestation changes and leaving are refused.

Pausing itself is a platform op, not syntax. See `howto-pause.md`.

### `download`: in a person's own download [ruled 2026-10-22, built, held for review]

A person's own download (`GET /download`) is off until the app developer
marks read ops with `download`:

```
op allNotes unbounded download =
  notes[id, title, body]
```

- Each marked op is one entity in the zip. Its projection is the fields, its
  conditions are the filter, and a blob field brings the files.
- The door runs the op as the person, so the row guard decides the rows.
- The word sits between the name and `=`, in any order. It is contextual, not
  reserved: a field or an op can still be named `download`.
- The manifest carries `flags.download: true`, and `ordo check` prints
  `(download: in a person's own download)` beside the op.
- Compile classes: `download_write`, `download_params`, `download_public`,
  `download_source`, `download_entity_twice`. See `howto-leave.md`.

### `public`: readable by anyone [settled 2026-10-03, built]

A field, an entity or an op marked `public` can be read with no token. A
visitor's call runs as `$anonymous` in the deployment's own space. Phase 1
builds public reads. Phase 2 builds public writes: a public op may create
rows and nothing else.

```
entity plans {
  name:   text     public
  price:  money(2) public
  margin: money(2)                 # private: no public op may read it
}

entity pages {
  slug: text unique
  body: text
  public*                          # this entity and the entities it owns
}

entity pageImages {
  doc   -> pages owned
  image: blob?                     # public, because its row is public
}

op pricing public =
  plans(price > 0)[name, price]
  sort name
  take 50
```

- On a field, `public` sits at the end of the line, after `sealed` and `indexed`.
- On an entity line of its own, `public` marks every field of that entity.
- `public*` marks the entity and every entity it owns, through `owned` refs
  only. A plain ref does not carry it.
- A child that writes its own `public` or `public*` line replaces the inherited one.
- On an op, `public` is a flag beside `unguarded` and `unbounded`.
- `public` is reserved, so nothing can be named `public`.
- A file follows its row. A `blob` field on a public row is served with no token.
- A public op reads public fields only. That covers the projection, every
  condition, every sort key and every composed op.
- A public op has no guard walk and writes no audit row. The compiler's check
  is what makes that safe.
- `ordo check` prints `(public: anyone may call it, with no token; …)` beside
  the op. The rest of the line says that such a call reads, or reads and
  writes, the deployment's own space only, never a tenant's. Under a public
  read it prints whether the op serves any row or the rows its condition
  admits.
- The CDK spells it `t.text().public()`, entity `.public()` and `.publicAll()`,
  and op `.public()`.

Compile classes:

| Class | Refused |
|---|---|
| `public_sealed` | `public` on a `sealed` field, directly or through an entity line |
| `public_private` | `public` on a `blob private` field |
| `public_guarded` | `public` on an entity that has `access read` or `acl` |
| `public_reads_private` | a public op reading any field that is not public, in a projection, a condition or a sort. Also an entity with no public field |
| `public_composes_private` | a public op that composes an op that is not public |
| `public_caller` | `$caller` in a public op |
| `public_write_not_create` | a statement in a public write that updates, converges or deletes, or that creates on a unique field (it would tell a visitor whether a value is taken) |
| `public_write_guarded` | a public write into an entity that has a guard or an `acl` |
| `public_write_ref` | a public write that sets a ref from a visitor's value to an entity with no public field (the answer would show whether that row exists) |

A condition on a private field is a read. `plans(margin > 100)[name]` would
tell a visitor one bit of the margin per call.

Row-by-row visibility (a draft, then published) is a condition in the op on a
field that is itself `public`. A `public` row condition on the entity line is
ruled and not built.

Not built: the `deployment` entity line, so `public_tenant_entity` is not
enforced. The public path reads the deployment's space. See `howto-public.md`
and `design-public-path.md`.

### `release member`: leaving a tenant [settled 2026-10-05, built 27aq]

Whether a member may leave a tenant on their own is the app developer's rule.
Ordo provides the mechanism (`std.space.leave`) and builds no override past it.

```
release member open                  # any member may leave
release member locked                # nobody leaves on their own
release member when not invoices(owner == $member and status == "open") {
  remove drafts.author
  reassign invoices.owner to people(member == $member).manager or owner
}
```

- **No line means locked.** A program with no `release` line lets nobody leave
  on their own. `ordo check` prints this under `RELEASE`, so a developer
  wondering why members cannot leave finds it there.
- **One line per program.** A second is `duplicate_release`.
- **`$member` is the seat being released.** It binds like `$caller` and cannot
  be supplied. `$caller` inside a release rule is `release_subject`. Outside a
  release rule, `$member` is an ordinary op parameter name.
- **Conditions are guard walks.** Each is `[not] entity(walk)`, joined with
  `and` and `or`, parenthesized when mixed. `not` applies to one condition. A
  rule longer than a line is written inside parentheses. A sealed field
  anywhere is `release_on_sealed`; an undeclared entity is
  `release_unknown_entity`.
- **What happens to rows that point at the leaver.** By default they stay and
  point at a seat that keeps its name and reads `status = left`. The block may say otherwise
  for a ref to `members`:
  - `remove e.f` deletes the rows whose `f` is the seat.
  - `reassign e.f to <target> [or <target>]` points `f` at the first target
    that names an active member other than the leaver. A target is `owner`
    (the tenant's longest-standing other owner) or a lookup
    `entity(walk).field`. With no target found, the leave is refused.
  - An effect on anything but a plaintext ref to `members` is
    `invalid_release_effect`; two on one ref are `duplicate_release_effect`.
- **The platform's own conditions always apply**, before the rule: the last
  active owner cannot leave (`last_owner`).
- Changing the rule is a class A change: no migration, it applies on
  activation.

The mode is also to become a layered setting (`member.release`, ruled
2026-10-05); that half waits on the settings machinery (checklist 24a). How a
leave and an account deletion run is `howto-leave.md`.

### Groups [settled]

A space may define named **principal collections**. A group is *a members row
with `kind: group`*, so it is nameable in exactly the places a principal is
nameable, with no new type and no grammar change:

- memberships, access profiles, and acl rows all name a members row, and a
  group *is* one. `grantBoardsAccess($board: $g, …)` is the same op it always
  was. Guard walks name members rows too, but what a walk *matches* is ruled
  below: `== $caller` is the caller's own row, never a group they belong to.
- **`groupMembers` is the platform's group-membership link entity [settled]**:
  `groupMembers { group -> members owned, member -> members owned }`, per space,
  platform-maintained and undeclarable (same status as `members` itself), but
  **queryable and walkable like any entity**, which is what makes group-aware
  guards and headcounts writable. Both refs point at
  `members`, so a reverse step into it must name the ref it arrives by (see G1's
  `entity.ref(…)` reverse-step spelling).
- **`== $caller` never expands groups [settled].** `x == $caller` means exactly
  one thing everywhere it can be written (guard walk, op body, `cond` arm,
  `check`, routine): `x` is the caller's **own** members row. It does not
  match a group the caller belongs to. This **replaces** the earlier rule (guard
  equality resolved through groups, op-body equality did not), which gave one
  spelling two truth values depending on where it sat: an author reading
  `member == $caller` in a guard and in `op myExpenses` was reading two different
  predicates, which is exactly what principle 1 exists to forbid, and the
  divergence was silently permissive in the guard direction.
- **Group resolution happens in the access layer, and only there [settled]**: an
  acl row or an access profile naming a group row applies to that group's
  members. A **guard** that wants group semantics says so with an explicit
  membership walk. That is one extra disjunct, still an indexed semi-join, still `sql`
  cost class, and visible in the source instead of implied by a rule:

  ```
  access read  project.projectMembers(member == $caller)
               or project.projectMembers(member.groupMembers.group(member == $caller))
  ```

  The acl-derived guards carry exactly this second disjunct, and the shape
  summary renders it in full. The derivation is the access layer, so it expands
  groups, and it discloses that it does by showing the walk it generated.
- **Built**: group commands are now platform ops: `std.space.createGroup`,
  `addToGroup`, `removeFromGroup`, `deleteGroup` and `groups`, each a command
  group in the tenant's chain. A group grants ops through the tenant's profile
  and confers no role. See `howto-roles.md`.
- `callersOf` resolves through groups, so "who can call X" stays one exhaustive
  query and answers with humans, not group names.
- **Counting people, not rows: `memberCount` [settled].** Every members row
  carries an implicit read-only `memberCount: int`, which is `1` for `kind: principal`,
  and for `kind: group` the number of principal rows currently linked by
  `groupMembers`. It is platform-maintained alongside the membership commands
  (same machinery as a tree's `depth`), so a quorum or seat rule can count
  humans, not acl rows that each happen to be one group:

  ```
  projectsAccess(project == $p)[member]
  reduce { seats: sum member.memberCount }
  ```

  **Stated limitation:** that is a **cheap upper bound**, not a headcount. A
  principal holding access both directly and through a group (or through two
  groups) is counted once per path. Where the exact distinct headcount matters
  (billing seats, quorum), it is a two-source pipeline over `groupMembers` with a
  `distinct` step, which is expressible because `groupMembers` is an ordinary
  queryable entity and nesting is forbidden (depth 1, so one expansion suffices):

  ```
  let direct = projectsAccess(project == $p)[member] | member.kind == "principal"
  let viaGroup = projectsAccess(project == $p)[] groupMembers[member]
                 match groupMembers.group          # both refs target members

  direct[member]
  append viaGroup[member]
  distinct member
  reduce { people: count }
  ```
- **Group membership changes are ordinary audited commands.** They are the same runtime
  state as roles and profiles, in the chain, never in IaC. Creating a group,
  adding a member, removing one: three commands, three log entries.
- **Groups may not contain groups in v1.** Nesting is rejected at write time
  (`group_nesting`). Depth 1 keeps the guard expansion a single join and keeps
  `callersOf` a flat enumeration. Nesting is a v2 candidate, and the cost of
  adding it later is a query change, not a model change.

This is the answer to org hierarchy: a department, a contractor cohort, a
project team is a group; grants name the group; the org chart lives in group
membership, which is data.

### Access guards [settled]

Row-level, data-driven authorization, declared in the shape and evaluated
against live data at every call. The rule is code; the facts are rows.
**This subsection is normative**; `guards-conformance.md` asserts these rules
and originates none of them.

```
entity tasks {
  project -> projects owned
  title: text
  access read   project.projectMembers(member == $caller)
  access write  project.projectMembers(member == $caller and canWrite)
}
```

**G1: Grammar (closed).** `access read` / `access write` take a
**`$caller`-anchored relationship walk** (the one non-walk form is the bare
keyword `open`, ruled in G9). It is an existence test over declared refs,
compiled to an indexed semi-join (`sql` cost class). The predicate grammar is
closed to: forward ref hops (`project.`), reverse collection steps
(`projectMembers(…)` where that entity declares a ref to the current position),
`==` tests against `$caller` or literals, bare `bool` fields, combined with
`and`/`or` under the parens-when-mixing rule. **No other operators, no
functions, no arithmetic, no `!=`, no ordering, no `in`.** Violations are
`invalid_guard_walk`. `or`-combinations are legal
(`project.visibility == "public" or project.projectMembers(…)`).

**Reverse steps name their ref when there is a choice [settled].** Where the
stepped-into entity declares **two or more** refs to the current position (the
platform's `groupMembers { group -> members, member -> members }` is the case
that forces this), the bare step is ambiguous and the walk must name the arriving
ref in the same `entity.ref` spelling §5 uses for duplicate refs:
`member.groupMembers.group(member == $caller)` means "rows of `groupMembers`
whose **`group`** ref points at the members row we are standing on, filtered by
`member == $caller`". One ref, no ambiguity, the bare form stays legal and is
`ambiguous_reverse_step` when it is not.

**G2: At least one disjunct must reference `$caller`.** A guard that never
consults the caller is a hidden filter wearing an authorization costume; hidden
filters belong in a named query, which is visible in the op's body. Class
`invalid_guard_walk`.

**G3: Guards may not touch sealed fields.** A guard predicate referencing a
sealed field, directly or anywhere along the walk, is a compile error
(`guard_on_sealed`). Guards walk the plaintext skeleton only. A guard that
cannot push down is a guard that silently degrades every read's cost into the
host, and authorization is the last place that should be a surprise.

**G4: `$caller` is legal in write RHS** (`assignee: $caller`,
`createdBy: $caller`). It binds the session principal like any id-typed
parameter. It remains **illegal in shape defaults** (`caller_in_default`):
defaults are evaluated without a session.

**G5: Guards attach to the entity, wherever it is read.** Every entity the
flattened plan reads contributes its read guard as a **conjunctive semi-join**,
dot-path targets included. A row whose dotted-through target fails its guard is
**removed**, never null-blanked (blanking would misreport data absence as data).
All contributing guards appear in the manifest, per entity.

**G6: Inheritance down owned subtrees.** A child entity with no `access` clause
takes its nearest guard-bearing ancestor's clauses, **rebased through the
ownership path**. For example, `taskNotes` (owned by `tasks`, owned by `projects`) reads
under `task.project.projectMembers(member == $caller)`. This is identical for
hand-rolled `access` clauses and `acl`-derived guards; there is one inheritance
rule, not two.

**G7: Link entities never inherit.** An entity with two `owned` refs has two
candidate inheritance sources, so it has none: a link entity either declares its
own `access` clauses or is unguarded. (The `acl`-derived link is not an
exception, because it gets *derived* guards, G16.)

**G8: A child `access` declaration replaces the inherited guard entirely,
and it is a complete clause.** No composition algebra, ever. The old ambiguity
("does declaring only `access read` also drop the inherited *write* guard?")
is dissolved, not answered: **an `access` declaration is both verbs or
neither** (G9), so whole-clause replacement and per-verb replacement are the
same rule. There is no partial clause to disagree about.

**G9: Read-guarded, write-open is not spellable [settled].** On an entity
declaring `access read`, **omitting `access write` is a COMPILE ERROR**,
class `incomplete_access_clause`. Genuinely open writes have an explicit
spelling, and that spelling is the word **`open`**:

```
entity announcements {
  body: text
  access read   viewers(member == $caller)
  access write  open                # deliberate: anyone who may call the op may write
}

entity viewers {
  announcement -> announcements owned
  member: text
}
```

`open` is a **clause body, not an expression** (§2 reserved words: it is
contextual, read by its position after `access read` or `access write`), and
the distinction is load-bearing:

- It **cannot appear inside a walk**: not as an operand, not as an `==` RHS,
  nowhere. `access write open` is the entire clause or it is a parse error, so
  there is no partially-open guard and nothing to misread.
- It is **greppable**: one word, one meaning, findable in every schema review
  and rendered in the shape summary and every manifest that inlines the entity.
- It **does not satisfy the guard-bearing test** for guest exposure (§8,
  Inter-space sharing). An entity whose verb is `open` is not guarded, so an op
  over it is not guard-bearing, so exposing it to guests remains a compile
  error. This is why the spelling had to be a keyword rather than a literal: a
  guard-bearing check that accepts `access read <literal>` can be defeated in
  one word, silently, by the author most likely to be reaching for it.

The previous spelling shown here, `access write true`, **did not parse and is
withdrawn.** G1 admits literals only as an `==` right-hand side and G2 requires a
`$caller`-referencing disjunct, so a bare `true` was never a legal walk; the
rule prescribed a form the grammar rejected. The symmetric case (`access write`
with no `access read`) is the same error and the same fix (`access read open`).

The rule exists because the failure it prevents is
**silent and it looks like success**: an entity carrying an `access` line reads
as guarded to every reviewer skimming a schema, and a missing verb is invisible.
Open-by-omission must not be spellable; open-by-declaration must be greppable.

**G10: Create-mode guards evaluate against the would-be row.** A creating write
checks the write guard against the row **post-defaults, pre-insert**, which is the row
that would exist. Rejection aborts before anything is inserted, and before any
other statement in the group.

**G10a: A creating write is exempt from a write guard that can only be
satisfied by the row it is creating [settled].** There is nothing to protect on a
row that does not exist yet, and a guard whose subject is that row is asking the
author to already hold access rows *for a row with no rows*. The test is static
and per-entity, so the compiler decides it at registration:

> A write guard is **create-exempt** iff **every** `$caller`-referencing disjunct
> of its walk begins with a reverse collection step rooted at the entity being
> created, i.e. every path to `$caller` runs through rows that reference the new
> row and therefore cannot exist yet. Such a guard is **not evaluated** on a
> creating write. It applies in full from the next touch onward.

- This covers the **acl-derived write guard on an acl root** exactly (its walk is
  `<entity>Access(member == $caller …)`, a reverse step into the derived link).
  That closed the create deadlock for good: the derived
  guard no longer refuses the create that the same-group grant exists to make
  reachable.
- It covers **explicitly-declared `access write` guards on the same shape**:
  `access write documentsAccess(member == $caller and canWrite)` on `documents`
  is create-exempt for the same reason and by the same rule. There is one rule,
  not one for `acl` and one for hand-rolled clauses.
- It does **not** exempt guards rooted at an already-existing row. `tasks`'
  `access write project.projectMembers(member == $caller and canWrite)` starts at
  the `project` the create supplies, that row exists, and the guard is evaluated
  normally, because there the question is "may you add a child *here*", which is
  a real question with a real subject. A guard with a mix of disjuncts (one
  self-rooted, one parent-rooted) is **not** exempt: the parent-rooted disjunct is
  answerable, so it is answered.
- What bounds a create for which no guard applies is the **door** (whether the
  caller may call the op at all, G18) plus the op's own body. The artifact says
  so per entity (`create: guard-exempt (self-rooted guard)`), so a reviewer sees
  which creates are door-gated only.

(This is also the honest answer to "join a club": the guard cannot refuse the
creating write, so a domain that does not want anyone creating memberships
withholds the op, or guards the *parent* (see the `acl` bootstrap rule).)

**G11: Bulk writes range over the caller's write view.** The write guard
composes into the bulk selection; an empty selection is the ordinary vacuous
no-op. "Never a silent skip" governs **addressed** writes, where a named row is
being refused; a bulk condition is a description, and describing zero rows has
always been a no-op. Without this rule, caller-scoped bulk ops would be
inexpressible, since write conditions are row-scoped.

**G12: A row you cannot read answers `not_found`, whatever you were trying to
do to it [settled, reverses the earlier ruling].** An addressed read or write
on a row outside the caller's **read** view is `not_found`, byte-identical to
the answer for an id that does not exist. `access_guard` narrows to its honest
meaning: *you can see this row and may not write it*.

The earlier rule answered `access_guard` for both and argued the blur was
unnecessary because server-minted ids are unguessable. That argument is weaker
than it looks. Ids leak into logs, support tickets, URLs, exports, and a former
member's mirror, and once one is in hand, a distinguishable error turns it
into an oracle answering *"does this row exist, and is it in a space I am not
in?"* That is exactly the question a tenancy boundary exists to refuse. The
diagnostic loss is real and small: an honest caller who cannot read a row does
not need to know which of two reasons applied, and the operational log records
the true cause for the operator.

**Creates inherit the same rule [settled].** A create naming a parent the
caller cannot read (`set tasks { project: $p, … }` where `$p` is outside their
view) answers `not_found` on the parent, never a class that distinguishes
"exists but not yours" from "no such project". Otherwise the parent's id space
stays enumerable through the one verb that was never addressed at it. Only once
the parent resolves does the would-be row's own guard run, and *its* failure is
`access_guard`, which is informative exactly when the caller has already been shown the
row.

**Ownership, so this never splits again** (V-010): **this document owns the
rule**, `api-engine-design.md` §4.1 owns the wire rendering, and
`guards-conformance.md` R-G10 owns the cases. Those two state it; neither may
re-rule it. GC016 previously asserted the opposite and has been corrected.

**G13: Guards apply before the op's own `sort`/`take`.** The guard is part of
the entity's **body semantics**: "top N of what the caller may see", never "the
caller's slice of the global top N". Under composition the order is fixed:
**callee guard → callee pipeline (including its `take`) → caller conditions.**
There is no position that outruns a guard.

**G14: `unguarded` composition rules.** Bypass is explicit:
`op allTasks unguarded = …` is greppable and manifest-flagged, for
admin/reporting ops. The marker is scoped and load-bearing:

- It bypasses guards **only for entity sources written directly in the op's own
  body**. A composed callee's guards are callee-body semantics (G13) and cannot
  be stripped from outside.
- Marking an op whose own body touches no guarded entity source is
  `unguarded_superfluous`. The flag must mean something at the point of bypass.
- **Composing a callee whose bypass is live requires the caller to carry its own
  `unguarded`** (`unacknowledged_unguarded`), mirroring the `unbounded` marker's
  rule. Acknowledgment does not launder through composition.
- The manifest lists the bypassed guards alongside the flag.

**G15: Anonymous callers.** `anonymous` = no principal, hence no members row,
hence **every guard evaluates false**, as a defined rule and not as a consequence
of null comparison. Reads return empty; writes reject `access_guard`.
**Unguarded ops do answer anonymous callers** (guards are bypassed; the door is
a separate layer), which is exactly why the `unguarded` flag is loud.

**G16: Guard entities are inlined base entities.** Entities reached by a guard
walk are part of the op's inlined base-entity set: they appear in the **scope
manifest** and are subscribed by **`?live`**. A membership or acl write
therefore invalidates guarded live queries, so permission changes are visible
changes.

**G17: Guard internals are not outputs.** Composition sees a callee's output
shape only; guard-only fields (`canWrite`, a level column) are not in it, and a
caller's condition on one is `not_output_field`. There is no introspection
channel through which a caller probes another principal's guard facts.

**G18: The door layer is upstream.** Roles, profiles, per-member overrides,
and capability allowlists decide whether the op may be called **at all** (§8
Access model); guards decide which rows it sees once it runs. `$caller` binds
post-door. Denial at the door is `access_denied`; denial by a guard is
`access_guard`; they are different answers to different questions and are never
conflated.

Two properties follow. First, the compiler **inlines
guards into every op touching the entity**: read guards filter, and write guards
are preconditions whose failure is a loud typed rejection, never a silent skip.
Second, guards appear in the op's scope manifest, hover, and catalog entry,
*including* inherited ones, so a child's ops always disclose them. Guards vary
results by `$caller` the way any op varies by parameters: the meaning is uniform
and written down. The no-hidden-filter rule is untouched, because guards are authored
in source by the domain; spaces still cannot mutate op semantics at runtime.

**Guards are not a cryptographic boundary in client-first spaces [settled].**
Everything above describes enforcement by a server that can read values. At the
client-first stop on the custody dial the server holds ciphertext and every
enrolled device holds the space key, so guards there are a UI and convention
boundary: they shape what the app shows and what a well-behaved client writes,
and they cannot stop a member from decrypting a row or submitting a write the
guard would have refused. Violations become *detected and revertible*, and are not
prevented. This is the disclosed trade of that custody position, not a
defect (see `implementation.md`, "What blindness costs"). Model accordingly: a
space whose members must not read each other's rows belongs at a custody stop
where the server can still referee.

### `acl`, derived permission machinery [settled]

The common case in one line:

```
entity projects {
  name: text
  acl (read, write, admin)
}
```

Derives, visibly (rendered in the shape summary like ownership):

- A real link entity `projectsAccess { project -> projects owned,
  member -> members owned, level: enum(…), unique (project, member) }`,
  which is queryable and writable like any entity. Its shape is fixed: a
  declared entity of that name is refused as `reserved_derived_name`. An app
  that needs more fields on its access rows writes its own link entity with
  `access` clauses.
- **The derived names are a rule, not an example [settled].** Ops, guards, and
  hand-written queries all have to spell this entity, so it is not allowed to be
  illustrative: the link entity is **`<entity>Access`**, the acl-bearing
  entity's name with `Access` appended, lowerCamel preserved (`projects` →
  `projectsAccess`, `careTeams` → `careTeamsAccess`). Its member ref is always
  **`member`**; its ref back to the acl root is the root's name with a **trailing
  `s` dropped when present** (`projects` → `project`, `careTeams` → `careTeam`,
  `staff` → `staff`). This is a mechanical rule, deliberately not English
  pluralization, because derivation must be predictable from the name alone. A
  domain declaring an entity or field that collides with a derived name is a
  compile error, class `reserved_derived_name`.
- **Guards on the entity and its entire `owned` subtree.** Children
  inherit the root's ACL through the ownership graph. An explicit `access`
  clause on a child **replaces** the inherited guard entirely, with no
  composition algebra, ever.
- Admin ops (`grantProjectsAccess`, `revokeProjectsAccess`, level changes) are
  ordinary registered ops with manifests. **The highest declared level
  gates them** (only `admin` grants/revokes), so meta-permissions are pinned.
  `grantProjectsAccess` is **converge-or-create** on
  `unique (project, member)` (mode label `creates-or-converges`: regranting an
  existing holder converges their level); `revokeProjectsAccess` is an addressed
  delete by the same key. These are **op names**, not language verbs, and there is
  no `grant` statement (see "Seeding access is an ordinary write" below).
- **Levels are a full ordering, left to right** (read ⊂ write ⊂ admin). Each
  level includes every lower level's rights, for reads *and* writes, not "for
  read purposes" only. Their names are the app's vocabulary; their order is the
  declaration order.
- **The three thresholds are POSITIONS in the ladder, not names [settled].**
  A derived guard tests "the caller holds a level **at or above** X", and X is
  found by position, because the order is what is pinned and the names are the
  app's:
  - **read** is the **first** level: any level reads the root and its owned
    subtree.
  - **write** is the **second** level: writing the root or its owned subtree
    needs that rung or higher.
  - **admin** is the **last** level: writing the derived link entity itself,
    directly or through the derived admin ops, needs the top and only the top.

  On a two-level `acl (read, write)` the second and last coincide, so `read`
  reads and `write` both writes and administers, which is what those two names
  mean. On a **longer** ladder the second rung is still the write threshold:
  `acl (read, comment, write, admin)` lets `comment` write, because `comment`
  is declared above `read`. An author who wants a rung that reads and does not
  write declares it first. This is stated and not inferred from the names,
  because the platform must never read meaning into `comment`.

  Each threshold compiles to a **closed disjunction of `==` over the qualifying
  levels** inside one reverse step, which is how an ordering fits in G1's closed
  grammar (`level >= "write"` is unspellable there and is not becoming
  spellable). The bottom rung emits no level test at all: every declared level
  qualifies, and the pinned enum is what makes that a tautology and not a
  gap.
- **A caller's effective level is the MAXIMUM of every acl row that applies to
  them [settled].** A caller may match a row directly *and* through one or more
  groups; levels are a full ordering, so the max is well-defined and total, and
  it is the rule. There is no "most specific wins", no "direct beats group", and
  no subtraction: a group grant can raise a caller above their direct row, which
  is the point of granting to a group. The derived guard therefore takes the
  highest level among {the caller's own row} ∪ {rows naming a group the caller
  belongs to}.
- **`revoke` reports every surviving grant path [settled].** Because access can
  arrive by several paths, deleting one row can leave the principal with access
  and an admin believing otherwise. `revokeProjectsAccess` therefore returns the
  paths that **remain** after the delete. For each, it names the acl row that still
  applies, whether it is the principal's own row or a group row (and which
  group), and the level it confers. The derived admin UI must show them.
  Silence here is the failure mode that matters: "I revoked Dana" must not mean
  "Dana is still in Contractors, which still holds write". Revoking group access
  for one person is removing them from the group, which is a `groupMembers`
  command, and the report says so.
- **Derived guards on the link entity itself**: read requires any level on the
  parent row (members may see who else holds access, which keeps "who
  can call X" one honest query); write, whether direct or through the derived
  admin ops, requires the **top level**. The derived walks expand groups
  explicitly (§3 Groups) and the level test compiles to a closed disjunction of
  `==` over the qualifying levels, so the generated guard stays inside G1's
  grammar and is rendered in full in the shape summary.

**Bootstrap: the creator gets the top-level row [settled].**

A freshly created acl-bearing row has no access rows, and the derived admin ops
are gated on holding the top level *on that row*. Without a rule, nobody,
including the creator, can open the door. This is a rule, not a
convenience:

1. **The creator is the principal attributed on the creating command**, that
   is, `$caller` at create time, resolved to their members row exactly as
   everywhere else. Not the op's author, not the domain, not the space owner:
   the identity the command log records. First to make is fine.
2. **The access row is minted in the SAME command group as the create.** One
   group, both facts, both or neither. So there is no instant at which the row
   exists unreachable, and a group revert takes the grant with it. It is an
   ordinary `set projectsAccess` command with an ordinary actor, visible in the
   chain and in `callersOf`, and the derived shape summary states it
   (`acl (read, write, admin): creator receives admin at create`). It is derived
   and disclosed, not declared in config: the commitments hold.
3. **The creating write is not refused by the guard it is trying to
   bootstrap [settled].** The acl-derived write guard on an acl root is
   **create-exempt** under G10a, because every path from it to `$caller` runs through
   the derived link rows, which cannot exist before the row does. This is the
   deadlock's actual close. The earlier
   formulation only *moved* it: a create evaluated against the would-be row (G10)
   would be refused by the very guard the same-group access row exists to
   satisfy, so the create failed before rule 2 could ever run. The guard binds
   from the next touch onward. The same exemption applies to a hand-rolled
   `access write` whose walk runs through the row being created. There is one rule for
   both, stated in G10a.
4. **A creator who is not a member of the space gets no auto-grant
   [settled].** The creator-gets-admin rule applies to **members of the space
   only**. A **guest** principal (bound to the space through an inter-space
   share, holding a members row with a null `role`) who creates an acl-bearing
   row receives **no** access row: the space owner administers it (rule 6), and
   the guest reaches it only through whatever the space grants them. Otherwise a
   guest invited into one corner of a space could manufacture rows they
   exclusively administer, and then extend access to principals of their
   choosing, inside a space they are a visitor in. This matches the
   routine/system rule below: **auto-grant follows
   space membership, not authorship.**
5. **When the create is attributed to a routine, system, or source principal
   (any principal with no members row), NO auto-grant is minted.** There is no
   human to grant to, and inventing one would be the platform declaring consent.
   Such rows are reachable through rule 6 and through whatever ops the domain
   registers; a domain that ingests rows for humans to own says so with an
   ordinary write to the derived link entity (next subsection).
6. **Space owners administer any acl row in their space, and the check is at the
   DOOR [settled].** A space owner may grant, revoke, and change levels on every
   acl-derived link entity in the space **without holding an access row on
   anything**. The mechanism matters, because a per-row reading of this rule
   reintroduces the deadlock it exists to break: the owner capability is
   evaluated **at the door (G18), once per call, before planning**, not as an
   extra disjunct in each row's guard. When it applies, the derived link
   entity's guards are not consulted for that call, and the command is logged
   with the owner as actor and flagged as owner administration.

   **This does not contradict "roles have no implicit hierarchy."** That pin
   (stated in `glossary.md` and `security-logging-design.md`) says access
   *profiles* confer nothing by role rank: a profile lists ops per role, and
   owner does not silently inherit manager's ops. The rule here is a **space-level
   capability the platform attaches to the owner role**. It is one capability, scoped
   to one space, over one thing (acl administration in that space), alongside the
   other owner-only capabilities already pinned (export, deletion, BYO custody
   changes). It confers no op, no level, and no rank over any other role. The two
   readings currently in circulation are the reason this is spelled out here; the
   sibling docs are being aligned to it.

   It covers the routine/system-created rows of rule 5, the guest-created rows of
   rule 4, and the "everyone with admin left the company" case, and it means no
   state of the data can ever lock a space's owner out of their own space. The
   disclosed consequence is stated here: an owner
   can always reach any row in their own space by granting themselves, and every
   such act is in the chain.

The alternative considered was promoting `let x = set …` (bind the server-minted
id and grant in one op body), which is more general and also solves
create-parent-and-child atomically; it is a larger surface and remains a
candidate for that second problem, but it makes day one of every multi-tenant
app a hand-written incantation, and the bootstrap belongs in the derivation.

**Seeding access is an ordinary write, and there is no `grant` statement
[settled].** The acl rules once told a domain ingesting rows for humans to "say
so with an explicit `grant` statement." **No such statement exists and none is
being added**: the language has exactly two verbs, `set` and `del` (§6), and
`grant` is not reserved. That prescription is **deleted**. It was also
unnecessary, because an acl access row is an ordinary derived entity: seeding a
co-owner is a `set <entity>Access { … }` in the same op, in the same command
group, with the same atomicity and the same command-log entry any other write
gets.

```
op assignInvoice($invoice: id, $owner: id) =
  set invoices       { id: $invoice, owner: $owner }
  set invoicesAccess { invoice: $invoice, member: $owner, level: "admin" }
```

Both statements are one atomic group (§6), so the invoice never changes hands
without the access row landing with it. The op-level mode label is
`converges + creates-or-converges`, and `invoicesAccess`'s own write guard
applies to the second statement in the ordinary way: the caller must hold the
top level on that invoice, or be the space owner at the door.

Rule 5's ingest case (the routine-created row with no human to grant to) uses
the same write, from the listener that already knows which rows landed:

```
routine seedInvoiceOwners in billing {
  trigger when billing.invoices.ingested
  run():
    invoices(id in $trigger.ids)[id, owner]
    each -> set invoicesAccess { invoice: id, member: owner, level: "admin" }
}
```

> **Built up to `$trigger.ids`.** The `routine` form and `each ->` bodies are
> built (§8, Routines). This block stops at `$trigger.ids`: reading `$trigger`
> in a body is not built, so `ordo check` refuses it there. The
> `op assignInvoice` form above compiles.

The created access rows are owned by invoices in `$trigger.ids`, so the run stays
inside the listener bound of §8 (a created row is within the bound when the row
it is owned by is). Note what this pattern does **not** need: no new verb, no
platform magic, and no exception to the write guard. The routine writes under
the `routine:` principal, and G10a exempts the creating write from the guard that
could not yet be satisfied.

**Naming a freshly created row in the same op [settled].** A create, and
only a create, may be bound:

```
op startClub($name: text, $coHost: id) =
  let club = set clubs { name: $name }        # CREATE mode, so it binds
  set clubsAccess { club: club.id, member: $coHost, level: "admin" }
```

The restriction is what makes this safe, and it is **statically decidable
because write mode already is**: `let` binds a `set` whose derived mode is
CREATE, because a create produces exactly one row with exactly one fresh
server-minted id. The other modes bind nothing and are a compile error
(`unbindable_write`): CONVERGE and CAS address a row whose id the caller
already holds (there is nothing to learn), and BULK affects an unknown number
of rows, so there is no single `.id` to name.

- The bound value is a **row descriptor** (`id`, `rev`, and the fields the
  statement wrote), usable in *later statements of the same op*, never in the
  same statement and never in a condition of the statement that produced it.
  Statements in a command group already execute in order; this adds no new
  ordering question.
- Writes remain statements. `let x = set …` is a statement that names its
  result, not an expression usable mid-condition. That distinction keeps
  the write grammar closed.
- It composes with the create-exemption (G10a) exactly as the example shows:
  the create is guard-exempt, the dependent write is not, and both land in one
  atomic command group.

This closes the shape every multi-tenant author reaches for first (create a
thing, immediately say who else may touch it) and the general
create-parent-then-child case, without reopening the ordering questions that
kept writes out of expression position.

### `each` over a list parameter [ruled and built 2026-12-29]

A write op may take many rows in one call and write them all in one command
group.

```
op placeOrder($customer: id, $date: date,
              $lines: list of { product: id, qty: int <= 1000 = 1 } <= 100) =
  let order = set orders { customer: $customer, placed: $date }
  $lines each ->
    set orderLines { order: order.id, product: $lines.product, qty: $lines.qty }
    set products   { id: $lines.product, stock: stock - $lines.qty }
```

**The parameter.**

- `list of { name: type, … }`. Each field takes a scalar type, a bound
  (`<= 1000`, `text(64)`) and a default (`= 1`), spelled as on a parameter.
- `<= 100` after the brace is the op's own limit on the number of elements.
- The deployment has a limit too, `ORDO_LIST_MAX_ELEMENTS` (default 500, at
  most 10000). The smaller of the two is in force.
- A list is always required. `[]` is a value: the block then runs 0 times, and
  the statements before it still run.
- `json` and `blob` are not element types. A list does not hold a list.

**The block.**

- `$lines each ->` starts it, and its statements are indented under it.
- They run once for each element, in the order sent.
- `$lines.qty` is this element's field. A bare name is still a column of the
  row being written, so `stock - $lines.qty` reads both.
- Statements that run once go before the first block. An op may hold several
  blocks, and they run in the order written.
- A `let` inside a block names that element's row, and ends with the element.
  A `let` before the block is in scope inside it.
- An element sees what earlier elements wrote. 2 elements naming the same
  product take from its stock twice.
- Each element is checked as a call of its own would be, before the next one
  is read: its guard, and the write guard again on the row as it then is. So
  no element can use access an earlier one was not allowed to take.
- A later block may delete or re-key a row an earlier block wrote.
- `rev: $lines.rev` asserts that element's own row, and a stale one refuses the
  whole call as `cas_miss`.

**What a block may hold.** Each statement writes at most 1 row for each
element: a `set` that creates, a `set` addressed by `id` or by a unique key, and
a `del { id: … }`. A `set e(cond)`, a `del e(cond)` and a `del … subtree` are
refused.

**All or nothing.** The call is one command group in one transaction. One bad
element refuses the whole call, and nothing is written. One revert undoes all
of it. An `Idempotency-Key` covers the whole call.

**What a refusal names.** Elements count from 0.

| What is wrong | Class | `param` |
|---|---|---|
| not an array | `invalid_param` | `lines` |
| too many elements | `bound_violation` | `lines` |
| an element is not an object | `invalid_param` | `lines[2]` |
| a field the element does not have | `unknown_param` | `lines[2].qyt` |
| a required field is absent or `null` | `missing_param` | `lines[2].product` |
| a wrong type | `invalid_param` | `lines[2].qty` |
| over the field's bound | `bound_violation` | `lines[2].qty` |
| the write is refused for this element | the write's own class | `lines[2]` |

**What does not compile** is `invalid_each`:

- a list on a read op, a routine, a `function` or a `public` op;
- a list no block runs over;
- `$lines.qty` outside `$lines each ->`, or `$lines` with no field;
- a field the element does not have, or `$x.f` where `$x` is not a list;
- a statement in a block that may write many rows.

A routine runs over rows it reads, not over a list it is sent: `<pipeline>
each ->` (§8).

**Splitting a total** over a list's weights is `allocate($total, $lines.weight)`
("Expression functions"), which is legal only in a block.

Example: `examples/syntax/22-list-parameters.ordo`, and an app with a page,
`examples/shopfront`. Design:
`docs/plan-each-list-parameter.md`.

### Indexes [settled]
Ref fields index automatically: one `(space, ref)` index per ref, named
`entity$field$ix` as the field modifier `index` names it. It is left out where
a declared `index (ref, …)`, a `unique (ref, …)` or a `unique` ref already
leads with the ref, since that index answers the same lookups (reported fix
25y). Composite/extra indexes declared with
`index (a, b)`. A single open field takes the field modifier `index`
(`status: text index`), the one-column form of the same index; `index (a)`
is refused at the spelling, as `unique (a)` is (reported fix 25w). On a
sealed field the only index is the blind index, `sealed indexed`: `index` on
one is `index_on_sealed`, and `indexed` on an open field is
`indexed_without_sealed`. Every generated index leads with the space column.
Build-time advisors (including LLM analysis of registered query
patterns) may *suggest* indexes and sealing changes. Suggestions land in the shape
file for human approval, never at runtime.

### `prev`: renames across versions [ruled 2026-10-04, built 2026-11-23, increment 15]

A `prev` mark says a field or an entity is the same thing as a name in the
version serving now. The plan then renders a rename, never a drop and an
add (`plan-syntax-additions.md` §5).

```
entity customers (key: cust, prev: clients) {
  fullName: text prev(name)
  note:     text? prev(orders.shippingNote)
}
```

- A field takes `prev(<old>)` in its modifier tail. An entity takes
  `prev: <old>` in its header's parenthesis, beside `key:`, in either order.
- `prev` reaches one version back only.
- `prev` is contextual: a field may still be named `prev`.
- A field rename (§5 B4 of `plan-schema-evolution.md`) adds the new column,
  copies every value into it, and keeps the old column with its
  `NOT NULL`, so the version before still loads over the database. The
  receipt's reverse copies the values back and drops the new column.
- No write is lost between the copy and the tenant's pin switch. The
  host's dual writes (increment 11a) run in each write's own transaction:
  a write by the version before also sets the new column, and a write by
  the new version also sets the old one.
- A required field renamed needs a default (`prev_default_required`). Each
  version's insert names only its own column, so the other takes its
  default first, and the dual writes set it in the same write. An old
  column with no default of its own takes the new field's.
- `ordo apply` makes a field rename itself, as it makes an additive change.
  A stored step copies the values with the backfill worker.
- An entity rename (built 2026-11-24) makes the new table, copies every
  row into it in chunks with the backfill worker, and keeps the old table
  whole, so the version before still
  serves. The rename is recorded in the database's `$renames`, and every
  write copies what it writes, and deletes what it deletes, into the other
  name's table in its own transaction. A reference another entity holds
  into the old table is checked at commit until the rename lands.
- An entity rename lands at a move's soak close, or when a version drops
  the mark. Then every reference moves to the new table, the old table is
  an orphan (§2.7 of `plan-versions.md`). Another deployment reads either
  only through this one's door, under its grant.
- Ids keep the key they were minted with. A row the new name writes takes
  the new name's key.
- An entity rename keeps its fields in the step that renames it
  (`rename_entity_reshaped`). Rename in one version, change the fields in
  the next.
- **An entity with `acl` takes its shares with it** (built 2026-12-15,
  board `evolution-3-refusals-still-in-place` ask 1). Renaming `projects`
  to `workstreams` renames its link `projectsAccess` to
  `workstreamsAccess` in the same step, as an entity rename of its own,
  and the link's ref back to the root from `project` to `workstream`.
  Every access row keeps its id, member and level, so each sharee, a
  group among them, keeps the same access. The derived ops and guards
  follow the new names (`grantWorkstreamsAccess`); a caller of
  `grantProjectsAccess` on the new version gets `unknown_op`, as for any
  renamed op. The link's ref into the new root lands after the copy and
  is checked at commit until the rename lands. Refused, before anything
  moves: a rename that adds, drops or changes the `acl`
  (`rename_entity_acl`; do it in 2 versions), and one whose new link
  name is an entity of the version serving now (`reserved_derived_name`).
- **A guest share follows a rename** (built 2026-12-22). A share stores
  the ops it opens and the entities and fields they reach. When a
  tenant's version changes, by a move, a revert, an activation or a
  rollout, its shares are restated in the new version's names
  (`std.workstreams.get` for `std.projects.get`), and a revert gives the
  old names back. `plan-versions.md` §1.7 has the detail and what is not
  carried. An op the app developer renames by hand is a removed op and an
  added one: no `prev` applies to ops, and a share of the old op is
  refused.
- **The plan lists the ops a version removes and adds** (built
  2026-12-22). `ordo plan` (its `OPS` section), `ordo evolve` (its `OP`
  lines) and the receipt file list each op and routine the new version
  removes or adds, hand-written and derived. A removed op shows how many
  live guest shares name it in each space. A derived op whose name moves
  with a `prev` rename shows as renamed. None of these refuses the plan.
  Example, an op renamed by hand from `allNotes` to `latestNotes`:

  ```text
  OPS (2)
    op `allNotes` removed: a call to it is refused once this version serves
        1 live guest share(s) in space `acme` name `allNotes`: ...
    op `latestNotes` added
  ```
- **An `acl` gains or loses a level** (built 2026-12-22). The plan shows
  it as the level set moving (C3). A level added applies with `ordo
  apply`. A level removed that rows still hold is refused, listing the
  value and its row count: map those rows to a level the new version
  keeps, through the app's own ops, first.
- **A new required field over rows.** Ordo never chooses what the rows
  already there get. The stored plan states it, and with no choice the step
  is refused, naming the field and the flag:

  | `--fill` | What each old row gets |
  |---|---|
  | `note.due=today` | the migration day, in UTC (a `date` field) |
  | `note.seen=now` | the time of the migration (a `datetime` field) |
  | `note.code=newid` | a fresh id of its own, like the ids a create gives (an `id` field) |
  | `note.due=2026-01-01` or `note.heading=title` | the value you state, or one from the row's own fields |
  | `note.heading=fn headline` | what a backend function answers |

  - `today`, `now` and `newid` were built 2026-12-29. The day is the one the
    row was filled on, so a fill that runs past midnight UTC gives 2 days.
  - A row that has a value keeps it. A row the version before adds while a
    tenant moves gets its value when it is written.
  - The receipt marks these 3 as not reproducible: staging gets other values.
  - A field of the row named `today`, `now` or `newid` is read as that field.
- **A required field becomes optional** (built 2026-12-29). Add the `?` and
  apply. No row changes, so `ordo apply` makes the change itself.
  - While 2 versions serve, each keeps its own rule. The version before still
    refuses a write that leaves the field empty.
  - Going back to a version that requires the field is refused while a row
    holds no value. The refusal names the tenant, how many rows, the query
    that lists them, and the fix.
  - Each tenant is asked for its own rows. After an aborted rollout, one
    tenant's empty rows do not hold back another.
  - The rows are asked again with the database's writes held, and the pin
    moves behind that hold, so no empty row arrives in between
    (`backfill.switch_hold_max`).
  - A later version that requires it again is a new required field over rows:
    state `--fill`.
- **`acl` is added to an entity that has rows** (built 2026-12-29). Add the
  `acl` line and run the stored plan (`ordo evolve`, a tenant's move or a
  rollout).
  - Each row's creator gets the top level on it, as at a create (§acl,
    "Bootstrap"). The creator is read from the tenant's command log, under
    each name the entity had and the entity it was split from.
  - These rows get no access row, so only the tenant's owners reach them: a
    row whose creation is pruned from the log, one made by an import, a
    routine or the system, and one made by a person who is not a member now
    (a guest, or one who left or was erased).
  - The receipt counts those rows and lists each with why. The pre-check
    gives the counts per tenant. Neither names a person.
  - Who made the row is all the step asks. A creator the app no longer shows
    a row to, because it was reassigned or a custom guard hides it, gets the
    top level on it again. The pre-check says so. Remove those access rows
    after the move.
  - A suspended member gets their rows. The suspension is what stops them.
  - Each grant is on the tenant's log, by the system and the step.
  - A log that does not verify stops its own tenant and no other: each
    tenant is moved singly, in its own database.
  - The log is checked from its first stored entry: each entry must follow
    the one before. No signature is read, so an altered entry is found, and
    a tail cut off or a log written over whole is not. A row whose creation
    was cut off goes to the owners. `ordo verify` holds the log against its
    signed checkpoints; run it first if the database may have been touched.
  - After `ordo evolve --run`, or after a rollback, the version before
    serves. Rows it adds are given out when the pin moves to the version
    with `acl`, with the writes of the database held, as for a tree.
  - A revert in the soak takes back what the step granted. A grant a person
    made or changed stays. Access taken away from a creator does not come
    back at the next move, whether a person, a routine or a function took it.
    A row split off another counts what was taken on the whole.
  - The version before still deletes a row that has access rows. They go with
    it.
- **An entity becomes a tree** (built 2026-12-29). Declare the parent ref
  first, without `tree`, and set it on the rows. Then add `tree` in the next
  version:

  ```
  parent -> category?        # 1.0.0
  parent -> category? tree   # 1.1.0
  ```

  - Each row's path and depth are worked out from its parent. A row with no
    parent is a root.
  - The rules are the ones a write meets: no cycle, a parent that exists, at
    most 64 levels. The pre-check lists the rows that break one, with why,
    and the step waits until they are fixed through the app's own ops.
  - It runs from a stored plan (`ordo evolve`, a tenant's move or a
    rollout). While a tenant moves, the version before keeps writing.
    Moving one row places its whole subtree again before the switch.
  - After `ordo evolve --run` the version before still serves, until the
    activation, the rollout's step or the pin. That change holds the writes
    of the database, works every place out again, and moves the pin. It is
    refused with `tree_rows_broken` when a row reaches no root.
  - A revert in the soak loses nothing: both versions keep the parent.
  - A change made to its rows before the step can no longer be undone
    (`unrevertable_tree`). The receipt says so.
- **Splits and merges** (built 2026-11-25, increment 15b). Two or more
  fields each `prev(name)` split `name`; one field `prev(a, b)` merges two.
  The rule for each value is the stored plan's, never guessed:

  ```
  entity person {
    first: text prev(fullName)
    last:  text prev(fullName)
  }
  ```

  ```
  ordo evolve --from 1.0.0 --to 1.1.0 \
    --fill 'person.first=before(fullName, " ");person.last=after(fullName, " ")' \
    --reverse 'person.fullName=first + " " + last'
  ```

  - `--fill` gives each new field's value, an expression over the old
    fields and the fields both versions share.
  - `--reverse` gives each old field's value from the new fields. It keeps
    the old column current through the soak, so a revert loses nothing.
    With no reverse the step is one way, and `--one-way` must accept it;
    its soak then cannot be reverted.
  - A row a required new field's mapping does not parse (null) is listed
    by `space/id`, and the move waits for it.
  - The plan previews the mapping on 3 rows. The values show where
    `preview.values` is on: off in production, on elsewhere.
  - It runs as a move (`ordo evolve --tenant`, or a rollout). `ordo apply`
    and `ordo evolve --run` refuse it.
- **Type casts** (built 2026-11-25, increment 15c). A rename whose type
  changes, `qty: int = 0 prev(count)` over `count: text`, is a one-to-one
  map. Its conversion is the plan's `--fill`, never guessed:
  `--fill 'item.qty=int(count)' --reverse 'item.count=text(qty)'`.
  - The conversions are `text(x)`, `int(t)`, `bool(t)`, `date(t)`,
    `date(t, format)` and `datetime(t)`, and `round(x, n)` for places. Each
    gives null where a value does not convert, so the pre-check lists the
    row and the move waits: `--fill 'item.dueOn=date(due, "DD/MM/YYYY")'`.
  - A mapping that gives another kind than its field holds is refused
    (`map_cast_required`), naming the conversion. One that loses places
    names `round`: Ordo never rounds unasked.
  - A conversion Ordo has no function for (a number to a date) is refused
    as `map_cast_not_built`.
  - Money (built 2026-11-25): a mapping reads and gives money in major
    units, as `check` does, and a `money(p)` column stores minor ones, so
    `--fill item.price=cost` turns 12.34 into 1234 cents, and the reverse
    turns them back. A value with more places than `p`, or places Ordo
    cannot tell, is refused naming `round`. A `money` field carries only its
    places, so the places are the check.
- **Entity splits** (built 2026-11-25, increment 15c). An entity marked
  `(prev: whole)` while `whole` stays declared is a part split off it. It
  takes the fields it declares from `whole`, as they were declared there:

  ```
  entity notes { title: text }
  entity stars (key: star, prev: notes) {
    note -> notes owned unique
    starred: bool = false
  }
  ```

  ```
  ordo evolve --from 0.3.4 --to 0.3.10 --correspond stars.note
  ```

  - `--correspond <part>.<link>` is the rule: one part row per row of
    `whole`, its link naming that row, its id `<part key>_<whole id>`. The
    link is `-> whole owned unique` and required, so the part takes the
    whole's access.
  - The plan previews the rule on 3 rows: the part row each gives, with
    values where `preview.values` is on.
  - The step makes the part's table and copies one row per whole row in
    chunks. The whole keeps the moved columns. Through `$renames` every
    write keeps both shapes current: a write of the whole by the version
    before reaches its part row, and a write of a part row by the new
    version reaches the whole's old columns. Deleting a part row puts them
    back to their defaults. A revert in the soak loses nothing.
  - At the close the moved columns are orphaned and the split leaves
    `$renames`.
  - A moved field must be optional or have a default: the new version's
    inserts of the whole do not name it.
  - It runs as a move. `ordo apply` and `ordo evolve --run` refuse it.
- **Moves and entity merges** (built 2026-11-25, increment 15d). A field
  marked `prev(other.field)` moves from `other`. Merging an entity is
  moving every field of it and removing it:

  ```
  entity person {
    name:   text
    street: text? prev(address.street)
    city:   text = "" prev(address.city)
  }
  # `address (key: adr) { person -> person owned unique ... }` is removed
  ```

  ```
  ordo evolve --from 1.0.0 --to 1.1.0 --correspond address.person
  ```

  - `--correspond <other>.<link>` is the rule: each `other` row gives its
    values to the row its link names. The link is `-> <entity> owned
    unique` and required, declared in the version serving now, so the rows
    pair one to one: the shape a split makes, read backwards.
  - A field keeps its name and its declaration as it moves. A required one
    needs a default: a row no `other` row names has no value for it.
  - The plan previews the rule on 3 rows, values where `preview.values` is
    on.
  - The step adds the columns and copies in chunks. Through `$renames`
    every write keeps both shapes current: a write of `other` by the
    version before reaches the row its link names, and deleting it puts
    the values back to their defaults. After a merge, a write by the new
    version reaches `other` too, making its row (`<other key>_<id>`) where
    there was none, so a revert in the soak loses nothing.
  - At the close a merged entity is orphaned and its references go; a
    moved field's old column is orphaned.
  - A move whose `other` stays is one way: a value the new version gives a
    row no `other` row names has no place in the version before. It needs
    `--one-way`, and its soak cannot be reverted.
  - It runs as a move. `ordo apply` and `ordo evolve --run` refuse it.
- **Moves through a link that is not unique** (built 2026-11-25,
  increment 15e; `forward-gaps` ask 7, owner: *"dev named"*). A person
  with several addresses, `person -> person owned` in `address`:

  ```
  entity person {
    name:   text
    street: text? prev(address.street)    # into the one side
  }
  entity address (key: adr) {
    person -> person owned
    kind:   text = "home"
    at:     int = 0
    city:   text = "" prev(person.city)   # into the many side
  }
  ```

  ```
  ordo evolve --from 1.0.0 --to 1.1.0 --one-way \
    --correspond 'address.person latest by at where kind == "home"; address.person first by at'
  ```

  - A rule is `<entity>.<link> first|latest|all [by <field>] [where
    <condition>]`. `<entity>` holds the link. The step is refused until
    the rule names its rows (`move_rule_required`).
  - Into the one side, the rule names the row that gives the values:
    `first` or `latest` by a field of `<entity>`, a null last, the id
    breaking ties. `all` is refused there: several rows cannot give one
    value.
  - Into the many side, the rule names the rows that take the values:
    `all`, or the `first` or `latest`. The rest take the field's default.
  - Ordo keeps no creation time for a row, so `first` and `latest` name
    their field.
  - `where` takes a condition in Ordo's own expression language, over the
    fields of `<entity>` in the version serving now.
  - Rules separated by `;` are tried in order. A row is in the first rule
    whose condition it meets. Into the one side, the first rule with a row
    for it gives the value.
  - The pre-check lists the rows that meet no rule, by id, never their
    values. The move does not start while any remain (`move_unmatched`).
    A last rule with no `where` meets every row. A row written during the
    move that meets no rule is not refused; it takes the default, and the
    soak's close refuses (`move_unmatched`) while any such row remains,
    listing it by id.
  - The plan previews the rule on 3 rows: the row each takes its values
    from, values where `preview.values` is on.
  - The step adds the columns and copies in chunks. Each write by the
    version before sets the values again for the rows it touches, in its
    own transaction, under the lock of their row of the one side.
  - Such a move is one way (`--one-way`): the version after writes nothing
    back. At the close the old column is orphaned.
  - A merge through such a link (the old entity gone, every field moved
    into the one side) is one way too. The rule picks the row that gives
    each value. The rows it leaves out stay only in the orphaned table,
    until `ordo evolve --prune`. Until the close, deleting a row of the one
    side deletes its rows of the old entity with it.
- **A moved link.** A link that is not `owned` moves like any field:
  `town -> cities? prev(address.town)`. Its new column gets its index and
  its reference, checked at commit while both shapes are written, and
  checked at once from the close. In a one way move the old column is set
  to null when the row it names is deleted, so it never holds back a
  delete. An `owned` link is refused (`move_ref_owned`): it makes its row
  part of the row it names, so moving it would change who reads the row.
- **A split whose whole is renamed.** Two entities `(prev: person)` with
  `person` gone: the one the other links to, `-> <it> owned unique` and
  required, is `person` renamed, and the other is a part split off it.

  ```
  entity people (prev: person) {
    name: text
  }

  entity address (key: adr, prev: person) {
    person -> people owned unique
    street: text?
  }
  ```

  The rename and the split run in one step and revert together. Each field
  of `person` must be in `people` or in a part (`rename_entity_reshaped`).
  With no such entity it is a split with no whole
  (`entity_split_needs_whole`).
- **`acl`.** An entity with `acl` splits and takes merges like any other.
  A part owned by it, and the fields merged into it, are guarded by its
  access rows. `acl` on the entity the fields leave is refused
  (`move_acl`): its rows' access rows cannot follow the values.
- **A part with `acl` of its own** (owner, 2026-11-29: *"It would make
  sense for the new entity to have the same permissions granted and
  recorded on the log"*) starts with the grants of its whole. Each part
  row gets one access row per access row of the whole row it came from:
  the same member, the same level.

  ```
  entity person {
    name: text
    acl (read, write, admin)
  }

  entity address (key: adr, prev: person) {
    person -> person owned unique
    street: text?
    acl (read, write, admin)
  }
  ```

  - The step copies them with the part rows, in chunks. Each copy is on
    the command log as a grant is: a create of its access row, with its
    image. The group's actor names the step, `system:backfill:<step>`.
  - While the version before writes, a grant, a level change or a revoke
    on the whole reaches the part. A grant on the part reaches nobody on
    the whole: it would widen the whole.
  - The receipt's reverse drops the part's access rows with the part.
  - Each level of the whole must be declared on the part, at the same
    place, so it confers the same rights (`split_acl_level`, naming the
    level and the ladder to declare). A part with `acl` split off a whole
    with none is refused (`split_entity_acl`): there is nothing to copy.
- **Not built:** a mapping over two entities, `prev(a.x, b.y)`
  (`prev_mapping_required`); a pick or a condition on a split or on a link
  that is unique, where each row has at most one other
  (`correspond_rule_not_built`).
- A clean `ordo apply` names each mark whose rename has landed in every
  environment. `ordo apply --remove-landed-prev` cuts those marks from the
  source. A mark has landed when this deployment is the last environment of
  its chain and every tenant is on a version with the new name. The stored
  plan keeps the rename for any tenant still behind.

Checked at compile time (the parser):

| Class | Refused |
|---|---|
| `prev_self` | `prev` naming the field's or entity's own name |
| `prev_still_declared` | `prev(name)` while `name` is still a field of the entity |
| `prev_duplicate` | a name a merge or a move claims beside another field, or one name twice in one `prev` (two fields each `prev(name)` alone are a split) |
| `external_unsupported` | `prev` on an external's field or in its header |

Checked at plan time, against the version serving now. With nothing
serving, nothing is checked and the program is created as declared:

| Class | Refused |
|---|---|
| `prev_unresolved` | the old name is not in the version serving now |
| `prev_type` | a rename to or from a file: a file's handle is never computed |
| `prev_mapping_required` | a mapping over two entities, `prev(a.x, b.y)`; a move from the entity itself; moves out of one entity into two; a move into an entity renamed in the same step |
| `move_renamed` | a field renamed as it moves |
| `move_rule_required`, `move_link` | a move with no `--correspond`, or through a link that is not unique with no pick; a rule whose link is not `-> <entity> owned` (and `unique` for one row per row) and required |
| `correspond_rule_invalid` | a rule with no pick, `all` into the one side, `first` or `latest` with no `by`, a field or a condition Ordo cannot read |
| `correspond_rule_not_built` | a pick or a condition on a split or a unique link |
| `move_reshaped`, `move_sealed`, `move_ref_owned`, `move_default_required`, `move_acl` | a field moved as it was not declared, a merge that leaves a field behind, or one still declared in `other`; a sealed or file field; an `owned` link; a required field with no default; an `other` with `acl` or a tree |
| `rename_entity_reshaped` | a field of an entity renamed and split in one step that neither the new name nor a part declares |
| `move_column_orphaned` | a moved field whose entity still holds an orphaned column of its name; prune it first (`ordo evolve --prune`) |
| `map_cast_required`, `map_cast_not_built` | a mapping that gives another kind than its field holds, or loses places (into money too); one Ordo has no conversion for |
| `split_rule_required` | an entity split with no `--correspond` |
| `split_entity_link` | a part whose link is not `-> whole owned unique` and required |
| `split_entity_reshaped` | a part field the whole did not declare the same way, or a moved field the whole still declares |
| `split_entity_sealed`, `split_entity_acl` | a sealed or file field moved; a part that is a tree, or has `acl` while the whole has none |
| `split_acl_level` | a part with `acl` that does not declare a level of the whole's, or declares it at another place |
| `split_default_required` | a moved field required with no default |
| `split_needs_stored_plan`, `split_needs_move` | an entity split through `ordo apply`, or `ordo evolve --run` |
| `entity_split_needs_whole` | two or more entities `(prev: x)` with `x` gone |
| `fill_required` | a new required field whose default is worked out at the write (a sealed field's is), with no `--fill` for the rows already there |
| `acl_needs_stored_plan` | `acl` added through `ordo apply` to an entity with rows |
| `acl_with_rename` | `acl` added to an entity the same version renames |
| `creator_log_unread` | `acl` added, and a tenant's command log does not verify |
| `tree_parent_required` | `tree` on an entity that had no parent ref in the version before |
| `tree_needs_stored_plan` | an entity made a tree through `ordo apply` |
| `tree_rows_broken` | a row in a cycle, under a parent that is not there, or more than 64 levels down, written since the pre-check |
| `tree_places_unheld` | a pin onto a tree from a command that does not reach the tenant's own database, so its writes cannot be held |
| `map_fill_required` | a split's or a merge's new field with no `--fill` |
| `one_way_unconfirmed` | an old field with no `--reverse`, and no `--one-way` |
| `map_needs_stored_plan`, `map_needs_move` | a split or a merge through `ordo apply`, or `ordo evolve --run` |
| `prev_sealed` | a sealed field: its ciphertext is bound to the field, so a copy cannot be read under the new name |
| `rename_entity_sealed` | an entity rename of an entity with a sealed field: its ciphertext is bound to the entity's name |
| `rename_entity_reshaped` | an entity rename whose new declaration has a column the old table does not hold |
| `rename_entity_needs_stored_plan` | an entity rename by `ordo apply`: its copy runs only in a stored step (`ordo evolve`), in chunks, so no write waits for it |
| `rename_entity_acl` | an entity rename that adds, drops or changes `acl`, or that parts split off in the same version; do it in 2 versions |
| `reserved_derived_name` | an entity rename with `acl` whose new link name, `<new name>Access`, is an entity of the version serving now; rename that entity first, or remove `acl` |
| `prev_stale` | a warning, never a refusal: the version serving now already has the new name, so the mark can go |

The CDK spells it `t.text().prev('name')` and `entity(…, { prev: 'clients' })`.

### `external`: a table another system owns [ruled 2026-11-15, built slices A, B and C]

Another system can keep its own table in the database where Ordo's SQL runs:
the deployment's database, or each tenant's database. An `external`
declaration translates that table into an entity Ordo can read. The
translation is a plain join inside Ordo's SQL. There is no door, no hop and
no second connection.

```
external customers from crm.customers shared {
  id <- "customer_id"
  name: text <- "full_name"
  email: text? <- email
  account -> accounts? <- "account_id"
  access read open
}

external accounts (key: acct) from crm.accounts shared {
  public
  id: uuid <- ref
  label: text <- label
}

entity orders {
  customer -> customers
  total: int
}
```

- `from crm.customers` names the foreign table with its schema. Ordo's own
  tables are in `public`, so a foreign table takes a schema of its own.
- `shared` is required. Every space reads every row, and the access profile
  decides which tenants may call the ops. A tenant column comes later.
  Without `access read`, every member of every space reads every row.
  `shared` is that choice, written down. `ordo plan` says so for each such
  external.
- `public` on a line of its own works as on an entity (owner, 2026-11-15).
  An authored `op ... public` may then serve the external's public fields.
  `public` as a field mark (`name: text public <- "full_name"`) works as on a
  native field. The key is never public, so the line needs one declared field
  to reach (`public_no_field`). Derived `std.<name>.*` ops are never public.
  The public path has no guard walk, so a guarded external cannot be public
  (`public_guarded`). The public cache for an external's answers is not
  invalidated by writes, since Ordo never writes the table, so the origin
  holds an answer for `ORDO_PUBLIC_CDN_S_MAXAGE` seconds at most (default 60).
  `ordo plan` says so for each public external.
- `id <- column` names the one key column. It must be unique and never null.
  The key is `int` unless the line says `id: text <- …` or `id: uuid <- …`.
- Each other line is `field: type <- column`, or `field -> external <-
  column` for a ref. Types are written out, so the compiler needs no
  database. `?` admits null.
- A foreign name that is not a legal Ordo name goes in quotes:
  `"customer_id"`. Bare names work when they are lowerCamel.
- `(key: acct)` sets the typed-id prefix, as on an entity. Otherwise it
  derives from the name. Prefixes are one namespace with the entities.
- `access read <walk>` is the one guard. It reads the row's own fields and
  `$caller`.
- `external` is contextual. A field can still be named `external`.
- The schema can differ per environment (owner, 2026-11-17). The setting
  `ORDO_EXTERNAL_<SCHEMA>_SCHEMA`, the schema as written and upper-cased,
  swaps it: `ORDO_EXTERNAL_CRM_SCHEMA=crm_dev` reads `crm_dev.customers`
  where the file says `crm.customers`. Unset, the schema is as written. A bad
  value refuses the boot naming the variable. A schema written in quotes that
  is not lowercase letters, digits and underscores (`"Legacy"`) has no
  variable and is never swapped. A name that is also a `peer` is that peer,
  read through its door (below).

How it reads:

- Ids are prefixed text over the raw key: row `42` is `cust_42`. Every
  equality, join, sort and cursor uses the raw key, so the foreign index
  serves and `cust_10` pages after `cust_9`.
- An id that is not this entity's (another prefix, a malformed key) matches
  no row. It never raises a cast error.
- The planner reads the table as a subquery, never a view. A view would let
  Ordo block the other system's own `DROP COLUMN`.
- Per tenant, the same SQL runs in whichever database the space maps to.
- Derived ops are the reads: `std.<name>.get`, `std.<name>.list` and
  `std.<name>.count`. There is no create, update or delete. Developer ops read
  and join it like any entity.
- A native ref to an external is a plain text column with no foreign key. A
  row that is gone reads as missing: a hop through the ref is null, and the
  ref's own row stays.
- The descriptor marks the entity `external: true`. The SDK and the console
  read the mark.
- The DDL, the schema diff, the apply, dev reset, erase and export never see
  an external. Removing one from the program plans no `DROP`.

An external entity is **not** what an Ordo entity is:

1. It is **not attested**. No chain, checkpoint or signed head covers its
   rows, and a response's head says nothing about them.
2. It is **not sealed and has no history**. Its columns are as plain as the
   other system keeps them, and it cannot be undone or reverted.
3. Its ids are **not permanent**. The other system can delete, reuse or
   change a key, and a ref to it can dangle or come to name another row.
4. It is **not live**. The other system's writes reach no Ordo log, so
   `?live=1` on an op that reads one answers `not_live`, and a routine cannot
   listen on it.
5. Its shape is **not Ordo's promise**. When the other system changes the
   table, ops that read it fail until the translation is updated and applied.

Writes go through the other system's own API, for example from a backend
function.

**The generator** (slice B). `ordo introspect --external crm.customers` reads
the live table and prints the block above, for a person to review.

```
ordo introspect --external <schema>.<table> [--name <entity>] [--key <column>] [--out <file>] [--db <database>]
```

- It never writes to the database. `--out` writes the block to a file.
- The entity name is the table's name in lowerCamel. `--name` sets it.
- The key is the primary key when it is one column. `--key` names another
  column that is unique and never null, and wins over the primary key. A
  composite primary key, or no key, is refused `external_no_key`, and the
  message names `--key`.
- Names that are not plain lowerCamel words are quoted: `"customer_id"`.
- Types: `text`, `varchar` and `char` become `text`. `smallint`, `integer` and
  `bigint` become `int`. `boolean` becomes `bool`. `timestamptz` becomes
  `datetime`. `timestamp` also becomes `datetime`, with a note that the zone is
  read as UTC. `numeric(p,s)` becomes `decimal(s)`, because an Ordo `money` is
  whole minor units and a `numeric` column is not.
- A column with no mapping is a comment naming the column and its Postgres
  type, so the file still parses: `jsonb`, arrays, `bytea`, floats,
  `interval`, enums, a `numeric` with no scale, and a `uuid` that is not the
  key.
- A table that is not there is refused `external_missing`.

**The check at plan and apply** (slice C). Every plan and every apply compares
each external's translation with the live table in the database the program
applies to: the deployment's own, and each tenant's when the program is
brought forward to it.

| Found | Result |
|---|---|
| table or schema gone | refused `external_missing`, naming the table |
| Ordo's role lacks `USAGE` on the schema or `SELECT` on the table | refused `external_no_grant`, naming the `GRANT` to run |
| a mapped column gone, of another type, or nullable where the file says never | refused `external_changed`, naming each column and `ordo introspect --external` |
| a column the translation does not read, added, changed or gone | taken, with a note |

A first apply is refused too, so no schema is created for a program that
reads a table that is not there. `ordo plan` prints the same refusals in its
verdict. Nothing is changed in the other system's schema.

**Present, not Ordo's** (27j). `ordo plan` and `std.deployment.plan` list the
tables and schemas the database holds that are not Ordo's and not declared
externals, under the `EXTERNAL` heading and as notes. Ordo's are the program's
entities and the platform's `$` tables in `public`. The list is capped at 20
lines. Nothing is changed.

**The watcher** (slice C). The host re-reads the declared tables every
`ORDO_EXTERNAL_WATCH_SECS` seconds (default 300, `docs/settings.md`). While a
table is gone, a mapped column is gone or retyped, or the role lost `SELECT`,
every op that reads that entity answers `external_changed` (HTTP 500) with the
table, the column and the fix. An op that does not read it, and a write that
only names a ref to it, keep answering. A read the generic bind cannot settle
(one that reads `$caller` as a value) counts as reading it. The first pass
that finds the table as the program says serves the entity again. The watcher
reads the deployment's own database. A tenant's own database is checked when a
program is applied to it.

Refusals, each naming the fix:

| Class | When |
|---|---|
| `external_not_shared` | the declaration has no `shared` |
| `external_composite_key` | the `id` line names more than one column |
| `external_read_only` | `access write` in the body, or a `set` or `del` on an external in an op or a routine |
| `external_owned` | `owned` on an external's ref, or a native ref `owned` by an external |
| `external_acl` | `acl (…)` on an external |
| `external_sealed` | `sealed` or `indexed` on an external's field |
| `external_inherited_guard` | an external would inherit a guard it does not declare |
| `external_ref_to_native` | a ref from an external to an entity Ordo owns, `members` included |
| `external_live` | a routine that listens for changes on an external |
| `external_missing` | at plan, apply or a watcher pass: the table or its schema is not in the database |
| `external_changed` | at plan, apply or a watcher pass: a mapped column is gone, retyped or nullable against the file |
| `external_no_grant` | at plan, apply or a watcher pass: Ordo's role cannot read the table |
| `external_no_key` | `ordo introspect --external`: no single-column unique, not null key |
| `external_unsupported` | `unique`, `index`, `check`, `std sealed`, `tree`, `normalize`, `prev`, a default or a `blob` on an external; `public*` (an external owns nothing, write `public`); `public` on the `id` line; or `whole` anchored on one |

### `peer { … }`: another Ordo deployment, through its door [ruled 2026-11-26, built G4 to G11]

A `peer` block lists the granter's ops this deployment calls through the
granter's door (`plan-federation-grants.md` §4):

```
peer notes {
  std.notes.list
  addComment
}
```

- Each line is one exact op name of the granter. Patterns and `!` belong in
  the granter's `grant` block, never here. No line, two ops on one line, or an
  op named twice is refused (`peer_block`).
- The granter's address is the setting `ORDO_PEER_NOTES_URL`, its handle at
  the identity service `ORDO_PEER_NOTES_DEPLOYMENT` (default the nickname),
  and its default space `ORDO_PEER_NOTES_SPACE`. Never the file. A call
  may name another space there (below, "Which space at the granter").
- At each apply, Ordo reads the granter's grant for this deployment
  (`std.peer.grant`, as itself) and refuses, by name, any listed op it does
  not grant (`peer_refused`, line `peer_op_not_granted`). Nothing is stored.
- The granter keeps nothing about this deployment. The apply shows what it
  serves ("peer notes serves 0.2.1 (Ordo 0.5.1)") and keeps it here.
- Between applies, each node reads the granter's grant live
  (`std.peer.grant?live=1`). The granter's activation of a version pushes a
  fresh answer. Each op it no longer grants that a version served here
  calls is a break, named by peer, op and those versions, in the next
  apply, in `ordo deploys` and in the console's Deploys screen. A granter
  that no longer grants this deployment anything grants nothing: every op
  called is a break, with the granter's words. A dropped stream opens
  again; after a failure it waits `ORDO_PEER_RECONNECT_SECS` (5 s),
  doubling up to `ORDO_PEER_RECONNECT_MAX_SECS` (300 s). A missing setting,
  or a granter on a release that cannot send its grant live, is shown there
  too.
- The granter's own plan and apply name, from its own grants, each op a
  change removes or stops granting and the grantee it was granted to:
  "stops granting archiveNote, granted to note_viewer". A warning; the
  granter's apply goes on, and from its activation this deployment's calls
  to that op are refused by name.
- `ordo plan` (`std.deployment.plan`) checks the same, keeping nothing.
- A block needs no external.
- **A call made for a person is refused in a space that requires a second
  sign-in step** (owner, 2026-12-09). The call carries no proof that the
  person took one. The granter records it as the second step required. A
  space with no requirement is not affected. This holds until the token can
  carry the person's second step. A deleted space refuses these calls too.
- **Removed in G8: the one-line `peer notes`.** It read another deployment's
  tables in a shared database. A file that still writes it is refused
  (`peer_name`), naming the block to write and `ORDO_PEER_<NAME>_URL` in
  place of `ORDO_PEER_<NAME>_SCHEMA` (owner, board
  `federation-ordo-deployments-share-data-through`, ask 2: "Remove").
- This deployment registers its grantee key at the identity service once.
  `ordo apply --host` does it by itself the first time the file has a `peer`
  block, with the owner's token it already holds (`std.peer.registerKey`).
  A later apply, and every plan, only ask whether it is registered
  (`std.peer.keyStatus`). The plan says which: `peer key    grantee key v1
  (3fA9xQ2k) is registered at the identity service`, or `is not registered`.
  Registered once, it stays so across plans, applies and restarts. Without
  the CLI, the apply is refused naming `std.peer.registerKey`.
- The owner's token sets the first key only. Once the identity service holds
  a key, a token for the deployment neither replaces nor removes it, so a
  stolen token cannot swap in a key of its own. An admin of the identity
  service's own deployment can, the recovery for a lost key
  (`ordo-identity-service deployment grantee-key <handle> <key>`).
- The key is never permanent. `ordo peers rotate-key` moves to the next key
  version (`v1` to `v2`) and registers the new public key with a statement
  signed by the key registered now. It takes no token and asks nobody to
  sign in, so it runs the same in CI. The key a rotation replaced does not
  sign another rotation. The old key stays accepted for a short overlap, `ORDO_IDENTITY_GRANTEE_KEY_OVERLAP_SECS`
  (3600 by default; `--overlap-secs <n>` asks for less, 0 drops it at once).
  After the overlap a call signed with the old key is refused. Every node of
  the deployment takes the new version up from the control database within
  15 seconds. `ordo peers key` shows the version and whether it is
  registered. `ordo peers key --direct` shows the key before any host is
  up, with the identity service command that registers it, for a first
  `ordo apply --direct`.
- Rotating the home space's blind-index key rotates the grantee key too,
  because the key is derived from it. The command that rotates the index key
  holds both index keys: it derives the new grantee key and registers it
  with a statement signed by the old one, then swaps. The old key stays
  accepted for the overlap, so peer calls keep working. A node that finds the
  service holding a key it no longer derives (the index key changed some
  other way) is refused by name: the plan says the index key changed, and
  `ordo apply` and `ordo peers register-key` name the home reset,
  `ordo-identity-service deployment grantee-key <handle> <new key>`.
  Index-key rotation itself is not built yet.

#### A peer's entities through its door [built in G5]

An `external … from <name>.<table>` is read through that deployment's door
at `ORDO_PEER_<NAME>_URL`, never its tables (`plan-federation-grants.md`
§4). The setting is required: unset refuses the boot, naming it.

- Each read of the entity is one call to the granter's `std.<table>.list`,
  or, when the `peer` block lists an op named like the table, to that op:
  `external published from notes.publicNotes` with `publicNotes` in the
  block reads `publicNotes`. An op is the granter's own read, under its own
  conditions, and keeps its output names across the granter's renames.
  Its conditions on the entity's own fields (`==`, `!=`, `<`, `<=`, `>`,
  `>=`, `in`, `is null`, on text, ids, ints, bools, dates and datetimes),
  its fields, and, for a read whose rows are the peer's, its sort and its
  `take`, are sent whole. The granter runs them as its own SQL. Anything
  else runs here over what the granter answered.
- A native entity's ref to it (`note.title`, a guard that walks into it)
  is one call with the refs of the rows read, never one call per row.
- `field == $caller` on it is the granter's `$caller`: the granter decides it
  for the person the call is made for. Only `==` and `!=` compare a peer's
  field with `$caller` (`peer_caller_compare`, at compile). Under `or` or
  `not` it is refused (`peer_refused`). With nobody signed in it matches nothing, and the granter
  is not asked.
- Each call is made for the person signed in here, under the granter's rules
  for them, or as this deployment itself when nobody is. The granter's grant
  must open the op to this deployment; the apply checks it as if the
  `peer` block listed it.
- A path with no client to another deployment's door (`ordo_exec::
  Executor::read_as`) refuses a read of a peer by name (`peer_refused`),
  never runs it.
- Nothing the granter answered outlives the read.
- **Consistency.** There is no transaction across deployments. 2 reads of
  the granter in one op are 2 calls, not one snapshot.
- A tenant kept in a database of its own reaches the peer as the
  deployment's own space does. Its people's sign-in links are read from
  the deployment's database.
- A granter that does not answer in `ORDO_PEER_TIMEOUT_SECS` (10 seconds)
  refuses the op `peer_unavailable`. A read the granter refuses is
  `peer_refused`, with its words. A read that would take more than
  `ORDO_PEER_READ_MAX_ROWS` rows from the granter with nothing to bound them
  there is `peer_refused`, naming the setting. A granter that answers 3
  pages of a whole read in a row with no rows and a next page each is
  `peer_refused` too, naming the peer and the op. It is a fault in the
  granter, so the fix is the granter's deployment owner's.

#### Which space at the granter [ruled 2026-12-06, built G11]

Spaces are not shared across deployments. The granter has its own space
and its tenant spaces, and every peer read is made in one of them (owner,
2026-12-06, `federation-build-5-choices-from-steps` asks 34 and 35).

- By default it is `ORDO_PEER_<NAME>_SPACE`.
- A call names another per peer, as it names its own space:
  `X-Ordo-Peer-Space: notes=<space id>` (several peers comma-separated),
  or `$peerSpace` in the envelope (`"notes=<id>"`, or `{"notes": "<id>"}`
  in a body). The app provides it; the file never names a space.
- Every peer read of the call uses it: an external read, a batched ref,
  and a guard's read inside a write.
- The granter decides. It checks the token, its grant, and the named
  space's own rules for the person, as for a direct call. Permission is
  never space to space.
- A space the person is not in, and one that does not exist, get the
  granter's one answer for a stranger (`peer_refused`, 403
  `access_denied`). This deployment adds the space and peer named and the
  fix.
- A call with nobody signed in names no space. It is refused at the door
  (`invalid_param` on `$peerSpace`), before the public cache.
- A delegated call (an agent acting for a person) names no space either.
  It reaches each peer's default space only.
- A call made as this deployment itself reaches only the default, unless
  it is a routine's `each` row that names its tenant (below). Naming
  another is refused here, before the granter is asked. The granter
  answers it in its own space, or in a tenant whose owner let this
  deployment's calling space in (`std.space.setGrantee`, above). That op
  comes with the granter's grant marked `as itself`; no line names it. The
  calling space is the space the call runs in here, never one the call
  names.
- A routine's call is made as this deployment itself, with nobody in it,
  and carries the space the routine runs in as its calling space (owner,
  2026-12-22, ask 8). Which tenant it reaches is an address, and the app
  provides it, as a page provides `$peerSpace` (asks 9 and 10):
  - `each -> peer <name> at <field>` names the field of each row that
    holds the tenant's id at that peer. Each row's reads of the peer
    through a ref are made in that tenant, sent as `$peerSpace` is;
  - the granter decides, as for any call that names a tenant: that
    tenant's list must let (this deployment, the calling space) in.
    Otherwise its one answer, `tenant_not_let_in`, the same for a tenant
    that does not exist. That row is skipped and logged, and the other
    rows are served (owner, 2026-12-24). A granter that is down, or a
    refusal of the call as written, still fails the run, which is retried;
  - a row whose field is null is skipped, and the log says so. It is
    never read in the default space;
  - a routine that names none reads the default, as above. The granter
    never picks a tenant for a call.
  See "Routines, two tiers" for the form. `examples/note-viewer` uses it
  for a team's pinned notes:

```
entity pins {
  tenant: text
  note -> published
  title: text = ""
  seen: datetime?
}

routine readPins {
  trigger every 10s
  run($now: datetime):
    pins[id, tenant, t: note.title]
    each -> peer notes at tenant
      set pins { id: id, title: t, seen: $now }
}
```

  - The page writes `tenant` and `note`. `note` holds an id of the
    external the routine reads, `published`, so the page takes it from a
    read of that same external, made for the person in that tenant. An
    id read through another external of the same table has another
    prefix and is refused, `not_found`.
  - The external must be one the granter answers as itself: here notes'
    `publicNotes`. Its `myNotes` answers nothing as itself.
- Who makes the call decides how it is made (owner, 2026-12-15, ask 5).
  A person's op calls for that person. A call with nobody signed in is
  made as this deployment itself. No line in the `peer` block changes
  that. So a person's click never makes a call as this deployment, and
  cannot read a tenant there that let this deployment in but gave the
  person no seat.
- Letting in from the grantee: `std.peer.setGrantee($peer, $space, $on)`,
  called in space X by a signed-in owner of X, makes 1 call to the
  granter's `std.space.setGrantee` for that person, in the granter's space
  `$space`. The granter fills the grantee and calling space from the token
  and checks the person owns `$space`. This deployment stores nothing.
  The granter's refusal is the answer, with what a caller can do. A
  member of X who is not an owner is refused here, and the granter is not
  asked. It asks a reauth at security level `High` only, as the granter's
  op does. In the SDK, name it with `withPlatformOps(iface,
  'std.peer.setGrantee')` and call it with `useCommit`.
- A backend function's call carries it to every op the function calls as
  the caller (`ctx.op`).
- Checked here:
  - the shape: a peer name (lowercase letters and digits), a space id
    (letters, digits, `_`, `-`, at most 128), at most 16 peers;
  - a header and `$peerSpace` that agree;
  - a peer the program declares. An unknown peer is refused, listing the
    peers the program declares.
  Each refusal is `invalid_param`. A declared peer the op never reads is
  ignored.
- A person new to the granter is signed up by their first call, which also starts their tenant where the granter's `ORDO_PROVISION_SELF_SERVE` is on (glossary: self-serve).
- A person's spaces at the granter are its `std.person.tenants`: list it
  in the `peer` block, and the granter grants it by exact name (a pattern,
  `*` included, never opens it, and a `!` line naming it does not either).
  No sort or take is sent for it: the grantee reads it whole and sorts
  and takes here. Read it with an external:

```
peer notes {
  std.person.tenants
}

external notesSpaces from notes."std.person.tenants" shared {
  id: text <- space
  tenant: text <- space
  name: text? <- name
  role: text? <- role
  status: text <- status
}
```

  Each row is `space`, `name`, `role` and `status`. It lists the granter's
  own space (no name), each tenant, guest seats (no role) and suspended
  seats (`status: suspended`). It is asked for the person and refused as
  itself. It takes no refinement: a condition on it runs here.
- In the granter's own space (`ORDO_SPACE`) it answers **any signed-in
  person** with their own seats: one with no seat there, a guest seat,
  or a member (owner, 2026-12-08, ask 37). A person whose seats are all
  in tenants lists them through a peer, as a direct app lists them with
  `GET /auth/spaces`. The grant must still name it. A suspended seat
  there is refused, as for every op: a suspension is somebody's act. A
  capability token and a delegated token are refused the op in every
  space, members included (owner, 2026-12-08, ask 39): the list is the
  person's memberships, and `GET /auth/spaces` refuses them too. The
  refusal is `access_denied`. A call another deployment makes for a
  signed-in person is not such a token and is answered. In every other
  space it answers members only, as before. In the own space
  it is exempt from that space's quota: never refused for it and never
  counted in its usage (owner, 2026-12-08, ask 38). In a tenant it counts.
- The SDK: `client.withPeerSpace('notes', id)`; `null` reads the default
  again. `ordo-react`'s client has the same.

### `peer` alone and `reader`: the shared-database path [ruled 2026-11-17 and 2026-11-18, removed in G8]

Two deployments in one database once read each other's tables: `peer
journal` named the other's schema (`ORDO_PEER_JOURNAL_SCHEMA`), and the
deployment being read consented with `reader note_viewer reads notes`,
which granted a database role (`ORDO_READER_NOTE_VIEWER_ROLE`). The owner
ruled it removed once the door path worked (board
`federation-ordo-deployments-share-data-through`, asks 1 and 2). Both
lines are refused by name, with what to write instead:

| Written | Refused | Write instead |
|---|---|---|
| `peer journal` | `peer_name` | `peer journal { std.notes.list }`, and `ORDO_PEER_JOURNAL_URL` |
| `reader note_viewer reads notes, notesAccess` | `reader_line` | `grant note_viewer { std.notes.list  std.notesAccess.list }`, and `ORDO_GRANTEE_NOTE_VIEWER_CLIENT` |

Gone with them: `ORDO_PEER_<NAME>_SCHEMA` for an Ordo peer,
`ORDO_READER_<NAME>_ROLE`, `ORDO_PEER_SHARED_ROLE`, the Postgres grants
(`$readergrant`), `$caller` resolved through the peer's sign-in tables
(`$peerlink`), the release column granted to readers (`$ordorelease`), and
the refusals `seal_read_by_reader` and `peer_tenant_database`. A plain
external of a system that is not Ordo keeps its schema and
`ORDO_EXTERNAL_<SCHEMA>_SCHEMA`.

### `grant`: what another deployment may call through this one's door [ruled 2026-11-26, built G1 to G11]

`plan-federation-grants.md` §3. A grant replaces `reader` once the door
path works (step G8). The apply expands it, stores it and shows it; the
door checks every call from another deployment against it (step G3).

```
grant note_viewer {
  std.notes.get
  std.notes.list
  /std\.notesAccess\..*/
  /add.*/
  !addAdmin
}

grant billing as itself {
  markPaid
}

grant provider hominem {
  std.notes.get
}
```

- The header is `grant <name>`, `grant <name> as itself` or
  `grant provider <name>`. The name is lowercase letters, digits and
  underscores, starting with a letter, and each block is declared once
  (`grant_block`).
- Without `as itself`, the grant is used only on behalf of a person. With
  it, calls carrying no person are allowed too.
- A grant marked `as itself` also grants `std.space.setGrantee`, with no
  line (owner, 2026-12-24, ask 13). The plan lists it as "comes with
  `as itself`", and `std.peer.grant` names it in `comesWithAsItself`.
  Naming it in the block is still legal and means the same.
- A grantee calls for a person only after that person has signed in to
  the grantee themselves (owner, 2026-12-09). Being on its sign-in list is
  not enough: an admin may add anyone there. Until the person signs in, the
  identity service refuses the token and records "never signed in to the
  grantee on this membership". A membership that was ended and made again
  needs a new sign-in.
- `grant provider <name>` covers every deployment registered at that
  identity service, on behalf of a person only. `as itself` is refused on
  it (`grant_block`). It needs no `ORDO_GRANTEE_<NAME>_CLIENT`: a
  deployment no grant names reads it at its apply (`std.peer.grant`) and
  calls under it for a person. Its call as itself is refused, naming
  `ORDO_GRANTEE_<NAME>_CLIENT=<its id>`. The plan shows it as
  `grant provider <name>` and names the service's issuer.
- The block holds op lines only, one per line. A line is an exact op name,
  a `/regex/` that must match the whole name (Rust `regex`, linear time;
  `\/` is a slash), or `*` for every op.
- `!` before a line takes the ops it matches away. Lines are read top to
  bottom and the last line that matches an op decides. An op no line
  matches is not granted.
- An empty block is refused (`grant_block`).
- **Grantable platform ops.** Besides the program's own, a line may name
  2 platform ops, by exact name only (a pattern, `*` included, never opens
  one, and a `!` line naming one does not either). A grantee calls each
  for a signed-in person, never as itself:
  - `std.person.tenants`, the person's own spaces here (see "Which space
    at the granter");
  - `std.space.setGrantee`, the person letting a calling space in to a
    space they own here (below). It comes with a grant marked `as itself`,
    named or not. In a grant for a person only, naming it opens nothing:
    the door refuses it, naming the mark to add.

**A tenant's list of calling spaces** [ruled 2026-12-15, I2 and I3 built]
(`plan-federation-service-spaces.md`; board
`federation-service-calls-past-own-space` asks 1, 2 and 7). A tenant here
keeps 1 list of the spaces of grantee deployments it has let in. A
grantee's call as itself reaches this deployment's own space, as before,
and a tenant only through this list (below, "What the list admits").

- `std.space.setGrantee($grantee, $from, $on)`: `$grantee` is the
  grantee's handle at the identity service, `$from` a space in that
  deployment, `$on` true to let it in and false to turn it off. Its owner
  only. Turning off a space never let in writes nothing.
- Called directly here, both names are checked for shape. Called through
  the grantee for a person, the grantee and `$from` must be the token's:
  a person lets in only the space they call from. Another is refused,
  naming the value to send. A token with no calling space (an identity
  service older than this release) is refused, naming the upgrade.
- An API key (`design-public-path.md` §7) is let in with the same op:
  `$grantee` is the key's name (`key-…`) and `$from` is `key`, the same for
  every key. Another `$from` is refused, naming the value to send.
- `std.space.grantees`: the space's list, `grantee`, `from`, `on`, `by`
  and `at` per row. Its owners and managers.
- It asks no reauth at the default security level and asks one at
  `high`, as `share` and `shareLink` do (owner, 2026-12-15, ask 2).
  Through the grantee no reauth can be asked, so at `high`, or with the op
  in `ORDO_STEP_UP_REQUIRED_OPS`, it is refused by name there: the owner
  does it here, signed in.
- Each change is recorded on the deployment's security stream and the
  tenant's: `grantee-let-in` and `grantee-turned-off`, naming the grantee,
  the calling space, what it was and the deployment it came through.
- On a paused space the list is read and a row is turned off; letting one
  in is refused `space_paused`.
- Erasing a space deletes its rows.

**What the list admits** [I3 built]. A grantee's call as itself, naming a
tenant C here, is admitted only when:

- the op is in a grant marked `as itself` for that grantee, as in the own
  space;
- the token carries the calling space X (`from`). A token with none is
  refused, naming the upgrade of the identity service;
- C's list has a row for this grantee and X, and it is on.

Otherwise the door answers alike for no row, a row for another calling
space, a row turned off, an erased space and a space that does not exist:
`access_denied`, with "the space named has not let in calling space X"
and the fix. The record says `GranteeNotLetIn`.

- The own space needs no row.
- Each replica holds the rows that are on in memory and reads them again
  with the memberships: on `ordo.members`, which every change announces,
  and on the access refresh tick (`ORDO_ACCESS_REFRESH_SECS`). The replica
  that made the change holds it at once. A row turned off refuses on every
  replica from its next read.
- An admitted call is recorded with the grantee and the calling space.
  `std.space.callersOf` lists it: principal `grantee:<handle>`, via
  `let-in`, detail `calling space X`.
- An op that asks for a reauth (security level `high`, or named in
  `ORDO_STEP_UP_REQUIRED_OPS`) is refused to a let-in call, by name: there
  is no person to reauth. No op a grant opens as itself asks one today.
  Pending the owner's answer.
- A tenant that requires a second sign-in step of its members still
  answers a let-in call: the step is its members', and the call is made
  for nobody.
- The pause gate runs after, as for any caller. A paused C refuses
  `space_paused`.
- A call made for a person is unchanged: a row lets no person in.

**At apply.** Each block is expanded against this program's own ops,
the derived `std.<entity>.get`, `.list` and the rest included. The
expanded list is stored with the version (`$granteegrant`), and the door
will check only that list. The plan (`ordo plan`) and the apply show each
list and every change to it against the serving version:
`grant note_viewer gains addReaction, matches /add.*/`. A later op that a
pattern matches is granted and shown this way. The lines as written are in
the version's artifact, so a changed grant is a new version.

**Sealed fields.** The door opens a sealed field in its own answers, under
this deployment's rules, and no key leaves it. A derived `std.<entity>.get`
or `.list` carries sealed fields only when the entity says `std sealed`
(§3), so a grantee reads them through a grant only then. Without it the
grantee's read is refused naming the field. A seal of a field a grant
opens is not refused; the plan names the grant as a warning.

**The grantee's id** is never in the file. The deployment owner sets
`ORDO_GRANTEE_NOTE_VIEWER_CLIENT`, the name upper-cased, to the grantee's
client id at the identity service. The plan shows its value. Unset is a
warning naming it.

**Refusals at apply**, each named with the fix, before anything is stored
(`grant_refused`):

- `grant_matches_nothing`: a line no op of the program matches.
- `grant_pattern_invalid`: a `/…/` that is not a regex.
- `grant_provider_not_identity_service`: `grant provider <name>` where
  `<name>` is not a sign-in connection to Ordo's identity service. A
  connection is the identity service when `ORDO_AUTH_<NAME>_KIND=oidc` and
  its `ORDO_AUTH_<NAME>_ISSUER` is `ORDO_IDENTITY_ORIGIN`. A preset (Google,
  Microsoft) or any other issuer is an outside provider, where everything
  registered is anyone.

**A warning, not a refusal** (owner, 2026-11-26):
`grant_line_changes_nothing`, a line whose removal leaves the grant the
same. Usually a later line overrides every op it matches; also a `!` line
with nothing above it to take away. The plan and the apply name the line
and go on. The likely cause is a typo or a wrong order.

---

## 4. Conditions

### The three scopes [settled]

| Where                  | Scoped to                                    |
|------------------------|----------------------------------------------|
| `entity(cond)`         | that entity's rows, before joining           |
| `\| cond` (pipeline bar)| the stream as it exists at that line         |
| `agg(cond)` in `{ }`   | rows inside the bucket being aggregated      |

A condition must leave the source parens only when it cannot live there:
cross-entity comparisons (both sides exist only after the join) and
post-aggregation conditions (the value doesn't exist until `group` makes it).
Entity-local conditions in parens vs. an immediate bar are equivalent (planner
pushes down either way); parens are preferred style.

### Boolean operators [settled]
`and or not` are words, one spelling each (`xor`/`nor` are dropped: rare, expressible,
and plausible-misuse magnets). Parens required when mixing (principle 2).
`true`/`false` are ordinary boolean literals, legal in any condition. Comma is
**not** a boolean operator (it separates projection fields and sort keys only).

### Comparisons [settled]
`== != < <= > >=` · `in` (membership: `category in ($a, $b)` is **exactly sugar
for a chain of `==`** [settled], so it inherits the truth table without
exception: a null in the list matches a null value, an empty list is `false`
for every row, and SQL's `NOT IN (… NULL …)` returning nothing has no
spelling here because `not (x in …)` is the strict negation of that chain) ·
`contains`, `starts`, `matches $pattern` (text; `matches` uses a linear-time
regex engine with Rust `regex` semantics: no backreferences or lookaround, so
pathological backtracking is structurally impossible; always scan-cost,
host-side on sealed fields) ·
`is null`, `is not null` (the only null tests) ·
`since <duration>` (dates: within the trailing window of execution time) ·
`under $id`, `above $id` (tree entities only).

### Null semantics [settled]
Two-valued logic. Comparisons against null are simply **false** (never
"unknown"); `is null / is not null` are the only null tests; `sum` of an empty
set is 0, `count` of nothing is 0. SQL's three-valued folklore is deleted.

**`!=` is strict negation of `==`**, and the full truth table is fixed:

| Expression     | Result |
|----------------|--------|
| `null == null` | true   |
| `null == 5`    | false  |
| `null != null` | false  |
| `null != 5`    | true   |
| `null < 5` (any ordering op) | false |

Equality is reflexive (null is a comparable sentinel for equality only);
ordering predicates always reject null; `==`/`!=` partition every row;
`x != y` ≡ `not (x == y)` with exactly one meaning however spelled.

**Planner note: two-valued logic is a compilation obligation [settled].**
Two-valued semantics do not survive naive SQL generation: `NOT (a = b)` under
SQL's 3VL yields `UNKNOWN` when either side is null and the row is **silently
dropped**, which is the opposite of `null != 5` = true. Therefore every
comparison returns exactly the rows of the distinctness family:
`IS NOT DISTINCT FROM` for `==`, `IS DISTINCT FROM` for `!=` and for
`not (==)`. This holds **everywhere**, without exception: pipeline conditions, source
parens, `cond` arms, `check` constraints, guard semi-joins, join `ON` clauses,
and the predicates behind bulk writes. A plain `=` in generated SQL is a bug
wherever a nullable operand can reach it and change the answer.

How it is spelled (owner ruling 2026-10-26, `guard-equality-uses-no-index`):
Postgres never serves the distinctness family from an index or a hash, so a
guard's semi-join scanned its whole table once per row. The planner therefore
spells `==` as a plain `=` wherever that returns the same rows, and only
there. In a filter (where a null answer drops the row as false does), one side
proven never null gives `a = b`; both sides possibly null give
`a = b OR (a IS NULL AND b IS NULL)`; `!=` with one side possibly null gives
`NOT (a = b) OR a IS NULL`. Under `not` and inside `match none`, a null answer
would be inverted, so only `=` between two columns the database declares
`NOT NULL` is used. Anything unproven keeps the distinctness form. "Never null"
is one rule (`ordo_plan::never_null`): a `NOT NULL` column of a row certain to
exist (not reached through an optional ref, a guarded hop, or an outer join),
`id`, `$caller`, a non-null literal, or an operation that cannot return null
over such inputs. A deployment whose database has lost a `NOT NULL` the rule
relies on refuses to load, naming the column; a parity test runs both forms
over null-filled data and requires the same rows. `check` constraints are
compiled separately and keep the distinctness form.

Ordering comparisons keep their SQL form and are wrapped so a null operand
yields false rather than `UNKNOWN`. This is the one place where the language's
cleanest rule costs the planner the most vigilance, and it is stated here so the
executor need not rediscover it per operator.

### Batch semantic pins [settled]
Rulings on existing syntax the corpora kept re-hitting. They add no new constructs:

- **Field-to-field comparisons** are legal in conditions and cond-arms:
  `commitDate < receiptDate`, `amount > account.limit`. Both sides may be any
  row-scoped expression.
- **`date - date → duration(d)`**, `datetime - datetime → duration(ms)`; date-part
  functions accept datetime (`day(ts) → date`, `month(ts) → month`).
- **Expression keys**: `group`, `take[…]`, and `sort` keys accept the closed
  expression grammar (`group month(placed)`, `take[week(at)] 1`,
  `sort lower(name)`, `sort cond(status == "urgent" -> 0, 1)`).
- **Nulls sort last, always, regardless of direction.** One rule, no modifier.
- **Write RHS = the full expression grammar** (`{ armed: not armed }`,
  `{ n: n + 1 }`, `cond`, functions).
- **`distinct` accepts a key list**: `distinct (customer, product)` yields distinct tuples.
- **`week()` = ISO-8601 week** (Monday start, week-year semantics).
- **Addressed writes return the written row** (post-defaults, post-`rev`) as a
  descriptor. This is protocol behavior, not syntax; bulk writes return affected ids.
- **Converge-or-create RHS reads the pre-write row on converge and the
  field's defaults on create.** So with `n: int = 0`, the counter upsert is
  `set counters { key: $k, n: n + 1 }`: create yields 1, converge
  increments. No branch syntax is needed. A read field with no declared default
  is refused at compile time (`invalid_binding_expr`, naming the field); an
  optional field is not read as null (owner, 2026-10-31).

### `since` and reproducibility [settled]
`since` anchors to execution time, so the same op returns different rows tomorrow.
Correct for dashboards and routine conditions. Where reproducibility matters
(audit views, statements), `since` is disallowed in that context; use explicit
bounds or parameters.

---

## 5. Queries (read pipelines)

### Core form [settled]

```
entity(conditions)[projection]
```

Source, restriction, and selection in one breath. Steps follow, one per line.
No `FROM`, no aliases, no `->` arrows between steps.

### Dot-paths [settled]
"Follow the arrow, read the field." `payee.name` walks the transaction's payee ref
and reads `name` there; `category.group.name` chains two hops. Legal anywhere a
field is legal: projections, conditions, group keys. Each hop compiles to a join.

**The one-direction rule:** dot-paths only walk toward "exactly one" (many→one).
A payee has many transactions, so `payees.transactions.amount` is not a value and
does not parse. Walking into collections is what `match any/none` (existence) and
`group` (aggregation) are for. *Values dot; collections match.*

### Projection [settled]
```
[date, amount, payee.name]      # named fields (joins compiled invisibly)
[*, -notes]                     # everything minus
[net: amount - fee]             # computed + renamed    [expressions: partial, see §10]
[at: created]                   # rename (used by append to line columns up)
```

**Each output has one name** (ruled 2026-12-28). A walked field takes the last
step of its path, so `[member.displayName, group.displayName]` would give two
outputs named `displayName`, and a row holds one value for each name. It is
refused with `duplicate_output_name`; rename one:
`[member.displayName, groupName: group.displayName]`. Two group keys with one
name (`group a.id, b.id`) are refused the same way. A key takes no rename of its
own, so name it in the projection before the group:
`[aId: a.id, bId: b.id] group aId, bId { n: count }`.

### Match [settled]
Implicit whenever listed entities connect unambiguously through declared refs,
including **transitively, iff exactly one path exists**. With one path through
the ref graph, the compiler inserts the bridge entities itself (`projects
receipts` compiles as `projects ← tasks ← receipts`); with two or more, the
error **enumerates the paths** and the fix is listing a bridge entity to
choose; with zero, the usual no-connection error.

**What "path" means [settled].** The ref graph is a directed multigraph with
parallel edges and self-loops, so the word needs pinning:

- A path is a **simple path in the UNDIRECTED ref multigraph**. Every declared
  ref is an edge usable in either direction, and no entity repeats along a path.
  Undirected because the spec's own bridged example traverses two *reverse* hops
  (`projects ← tasks ← receipts`); simple because non-simple paths admit
  infinitely many walks through any cycle.
- **Parallel edges are distinct paths.** `transfers.fromAccount` and
  `transfers.toAccount` are two edges between the same pair, so `transfers
  accounts` is ambiguous, which is exactly the duplicate-ref case the language
  already handles with `match transfers.fromAccount`. Collapsing parallel edges
  would delete that case.
- **Tree self-loops are excluded.** A `tree` self-ref is not an edge for
  inference purposes; `under`/`above` are the operators for walking it.
- **A unique length-1 path wins.** If exactly one *direct* ref connects two
  listed sources, that edge is the inferred path and longer paths are not
  considered. The direct relationship is what the author means, and this is the
  only rule that makes the intuitive case decidable. Without it,
  `orders products` becomes ambiguous the moment any bridge entity refs both,
  and the prescribed remedy ("list a bridge") **cannot name a direct edge**,
  leaving an error with no expressible fix. Ambiguity *among* direct edges is
  still ambiguity (previous bullet), resolved by `match <ref>`.
- With the direct edge excluded or absent, two or more simple paths remain an
  error that **enumerates the paths**; the fix is listing a bridge entity as a
  source. The enumerate-the-paths error is kept for genuine ambiguity. It is a
  good error and it should fire only when the author really has a choice to make.

**Three or more sources: the minimal connecting subgraph [settled].** Everything
above is defined *pairwise*, and "exactly one path exists" has no meaning for
three or more listed sources: there is no single path to be unique about, and
resolving each pair independently can accept a set of pairwise-unique choices
that do not agree on one join. The rule for the general case:

- Inference considers every **subgraph of the undirected ref multigraph that
  connects all listed sources** (the same graph as above: parallel edges
  distinct, tree self-loops excluded).
- Take those with the **fewest edges**. **Exactly one** ⇒ that is the inferred
  join. **Two or more** ⇒ ambiguity error **enumerating the alternatives**, with
  the same fix as the pairwise case: list a bridge entity as a source, which adds
  a source and usually makes the minimum unique. **Zero** ⇒ the ordinary
  no-connection error.
- **The pairwise rules are exactly the two-source instance of this**, not a
  separate mechanism: with two sources, the minimum-edge connecting subgraphs are
  precisely the shortest simple paths between them, so "unique shortest path
  wins, ties are ambiguity" is the same sentence, and "a unique length-1 path
  wins" is the case where the minimum is one edge.
- Two properties fall out and are worth stating. A minimum-edge connecting
  subgraph is always a **tree** (any edge on a cycle could be dropped and the
  sources would still connect), so inference never fabricates a cyclic join. And
  because the criterion is a global minimum, **listing an extra bridge source can
  only remove ambiguity**. It can never silently substitute a longer join for a
  shorter one.

Guardrails on inference, all compile-time:
- **Pinned at registration** (as with duplicate refs): the resolved path bakes
  into the artifact; later ref additions can never re-route a deployed op.
  If a recompile's inferred path *differs* from the previous version's, the
  deploy diff surfaces it as reviewable drift (like cost-class drift).
- **Disclosed everywhere**: inferred bridges appear in the plan, the scope
  manifest (their guards inline too), hover/inlay, and the catalog.
- **Fan-out accounting**: inferred hops count against the fan-out guard
  identically to listed ones.
**Brackets are optional when a source projects nothing [settled].** `[]` means
"listed, nothing projected", and a source that projects nothing may spell it
either way: `customers[] orders[]` and `customers orders` are the same
pipeline, and a **fully bare source parses**: `plants reduce { n: count }` is
legal, as is `transactions group month(date) { … }`. This closes three
questions at once: an explicitly listed **bridge** takes `[]` or nothing; a
**grouped anchor** that contributes only its key (`let o = customers[]
orders[] group customers.id { … }`) is legal, because it is projecting nothing
and that is now a general permission, not a bridge-only exemption; and
the single-source no-projection form needs no ceremony. The projection-of-nothing
error is retired, because there was never a way for `[]` to mean anything else.
Unqualified field names are legal only when unique across sources; otherwise
qualification is mandatory.
Ambiguity errors surface when compiling new/edited
queries, which is where they belong. The word `match` appears only when it
carries information:

```
match transfers.from_account     # choose between duplicate refs
match any receipts               # semi-join: has at least one (nothing projected)
match none receipts              # anti-join: filter by absence
```

### Aggregation [settled]

```
group payees.name { n: count, refunds: count(amount > 0), spent: sum amount }
| refunds >= 3
```

- Aggregates: `count sum avg min max`, `median field`,
  `percentile(field, p)` (0 < p < 1 literal; continuous interpolation, exact
  decimal, empty set ⇒ null), `distinct field` (count-distinct), and
  `joined(field, ", ")` (ordered string aggregation of a text field; order =
  the pipeline's current sort, id tiebreak)
- **Aggregate arguments admit expressions**: `sum (price * (1 - disc))`,
  `avg (qty * weight)` (same closed expression grammar as projections)
- `distinct` is also a **step**: bare `distinct` after a projection dedupes rows
  (SELECT DISTINCT)
- Legal **only** inside `{ }` after `group`/`reduce`, and nowhere else in the grammar
- **Only aggregates and renames of aggregates are legal inside `{ }`**. A bare
  per-row field there is a compile error; carry per-row values by putting them
  in the (comma-separated, multi-key) group key: `group invoices.id, total { … }`
- An aggregate's name is its own: two aggregates of one name, or an aggregate
  named as a group key, are refused with `duplicate_output_name`
- Conditional aggregates: `agg(cond)`, where the condition chooses which rows
  participate in the math
- The bar **after** a group filters buckets (SQL's HAVING, deleted by position)
- `reduce { ... }` = aggregate to exactly one row (a group with no key)

### Multi-source join semantics [settled]
The explicit multi-source form **preserves rows from the one side**
(outer-preserving): `vendors[name] invoices[total]` keeps vendors with no
invoices. Their child columns are null, and aggregates see an empty bucket
(`sum` 0, `count` 0). Consistent with nullable-ref dot-paths keeping the row.
Beware the null-comparison trap this sets: a parent with no children has null
child fields, and under two-valued logic `at <= $x` is false for null, so "never
watered" needs `or at is null` to count as thirsty. (Conformance case.)

**One output name, one column [settled 2026-10-05].** Each source's
projection adds its fields to one output list, and each output name may
appear in it once. `customers[note] orders[note]` is refused as
`projection_unknown_field`. Rename one side to keep both:
`customers[note] orders[order_note: note]`. Every reader of a result finds a
column by its name, so two columns with one name would leave the caller with
one of them and no way to know which.

### Fan-out guard [settled]
A pipeline may contain **at most one many-path**. Joining two independent
many-sides under a shared parent (accounts × transactions × receipts-of-account)
is the classic star-aggregation double-count. In Ordo it fails to parse.
Compose with `let`, `match any/none`, or separate queries instead.

**The guard counts BRANCHES, not hops [settled].** A chain of one-to-many steps
that keeps descending the same line, such as `projects ← tasks ← receipts` (the inferred
bridge in this document's own flagship match example), is **one many-path, not
two**. Depth is free; branching is not. Precisely: the guard fails when the join
tree contains an entity with **two or more child many-branches**, or when two
independent many-chains are joined. It does not fail on a longer chain.

The reason is what the guard is for. Two *independent* many-sides under one
parent multiply into a Cartesian product of unrelated multiplicities, and an
aggregate over it counts each row once per row of the other side, giving a wrong
number silently. A chain does not do that: each step refines the grain of the
previous one, the result rows are rows of the deepest entity, and `sum` over them
counts each deepest row exactly once. Requiring the flagship example to be
rewritten (or worse, letting it fail to parse) would have cost the language its
most-used inference for no correctness gain.

The rollup rule above (§3, `whole`) is the same distinction seen from the other
side: within one anchor the owned closure is a tree, so a chained descent counts
each row once; two branches would not.

### Determinism [settled]
The typed id is auto-appended as the final key to every `sort`, `take[…]`
ranking, and pagination ordering. Total order holds everywhere and ties are impossible.

**Cursor stability is conditional, and the condition is provable [settled].**
Keyset pagination gives no-skip / no-duplicate results **iff every sort key of
the op is write-stable**. The compiler can decide this: it knows every registered
write's braces, so it knows the closed set of fields any op can move.

**Write-stability is judged against AUTHORED writes only [settled].** A field is
**write-mutable** iff some **authored** `set`/`del` statement in the deployment
(an op body or routine body a person wrote) can write it. The std family's
derived full-row converges are **excluded from the analysis**. Without this
exclusion the label is vacuous and provably so: `std.<entity>.update` is derived
for *every* entity and lists *every* declared field, so every non-id sort key in
every deployment would be write-mutable, `cursor: stable` would be unreachable
except for id order, and a label no op can carry is not a label. What the
exclusion costs is stated openly: a deployment that **grants**
`std.<entity>.update` to callers can move any field, so `cursor: stable` means
"no authored write moves this key", not "no command in the universe can". The
artifact therefore also records, per sort key, whether the std family could move
it, so a reviewer granting that family sees which paginated ops become drifting
in fact.

Consequently:

- **All sort keys write-stable ⇒ the op is labeled `cursor: stable`** and the
  no-skip/no-duplicate guarantee holds unconditionally. The implicit id
  tiebreaker is always stable, so an unsorted or id-sorted op is always stable.
  That is the common case and the std default.
- **Any sort key writable ⇒ the op is labeled `cursor: drifting`** in its
  artifact, its catalog entry, and its descriptor. Pages remain totally ordered
  and individually correct; a row whose key a concurrent write moves may be
  skipped or repeated across page boundaries. Sort `-spent`, page 1 ends at
  `spent = 16000`, a write drops that customer to 5000: page 2's predicate
  matches the same row again. That is a property of keyset pagination over
  mutable keys, and the label is the honest form of it.
- **Composed post-take pagination is always `cursor: drifting`.** Paginating a
  caller's filter over a callee's `take 100` recomputes the window per page, so
  both skips and duplicates are possible even when the outer keyset is
  well-behaved.

The label is derived, costs no runtime machinery, and is the reason the
unqualified claim "no skips, no duplicates, ever" is not made anywhere in this
document.
`append` is UNION ALL: columns matched by name, types must agree exactly (no
coercion, no null-filling). Misalignment is a compile error; use projections and
renames. An entity may appear **once** as a source per pipeline; two-role access
goes through distinct refs and dot-paths (`transfers.from_account.name` vs
`transfers.to_account.name`); true self-joins are intentionally unexpressible
until proven needed. `let` results may be referenced as scalars **only when the
body ends in `reduce`**. Otherwise the reference is a compile error.

### Let outputs as sources [settled]
A `let` result is a first-class source: list it beside entities (or other
lets), restrict it with parens, project it, and **join it back** via
provenance-tracked keys. Group-key columns remember where they came from (an
entity's `id`, or a ref such as `dept`); match inference connects a let's key
column to any listed source of that entity (or sharing that ref) exactly as if
it were a declared ref. Explicit `match on <col>` resolves ambiguity; joins are
outer-preserving like all multi-source joins. A let may be referenced by any
number of later pipelines in the op.

```
let deptAvg = employees[salary] group dept { a: avg salary }

employees[name, salary, deptName: dept.name]  deptAvg[a]     # match inferred: dept
| salary > a
```

```
let o = customers[] orders[]  group customers.id { nOrders: count }
let r = customers[] reviews[] group customers.id { nReviews: count }

customers[name]  o[nOrders]  r[nReviews]           # both matched on customers.id
```

### Cost classes [settled]
Every registered op classifies by its worst stage:
`sql` (fully pushed) · `blind-index` · `bounded-host` · `unbounded-host`.
**Bounded means statically provable**: the compiler can prove a maximum
candidate count from identity/unique addressing, `take`, a bounded list
parameter, or a declared relationship cap.

**`take` bounds *returned* rows, not *examined* ones [settled].** The
distinction decides whether an op needs the marker, so it is stated here. `take 50` after a filter proves the caller receives fifty rows;
it proves nothing about how many were looked at to find them. So `take` bounds
the host-side work in a **projection** (decrypting the sealed fields of the
rows that survive) and bounds nothing when the sealed work is in a **filter or
a sort key**, because those touch every candidate before `take` can discard
anything. Practically: `entity(open filter)[sealed field] … take 50` is bounded;
`entity(sealed field == $x) … take 50` and `sort <sealed field> … take 50` are
not, and need the acknowledgment. A `reduce`-ended op is never bounded by
`take`, since it has no `take` to give. A date predicate *filters* but
proves no maximum, so sealed aggregates over date ranges are `unbounded-host`.
Sealed sort keys with keyset pagination are **prohibited** (cursor stability
cannot be guaranteed host-side); paginate on open keys or acknowledge a bounded
window.

**A keyset page is a row bound [settled 2026-09-05].** A plan served as a
keyset page over a total order is row-bounded (`corpus-rulings.md`, "Keyset
paging counts as a row bound"). A many-side join below the order breaks the
total order, so that plan is not. The page bounds a sealed **projection** the
way `take` does: each request opens the payloads of one page. A `group` or
`reduce` over rows that carry a sealed field opens nothing when no aggregate
reads the sealed value: `count` folds the rows away, no sealed value
survives, so the plan is plain SQL, releases no key and needs no `unbounded`
(ruled 2026-10-05). An aggregate over the sealed value itself (`sum total`,
`min total`, `avg total`) and any expression over it (`coalesce(total, 0)`)
is refused as `sealed_unsupported`. The database holds only the ciphertext
and cannot compute on it, and opening every row on the host to fold it is
not built. This is what lets a sealed-inclusive `std.E.list`
register as `bounded-host` (`std-library.md` §5, rules 6 and 7).

**Served [2026-10-05].** The executor serves a `bounded-host` read. Each page
takes one read key release for the tenant and the request, opens that page's
envelopes, and returns plaintext. A read answered whole needs a bound the
plan proves. An `unbounded-host` read is refused at run time as
`sealed_unsupported`, naming the sealed field and the fix.

**The `unbounded` gate covers row cardinality as well as venue [settled].**
Cost *classes* rank where work happens. Scanning is a separate dimension, and
for a while this document claimed the venue gate covered both. It does not: an
op that aggregates every row of every entity in a space classifies `sql`,
because every stage pushed down, and would have needed no acknowledgment at all.
"Nobody ships an O(space) dashboard by accident" was false for open fields, so
the gate is extended to make it true:

- **Registration computes a row-cardinality bound alongside the cost class**,
  from the same evidence (identity/unique addressing, `take`, bounded
  parameters, declared relationship caps, tree depth caps).
- **An op with no provable row bound fails registration unless acknowledged with
  `unbounded`**, independent of venue. `unbounded-host` and unbounded-`sql` are
  the same acknowledgment word, because they are the same author decision: *this
  op's work grows with the size of the space, and I mean it.*
- The artifact carries both facts (`cost: sql, rows: unbounded`), so a reviewer
  reading a deploy diff sees a full-space scan appear as a change.

The claim is now true as stated for every field, sealed or open: an O(space)
dashboard is shippable, greppable, and never accidental.

**Refinement and effective cost class [settled].** Every program read accepts
caller-supplied refinement (`$refine`, see `api-engine-design.md` §7), with no
op-level word and no off switch (ruled 2026-10-05). Writes, platform ops and
public reads take none. The registered class is not automatically the served
class, so the door computes an **effective cost class per request**: the
registered class **⊔** the class implied by the refinement's own conditions.
The language-side rules that make that decidable:

- **An open field's condition is `sql` and is never gated.** It compiles into
  the op's plan like a parameter's condition, whatever the operator.
- **Refinement over a sealed field is opt-in per field at declaration**
  (`sealed indexed refinable`), so it lands in the field's shape summary, in the
  op's manifest, and on the consent page. Default is not refinable.
  `refinable` is a mark on sealed fields only; on an open field it is
  `refinable_without_sealed`.
- **Where enabled, sealed refinement is equality-only**: it rides the blind
  index. Caller-controlled post-decrypt *ordering* or range refinement is the
  oracle, so neither is expressible.
- **Aggregate-only ops accept no sealed refinement at all** (`invalid_refinement`).
  A `count` that pairs with a `list` inherits the list's manifest for field
  *names*, but a sealed condition under an op that returns only a number is a
  per-row equality oracle with a row-count readout: *if you may not read the
  rows, you may not measure them.*
- **A refinement that would push the effective class to `unbounded-host` is
  rejected**, `refinement_unbounded`, unless the op was registered with the
  `unbounded` acknowledgment. A raise to `blind-index` is served. The
  declaration-time gate and the request-time gate are complementary; either
  alone leaves the hole open in one direction.
- **A sealed condition only the host can answer is refused at the door** as
  `sealed_unsupported`, naming the field, until host-side filtering is built.

`ordo check` prints each read's refinable fields and what each allows (any
operator, equality only, refused). What the door refuses only at run time,
and how to avoid each refusal, is `docs/howto-cost.md`.

### Other steps [settled]

```
sort -total, date          # multi-key; - = descending
take 20                    # query semantics only ("the top 20 IS the result").
                           # Pagination is NOT syntax: any op's results page at
                           # call time via an opaque token in the request
                           # envelope (keyset, derived from the op's sort +
                           # id tiebreaker; stateless; stability per the op's
                           # derived cursor label; see Determinism)
take $n                    # legal: the count may be a parameter, and the
                           # parameter must carry a bound ($n: int <= 200) so
                           # the op's cost class is still statically provable.
                           # An unbounded parameter here is `unbounded_take`.
take[accounts.id] 1        # grouped limit: "from each set defined by the keys,
                           # take N", with ranking = the pipeline's current sort (no
                           # sort yet -> id order, still deterministic). Keys are
                           # any fields/dot-paths incl. the implicit id; multi-key:
                           # take[property.id, kind] 1. Brackets always enclose a
                           # field list: after a source it's the projection,
                           # after take it's the bucket keys; anywhere else they
                           # fail to parse (loud, never silent).
append <source...>         # union replacement; columns line up by name
let name = <pipeline>      # named intermediate step; replaces subquery nesting
```

### Live queries [settled]
Every named query is live-capable by nature (named ⇒ callable ⇒ sourceable ⇒
subscribable). There is no definition flag. **Liveness is a call-time choice**: the
caller opts in (`?live`), holds a session subscription, and may pause or drop it.
Live sessions stay fresh via **invalidation**:
a session-owned listener on the command-log envelope (same machinery as
triggers, so it inherits its blindness: it knows *that* something relevant changed,
never *what value*); on match the server signals stale and the client refetches
through the normal op under its own scope. Transport is modular: delta-push can
replace refetch behind the same subscription interface, and does for the ops a
device keeps in sync. The IndexedDB mirror is that pattern one level up. A
device keeps named ops in sync, and for each the server sends row-level changes
to that op's guarded result for the caller, so a device holds only what an
ordinary call would return; a principal whose reads are unguarded may sync
whole entities, which is the whole-space feed as a special case (owner-ruled
2026-09-14, `plan-client-cache.md` §2). Per-query subscriptions serve screens
nothing syncs.

**Time-relative ops carry a derived re-evaluation tick [settled].**
Invalidation is commit-driven, but an op containing `since` changes its result
by **the passage of time, with no commit**, so a subscription to
`transactions(date since 30d)` would otherwise display a 31-day-old row forever:
a staleness false negative in the one feature whose entire point is not being
stale. The rule: **an op containing `since` carries a re-evaluation tick,
derived from the finest granularity in the op**: day for a `date` anchor, the
smallest addressed unit for a `datetime` anchor. The subscription
re-signals on that boundary in addition to on commit. Derived, never configured;
an op with no `since` has no tick and costs nothing.

### Named-query composition [settled]

Every registered read query is one concept, two faces: an **API operation**
(called by name with params) and a **source** (other queries build on it by
name). There is no separate "view" construct, and composition adds no
keywords. A registered query name is legal anywhere an entity can appear, in
exactly the entity source form:

```
name(bindings-and-conditions)[projection]
```

- **Parens: dollars bind, fields filter.** Comma-separated, two kinds of entry,
  told apart by the `$`: parameter bindings `$param: expression` and
  conditions. Every required parameter of the callee must be bound, and the compile
  error otherwise; defaulted parameters may be omitted. Binding expressions use
  the closed expression grammar and may reference the caller's own `$params`
  (parameters flow through). Conditions see the callee's **output fields
  only**: its result shape, never its internals or base entities. Parens are
  omitted entirely when there is nothing to pass (`activePosts[title]`); empty
  parens do not parse.
- **Projection selects output fields.** `[…]` names a subset of the callee's
  output fields; omitted = all of them. A ref-typed output field remains a
  typed ref, so dot-paths keep walking through it downstream; value fields are
  plain values. Renames and computed projections over output fields follow the
  ordinary projection grammar.
- **Semantics: the callee finishes first.** Composition is compile-time
  inlining: the composed query flattens to **one SQL plan**; nothing consults
  a view at runtime (materialization = later optimization flag; the semantics
  here are the contract either way). The callee's full pipeline, including its
  `sort`/`take` if any, completes first; the caller's conditions apply to that
  **result** (post-take), and the caller's pipeline continues from there
  (further conditions, `group`, `sort`, `take`, `append`, `let` all legal).
  "Top 10, then filter" and "filter, then top 10" are different queries, and
  position says which.
- **Depth unlimited, cycles never.** Queries compose to any depth. A query
  sourcing itself, directly or transitively, is a compile error at
  registration.
- **One name space for ops and entities.** An op may not take the name of an
  entity, native or external, `members` included. `notices(…)` would mean
  either one, so the compiler refuses the program with
  `op_named_like_entity`. The message names the op and the entity. Rename
  one of them: `op shownNotices` over `entity notices`. Reported fix,
  2026-11-19: before this refusal the door's call of such an op answered the
  entity's own read, without the op's conditions.
- **One op per name.** Two ops may not share a name, and a routine may not
  share the name of an op. A request names one op, so the compiler refuses
  the program with `duplicate_op_name`. The message gives the line of each
  declaration. Rename one of them. The registry keeps the first and never
  replaces it. Reported fix, 2026-11-19: before this refusal the later op
  silently replaced the earlier, and a request ran the later body with the
  later access rules.
- **Everything derives through the flattening.** The field-scope manifest
  derives from base fields through any depth, so composition cannot launder
  scope. The composite's cost class is the max of everything inlined.
  Determinism holds: the implicit id tiebreaker survives inlining, so ordering
  stays total on composed ops. Cursor stability does **not** automatically
  survive: a composed op inherits the weakest cursor label of everything
  inlined, and any pagination applied *after* a callee's `take` is
  `cursor: drifting` by construction (see Determinism). `?live` on a
  composed op subscribes invalidation to the base entities of everything
  inlined.
- **No special cases.** A composed source is a source: it counts against the
  fan-out guard like any other, and sealed/blind-index rules are unchanged. A
  condition on a sealed output field costs what it always costs (see cost
  classes), wherever it is written.

```
op monthlySpend =
  transactions(amount < 0)[amount]
  group month(date) { spent: sum amount }

op heavyMonths($floor: money) =        # condition on the callee's OUTPUT
  monthlySpend(spent < $floor)[month, spent]
  sort month
```

```
op recentTransactions($from: date) =
  transactions(date >= $from)[date, amount, payee]   # payee: still a typed ref

op recentByPayee($from: date) =        # $from flows through; ref dots onward
  recentTransactions($from: $from)[amount, payee]
  group payee.name { n: count, spent: sum amount }
```

```
op topSpend =
  transactions(amount < 0)[date, amount, payee]
  sort amount
  take 100

topSpend(date since 30d)[payee.name, amount]   # filters the top-100 RESULT,
sort amount                                    #   not "top 100 of the last 30d"
```

### Worked examples

Simple:
```
transactions(amount < 0 and date since 90d)[date, amount, payee.name]
sort amount
take 10
```

Star join, four entities, zero ceremony (dot-path form):
```
transactions(date >= $from)[date, amount, accountName: account.name, categoryName: category.name, payeeName: payee.name]
sort -date
```

Same star, explicit multi-source form (needed when aggregating across levels):
```
transactions(date >= $from)[date, amount]  accounts[name]  categories[name]
sort -transactions.date
```

Aggregate + bucket filter:
```
payees[name]  transactions(amount < 0)[amount]
group payees.name { n: count, spent: sum amount }
| n >= $min
sort -n
```

Anti-join, transactions with no receipt:
```
transactions(date since 90d)[date, amount, payee.name]
match none receipts
```

Scalar baseline via `let`, spends over 3× average:
```
let baseline = transactions(amount < 0) reduce { a: avg amount }

transactions(amount < 3 * baseline.a)[date, amount, payee.name]
sort amount
```

Latest-per-group, each account's most recent transaction:
```
accounts[name]  transactions[date, amount]
sort -transactions.date
take[accounts.id] 1
```

Append, one feed from two shapes:
```
alerts(active)[title, at: created]
append reminders(due)[title, at: due_date]
sort -at
take 20
```

Named-query composition (formalized above), where dollars bind and fields filter:
```
monthlySpend(month >= $from)[month, spent]
frequentPayees($min: 5, spent < -1000)[name, spent]
```

Cross-entity condition (can't live in either source's parens):
```
accounts[name, limit]  transactions[amount]
| transactions.amount > accounts.limit
```

Tree traversal (projects domain):
```
tasks(project under $root and status == "open")[title, project.name]
```

Time bucketing, the finance report:
```
transactions(amount < 0)[amount]
group month(date) { spent: sum amount }
sort month
```

---

## 6. Writes

### One verb: make true [settled]

`set` means **make the described state true**. Its mode is derived statically
from the statement's content. The compiler decides it, never the runtime:

```
set txns { account: $a, amount: $amt }         # no identity → CREATE
                                               #   (a new member is the only way
                                               #    to make this state true)
set txns { id: $id, category: $c }             # id → CONVERGE that member
                                               #   (absent = error; ids are
                                               #    server-minted, so absence
                                               #    means deleted; no resurrection)
set txns { id: $id, rev: $rev, category: $c }  # rev present → compare-and-set
set txns { externalId: $e, amount: $amt, ... } # unique key → CONVERGE-OR-CREATE
                                               #   (idempotent ingestion:
                                               #    one statement per record)
set txns(payee == $p and category is null) { category: $c }
                                               # parens → BULK CONVERGE all
                                               #   selected; empty selection is
                                               #   vacuously true (no-op)
del txns { id: $id }                           # remove addressed member
del txns(status == "void")                     # bulk remove
```

Two verbs total: `set` (make true) and `del` (remove). Removal is a genuinely
different operation. No `add`, no `ensure`, no `one`.

### Safety rules [settled]: all compile-time or structural

1. **Mode is static and displayed.** The compiler labels every registered write
   op `creates` / `converges` / `creates-or-converges` / `bulk` in registration
   output and in deploy diffs. Reviewers read a machine-checked label, not a
   human-remembered convention. **Multi-statement ops carry per-statement labels
   [settled]**: the artifact lists one label per `set`/`del` statement, in
   statement order, and the **op-level label is the union** of them (a transfer
   that creates a ledger row and converges two balances is
   `creates + converges`). A single label would have to lie about at least one
   statement, and the reason the label exists is that a reviewer can trust it.
   The wire response reports the op-level union; the artifact and the catalog
   carry the per-statement list.
2. **Creation-capable statements must be insert-complete**: any statement whose
   mode can create (no-identity, or unique-key form) must statically cover all
   required fields. There are no fair-weather writes that work only when the row exists.
   Compile error, class `insert_incomplete`, naming every uncovered field.
   "Required" is the schema's word: neither optional nor defaulted, and not
   implicit. `id`/`rev`/`depth` are the platform's and are never covered by
   the caller. **Both checks run at registration** (the same gate as the
   `unbounded`/`unguarded` acknowledgments), so a statement that could only
   fail on the create branch never deploys and never surfaces as a NOT
   NULL violation to whichever caller reaches it first.
3. **Bulk braces may not contain identity or unique-key fields** (compile
   error, class `bulk_identity_field`). Addressed and bulk cannot blur, and
   one unique value across a range asks every matched row to collide on that
   key. A `sealed indexed unique` field counts: the claim rides the blind
   index. Deletes carry no braces, so the rule has nothing to say about them.
4. **No resurrection**: converge on an absent id is an error, never a create.
5. **Bare `del entity` does not parse**; delete-everything is `del entity(true)`.
6. **Plain refs restrict deletes** (refuse-with-referrers); **owned rows go
   with their owner** (owner ruling 2026-09-29, `owned-delete`): a plain `del`
   deletes every row that references the target through an `owned` ref,
   transitively, derived acl rows included, in the same command group. A tree
   node's own children need the explicit `subtree` form. Rows a plain ref
   still points at from outside the cascade refuse the whole delete.
7. **The condition is the write's entire specification.** Row counts are outputs
   of reads, never inputs to writes, so there are no cardinality bounds anywhere. A caller
   that wants the number first runs the same condition as a count query
   (ordinary read, obviously advisory); bulk-confirm UIs compose exactly that.
8. **Identity precedence**: `id` in braces → id-addressing, always (other
   unique fields are just values). No id + exactly one covered unique key →
   converge-or-create on that key. No id + **two or more covered unique keys →
   compile error** (ambiguous identity). At runtime, if the addressing key
   identifies row A but another unique value collides with row B, the write is
   rejected as `conflicting_identity` and nothing is applied. If the addressing key's
   bound value is **null**, the write is rejected as `null_key_address`
   (see Uniqueness, §3), never a create.
9. **`rev` states a belief about the addressed row, and is legal alongside
   `id` *or* a unique key [settled, extends the earlier id-only rule].**
   `rev` was previously legal only with `id`, which left a real hole: a
   unique-keyed write is converge-or-create, so
   `set txns { externalId: $e, amount: $amt }` called twice with different
   amounts **silently updates** the first row. The caller who meant "record
   this once" had no way to say so, and the platform's own idempotency key
   only covers transport retries, not a second call made in earnest.

   Two beliefs, one spelling:

   - `rev: $r` means *"the row is at version r."* Converge if so; `cas_miss`
     otherwise. Now available on keyed writes as well as id-addressed ones:
     "update the row with this external id, but only if it is still the
     version I read."
   - `rev: null` means *"there is no such row."* The write must **create**; if the
     key already matches a row, it is a typed rejection (`expected_absent`)
     and nothing is applied. This is create-once, and the mode label the
     compiler prints becomes `creates` instead of `creates-or-converges`,
     so the intent is machine-checked and visible in the deploy diff.

   `id` with `rev: null` is a compile error: an id is only obtainable from a
   row that existed, so asserting its absence is incoherent. Everything else
   follows the existing rules: `rev` still requires *some* addressing, and a
   bulk form still may not carry identity fields.
10. **Converge touches only described fields**: unlisted fields keep their
    current values (the create branch applies defaults). "Make the described
    state true" describes fields, not the whole row.

### Atomicity [settled]

A registered write op is **atomic across all its statements**: a transfer is one
op containing two addressed `set` calls, and both land or neither does. Commands from
one invocation form a **command group** (shared correlation id) committed in a
single database transaction. A block over a list parameter (`$lines each ->`) is
part of it: every element's writes land, or none do. **Triggers and live-query invalidations fire only
on commit**, so intermediate states are unobservable, and revert operates on whole
groups. Routine proposal batches apply identically.

### Concurrency & idempotency [settled]

- **Compare-and-set**: include `rev` in an addressed converge; a rev miss is an
  error, the client refetches. Generated forms and agents CAS by default; lost
  updates become explicit conflicts.
- **RHS field references**: `{ n: n + 1 }` is computed server-side inside the
  row's transaction, giving atomic increments without read-modify-write races.
- **Idempotency & duplicates** are decomposed, with each piece owned where it
  is solvable. Ids are **server-minted, always** (typed format as settled; no
  client-born identity). *Transport retries*: an idempotency key in the request
  envelope, auto-generated and auto-reused by the SDK retry loop (plumbing, not
  data identity; the gate dedups: same key, same result, no re-execution).
  *Ingestion duplicates* (webhook redelivery): converge-or-create with a
  declared unique external id. *Semantic duplicates* (a human legitimately
  entering the same purchase twice): unsolvable by the platform by definition;
  belongs to UX. Bulk `set` has no CAS by design: its condition evaluates
  atomically at commit, so it is last-writer-wins, declared; callers needing more pin it
  in the condition.

### Blessed patterns (system over syntax) [settled]

- **Soft delete / default scopes**: no entity-level filter construct. Define a
  named query (`activePosts = posts(deleted is null)`) and source everything
  from it; composition is the scoping mechanism, and scope-flattening keeps
  manifests honest.
- **Orphan/conditional-existence cleanup**: write conditions stay row-scoped
  (no existence predicates). Cleanup is a rule: query with `match none` →
  `each -> del …`, which is attributed, scheduled, and revertible.
- **Quotas/limits**: counter field + `check` invariant (above), inside one
  atomic group.
- **External effects ("call Stripe, write the result") use the outbox
  pattern**: a rule names no host, file or socket, so an effect is *data
  first*. The
  domain op writes an **intent row** (an ordinary entity: kind, payload
  fields, `status = "pending"`, unique idempotency fields) atomically with
  its domain state in one command group, so intent and cause commit or abort
  together. A blind listener trigger wakes a **tier-2 effector**
  (service-principal, capability token, declared egress) that reads pending
  intents through a registered query, performs the outside call, and records
  the outcome with converge-or-create on the intent's unique key, which is idempotent
  under redelivery and retries by construction. **The provider-side idempotency
  key is derived from the intent id** [settled]. The effector sends the
  intent's typed id (or a deterministic function of it) as the provider's
  idempotency header, so a redelivered intent is deduped *by the provider* as well as by us. Ordo's own converge-or-create makes the *record* idempotent;
  only the derived provider key stops the outside world from being charged
  twice. Timeouts/retries ride
  trigger modifiers + an `attempts` counter with a `check` cap; compensation
  is another intent. The consent page shows the effector's egress; the
  command log shows the whole causal chain
  (`user → op → intent → source:stripeEffector → outcome`).

### Compilation [settled]

Every write compiles to per-row, actor-attributed commands through the gate,
with before/after images captured, hash-chained per space, grouped per invocation.
Even a bulk `set` gone wrong is one group-revert away; the command log is the
safety net under the whole write family.

---

## 7. Triggers [settled]

> **Built since 2026-10-08 (checklist 12a), in the routine's spelling.** A
> trigger is written inside a routine, as `trigger every 5m`, `trigger every
> day 09:00Z` or `trigger when <domain>.<entity>.<kind> [debounce 60s]
> [coalesce]` (§8). The platform runs it in every tenant. Two compile classes
> guard it: `invalid_routine` and `routine_out_of_bound`. See
> `howto-routines.md`.
>
> **Not built yet:** the top-level `when … -> run x` line shown below is
> refused with a pointer to the routine form. A wildcard entity in a change
> trigger, reading `$trigger` in a body and rate caps are not built. The design
> text stands.

Blind and logicless: the trigger layer sees only shape and time, never values.
Two primitives (everything else reduces to them, and webhooks and manual/agent
requests enter as appended events):

```
when finance.transactions.ingested -> run spendWatch    debounce 60s
every day 02:00Z                   -> run nightlySweep
every 5m                           -> run heartbeat coalesce
```

- **Listener**: pattern on the command envelope only (event kind, space, entity
  type, actor, all fields outside the encryption boundary by construction)
- **Clock**: cron-grade schedules
- Modifiers (no data needed): `debounce <dur>`, `coalesce` (at most one pending
  run), rate caps

**Event kinds are a closed set [settled].** A listener pattern is
`<domain>.<entity>.<kind>`, and `<kind>` comes from this vocabulary and no
other. An unrecognized kind is a compile error (`unknown_event_kind`), not a
pattern that silently never fires:

| Kind | Fires on |
|---|---|
| `created` | a command whose mode created the row |
| `converged` | a command that changed an existing row |
| `deleted` | a row removal (including the per-row commands of a `subtree` cascade or of an `owned` cascade) |
| `written` | the union of the three above (the common case, one word) |
| `ingested` | a create attributed to a `source:` principal (webhook, sensor, mail slot) |
| `fed` | a write attributed to `source:feed-*` (an inter-space feed copy landing) |
| `reverted` | a group revert touching the entity |

Wildcards are legal at each position (`finance.*.written`,
`*.transactions.ingested`), and only at a whole position, with no prefix globbing.
`ingested` and `fed` are *narrowings* of `created`/`written` by actor kind, not
separate events: a listener on `written` sees feed copies too, which is what
makes feeds locally reactive, and the anti-loop rule in §8 is what keeps that
from being a cycle.

Modifier example, since both are named more often than shown:

```
when estate.readings.written -> run meterAnomaly   debounce 5m coalesce
```

`debounce 5m` is trailing-edge: the run fires 5 minutes after the last event in
the burst, with a declared max-wait; `coalesce` caps pending runs at one.

Anything that must *see a value* ("field A > 5") is not a trigger. It is the
first line of a routine, running under a grant, with its key release logged.

**Key release [settled]:** there is no separate key-release grant to manage.
Release is **derived from op access**: a caller allowed to invoke an op whose
manifest includes sealed fields thereby (and only thereby) triggers release
for exactly those fields, for that run. Every release is logged (principal,
op, fields, space, instant). No op access, no path to a key: revoking the
op revokes the release; manifest expansion kills grants as usual.
Wasted wake-ups are mitigated by debounce and by routines' declared retained
state (rolling aggregates readable without re-slicing the ledger).

**Blind but addressable [settled]:** the run receives an opaque `$trigger`
context holding the command-group id, **affected row ids**, batched event ids, and timestamp.
All plaintext-skeleton data (no field values), so trigger blindness is intact,
but rules can scope to what changed (`events(id in $trigger.ids and …)`)
instead of rescanning history. Clock-fired runs get an empty id set.

**Operational semantics [settled]:** delivery is **at-least-once** with
idempotent runs (a run is keyed by **batch id × routine version**, so a debounced
batch is one identity and redelivery is a no-op);
failures retry with backoff, then dead-letter as an operator alert; ordering is
guaranteed **per space only**; `debounce` is trailing-edge with a declared
max-wait; schedule times **must be written with the `Z` suffix**
(`every day 08:00Z`), so UTC is explicit at the keyboard and never silently implied;
per-space local scheduling is a possible later extension, DST sidestepped.

Listener cursors interact with log pruning, and the interaction is what makes
the guarantee true: **the archive floor never passes the slowest registered
consumer, and a listener cursor is never evicted from that calculation.**
At-least-once is the same promise as the floor rule, seen from the routine's
side. A stalled *mirror* may be evicted so one
abandoned device cannot pin a space's history forever
(`security-logging-design.md` §7, `consumerStall`); a listener may not, because
evicting one and resuming it at the current floor would silently turn
at-least-once into zero-times. A listener that stops making progress
dead-letters as an operator alert, which loses nothing; a listener that should
stop pinning the floor is **deregistered**, explicitly and attributably.

The command log serves as the event bus today: ordered, attributed, per-space.
This is an implementation choice and not a permanent promise; a broker could replace the
transport without changing the language model.

---

## 8. Platform definition blocks

All illustrative syntax is **[lean]**: concepts are settled and the file format is not final.

### Routines, two tiers [settled]

> **Built since 2026-10-08 (checklist 12a): a routine with a write body.**
> `routine <name> [in <domain>] { trigger ... run[(...)] [unguarded] [nopause]:
> <write statements> }` compiles and runs. Each run lands as one command group
> attributed `routine:<name>@<version>`. Parameters are `$now` and `$today`
> only. A change routine may touch the changed rows and rows one declared ref
> away, unless `run` says `unguarded`. A paused tenant's runs are skipped and
> recorded unless `run` says `nopause`. Two compile classes guard it:
> `invalid_routine` and `routine_out_of_bound`. See `howto-routines.md`.
>
> **Built since 2026-10-08: `each ->` bodies over a read pipeline.** A run
> handles at most `ORDO_ROUTINE_EACH_MAX_ROWS` rows, 500 by default, and the
> log says when more matched. Tier-1 blocks that read `$trigger` in a body
> stop there: reading `$trigger` is not built. A routine added or retimed by a hot deploy takes effect at the next
> restart; an edited body takes effect at once. The design text stands.
>
> **Built since 2026-12-22: a routine reads a peer through its door.** A
> body or an `each` pipeline that reads an external from a `peer` is asked
> of the granter while the run's write is open, outside its transaction.
> The call is made as this deployment itself, with nobody in it, from the
> tenant the run is in. It reads the peer's default space
> (`ORDO_PEER_<NAME>_SPACE`), unless an `each` row names its tenant there:
>
> ```
> routine nightlyUsage in billing {
>   trigger every day 02:00Z
>   run($today: date):
>     accounts(productTenant is not null)[id, productTenant, total: meter.total]
>     each -> peer product at productTenant
>       set dailyUsage { account: id, day: $today, total: total }
> }
> ```
>
> - `peer <name> at <field>` follows `each ->`, once per peer. `<field>` is
>   a field of the row, `text` (the type `std.person.tenants` answers a
>   space id as). The file names a field, never a space id.
> - `meter` is a ref to an external of `product`: each row's `meter.total`
>   is read in the tenant its `productTenant` names. 2 rows may name 2
>   tenants. A read of the peer's own rows as the pipeline's source has no
>   row of this app's to say where, and is refused by name.
> - A null field skips the row; the log says how many.
> - Refused at compile (`invalid_routine`): a field the row does not
>   carry, a field that is not `text`, a peer the file does not declare.
> - A plain body has no row: the line there is refused, naming `each ->`.
>   Its peer reads go to the default space.
> - The granter decides whether that tenant let the calling space in
>   ("Which space at the granter"). A row whose tenant refuses is skipped;
>   the log says how many, the peer and the fix.

**Tier 1: rules, written in `.ordo` itself.** Most routines are "query → per
row → propose," which the language already expresses; one construct added:
`each ->` (per-row proposal emission).

```
routine leaseExpiry in estate {
  trigger every day 08:00Z
  run($today: date):
    leases(status == "active" and end is not null and end <= $today + 60d)
      [id, end, unit.name]
    each ->
      set alerts { key: "leaseExpiry:" + id, severity: "warning",
                   title: unit.name + " lease ends " + end }
}
```

Consequences: compiled once per version like every op; **scopes are derived**
from the ops the body uses (no hand-declared reads/writes to drift); sandboxing
is moot because a rule names no host, file or socket, so a rule cannot misbehave; and
user-authored automations are just rules (same grammar, same limits). A rule
reaches its own data and, in a grantee, the ops a granter granted it through
Ordo (`each -> peer`). A granter's routine reaches nothing in a grantee
(owner, 2026-12-26). Retained
`state` may still be declared (enumerated, user-visible, deletable,
re-derivable).

**`each ->` scope [settled].** Inside the emission braces, the names in scope
are exactly **the fields of the row the pipeline just produced**, and no more. After
a `group`, that means **the group keys and the aggregate names**, and nothing
else: the per-row fields that went into the bucket are gone, because the bucket
is the row now. Carry a per-row value into an emission by putting it in the
group key, which is the same rule as §5's "only aggregates and renames of
aggregates are legal inside `{ }`". `$trigger` and the run's own `$params`
remain in scope throughout, as parameters always are.

A write op's `$lines each ->` is the other `each`. It runs over the elements of
a list parameter, and names them `$lines.qty` (§3, "`each` over a list
parameter").

```
routine cohortDigest in reading {
  trigger every day 07:00Z
  run($today: date):
    progress(at since 1d)[pages]  clubs[name]
    group clubs.id, clubs.name { pages: sum pages }
    each ->
      set digests { key: "daily:" + id, club: id,
                    title: name + " read " + pages + " pages" }
}
```

#### Routines are not callers [settled]

A routine has no membership row, so under G15 every guard would evaluate false
and **every clock-driven rule in a guarded domain would be a silent no-op,
forever, with no error**. That is the wrong failure, and the fix is to say what
a routine actually is:

**A tier-1 routine runs as a distinguished `routine:` principal that access
guards evaluate as trusted platform code, so guards pass.** It is not "the routine holds
rows" and not "the routine is exempt from a rule it would otherwise fail". Guards
constrain **callers**: they answer "which rows may *this outsider* see through
this op". A tier-1 routine is not a caller. It is the domain acting on itself,
authored in the same file as the shapes, deployed in the same artifact, running
inside the same trust boundary as the guards themselves. Asking a domain's own
rule to prove membership to its own data is asking the lock to present a key to
itself.

What actually bounds a routine, therefore, is not guards:

- **Its DERIVED SCOPE MANIFEST is its real constraint.** The routine can read
  and write exactly the entities and fields its body touches. These are computed from the
  body, never declared, greppable in the artifact, rendered on the consent page,
  and pinned into every grant. A routine that starts reading a new entity gets a
  new manifest and is dead for every space until re-consent. This is a *tighter*
  and far more legible bound than a membership row would be, because it is
  per-field and it cannot drift.
- **Its trigger is its second constraint.** A routine runs when its clock or its
  listener says so, on the rows `$trigger` names, and never on demand from an
  outsider. There is no path by which a caller invokes a routine to launder
  their own visibility: routines are not registered ops and are not callable.
- **Its attribution is its third.** Every command a routine writes is attributed
  `routine:<name>@<version>` in the space's chain, so the audit question is
  answerable in the ordinary way.

**Trigger provenance sets the bound [settled, supersedes the blanket rule
above].** "Guards pass" is correct only where nobody outside chose when the
routine runs. Two reviewers independently found the hole: `when` listeners
fire on `ingested` (source principals) and `fed` (copies from another space),
and `$trigger.ids` hands the run exactly the rows an outsider just wrote. So
a guard-exempt routine becomes a **confused deputy**, doing work an outsider
steered on rows the outsider could never touch. The bound therefore follows
the trigger, not the principal:

| Woken by | Bound |
|---|---|
| **clock** (`every …`) | guards pass, because nobody outside chose the moment |
| **listener** (`when …`) | the run may read and write **only rows reachable from `$trigger.ids`**; every other row is invisible exactly as a guard would make it |

A listener routine that must legitimately range wider says so with the
existing `unguarded` flag on its `run` header. That is one greppable word, a decision
someone made on purpose. This keeps what the blanket rule was protecting (a
clock-driven rule can never silently do nothing) and removes what it created
(an outsider-steerable master key). Scope manifests are unchanged: they bound
*which fields*, and were never a row bound. That conflation was the error.

**Tier-2 service principals are the opposite case and keep guards.** An external
categorizer holding a capability token *is* an outsider calling registered ops;
it gets a members row like any other principal, and guards apply to it in full.
The distinction is trust boundary, not automation.

**The `run` header takes flags [settled].** Acknowledgments that are expressible
on ops are expressible on routines, in the same words and the same position:

```
routine nightlyAudit in finance {
  trigger every day 02:00Z
  run($today: date) unguarded unbounded:
    allTransactions[...]                 # composes an unguarded op
    each -> set auditFindings { ... }
}
```

Flags sit between the parameter list and the `:`, and are the same closed set as
§13's op flags: `unguarded`, `unbounded`, `reproducible`. This closes the hole
where G14 required a composing op to carry `unguarded` and the routine grammar
had nowhere to write it: the required acknowledgment is now writable, so the
bypass stays greppable at the point of composition. Whether a routine's own
direct entity sources need `unguarded` follows the trigger, per the provenance
rule above: a **clock-woken** routine's direct sources need nothing (guards pass
for it), while a **listener-woken** routine's sources are bounded to
`$trigger.ids` and reaching past that bound is exactly what `unguarded` on the
`run` header acknowledges. Composing a callee whose bypass is live requires the
marker in either case, because that marker is about the callee's semantics, not
the caller's identity.

**Grant pinning [settled].** A grant pins **per-op manifest hashes**, not one
combined hash. Per-op rather than combined because an unrelated op's change must
not invalidate a consent that never mentioned it.

**A pinned manifest carries the field set AND the row-scope shape [settled].**
Comparing field sets alone is decidable and **wrong**, and the counterexample is
not exotic. It is the most ordinary edit in the language. Delete
`member == $caller` from an op body, or add `unguarded` to its header, and the
op's **output field set is byte-identical**: same columns, same types, same
order. A field-set comparison reads that as "not an expansion", classifies it as
narrowing, and **applies it silently**. A grant a person consented to as *"this
app may read my expenses"* becomes *"this app may read everyone's expenses"* with
no re-consent prompt, no audit flag, and no visible change anywhere. Field sets
answer **which columns**; they never answered **which rows**, and rows are what
the consent was about.

So the pinned manifest carries both, per op:

1. **Field set**, as before, per entity, derived through composition.
2. **Row-scope shape**, for every entity the op reads or writes: the **guards
   that apply** (entity, verb, and the identity of the walk, including inherited
   and acl-derived ones), whether the op body carries a **`$caller` restriction**,
   and the **`unguarded` flag**. For a routine, the shape additionally carries the
   **trigger class** (clock vs listener), because that is what bounds which rows
   the run may touch (§8, Trigger provenance).

**Narrowing = field-set subset AND row scope no weaker.** Both conditions, or it
is not narrowing:

- *No weaker* means: every guard present in the consented shape is still present
  and is the same walk; a `$caller` restriction present then is present now;
  `unguarded` is not newly set. **A trigger-class change alone does not kill a
  grant [settled].** Clock↔listener changes *when* a routine runs and which
  rows it may reach, but a grant is consent to a **kind** of access, not to a
  schedule, so the class change matters only when it changes the grant kinds
  the routine needs (a listener reaching past `$trigger.ids` must set
  `unguarded`, and *that* flag is a row-scope weakening that does kill the
  grant; a clock routine narrowing to a listener bound is strengthening and
  applies silently). The rationale: killing every
  consent whenever an author retimes a routine would train owners to click
  through re-consent, which is how consent screens stop being read.
- **Strengthening row scope is narrowing** and applies silently like any other
  narrowing: adding a guard, adding a `$caller` restriction, or clearing
  `unguarded` all shrink what the grant reaches.
- **Any weakening of row scope kills the grant.** Dropping a guard,
  dropping the `$caller` restriction, or setting `unguarded` makes the grant
  **dead for that space until re-consent**, *even when the field set is
  unchanged or strictly smaller*. There is no combination of column narrowing
  that buys a row-scope widening.
- A **superset or disjoint** field set is expansion, exactly as before.

This remains decidable from the two manifests alone, with no registry history.
The pre-round-1 formulation quietly required that history, since it promised that
narrowing applied silently *and* that any hash change killed the grant, and
narrowing changes the hash.

**Tier 2: heavy intelligence lives outside the platform.** LLM categorizers,
vision analysis, model retraining are **external services** calling
the generated API: capability tokens, registered queries in, registered writes
out, egress declared on the consent page. Short code the deployment owns runs
in the platform as backend functions (next section). Long-running services
stay outside it until v2.

### Functions and secrets [built, increments 1, 2, 4 and 5]

A `function` is for what the language cannot express, such as calling an
outside API. Its code is a JavaScript file bundled with the program. It runs
in a fresh WebAssembly instance per call. It holds no database URL and no
secret value. `howto-functions.md` is the user guide.

```
function suggestTitle in notes {
  call($text: text(20000)) -> json by member
  code "fn/suggest-title.js"
  egress api.anthropic.com
  secrets llmKey
  limit wall 30s, cpu 2s, memory 64 mb
  nopause
}

secret llmKey for api.anthropic.com
```

Grammar:

```
function <name> [in <domain>] { <clause> ... }
clause = call(<param>, ...) -> json [by member]
       | trigger every <interval> | trigger every day <HH:MM>Z
       | trigger when <domain>.<entity>.<kind> [debounce <duration>] [coalesce]
       | code "<path>.js"
       | egress <host>, <host>, ...
       | secrets <name>, <name>, ...
       | uses <op>, <op>, ...
       | limit <wall|cpu> <duration> | memory <size>, ...
       | nopause
       | unguarded
secret <name> for <host>, <host>, ...
secret <name>
```

- `function` and `secret` head a declaration only at the start of a top-level
  line. They are not reserved words, so a field may be named `secret`.
- Clauses go in any order. Inside the braces a line break ends nothing.
- `code` is required. A function has one wake-up: `call` from the page, or
  `trigger`, each once. Neither, or both, is refused. `call` takes typed
  parameters like an op, checked at the door. It answers `json`.
- `trigger` takes the routine trigger grammar (§8): `every 5m`, `every day
  07:00Z`, or `when <domain>.<entity>.<kind>` with `debounce` and
  `coalesce`. Its pattern is checked as a routine's: this program's domain,
  a declared entity, not a wildcard, not an external one. The trigger
  engine routines use runs it: one run per tenant for a schedule, one per
  batch of changes for a change. A failed run is retried with backoff (2,
  4, 8, 16 s) and dead-lettered at its 5th attempt. In a paused tenant
  the run is skipped and written to `$routineskips`, unless the function
  says `nopause`. Runs are at least once, so the code must be safe to run
  twice; `ctx.runId` is the same on every attempt.
- A triggered function runs as `function:<name>@<version>`, with no person.
  Its input is the trigger: `{ trigger, runKey, attempt, ids, events, at }`
  (`ids` and `events` are the changed rows and their kinds; empty for a
  schedule). Its answer is not kept; the run's outcome is its `$fnruns`
  row, `wake` `trigger`. It has no door: `POST /fn/<name>` answers it as a
  function the program lacks, and no role is granted it. It reads no file.
- An op a triggered function calls runs by a routine's rules (§8, R-G20):
  - It runs as `function:<name>@<version>`, which is the actor of its
    command group. Entity guards pass.
  - On a change run it reads and writes only the changed rows and the rows
    one ref away from them. `unguarded` on the function lifts that bound.
    `unguarded` on the op lifts nothing here.
  - A schedule run has no such bound.
  - `ordo check` refuses, as `invalid_function`, an op that reads `$caller`
    or composes an op whose guards read it. It refuses, as
    `routine_out_of_bound`, a create on a change run that is not
    `unguarded`.
  - Each op call is its own transaction. A run that fails keeps the writes
    it made, and its retry runs the code again.
- `unguarded` needs `trigger`. On a function the page calls it is
  `invalid_function`.
- A `call` parameter may be `blob`: `call($file: blob)`. An op parameter
  may not (`blob_parameter`). The page uploads the file to the blob door
  first and passes its handle, 32 hex characters. The code reads it with
  `ctx.blob(input.file)`, as the caller: the door checks `std.$blob.get`,
  and the row guard decides. A file the caller may not read is
  `not_found`.
- `by member` is the default and the only caller built. `by public` and any
  other caller are `invalid_function`.
- `code` is a relative path ending in `.js` or `.mjs`, at most 20 MB. It
  stays inside the program's directory. `ordo apply` hashes the file into
  the manifest.
- `egress` lists the hosts `fetch` may reach. A host with a hyphen goes in
  quotes: `"my-model.example.com"`. Any other host is refused before DNS.
  An entry may be `*.example.com` (every name under it, at any depth, never
  `example.com` itself) or `*` (any host). Any other `*` is refused. With
  no `egress` line the function reaches no host.
- `secrets` lists the secrets the code may use, by name. Each must be a
  declared `secret`. A secret bound to hosts must share one with the
  function's `egress`.
- `limit` takes `wall` and `cpu` (durations such as `30s` or `500ms`) and
  `memory` (a size with a space, `64 mb`). Defaults: wall 60 s for a page
  call and 15 min for a triggered run, cpu 10 s, memory 128 MB. Default ceilings: 15 min, 60 s, 512 MB. A deployment owner
  sets the defaults and the ceilings (`ORDO_FN_WALL_SECS`,
  `ORDO_FN_TRIGGER_WALL_SECS`, `ORDO_FN_WALL_CEILING_SECS` and the same for CPU and memory), up to a
  day of wall time, a day of CPU time and 4 GiB. A `limit` over the
  deployment's ceiling is refused at apply, naming the setting. `ordo check`
  has no deployment, so it refuses only a `limit` over those caps. Memory
  under 8 mb and a zero `wall` or `cpu` are refused.
- `uses` lists the ops the code may call with `ctx.op(name, args)`. Each
  is an `op` the program declares, or one `acl` derives, listed once. A
  platform op cannot be named, and a function is not an op. From a page
  call each op runs as the person who called the function, through the door's own checks, so
  the function reaches `uses` intersected with what that person may do. The
  chain records `agent:function:<name>@<version> on behalf of user:<id>`.
  A sealed field an op answers reaches the code only as a handle;
  `ctx.sealed(handle)` puts it in a header for an `egress` host. Without
  `uses` a function reaches no op, and its manifest is what it was before
  `uses` existed.
- `nopause` keeps the function answering while the tenant is paused.
- `secret name for host, host` binds the value to hosts: exact names,
  `*.example.com` or `*`, as on `egress`. The value goes only to a host
  that matches both lists. A URL, a port or any other `*` is
  `invalid_secret_host`.
- `secret name` alone is a signing key. It is bound to no host and is
  never sent. A function uses it only as an HMAC key the host holds
  (`crypto.subtle.importKey("secret", ...)`), so it needs no `egress`.
  `secret name host` without `for` is refused. A host whose first label starts with a digit is
  quoted. The value is never in the program. The deployment owner sets it
  with `ordo secret set`, from standard input.
- `webhook` on a function is not built. The parser refuses it and says so.
- `ctx.trigger` says how the run was started: `"call"`, `"schedule"` or
  `"change"`. A backfill's run reads `"call"`.

Refusals:

| Class | When |
|---|---|
| `invalid_function` | a duplicate name, a name an op or routine has, a domain that is not the program's, an answer other than `json`, a caller other than `member`, a bad code path, a bad or repeated host, a repeated secret, a limit outside its bounds, a listed secret that is undeclared or not bound to an `egress` host, a `uses` name that is not one of the program's ops or is listed twice, a `trigger` that could never fire, `unguarded` without `trigger`, or an op in a triggered function's `uses` that needs `$caller` |
| `routine_out_of_bound` | an op in the `uses` of a function woken by a change creates a row, and the function is not `unguarded` |
| `duplicate_secret` | two `secret` lines name one secret. Put every host on one line |
| `invalid_secret_host` | a host that is a URL, has a port, has a `*` other than a leading `*.` or the whole `*`, or is not a DNS name |

The page calls a function with `POST /fn/<name>` or the SDK's
`callFunction`. The body is at most `ORDO_FN_BODY_BYTES` (1 MiB). One call
reads at most `ORDO_FN_BLOB_BYTES` (20 MiB) of files. Run history is
`ordo fn runs` and `ordo fn log`.

### Edition [built 2026-11-23]

One top-level line names the language edition the source is written in:

```
domain shop @ 0.1.0
edition 1
```

- A source with no edition line is edition 1, for good (ruled 2026-11-03).
- At most one per program. `edition` stays an ordinary name elsewhere, so
  a field may be called `edition`.
- What each edition means, its load window and `ordo fix` are in
  `deploying.md` ("Language editions and `ordo fix`") and
  `plan-versions.md` §2.8.
- Only edition 1 is released. Edition 2 is written, unreleased: it would
  refuse bare `money`, and `ordo fix` would write `money(0)`.

| Class | Refused |
|---|---|
| `duplicate_edition` | a second `edition` line |
| `edition_unknown` | an edition newer than this Ordo release knows |
| `edition_expired` | an edition outside `editions.load_window`; the refusal names `ordo fix` |
| `edition_rule` | a construct the named edition refuses; the refusal names `ordo fix` |

### Domain package

> **Not built yet [2026-10-04]: the compiler refuses the block form today.**
> Only the header line `domain finance @ 2.1.0` parses; a `{` after it answers
> "expected a declaration". The `shapes`, `ops`, `routines` and `bootstrap`
> lines below have no parser arm. The design text stands.

```
domain finance @ 2.1.0 {
  shapes   accounts, transactions, categories, payees, receipts
  ops      register, spendingByPayee, monthlySpend, setCategory
  routines categorizer, spendWatch, receiptMatcher, missedPayments
}
```

**A package may declare the root rows a space cannot function without
[settled].** Many domains have exactly one row that everything else hangs off:
the organization, the household, the practice. Before this block the only
way to get one was a second call after space creation, which is the state
`bootstrap.md` exists to abolish. The `bootstrap` block names those rows and the
fields the creating caller must supply:

```
domain incidents @ 1.0.0 {
  shapes    organizations, incidents, responders
  ops       …
  bootstrap organizations { name, timezone }     # singleton root rows
}
```

Rules, and they are narrow on purpose: a bootstrap entity must be an **`acl`
root** or unowned; its listed fields are **required inputs** to space creation
(and to enabling the package on an existing space); its row is created **inside
the genesis command group** with the bootstrap actor as creator, so the settled
creator-gets-top-level rule (§3) mints its `acl` row in the same group. **A
bootstrap block declares rows, never grants, never principals, never
memberships**, so the IaC boundary is unmoved.

### Principals [settled]
A principal is anything whose actions must be attributable and permissible. It is the
unit identity, grants, and the command log hang off. Taxonomy:

| Kind     | Examples                          | Provisioned via                          |
|----------|-----------------------------------|------------------------------------------|
| human    | users                             | identity service (invite / auto-onboard);|
|          |                                   | IaC only for the bootstrap admin         |
| routine  | spendWatch, categorizer          | implicit, from manifest                  |
| worker   | platform pods                     | implicit, infrastructure                 |
| agent    | an assistant/LLM client w/ token  | **IaC**                                  |
| source   | camera hub, bank webhook sender   | **IaC**                                  |
| client   | finance PWA, web shell            | **IaC** (see below)                      |

Only externally-originating identities are declared; everything platform-born is
implicit. **Agents** are outside callers using what domains expose: registered
ops (HTTP or MCP) plus trigger requests; no special machinery, identity exists
so scope and attribution apply. Delegation recorded: `agent:<name> on behalf of
user:<id>`. **Delegation is itself a grant [settled]**: acting on behalf
of a user requires that user's own consent (user → agent, expiring,
revocable, command-logged), distinct from the capability token's op
allowlist. A manager granting an agent ops never grants it *someone else's
face*; without a live delegation grant the agent acts only as itself. **Sources** are mail slots: write-only outsiders (bank webhooks,
camera hubs, email-ingest, sensors), authenticated per sender, scoped to event
kinds, attributed in the log (`source:cameraHub`); never readable access.

```
principal cameraHub { kind: source, writes: [security.event] }
principal ellanor    { kind: agent }
```

> **Not built yet [2026-10-04]: the compiler refuses `principal` blocks
> today** ("`principal` is reserved and not implemented"). The same holds for
> `client`, `channel` and `route` below, and for the `policy` blocks
> further down. The design text stands. `auth` is built: see "Sign-in: the
> `auth` block" below.

### Identity clients (OIDC relying parties) [settled]
One Ordo deployment, one OIDC issuer (horizontally scaled pods are one logical
platform). A *client* is not a domain: domains are server-side cargo; a client is
a thing that authenticates and calls ops, and a web shell serving several domains can
be a single client. **Apps are plural per deployment [settled]**: an *app* (a
named UI surface manifest, see `ui-gen.md`) sits above domains; several apps
share the issuer and may share a client (sign in once, every app live). An app
may reference ops from any enabled domain, since the manifest compile-check spans
domains, and apps targeting the same space are just windows onto one world
(same membership, profiles, chain). App ↔ domain ↔ space are deliberately
many-to-many.

```
client appWeb {
  redirect  https://app.example.com/cb
  tokens    access 15m, refresh 30d
  stepUp    [export.all]        # ADDS to what these ops already require
}
```

**Step-up is a property of the op, not of the client [settled, corrects the
earlier client-config reading].** A client may **add** or **tighten** a
requirement and can never subtract one: requirements combine by *strongest*
(presence beats none; the shorter freshness window wins), the deployment's
window is a hard ceiling, and a token's `azp` names the client so the door can
look up the op's intrinsic minimum independently. The earlier arrangement kept the
step-up list only in the client block, which let a caller present a
permissive client and reach a step-up-gated op through it. Protection then
depended on which door the caller used.



**Login methods [settled]:** one human identity, multiple linked authenticators.
Methods are pluggable and per-deployment configurable:

- **Default-on:** passkey (RP = the deployment's registrable apex domain,
  which is **deployment configuration** set by `ORDO_APEX_DOMAIN` [proposed], see
  `licensing.md`. Changing it strands every enrolled authenticator, so it is
  a one-time decision per deployment.
  Always required for step-up), username/password, email OTP (reuses the
  platform email channel)
- **Configurable:** OAuth providers (Google, Discord, …) per deployment

The app developer chooses the methods in the `auth` block below. The
deployment owner sets each provider's client id and secret on the instance,
never in the file.

### Sign-in: the `auth` block [parsed and checked 2026-11-14; the host reads it in a later step]

The block holds the app developer's sign-in choices
(`plan-configuration-in-the-file.md` §2). The rule (owner, 2026-11-14): the
file sets the value, the deployment owner's ceiling wins, and the file can
tighten and never loosen. A value that cannot change once used is set on the
instance and never here: the deployment handle, the database, the key
provider, the apex domain, the relying party id and the listen addresses.
Credentials stay on the instance too.

```
auth {
  methods           passkey, email, google, work
  provider google   preset google
  provider work     kind oidc, label "Work account"
  passkeyName       "Human Agent Link"
  provisioning      domains example.com, example.org
  selfServe         off
  guest             on, keep 7d
  linking           on, window 5m
  secondFactor      optional
  userVerification  required
  session           token 1h, max 12h, tenants 15m to 4h
  remember          on, idle 30d, max none
}
```

Grammar. One clause per line, a keyword then values, commas between list
items. Clauses go in any order. One block per program.

```text
auth { <clause> ... }
clause = methods <method>, ...
       | provider <name> (preset <preset> | kind oauth2 | kind oidc) [, label "<text>"]
       | passkeyName "<text>"
       | provisioning invite-only | open | domains <domain>, ...
       | selfServe on | off
       | guest off | on [, keep <duration>]
       | linking off | on [, window <duration>]
       | secondFactor off | optional | required-without-passkey | required
       | userVerification required | preferred
       | session token <duration> [, max <duration>] [, tenants <duration> to <duration>]
       | remember off | on [, idle <duration>] [, max <duration> | none]
method = passkey | password | email | <provider name>
```

- A duration is `s`, `m`, `h`, `d` or `w`: `30s`, `5m`, `1h`, `30d`.
- A domain with a hyphen or a label that starts with a digit is quoted, and an all-digit domain such as an IP address is refused:
  `"my-co.example"`.
- The presets are `discord`, `github`, `google` and `microsoft`.

What holds when a clause is absent. Each default is the secure one.

| Clause | Default |
|---|---|
| `methods` | none: nobody signs in |
| `passkeyName` | the relying party id |
| `provisioning` | `invite-only` |
| `selfServe` | `off` |
| `guest` | `off` |
| `linking` | `on`, window 5m |
| `secondFactor` | `optional` |
| `userVerification` | `required` |
| `session` | token 1h, max 12h, tenants inside the deployment's ceilings |
| `remember` | `on`, idle 30d, max none |

Platform ranges. A value outside one is refused and the refusal names the
range.

| Value | Range |
|---|---|
| `linking … window` | 1m to 15m |
| `guest … keep` | 1m to 400d |
| `session token`, both ends of `tenants` | 1m to 1d |
| `session … max` | 1m to 30d, and not below `token` |
| `remember … idle`, `max` | 1m to 400d |

Refusals:

| Class | Refused |
|---|---|
| `parse_error` | a clause the parser cannot read, a clause written twice, or a comma after the last item of a list. It points at the clause, the value or the comma |
| `duplicate_auth` | a second `auth` block |
| `auth_unknown_method` | a method that is not built in and names no `provider` |
| `auth_unused_provider` | a `provider` no `methods` line names |
| `auth_unknown_preset` | a preset the host does not ship |
| `auth_duration_range` | a duration outside its platform range |
| `invalid_auth` | a method listed twice, a provider declared twice or named like a built-in method, an empty provider `label`, a bad or repeated domain, an empty `passkeyName`, a session `max` below its `token`, a `tenants` range that runs backwards or reaches above the session `max`, a remember `max` below its `idle` |

Where the values go:

- The compiled program carries an `auth` section with every default filled
  in. A program without a block keeps its document and its version.
- The interface descriptor (`ordo.interface/2`) has an `auth` key for the
  values the host enforces, and no others: a page is never told of a
  protection that is not there. None is enforced today, so the key is absent.
  It will hold the methods, each provider's name, preset, kind and label, the
  provisioning **mode**, whether guests, linking and self-serve are on, the
  second factor level and user verification. It never lists the provisioning
  domains (owner, 2026-11-14). The app developer decides what a person sees.
- The CDK writes the block with `auth({ … })`.

Not yet: the host still reads sign-in from its settings, so nothing in the
block is enforced, `secondFactor required` included. `ordo check` warns
`auth_not_enforced` and names the settings to set. A page that needs what the
deployment does today asks `GET /auth/methods`. Reading the block at
boot and on apply, the ceilings, and the migration of the old settings are
the next step of the plan.

### Access model [settled]
Definitions declare what exists and what it touches (field-scope manifests,
which are disclosure metadata derived from bodies). **Who may call what is runtime state,
never syntax, never IaC**, the same boundary as grants. Four layers:

1. **Membership roles** are per space and user-managed: owner / manager / editor /
   viewer. **Space owners additionally hold one platform capability: acl
   administration in their own space** (§3, bootstrap rule 6). It is **checked
   here, at the door, once per call**, and not as a per-row disjunct in every
   derived guard. So no arrangement of the data can lock an owner out of their
   own space, and the check cannot itself deadlock on the rows it exists to
   repair. It is a **space-level capability, not a role tier**: it grants no op,
   no acl level, and no rank over manager/editor/viewer, so it is consistent with
   the "roles have no implicit hierarchy" pin in `glossary.md` and
   `security-logging-design.md`. Profiles still confer ops per role with no
   inheritance between roles.

   **No acl row is private from the space owner, and that is the definition of
   an owner [settled, resolves Z-004].** An owner who can administer acl rows
   can grant themselves any level on any row, so nothing inside their own space
   is cryptographically or structurally hidden from them. This is a *disclosed
   property*, not a hole: a space is the unit of custody, and the person who
   holds custody is by construction able to reach what they hold, the same way
   a database owner can read their database. Two obligations follow rather than
   a fix: every such reach is an ordinary attributed command in the space's
   chain (the owner cannot look without leaving a record), and the consent page
   for anyone joining a space they do not own must **say so plainly**. Members
   who require rows the owner cannot reach need a different space, not a
   different rule.
2. **Groups** are named principal collections, per space and user-managed (§3). A
   group may be named anywhere a principal may (memberships, profiles, acl
   rows), and `callersOf` resolves through them, so "who can call X" still
   answers with humans. **Group expansion lives in this layer only**: `== $caller`
   never expands groups anywhere in the language (§3), so a *guard* that wants
   group semantics writes the membership walk explicitly, while acl rows and
   profiles naming a group apply to its members by this rule. Group membership
   changes are ordinary audited commands. Groups are what covers departments,
   contractor cohorts, and org hierarchy; the four roles stay fixed and the org
   chart lives in data.
3. **Access profiles** are a role→ops mapping, per space, runtime data. A domain
   ships a default profile as a *template*, applied when a space enables the
   domain, then owned by the space (managers tighten/loosen). Profile changes
   are commands, so permission history is auditable.
   **Per-member overrides [settled]**: a profile may add or remove ops for a
   named member on top of their role. The four roles stay fixed; overrides
   carry the long tail of "this person specifically." Same runtime state,
   same audited commands; "who can call X" remains one exhaustive query.
   **Visibility is ops, never mutation of ops [settled]**: a space tunes
   what a member sees by which ops it exposes to them (domains ship op
   families at different disclosure levels; `$caller`-scoped bodies give
   per-row self-visibility). A space can withhold an op or expose a
   narrower one, but it can never attach a hidden filter that makes the same
   op silently mean less. Allow, deny, or a different *visible* op.
3. **Capability tokens** apply to synthetic callers (agents, API clients), which never inherit
   role defaults. Their token carries an explicit op allowlist, enumerated by a
   human at grant time on the consent page.

Enforcement is one check at the door before planning: token → principal →
(role → profile) or allowlist → op included? Denials logged with the attempted op.

### Inter-space sharing [settled]

Spaces never merge; sharing goes through one of two doors. Rule of thumb:
**window vs copy**.

**Guest access (the window).** A guest is a person who holds a **seat**
in the granting space: a `members` row with a null `role`, keyed by their
deployment principal and minted by the platform when they accept a share. The
guest passes exactly the guards their ACL rows satisfy, calls the granting
space's ops under their own identity, and is attributed in the granting
space's chain as themselves. Same rows, same guards, same `callersOf` audit.
The member just isn't from around here. What a seat reaches comes from a share
grant and from nothing else (`docs/plan-sharing.md`). Pins:

- **Guests hold no role and no profile.** A session token for a seat with no
  role is refused at the door (`NoRole`); the seat reaches only the ops a share
  grant lists, through a window token. An op exposed to guests must be
  **guard-bearing** (an `access` guard or `$caller` condition), enforced when
  the share is registered (`std.space.share`), so exposing an unguarded op to
  guests is a refusal (`guest_exposure_unguarded`) before any ticket exists,
  not an incident. A share is read-only until a guest may write, and never lists
  a platform op. **`access read open` / `access write open` are not
  guard-bearing** (G9): `open` is a keyword declaring the absence of a guard, so
  an op over such an entity fails this check exactly as an unmarked entity
  would. This is why the explicit-open spelling is a keyword and not the literal
  `true`. A literal that satisfied the walk grammar would have defeated this
  check in one word.
- **A guest creating an acl-bearing row gets no auto-grant** (§3, bootstrap rule
  4): the creator-gets-admin rule follows space membership, not authorship, so a
  visitor cannot manufacture rows they exclusively administer and then extend
  access from inside someone else's space. The space owner administers such rows.
- **Invitation, never enumeration**: shares flow link/invite → accept →
  principal binding. Ids are exchanged only on accept; acceptance is recorded
  in the granting space's chain and in the deployment's security stream against
  the person (owner, 2026-09-29: the other party is a person who may hold no
  tenant, so nothing is written to a tenant of theirs); no cross-space
  principal lookup exists.
- **Shareability is computed from custody** and shown at share time: a
  window requires the granting space's key-release path (sealed fields), so
  user-keyed / client-first content is unsharable-by-window. Offer a copy
  instead.
- Revocation closes the window at the next call. It stops access, not
  memory (a guest's mirror may hold what it already fetched). This is stated
  plainly.

**Consented feeds (the copy).** A standing routine replicating a *defined
slice*, which is a named query's output so the shared surface has a manifest,
into the receiving space. Pins: **one-way**; both ends consent (a feed
nobody asked for is spam); receiver owns the copies outright (attributed
`source:feed-<name>`, no write-back in v1, because bidirectional sync is a
different product); revocation stops the feed, already-copied data stays,
stated at consent. Feeds out of client-first spaces compute on the
sharer's device, best-effort and device-gated. Copies land as ordinary
writes on the receiver's chain (`source:feed-<name>`), so **the
receiver's own triggers and rules fire on them**. Cross-space
reactivity becomes local reactivity, which makes feeds the blessed
app-to-app interface (routines and triggers are space-local by design;
the only other automated bridge is a tier-2 service principal holding
capability tokens for both spaces, consented on each side).

Budget sharing, concretely: partner on managed custody → window (an ACL
row on the budget's subtree; live, revocable). Read-only snapshot out of a
client-first space → copy (computed on-device, receiver's custody).

### Space bootstrap [settled]

Creating a working space is **one platform operation**, `std.space.create`, and
this subsection states the guarantees the rest of the corpus may rely on. The
full input inventory, the three entry paths, and the failure semantics live in
`bootstrap.md`; the rules are here because guards, `acl`, and the access model
all assume the state it produces.

- **One surface.** Space creation, the owner's `members` row, domain
  enablement, access-profile instantiation, the domain's bootstrap rows, and
  their `acl` creator grants are **one op with one input set**. There is no
  sanctioned sequence of smaller calls that reaches the same state, and no
  documented order to get wrong.
- **One command group.** Every fact in the previous bullet lands in a **single
  command group at chain position 0** of the new space's chain, with an ordinary
  actor, ordinary before/after images, and `revert_group` semantics. It is
  single-space like every group: the deployment-level facts (slug uniqueness,
  the space registry) are database constraints and control-plane records, not
  space-chain commands. There is no `unguarded` in it and no synthetic "the
  platform did this" actor.
- **A space always has at least one owner, minted at creation [settled].** The
  genesis group mints exactly one `members` row with `role: owner`,
  `status: active`, for a **human** principal, and a space can never exist
  without it. This is not a convenience: §3's `acl` bootstrap rule 6 makes the
  space owner the universal repair path for orphaned `acl` rows, checked at the
  door, so a space with zero owners is the one data state from which nothing
  can be repaired from inside. The owner is minted even when that human has
  never logged in (an invited owner's principal is provisioned first); "pending
  owner" is not a state.
- **Ordering is fixed**: validate everything, reserve the space, provision
  keys, provision storage and schema, write the genesis group, activate. **A
  space that has not reached `active` is not callable by anyone**, including for
  reads and including by its owner, so no half-created space is ever a usable
  space. Detection and removal of half-created spaces is
  `bootstrap.md` §4.
- **`std.space.create` binds no space [settled].** It declares
  **`scope deployment`**, the one op class whose door check consults a
  deployment capability rather than a space's access profile, because there is
  no space yet whose profile could list it. `$space`/`X-Ordo-Space` on such a
  call is an error, not a hint; everything else about the door is unchanged.
- **Custody and jurisdiction have no defaults [settled].** Both are required
  inputs to space creation. Deployment config may pre-fill the form; it may
  never satisfy the input. Every other position on the custody dial than
  `managed` additionally requires the acknowledgement token that proves the
  computed capability list and the envelope disclosure were shown.
- **Bootstrap grants nothing beyond the owner.** No capability tokens, no
  additional memberships, no per-member overrides, no group memberships, no
  outbound sinks. The access-profile **template** is the only permission-shaped
  thing that crosses from a package into a space, and instantiating it is a
  copy, not a grant. Consent remains runtime state a human creates, which is the same
  boundary that keeps grants and memberships out of IaC.

### Exit ops [settled]
Full space export and space deletion always exist, and they are **owner-only,
step-up gated, command-logged ops** (export = total disclosure; deletion =
the crypto-erasure path, DEK destruction after an explicit confirmation
window). BYO-DB spaces use the same ops with the same gating. Custody changes where
the bytes live, never who may end them.

### Policies (deployment owner decisions, never user consent)

> **None of the policy blocks in this section parse yet [2026-09-16].** The
> word `policy` is lexed and the trail ends there: there is no parser arm, no
> AST node, and no consumer in `ordo-schema` or `ordo-plan`. That holds for
> every block below, and for `policy compliance` further down. The status
> markers say whether a design is agreed, which these are; they say nothing
> about whether anything reads them, and until now this document gave a
> reader no way to tell the two apart. Building the grammar is roadmap
> **18g**, ruled 2026-09-16 (`policy-grammar`): mark them here now, and
> schedule the grammar when policies are actually wanted, so the first caller
> does not get to shape it around the narrowest case. The spellings below
> stand; what is missing is a producer for them.

**`policy spaces`: who may make a space, and how many [settled].** Space
creation is the one write that happens *before* a space exists, so it cannot be
governed by a space's own profile. It is governed by the deployment, and the
governing is a policy and not a special grant kind:

```
policy spaces {
  creators   owner, agent(provisioner)   # who may call std.space.create
  allowance  data                        # how many: a runtime number, not a constant
  defaults   custody: managed, jurisdiction: US, retention: standard
  requires   acknowledgement(custody), acknowledgement(jurisdiction)
  genesis    managed | client-first      # the dev's choice; see bootstrap.md
}
```

The split follows the pattern the rest of the platform uses: **the rule is
code, the facts are data**.

- **The rule** lives here: which principal kinds may create at all, which
  defaults apply, which acknowledgements are mandatory, and whether a space may
  be born client-first or must be created managed and converted.
- **The allowance is runtime state**, one number per owner, moved by whatever
  the deployment uses to move it, such as a billing integration, the deployment owner, or a
  free-tier default. "Three spaces on the free plan, more when you subscribe"
  is therefore not a platform feature and needs no platform vocabulary. It is a
  counter a service updates, enforced by the ordinary quota shape (a counter
  field plus a `check` invariant, §3), inside the same atomic group as the
  creation. Overselling is structurally impossible for the same reason seats
  are.
- **Capability tokens need no new scope.** An agent that provisions spaces is
  named in `creators` and holds an ordinary capability grant for
  `std.space.create`; the grant is deployment-bound because the *op* is
  deployment-scoped (`scope deployment`, see `api-engine-design.md`), not
  because grants gained a second kind of scope. The pinned rule that a grant
  names exactly one space is untouched: deployment-scoped ops name none.

Enforcement sits at the deployment door, before the space registry row is
reserved, and a refusal is an ordinary logged denial naming the attempted op.
It is `quota_exceeded` when the allowance is the reason, so a caller can tell "you
may not" from "not right now."


```
policy commandlog {
  undoHorizon    90d         # fine-grained undo guaranteed
  checkpoint     1mo         # signed chain checkpoints (enable pruning below)
  archive        r2://ordo-archive, bundle 1mo   # JSONL per space per month
  attest         every 1000 commands or 1h       # external anchoring cadence
  consumerStall  30d         # cursor idle this long leaves the floor calc
}
# This block is the closed key list for `policy commandlog`. Every key here is
# specified in security-logging-design.md (§7 for the first three and
# consumerStall, §6 for attest); a key that document introduces and this list
# does not carry is a bug in this list.

policy vault {                   # client-first spaces only
  snapshot  every 5000 commands or 7d   # sealed client-side, chained, verifiable
  keep      3                           # snapshots retained before pruning
}
# A device cold-starts from the newest snapshot it can open and folds forward
# from there; segments below the newest snapshot that every enrolled device has
# acknowledged may be discarded. An enrolled client-first device is a
# non-evictable consumer; un-enrol it to stop it pinning the floor.
# (implementation.md, "Snapshots and compaction")
policy llm-egress { redact [accountNumbers, notesPatterns] }
policy retention {
  events   keep 90d                    # age-based
  logs     keep 100 per user           # count-based, per key
}
# enforced by the platform's nightly sweep as attributed system deletes
# (actor: system:retention). "Keep last N" is policy, never a query
```

### Compliance pack [lean, draft, needs legal review]

> **Unparsed, as above [2026-09-16]:** `policy compliance` has no producer
> either, and waits on roadmap 18g with the rest.
Per-space jurisdiction flag drives defaults; platform features map to legal rights:

```
policy compliance {
  jurisdiction  EU | US | US-CA        # per space, set at creation
  erasure       crypto                 # GDPR Art.17 / CCPA delete → DEK destruction
  portability   export-bundle          # GDPR Art.20 → full space export (JSON + files)
  breachWindow  72h                    # GDPR Art.33 notification clock
  retention {
    finance.transactions  7y  legalHold-capable   # financial/tax record norms
    commandlog            per commandlog policy
    notifications         90d
  }
}
```

Known tension, resolved per-jurisdiction: GDPR data-minimization vs. financial
record retention (5–7y norms). Retention schedules are per-entity-class, with
legal-hold flags suspending erasure where law requires. Consent-page language must
state retention per class. (Determined by engineering reading of GDPR/CCPA; get
counsel before commercial tenants.)

### Notification channels [settled]
Platform-owned delivery; domains never touch providers and emit `notify`
proposals, the platform routes. Transports: web push (user's registered devices),
email, SMS, outbound HTTP hooks (machine consumers), Discord DM (later). Platform
manages provider credentials, templates, per-user routing preferences, payload
minimization (detail revealed in-app), and delivery receipts in the command log.
Email OTP login reuses the email channel.

```
channel email { provider: resend }
channel push  { provider: webpush }
route alerts.critical -> [push, sms] fallback email
```

> **Not built yet [2026-10-04]:** `channel` is reserved and not implemented;
> `route` is contextual and has no parser arm. The design text stands.
>
> **First piece built [2026-10-22]:** a routine's `notify <level> "<text>"`
> line emails the holders of an acl level on the rows a run wrote, through
> the deployment's mail channel. The text is a literal, so the payload is
> minimized by construction. Email only, no routing. See `howto-routines.md`,
> "Telling people by email".

**Outbound hooks are egress [settled]:** providers and routes are deployment owner
policy, but an outbound **HTTP hook destination carrying a space's data is a
per-space granted sink**. It needs space-owner consent naming the endpoint, with payload
class stated (minimized vs full), revocable, and every delivery logged. A
config file can route; only a grant can point a space's data at an outside
URL (mirror of the source principal: sources write in, sinks are consented
out).

---

## 9. Deployment model [settled]

One engine, Terraform-shaped, across **all** definition kinds:

1. `plan` diffs declared vs. deployed (shapes, ops, routines, clients, policies)
2. Classify each change:
   - **additive** (new entity, defaulted field, new op) → auto-applies
   - **transforming** (rename, type change, required-field addition) → requires a
     declared mapping; runs as a backfill job. Sealed-field transforms route
     through the worker (decrypt → transform → re-encrypt), never SQL.
   - **destructive** (drops) → explicit confirmation; the apply itself is a
     command with an actor. For BYO-DB spaces: **space owner** confirms drops;
     the domain developer owns everything else.
3. `apply` executes; every apply lands in the command log.

Defaulted-field additions split into four classes: **metadata-only** (`= null`, truly additive), **constant backfill** (deterministic literal, additive, bulk
write), **execution-time backfill** (`= today`, `= newid`, a *transforming* job
where each existing row's resolved value is computed and recorded, consistent with
resolved-value recording), and **mapping-required** (developer-supplied
transform). Required-field addition is always transforming. Each space's database carries its shape
version, and the same diff engine replays per target on connect (BYO-DB).

**The IaC boundary:** definitions, policies, and registrations are code-owned and
live in these files. Spaces, memberships, grants, and data are user-owned runtime
state and **never** appear in IaC. A grant declared in a config file would be
consent granted by a file, which the platform exists to prevent.

---

## 10. North star: out-of-the-box apps [settled as goal]

A self-hoster (or their LLM) writes ~two pages of `.ordo` (shapes, a few ops,
a routine or two), deploys, and has a working app: API, auth, permissions, audit,
notifications included. Two platform pieces this demands beyond what's designed:

1. **Generated UI** (later phase, direction pinned): rendered **on the fly from
   schema + op metadata**. A registered op knows its result shape, so
   table/detail/form surfaces derive at runtime; styling is layered per app.
   Custom UIs replace generated ones per-surface, not all-or-nothing.
2. **The grammar as a prompt**: the closed grammar published as an LLM system
   prompt with a budget of **two pages**: one of syntax, one of the semantic rules
   (values-dot-collections-match, condition scopes, null behavior, fan-out guard,
   let-scalar rule, sealed cost awareness) that plausible-variant emitters drift
   on. Rigidity rules exist precisely so generated definitions either parse or
   fail loudly, never drift semantically. **Written 2026-10-29:**
   `docs/ai-guide.md`, with the platform an app also needs (tenants, roles,
   sign-in, the SDK). Its examples are checked by
   `crates/ordo-cli/tests/ai_guide_check.rs`.

3. **Reserved UI annotations**: shapes and ops accept optional presentation
   metadata now (`label`, `desc`, `order`, `choices`, `danger` on destructive
   ops) so the generated-UI phase doesn't discover the kernel lacks channels for
   it. Inert until that phase.

## 11. Declined: inter-row computation (`extend`) [settled decision]

Window-family computation (running totals, prev/next, rank-as-value, moving
frames) is **deliberately outside the language**. A rigidity-compatible design
exists (`extend[keys] { rank, prev field, next field, runsum field, share
field }`, with fixed frames, no OVER/PARTITION ceremony, and tie-free by total order)
and is preserved here as the v2 candidate should third-party demand
materialize. Evidence for declining: a full finance application (statements,
anomaly detection, recurrence analysis) shipped with zero server-side windows.
The three blessed homes for neighbor-math:

1. **Client compute** over fetched rows (screens that show a window already
   hold it).
2. **Paged running balances**: one `reduce` for the opening value
   (`transactions(placed < $pageStart) reduce { opening: sum amount }`) +
   client accumulation within the page.
3. **Rule-materialized state** for durable derived series (balances, baselines,
   session tables), which is attributed, revertible, and queryable as plain fields.

`$lines each ->` does not reopen this. Its elements are what the caller sent,
not rows a query produced, and one element's statement has no name for another
element.

## 12. Next artifact [settled]

Surface syntax pauses here. The next artifact is a **conformance suite**.
Each case has Ordo source, resolved types + join graph, generated
SQL/execution stages, expected rows, expected registration errors, and cost class.
Priority cases: optional refs, duplicate-ref pinning, the null truth table
(`null == null`, `null != null`), uniqueness on nullable fields incl. nullable
blind indexes, `conflicting_identity` (two unique keys, two rows), empty
`avg/min/max`, division at fixed scale 12 (host vs SQL parity, `/ 0`),
`implicit_rounding` rejection at typed boundaries, `allocate` remainder
distribution (largest-remainder, parts sum to total), int/money overflow,
`+ 1mo` on Jan 29–31, duration unit classes (`duration(ms)` ordering legal,
calendar-class ordering rejected, `1mo` into `duration(ms)` rejected at the
door), space-scoped uniqueness (two spaces, one null, both admitted),
minimal-connecting-subgraph inference over three sources (unique, ambiguous,
disconnected), chained fan-out accepted vs branched fan-out rejected,
create-exempt write guards (G10a: self-rooted exempt, parent-rooted evaluated),
`access … open` rejected as guard-bearing for guest exposure, acl level
combination by max across direct and group rows, `revoke` surviving-path report,
`memberCount` vs distinct headcount, grant pinning row-scope weakening (drop
`$caller`, add `unguarded`: identical field set, grant dies), return types of
date-part functions, Unicode/case behavior across equality, `lower`,
uniqueness, and blind indexes, outer-preserving multi-source + the
null-comparison trap (`or … is null`), sealed-aggregate cost classification,
`$trigger.ids` batches with multiple rows, sealed filter × sort/take,
pagination ties, CAS conflicts, mode-label derivation, take[] ranking, failed
addressed converges, retried idempotency keys, defaulted-field migrations,
trigger replay, named-query composition (scope flattening, post-take
filtering, cycle rejection, cost-class max through depth), let-join provenance (ref keys,
id keys, ambiguity), `matches` cost classification, median/percentile on
empty and even-sized sets, `cond` ordering/totality/type-agreement and
nested-in-aggregate forms, `least/greatest` null-ignoring, `mod` with
negative operands, `dow` numbering, `hash` stability across versions. When the suite starts, this doc splits into
three: language spec, execution spec, platform spec.

## 13. Open items

- ~~Op/registration wrapper~~ **[settled]**: one keyword for every
  registration, read or write: `op name($params) flags = <body>`. Flags
  between name and `=`: `reproducible` (forbids `since`), `unbounded`
  (cost-class acknowledgment), `unguarded` (guard bypass), `nopause`
  (answers while the tenant is paused, 27ar). The op's **kind
  is derived from the body** (any `set`/`del` ⇒ write; pipeline ⇒ read),
  never asserted; the compiler prints it on the artifact, only read ops are
  legal composition sources, and the REST layer enforces kind as the HTTP
  method (reads `GET`, set-writes `POST`, pure deletes `DELETE`; a wrong
  method fails; see api-engine-design). "Query" survives in prose for read
  ops; it is not syntax. **No authorization in syntax**: access is runtime
  platform data (see Access model).
- **Such-that bar `|`** was chosen over `?`; boolean OR is the word `or` (no
  symbol collision). Confirm no regrets after more writing.
- ~~Generated UI~~ **[settled elsewhere, 2026-09-07]**. This entry said
  *"surface inventory, theming, override mechanism (north star dependency;
  undesigned)"*, and it was out of date: `ui-gen.md` §1–§4 are `[settled]`
  and answer all three: descriptors instead of components (§1), a headless
  runtime with the skins layered above it (§2–§3), and per-surface ejection
  as the override mechanism (§4). The contradiction was recorded in
  `audit-board-coverage.md` #19 and is **resolved toward `ui-gen.md`**, the
  later and more specific document. This list keeps the row struck through
  and does not delete it, because a reader who followed the old claim needs to
  find out what happened to it. Two things genuinely remain open and they
  live in `ui-gen.md` §10, not here: the **app manifest's** block set and
  namespacing, and the **theming token inventory** (which `--ordo-*`
  variables are the contract). The B1 interface descriptor those descriptors
  project from is built: `ordo interface`, `GET /interface`.
- **Compliance pack**: the engineering draft is above; it needs counsel review before
  commercial tenants.
- ~~Text search beyond contains/starts~~ **[settled]**: not in the grammar.
  Search-box UX (fuzzy, ranking) runs client-side over the IndexedDB mirror,
  where plaintext legitimately lives, with zero key releases and instant results. Server
  full-text on open fields is a future capability; `matches` reserved.
