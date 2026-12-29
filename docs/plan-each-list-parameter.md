# Ruling: `each` over a list parameter (4th agent, 2026-12-29)

## 1. Decision

Settle it and build it. The spelling is the usability judge's form D, with 2 changes:
the length bound is spelled `<= N` (the bound spelling parameters already have), and
the bound is optional (a deployment setting supplies the default).

The reference's `set X each $list { ... item.f ... }` is retired. `item` never becomes a word.

## 2. The spelling

```
op splitBill($bill: id, $shares: list of { member: id, weight: int } <= 100, $total: money(2)) =
  $shares each ->
    set billShares { bill: $bill, member: $shares.member, amount: allocate($total, $shares.weight) }

op placeOrder($customer: id, $placed: datetime, $lines: list of { product: id, qty: int <= 1000 }) =
  let o = set orders { customer: $customer, placed: $placed }
  $lines each ->
    set orderLines { order: o.id, product: $lines.product, qty: $lines.qty }
    set products   { id: $lines.product, stock: stock - $lines.qty }
```

Grammar:

```
param      := '$' name ':' ( scalar-type [bound] [default] | list-type )
list-type  := 'list' 'of' '{' elem (',' elem)* '}' [ '<=' INT ]
elem       := name ':' scalar-type [bound] [ '=' literal ]      # a parameter declaration without the '$'
write-body := write-stmt* each-block*                           # at least 1 statement or block
each-block := '$' name 'each' '->' write-stmt+
elem-ref   := '$' name '.' name                                 # an expression
```

`list` and `of` stay contextual words. No word is added to the reserved list.

## 3. Why this form (what the repo shows)

- The built routine `each ->` already works by turning each row field into a typed
  parameter named `$row.<field>` and running the writes once per row inside one batch
  (`crates/ordo-plan/src/each.rs` `check_op`, `ROW_PARAM`; `crates/ordo-write/src/routine.rs`
  `run_each_on`, `each_row`). Form D writes in the file what the machine already does.
  The same checks and the same batch serve both (AGENTS.md rule 11).
- "Parameters are `$`-prefixed and fields never are" (`docs/definition-language.md` 632-634).
  Element values are caller data. D keeps the `$` on them.
- A bare name on a write's right-hand side in an op means the row being written
  (`{ n: n + 1 }`, reference 3918). D leaves that untouched, so a stock decrement is sayable.
  Form C (bare element fields) cannot say it.
- The reference's scope rule for a routine's `each ->` (4158) says the row's fields are in
  scope bare and "`$params` remain in scope throughout". Under D an element field is a
  parameter, so the rule is not contradicted. Routine `each ->` does not change.
- A write op is planned at each call, after its parameters are substituted
  (`crates/ordo-write/src/write.rs` `run_write_body`: "Substituted BEFORE planning"). A row
  count not fixed by the text needs no new plan form.
- `ordo_plan::allocate_at_places(total: &str, places, weights: &[i64], mode)` takes the whole
  weight vector and returns every part. It fits a call-time substitution exactly.
- `$trigger` is not built (`examples/syntax/README.md` 363), so `$name.field` has no parser
  today. The lexer stops a parameter name at `.` (`lexer.rs` `take_word`). The cost is 1 arm
  in `parser.rs` near 863: `Param`, `Dot`, `Ident` becomes `Expr::Param { name: "shares.member" }`,
  the dotted-name device `ROW_PARAM` already uses.
- No owner ruling on this spelling exists. `docs/corpus-rulings.md` 563-582, 1056-1082 and
  1137-1142 quote the reference and earlier agents, not the owner. They say the spelling was
  open and that a negative-weight refusal "is owed with the surface syntax". This ruling
  supplies both.

Where I differ from the judge:
- `<= N`, not `max N`. Parameters already have one bound spelling, and `param_bound`
  refuses others by name. `ParamDecl.max` already carries it.
- The bound is optional. A required number on every list is friction; the secure default
  comes from the setting (owner principle: a fixed number becomes a setting; ease of use).

## 4. The rules

### 4.1 The list type
1. `list of { ... }` is a parameter type only. Never a field type.
2. Only on a write op. On a read op, a routine or a function's `call(...)`: `invalid_each`.
3. An element is a flat record of 1 or more named scalar fields.
4. Element field types: `text`, `text(n)`, `int`, `money(p)`, `decimal(p)`, `bool`, `date`,
   `datetime`, `duration(u)`, `id`, `uri`. Not `json`, not `blob`, not a list.
5. An element field takes the bound and default a parameter of its type takes
   (`qty: int <= 1000`, `note: text(200) = ""`). No `filled`.
6. An element field with no default is required in every element.
7. A list parameter has no default. It is required. `[]` is a value.
8. A list parameter that no `each` block consumes is `invalid_each`.
9. An op that takes a list parameter cannot be `public`: `invalid_each`.

### 4.2 The size limit
1. Setting `ORDO_LIST_MAX_ELEMENTS`: default 500, floor 1, cap 10000, unit count.
   Declared as an `ordo_env::Number` in `crates/ordo-host/src/settings_declared.rs` and listed
   in `settings.rs`, installed into the door at boot the way `ordo_schema::json::install_limits` is.
2. `<= N` on the type is the op's own limit. N is an integer from 1 to 10000; outside that
   is a parse error naming the range.
3. The limit in force is the smaller of N and the setting. With no `<= N` it is the setting.
4. Over it: `bound_violation` at the door, `param: "shares"`. The message gives the count,
   the limit, and which one bound: "its declared bound `<= 100`" or "the setting
   `ORDO_LIST_MAX_ELEMENTS` (500); the deployment owner can raise it, up to 10000".

### 4.3 The `each` block
1. `$list each ->` then 1 or more write statements. `$list` must be a list parameter of this op.
2. The block runs to the next `$x each ->` or to the end of the op. Statements that run once
   are written before the first block. Blocks cannot nest (the grammar has no way to).
3. An op may hold several blocks, over the same list or different ones. They run in order.
4. Allowed inside: `set` that creates; `set` addressed by `id`; `set` that converges or
   creates by a unique key; `del` addressed by `id`. Each touches at most 1 row per element.
5. Refused inside: a bulk `set` or bulk `del` (a condition that can match many rows), and
   `del ... subtree`. `invalid_each`.
6. `let x = set ...` is allowed inside. The name lasts for the rest of that element only.
   A `let` from before the block is in scope inside it (`o.id`).
7. No reads inside the body, as in any write op. What a guard or a `check` reads is unchanged.
8. Elements run in the order sent. Statements see what earlier elements wrote, as later
   statements of one op see earlier ones. 2 elements addressing the same row both apply.
9. An empty list runs the block 0 times. Statements before it still run.

### 4.4 Names
1. Inside a block over `$shares`, `$shares.member` is this element's `member`. It is legal
   wherever a parameter is: a right-hand side, an addressed `id`, a statement's condition.
2. Every other name keeps its op meaning. A bare name on a right-hand side is the row being
   written. `{ n: n + $bumps.n }` is legal and means what it says.
3. `$shares.member` outside a block over `$shares`: `invalid_each`, "names one element; it is
   legal after `$shares each ->`".
4. `$shares` alone as a value, anywhere: `invalid_each`, "is a list; write `$shares.<field>`
   inside `$shares each ->`".
5. `$shares.nope`: `invalid_each`, listing the element's fields.
6. A bare name that is no field of the written entity but is an element field keeps its
   existing refusal, with one sentence added: "the element's field is written `$shares.member`".
7. `$x.field` where `$x` is not a list parameter: `invalid_each`, "`$x` is not a list".
8. There is no collision to rule on: `$` separates the 2 namespaces. An entity or field named
   `item`, `list` or `of` stays legal.

### 4.5 `allocate`
1. Legal only inside a block over `$L`, in a `set`'s right-hand side, written
   `allocate(<total>, $L.<field>[, <mode>])`.
2. `<total>` is a `money` parameter of the op or a money literal. Not a row field, not an
   element field. `$L.<field>` is an `int` element field of the block's own list.
3. Its type is the total's `money(p)`. It may sit inside a larger expression.
4. Anywhere else, or with another shape: `invalid_allocate` (existing class), message updated
   to the new spelling.
5. At the call, before planning, the weights of all elements are read once and
   `allocate_at_places` runs once. Element i gets part i as a money literal.
6. A negative weight: `invalid_param` at the door, `param: "shares[3].weight"`, "a weight is
   0 or more". Zero is legal.
7. Weights that sum to 0, the empty list included: `arithmetic_error` (existing), `param: "shares"`.
8. `implicit_rounding` and overflow on the total: as the kernel answers today.

### 4.6 At the door (`crates/ordo-api/src/bind.rs`)
The wire value is a JSON array of objects. Checked before planning, first failure answers.
`param` names the place, 0-based.

| Seen | Code | `param` |
|---|---|---|
| not an array | `invalid_param` | `shares` |
| too many elements | `bound_violation` | `shares` |
| element 2 not an object | `invalid_param` | `shares[2]` |
| a key the type does not have | `unknown_param` | `shares[2].wieght` (message lists the fields) |
| a required field absent or null | `missing_param` | `shares[2].member` |
| wrong type | `invalid_param` | `shares[2].weight` |
| over a field bound or `text(n)` | `bound_violation` | `shares[2].weight` |

- Each field goes through the existing `validate_value` and `canonicalize` (NFC). No second checker.
- The message says `parameter `shares[2].weight`` in the existing wording.
- The op's interface entry gains `bound_violation`, `invalid_param`, `missing_param`,
  `unknown_param` whenever it has a list parameter (`crates/ordo-plan/src/interface.rs` near 1050).

### 4.7 At check time (registration)
- New class `invalid_each`, added to the closed refusal inventory. It covers 4.1 (2, 8, 9),
  4.3 (1, 5), 4.4 (3, 4, 5, 7).
- The block's statements are checked as an op whose element fields are typed parameters
  named `<list>.<field>`, the way `ordo_plan::each::check_op` does for a routine. So
  `insert_incomplete`, typed slots, money places, `unbindable_write` and the rest apply unchanged.
- `check_allocate_site` (`crates/ordo-plan/src/writes.rs` 320) and the sema arm
  (`crates/ordo-sema/src/lib.rs` 6553) exempt exactly the site in 4.5.

### 4.8 Running, atomicity, log, revert
1. The list rides the call the way a `json` parameter does, already validated.
2. `run_write_body` expands before planning: statements before the blocks once, then for each
   block, for each element, the block's statements with `<list>.<field>` bound to that
   element's values. A `let` inside a block is renamed per element.
3. It is one call, one command group, one transaction. All of it lands or none does.
   Triggers and live queries fire once, on commit.
4. A refusal raised by an element's statement (`check_violation`, `not_found`, a guard, a ref)
   refuses the whole op. Its message starts "element 7 of `lines`: " and its `param` is `lines[7]`.
5. The command log holds one group: the call once, then the commands of the expanded
   statements in element order. Nothing marks a command as "from an each".
6. Revert undoes the whole group. There is no revert of 1 element.
7. The idempotency key covers the whole call, as today.
8. Cost: the op's cost class is computed as today from its statements; the element limit is
   what bounds the multiplier.

## 5. Left out, on purpose
- Lists of scalars (`list of id`). Write `list of { id: id }`.
- Nested lists, `json` or `blob` element fields.
- List parameters on read ops (`id in $ids`), routines and functions.
- Bulk writes and `subtree` deletes per element.
- `each` over a query inside an op. Routines keep that.
- An index name for the element (`$lines.#`), `>=` bounds, a minimum length.
- Per-element partial success. It is all or nothing.
- Query-derived weights for `allocate` (already declined, section 11).
- A repeating group in generated forms. Until then a generated form does not render an op
  with a list parameter and says so.
- `public` ops with a list parameter.

## 6. CDK (same pull request as the syntax, rule 13)
`clients/ordo-cdk/src/core/`:
- A list type beside the existing parameter type helpers:
  `list({ member: id(), weight: int() }, { max: 100 })`, printing `list of { ... } <= 100`.
- `each` gains an overload on its first argument. Given a list parameter it takes a callback
  handed the element's fields:
  `each(p.shares, (s) => [ set('billShares', { bill: p.bill, member: s.member, amount: allocate(p.total, s.weight) }) ])`.
  `s.member` prints `$shares.member`. The query form `each(q, writes)` is unchanged.
- `op(...)`'s body may return statements followed by such blocks.
- IR (`ir.ts`): the write body gains `each: { list: string, statements: WriteNode[] }[]`;
  the param node gains the list type. `print.ts` prints the spelling in section 2.
- `allocate(total, weight, mode?)` as a value helper.
- Throws at build time on what 4.3 and 4.4 refuse where it can tell (empty block, a list
  parameter used as a value).

## 7. Documents
`docs/definition-language.md`:
- Section 2, Types (547-560): replace the [lean] sentence and the "Not built yet" note with
  a [settled] "List parameters" entry. `enum` keeps its own note.
- Section 2, Parameters (632 on): add the list type, element bounds, the setting.
- Section 3, Allocation (950-984): new spelling in both examples, the legal site in 4.5,
  the negative-weight rule; delete the [lean] parenthetical and the "Not built yet" note.
- Section 3: a new entry "`each` over a list parameter [settled]" after "Naming a freshly
  created row", holding 4.3 and 4.4. Atomicity (3903): one sentence that an expanded op is one group.
- Section 8, `each ->` scope (4158): one cross-reference saying a routine's row fields are
  bare and a list's element fields are `$list.field`, and why.
- Section 11 (5103-5110): the wording "param-driven only" updated to the built form.
- Refusal inventory: `invalid_each`.

Others:
- `docs/traps.md` 558-565: new spelling. A new trap: "inside `$lines each ->` a bare name is
  the row being written; the element is `$lines.qty`". A second: "one op, one group; 1 bad
  element refuses all".
- `docs/glossary.md` `allocate` entry. `docs/syntax-examples.md` 460-500.
- `docs/api-engine-design.md` section 5 wire table: the array row and its codes.
- `docs/ai-guide.md` (error table near 1223, `FormIssue.param` may be `lines[2].qty`).
- `docs/howto-routines.md`: 1 line pointing at the op form and stating the difference in names.
- The settings reference: `ORDO_LIST_MAX_ELEMENTS`.
- `examples/syntax/README.md` 368: drop the row. New file `examples/syntax/22-list-parameters.ordo`
  with `placeOrder` and `splitBill`.
- Example app: `examples/shopfront/shopfront.ordo`. `orders` loses `product` and `quantity`;
  a new `orderLines`; `placeOrder` takes `$lines` and decrements `stock`. Its existing
  `check stock >= 0` makes an over-order refuse the whole order, which is the e2e case.
- The board and `docs/roadmap-checklist.md`, and the ruling in `docs/corpus-rulings.md`
  (the coordinator's, not the builder's guess).

## 8. Tests
Parser (`ordo-syntax`):
- the 2 ops in section 2 parse; several blocks parse; `<= 0` and `<= 10001` are refused;
  the old `set X each $l { item.f }` is refused with a message showing the new form.

Checker (`ordo-conformance`, new `each_list.rs`):
- each `invalid_each` case in 4.7, 1 test apiece, asserting the message's fix;
- `insert_incomplete` fires inside a block; a bulk `set` inside is refused;
- `{ n: n + $bumps.n }` registers; `let` inside a block registers and is not visible in the next block.

`allocate` (`allocate.rs`, `dl_spec_gaps.rs`, `decimal.rs`):
- the tests that pin "every site is `invalid_allocate`" now pin "every site but 4.5";
- 100.00 over weights 1,1,1 writes 33.34, 33.33, 33.33; the rows sum to the total for the
  existing property cases; each mode; negative weight; zero sum; empty list.

Door (`crates/ordo-api/tests/api.rs`): 1 test per row of the table in 4.6, asserting `code`
and `param`; the setting bound and the declared bound each, asserting the setting's name is
in the message; NFC on an element's text.

Write path (`ordo-write` or conformance against Postgres):
- 3 lines write 1 order, 3 lines and 3 stock changes in 1 command group, 1 correlation id;
- element 2 breaking a `check` leaves nothing written and answers `param: "lines[2]"`;
- 2 elements naming the same product decrement it twice;
- revert of the group restores stock and removes the order and lines;
- a retry with the same idempotency key writes once;
- an empty list writes only the once-statements.

Settings (`ordo-host`): `ORDO_LIST_MAX_ELEMENTS` at 0 and 10001 is refused at boot by name.

CDK (`clients/ordo-cdk/test`): the 2 ops print byte-for-byte as section 2, and the printed
text passes the compiler (the existing round-trip harness).

Example (`examples/shopfront/e2e`): place an order with 2 lines and see both lines and the
lower stock; over-order 1 line and see the whole order refused with the line named.

Also `node scripts/layers.mjs`, the test map and the coverage inventory in `scripts/pre-push.sh`.

## 9. Build order
1. **L. The construct, without `allocate`.** Parser, AST, checker and `invalid_each`, the
   artifact's parameter type, the door table, the setting, the expansion in the write path,
   the CDK, the reference and traps, `22-list-parameters.ordo` (`placeOrder` only), all tests
   above but the `allocate` and shopfront ones. 2 to 3 sessions with a review between; 2 to 3
   CI rounds. Ships alone. Not split: syntax that checks but cannot run must not reach a release.
2. **M. `allocate` in its home.** The site exemption, the call-time split, 4.5's refusals,
   the CDK helper, the Allocation section, glossary, traps, `splitBill` in file 22, the
   flipped conformance tests. 1 session, 1 to 2 CI rounds. Ships alone after step 1.
3. **M. Shopfront orders with lines.** Schema, ops, page, e2e, the generated-form message
   for a list parameter, the SDK's generated types (`Array<{ product: string; qty: number }>`).
   1 session, 1 to 2 CI rounds, plus 1 e2e round on `bleeding`. Ships alone after step 1.
   Shopfront is deployed nowhere that I know of; if it is, its `orders` change needs the
   evolution path, and the board says which.

Steps 2 and 3 are independent and can run at once (2 builders).
What sets the pace: CI at about 12 minutes a round, and the review after step 1.

## 10. Not verified
- Whether 2 statements of one group converging the same row already produce correct before
  and after images in the command log (4.3 rule 8). The right-hand side is computed in SQL,
  so the values should be right. Step 1's same-product test decides; if it fails, the fix
  belongs in the write path, since an ordinary op with 2 addressed `set`s on 1 row has the
  same defect.
- How the write path attaches `param` to a refusal raised while planning a statement (4.8
  rule 4). `WriteFail` carries "class: message" text; the `param` may need 1 new field.
- How generated forms and the SDK type generator treat a parameter type they do not know.
- Whether an op called from a function's `uses`, or by a grantee through a peer, binds
  through `ordo_api::bind`. If either has its own binder, it must call the same checks (rule 11).
- The exact names of the CDK's parameter type helpers; section 6 follows their style.
- Whether a list value in the call text reaches the command log in clear when an element
  field is written to a `sealed` field. Scalars have the same path today; step 1 checks it
  with 1 test and treats a leak as a defect of its own.
- No point needs the owner. The 2 choices closest to taste are `<= N` over `max N`, and the
  setting's name `ORDO_LIST_MAX_ELEMENTS`; both follow what is already built.
