# Backend functions

A backend function is your own code that the deployment runs on request.
It runs inside the Ordo binary, in a fresh WebAssembly instance per call.
It can call outside APIs through `fetch`, use a secret by name, call the
program's own ops as the person calling, and log. It holds no database
URL, no service key and no secret value.

Two kinds are built. A function the page calls: JSON in and JSON out,
with files in through `blob` parameters and ops through `uses`. And a
function a schedule or a change wakes, through `trigger` (see "Woken by a
schedule or a change"). Webhooks come later
(`plan-backend-functions.md` §12).

The worked examples are `suggestTitle` and `titleNote` in
`examples/notes-v2`.

## Declaring a function

A `function` block sits in the `.ordo` program beside `entity` and `op`:

```ordo
function suggestTitle in notes {
  call($text: text(20000)) -> json by member
  code "fn/suggest-title.js"
  egress api.anthropic.com
  secrets llmKey
  limit wall 30s, memory 64 mb
}
```

| Clause | Means |
|---|---|
| `call($p: type, ...) -> json` | Called from the page. The parameters are typed and checked at the door like an op's. A `blob` parameter takes a file (see [Reading a file](#reading-a-file)). It answers JSON. |
| `by member` | Who may call it: a signed-in member of the tenant. The default. |
| `code "fn/x.js"` | The bundled ES module, relative to the program's directory. `.js` or `.mjs`, at most 20 MB. |
| `egress host, ...` | The hosts it may reach: exact names, `*.example.com` or `*` (see [Wildcards](#wildcards)). Any other host is refused before DNS. With no `egress` line it reaches no host. A name with a hyphen goes in quotes: `"my-model.example.com"`. |
| `secrets name, ...` | The secrets it may use, by name. Each must be a declared `secret`. A secret bound to hosts must share at least one host with the function's `egress` list; `ordo check` refuses it otherwise, naming both lists. A signing key (`secret hookKey`, no host) needs no `egress`. |
| `uses op, ...` | Optional. The program's ops it may call with `ctx.op`, as the person calling (see [Calling ops](#calling-ops)). Each must be an `op` the program declares, or one `acl` derives. Without it the function reaches no op. |
| `limit wall 30s, cpu 2s, memory 64 mb` | Optional. Unset limits take the defaults below. Write a size with a space: `64 mb`. |
| `nopause` | Optional. It keeps answering while the tenant is paused. |

`ordo check` compiles the block and lists it under `FUNCTIONS`. A function
may not share a name with an op or a routine.

### Wildcards

An `egress` host may be a pattern (owner, 2026-12-24). Endpoints change,
and one party usually owns a whole domain.

```ordo
function sync in notes {
  call() -> json
  code "fn/sync.js"
  egress *.example.com, api.other.com
}
```

| Written | Reaches | Does not reach |
|---|---|---|
| `api.example.com` | that name only | any other name |
| `*.example.com` | `a.example.com`, `a.b.example.com`, at any depth | `example.com` itself, an IP address |
| `*` | any host, an IP address included | nothing |

- List `example.com` beside `*.example.com` to reach both.
- A `*` is a whole leading label or the whole entry. `api.*.com`,
  `*example.com` and `foo*` are refused, and the refusal names the
  accepted forms.
- Case does not matter. A trailing dot (`api.example.com.`) is the same
  name.
- A pattern widens only the names. Every other rule holds under `*` too:
  `https` only, the address is resolved and pinned, an address inside the
  deployment is refused (`host_denied`), and a redirect is never followed.
  Only the deployment owner's `ORDO_EGRESS_PRIVATE_HOSTS` opens a private
  address.
- `ordo check` lists each host as written, so a `*` is plain to see.
- No `egress` line still reaches nothing. Widening it is the app
  developer's choice.

### The code

The module's default export has a `call(input, ctx)` method:

```js
export default {
  async call(input, ctx) {
    const r = await fetch("https://api.anthropic.com/v1/messages", {
      method: "POST",
      headers: {
        "x-api-key": ctx.secret("llmKey"),
        "content-type": "application/json",
      },
      body: JSON.stringify({ /* ... */ }),
    });
    if (!r.ok) throw new Error("the model answered " + r.status);
    return { title: (await r.json()).content[0].text };
  },
};
```

- `input` holds the declared parameters.
- `fetch`, `Response` and `Headers` follow the Web standard. A body is a
  string (use `JSON.stringify` for an object), a `Blob`, an `ArrayBuffer`
  or a typed array. A string goes as UTF-8; bytes go as they are. Only
  `https://` URLs to declared hosts work.
- `ctx.secret(name)` returns a handle, never the value. Put it in a header
  as it is, or as `ctx.secret(name).bearer()` for `Bearer <value>`, or
  `ctx.secret(name).template("Token {}")`. The host fills the value in on
  the way out, for the secret's bound hosts only.
- `console.log`, `console.warn` and `console.error` go to the run's log.
- `ctx.blob(input.file)` reads a file the call was given, as the caller.
  See [Reading a file](#reading-a-file).
- `ctx.op(name, args)` calls an op in `uses`, as the caller, and answers
  its rows. `ctx.sealed(row.field)` puts a sealed field it answered in a
  header. See [Calling ops](#calling-ops).
- `ctx.tenant`, `ctx.function`, `ctx.version` and `ctx.runId` describe the
  call. `ctx.runId` is the page's `Idempotency-Key` when it sent one.
- Throwing ends the call with `function_error` and your message.

Bundle anything you import into the one file, with esbuild or similar.
The engine is Boa, a JavaScript engine written in Rust and compiled to
WebAssembly. It runs ES2023 with promises and `async`. It has no Node APIs
and no `setTimeout`.

### What the engine offers

Beside `fetch`, `Response`, `Headers` and `console`:

| API | What works |
|---|---|
| `Blob` | `new Blob(parts, { type })`, `size`, `type`, `bytes()`, `arrayBuffer()`, `text()`, `slice()`. A `Blob` can be a `fetch` body. |
| `Uint8Array` base64 | `bytes.toBase64()` and `Uint8Array.fromBase64(text)`, with `{ alphabet: "base64url" }` and `{ omitPadding: true }`. The work runs in Rust. |
| `TextEncoder` | `encode` and `encodeInto`, UTF-8. A lone surrogate becomes U+FFFD. |
| `TextDecoder` | UTF-8 only, with `fatal` and `ignoreBOM`. `stream: true` throws; decode the whole input at once. |
| `crypto.getRandomValues` | Integer typed arrays, up to 65536 bytes per call. |
| `crypto.randomUUID` | A version 4 UUID. |
| `crypto.subtle.digest` | SHA-1, SHA-256, SHA-384, SHA-512. |
| `crypto.subtle.importKey` | `raw` HMAC keys, and `"secret"` keys the host holds (below). |
| `crypto.subtle.generateKey` | HMAC keys. |
| `crypto.subtle.exportKey` | `raw`, for a key made extractable. A `"secret"` key refuses. |
| `crypto.subtle.sign`, `verify` | HMAC with any of the hashes above. `verify` compares in constant time. |

Random bytes come from the server's operating system, fresh for every call.
Two calls never share a sequence. The hashing runs in Rust inside the
engine. RSA, ECDSA, AES and other `crypto.subtle` algorithms reject with
`NotSupportedError`.

A webhook check, for a sender that signs the body with HMAC-SHA256 in hex:

```js
const unhex = (s) => new Uint8Array(s.match(/../g).map((h) => parseInt(h, 16)));

export default {
  async call(input) {
    const enc = new TextEncoder();
    const key = await crypto.subtle.importKey(
      "raw", enc.encode(input.signingKey), { name: "HMAC", hash: "SHA-256" },
      false, ["verify"]);
    const ok = await crypto.subtle.verify(
      "HMAC", key, unhex(input.signature), enc.encode(input.body));
    return { ok };
  },
};
```

That example takes the key as input. A key kept as a secret is used by
its name instead: see [Checking a webhook's signature](#checking-a-webhooks-signature).

### Limits

| Limit | Default | Ceiling | Over it |
|---|---|---|---|
| Memory | 128 MB (`ORDO_FN_MEMORY_BYTES`) | 512 MB (`ORDO_FN_MEMORY_CEILING_BYTES`) | `function_oom` |
| CPU | 10 s (`ORDO_FN_CPU_SECS`) | 60 s (`ORDO_FN_CPU_CEILING_SECS`) | `function_timeout` |
| Wall time, called from the page | 60 s (`ORDO_FN_WALL_SECS`) | 15 min (`ORDO_FN_WALL_CEILING_SECS`) | `function_timeout` |
| Wall time, woken by `trigger` | 15 min (`ORDO_FN_TRIGGER_WALL_SECS`) | 15 min (`ORDO_FN_WALL_CEILING_SECS`) | `function_timeout` |
| Calls at once, per tenant on 1 server | the server's limit (`ORDO_FN_PER_TENANT` sets a lower one) | 10000 | `function_busy` (429), naming the setting |
| Calls at once, per server | 100 (`ORDO_FN_PER_REPLICA`) | 10000 | `function_busy` (429), naming the setting |
| Outbound calls per call | 50 (`ORDO_FN_FETCHES`) | 500 (`ORDO_FN_FETCHES_CEILING`) | the `fetch` rejects |
| Op calls per call | 50 | 500 | `ctx.op` rejects with `op_limit` |
| Log per call | 64 KB | | the rest is dropped and marked |
| Answer | 1 MB | | `function_error` |
| Input | 1 MiB, `ORDO_FN_BODY_BYTES` | 64 MiB | `bound_violation` at the door, naming the setting |
| Files read per call | 20 MiB, `ORDO_FN_BLOB_BYTES` | 1 GiB | `ctx.blob` rejects with `blob_too_large`, naming the setting |

The deployment owner can change each default and each ceiling, up to a day
of wall time, a day of CPU time and 4 GiB of memory. A `limit` over the
deployment's ceiling is refused at apply, and the refusal names the setting
to raise (`ORDO_FN_WALL_CEILING_SECS`, `ORDO_FN_CPU_CEILING_SECS`,
`ORDO_FN_MEMORY_CEILING_BYTES`). `ordo check` has no deployment, so it
refuses only a `limit` over those caps. A ceiling lowered after an apply does
not stop the version loading: each function runs under the lower of its own
`limit` and the ceiling, and the boot log names each function held under it.

CPU is counted as WebAssembly fuel. Waiting on the network counts toward
wall time and not toward CPU.

### Start time

The first call after a server starts needs the engine compiled, which
takes about a second. The server keeps the compiled engine on disk, in
`ORDO_FN_CACHE_DIR` (`$XDG_CACHE_HOME/ordo/fn`, else
`$HOME/.cache/ordo/fn`). The one image sets it to `/var/cache/ordo-fn`,
the `fn-cache` volume. A restart loads it in about 30 ms. A new Ordo
release compiles once and replaces the file. `off` turns the cache off.
See `docs/settings.md`.

## Reading a file

A function takes a file as a `blob` parameter. The bytes never ride in the
call's JSON. The page uploads the file to the blob door first
(`howto-files.md`), then passes the handle.

```ordo
secret mistralKey for api.mistral.ai

function extractDocument in documents {
  call($file: blob) -> json
  code "fn/extract-document.js"
  egress api.mistral.ai
  secrets mistralKey
  limit memory 256 mb
}
```

```js
export default {
  async call(input, ctx) {
    const file = await ctx.blob(input.file);
    const data = (await file.bytes()).toBase64();
    const r = await fetch("https://api.mistral.ai/v1/ocr", {
      method: "POST",
      headers: {
        authorization: ctx.secret("mistralKey").bearer(),
        "content-type": "application/json",
      },
      body: JSON.stringify({
        model: "mistral-ocr-latest",
        document: { type: "document_url", document_url: `data:${file.type};base64,${data}` },
      }),
    });
    if (!r.ok) throw new Error("OCR answered " + r.status);
    return await r.json();
  },
};
```

The page's steps:

1. Write the row that owns the file, with an op.
2. Upload the bytes: `PUT /blob/{entity}/{field}/{id}`, or `useFileUpload`.
3. Read the row back. An op that answers the `blob` field answers its handle.
4. Call the function with the handle: `{ "file": "<32 hex characters>" }`.

How the read works:

- `ctx.blob(handle)` answers a `Blob` with the file's bytes, its `type` as
  uploaded, and its `size`.
- It reads as the person calling. The door checks `std.$blob.get`, the
  check `GET /blob/{handle}` makes, before the code runs. The row guard
  runs on the read. A file the caller may not read is `blob_not_found`,
  the same answer the blob door gives for a file that does not exist.
- It reads only the handles in the call's own `blob` arguments. Any other
  handle is `blob_not_argument`, even one the caller could read.
- One call reads at most `ORDO_FN_BLOB_BYTES` of files, 20 MiB by default.
  A file over what is left is refused on its size, before its bytes are
  read.
- A refusal rejects with a `BlobRefused` error whose `code` is the reason.
  Uncaught, it ends the call:

| Reason | Answer | Means |
|---|---|---|
| `blob_not_found` | 404 `not_found` | no such file, or the caller may not read it |
| `blob_too_large` | 400 `invalid_param` | over the call's cap; the message names `ORDO_FN_BLOB_BYTES` |
| `blob_not_argument` | 500 `function_error` | the code read a handle it was not given |
| `blob_unavailable` | 503 `server_busy` | file storage is busy; try again |
| `blob_no_store` | 500 `internal` | the deployment has no file storage |

A file sent out passes the egress limits too: one `fetch` body is at most
`ORDO_FN_FETCH_BODY_BYTES`, 32 MiB by default. Base64 makes a file a third
larger, so a 20 MiB file fits. Raise both settings together. A large file also needs memory:
the bytes, the base64 text and the JSON body are each held at once, so give
such a function `limit memory 256 mb` or more.

## Secrets

An app secret is a key or token a function sends to an outside API, such as
an OpenAI key. The function never holds the value. It holds a handle, and
the egress kernel puts the value into the request as it leaves.

### Declare it in the program

```ordo
secret openaiKey for api.openai.com
secret mistralKey for api.mistral.ai, eu.mistral.ai
```

- The name is how a function asks for it.
- The hosts are the only places the value is ever sent.
- A host is an exact name, `*.example.com` or `*`, as on an `egress`
  line ([Wildcards](#wildcards)). A URL, a port or any other `*` is refused
  (`invalid_secret_host`).
- The value is sent only to a host that matches both the secret's hosts
  and the calling function's `egress` list. `secret k for *` sends it to
  any host the function may call. `ordo secret ls` shows the hosts as
  written.
- The two lists must share a host: some name must match an entry of each.
  `*.example.com` and `api.example.com` share one. `*.example.com` and
  `example.com` do not. `ordo check` refuses lists that share none.
- A host whose first label starts with a digit is written in quotes:
  `secret k for "1password.example"`.
- One line per name. A second line for the same name is `duplicate_secret`.
- A binding is part of the program, so changing a host is a new version.

### Set the value

The deployment owner sets it through the door. The value is read from
standard input, never from the command line:

```sh
ordo secret set openaiKey --host <h> --space <s> < openai-key.txt
```

- Under `ordo dev`, add `--token` with the `deployment token` it printed
  (`deploying.md` 1b).
- The value is sealed under the deployment's keys in `$secrets`, in the
  control database.
- Each set is a new version.
- Setting needs a reauth by default, like every platform change.
- The deployment's security record gets one `secret` entry per set: the
  name, the version and who set it. Never the value.
- A value may be set before the program declares the secret. It is sent
  nowhere until a declaration binds it.

### A signing key

A secret declared with no host is a signing key:

```ordo
secret githubHookKey
```

- It is sent to no host. A `fetch` that puts it in a header is refused
  with `secret_host_mismatch`.
- A function that lists it signs or verifies an HMAC with it. The host
  does the HMAC.
- A secret bound to hosts can be used for an HMAC too.

### Checking a webhook's signature

GitHub signs each delivery with HMAC-SHA256 over the body. It sends
`X-Hub-Signature-256: sha256=<hex>`. The function checks it with a key
the host holds:

```ordo
secret githubHookKey

function checkGithubHook in repos {
  call($body: text(20000), $signature: text(200)) -> json
  code "fn/github-hook.js"
  secrets githubHookKey
}
```

```js
const unhex = (s) => new Uint8Array((s.match(/../g) || []).map((h) => parseInt(h, 16)));

export default {
  async call(input) {
    const key = await crypto.subtle.importKey(
      "secret", "githubHookKey", { name: "HMAC", hash: "SHA-256" }, false, ["verify"]);
    const [scheme, hex] = input.signature.split("=");
    if (scheme !== "sha256" || !hex) return { valid: false };
    const valid = await crypto.subtle.verify(
      "HMAC", key, unhex(hex), new TextEncoder().encode(input.body));
    return { valid };
  },
};
```

- `importKey("secret", name, ...)` takes the secret's name, or
  `ctx.secret(name)`. The hash is SHA-1, SHA-256, SHA-384 or SHA-512.
- The key holds only the name. `sign` and `verify` go to the host, which
  opens the value, computes, and answers the MAC or `true` or `false`.
- `verify` compares in constant time.
- `extractable` must be `false`. `exportKey` on the key throws
  `InvalidAccessError`.
- The checks are those of `fetch`. A secret the function does not list is
  `secret_not_listed`. One the program does not declare is
  `secret_unknown`. One with no value is `secret_not_set`, and the message
  names `ordo secret set <name>`.
- A refusal rejects with a `SecretRefused` error whose `code` is that word.
  Uncaught, it ends the call as `egress_refused`, and the run's outcome is
  the word.

Until webhooks arrive (`plan-backend-functions.md` §12), the page or a
relay passes the body and the header in as parameters.

### List and remove

```sh
ordo secret ls --host <h> --space <s>
ordo secret rm openaiKey --host <h> --space <s>
```

- `ls` shows each name, its bound hosts, its version, and who set it when.
- No command and no op reads a value back.
- `rm` removes the value. A function that uses it is then refused with
  `secret_not_set`.

The ops behind these are `std.deployment.setSecret`,
`std.deployment.secrets` and `std.deployment.removeSecret`. They answer only
the deployment owner, only in the deployment's own space.

### Per environment

Each deployment is one environment, with its own control database and its
own keys. Set each secret in each deployment. Staging's value never reaches
production.

### What a function's fetch is refused for

Every refusal comes back with one reason word:

| Word | Meaning | What to do |
|---|---|---|
| `host_not_allowed` | the host matches no entry of the function's `egress` list (`*.example.com` does not match `example.com`) | add it, or a pattern for it, to the function |
| `host_denied` | the host resolves inside the deployment | use a public host |
| `secret_not_listed` | the function does not list the secret | add it to the function's `secrets` |
| `secret_unknown` | the program declares no such secret | add a `secret` line |
| `secret_not_set` | no value is set in this deployment | `ordo secret set <name>` |
| `secret_host_mismatch` | the host matches none of the secret's hosts | bind the host or a pattern for it, or call a bound one |
| `body_too_large` | a request or response body is over its limit | send or ask for less |
| `timed_out` | the request took longer than its time | try again |

`secret_host_mismatch` is checked before any DNS lookup. So code steered to
another allowed host still cannot carry the key there.

### Limits

| Limit | Default |
|---|---|
| Request body | 32 MiB, `ORDO_FN_FETCH_BODY_BYTES` |
| Response body | 25 MB |
| One request's time | 60 s |
| A secret's value | 64 KiB |

A redirect is returned to the function as an answer. It is never followed.
If an answer repeats a secret's value, the value is replaced with `[secret]`
before the function sees it. A value in the function's own answer, log
line or error message is replaced the same way.

## Deploying a function

`ordo apply` deploys the code with the program:

```
ordo apply examples/notes-v2 --direct --db <database>
```

1. It reads each `code` file and refuses a missing one or one over 20 MB.
2. It puts each file's SHA-256 in the program's manifest, so a change to
   the code alone is a new version.
3. It stores the code in `$fncode` by that hash, then stores and activates
   the version.

Each server loads the active version's functions at boot and on every
deploy. New calls run the new code; calls already running finish on the
old one. A rollback brings its own code back, because the old version's
code is still stored by hash.

An apply over `--host` does the same through the door:

- The CLI reads and hashes each code file and sends it with the program.
- The door hashes each file again. A file that is missing or hashes to
  something else is refused as `function_code_refused`, naming the file.
  Apply again.
- The door stores each file by hash before the version that names it.
- Over `--host` all code files together may be at most 1,048,576
  characters, because the door takes a body of at most 2 MB. A larger
  bundle goes through `ordo apply --direct`.

A secret with no value does not block an apply, on either path. The
function answers `secret_not_set` until `ordo secret set` runs.

### A new version of the program

What an apply of a new version does to the functions:

- A changed code file is a new hash. Every tenant runs the new code once
  the version is served.
- A secret's value is the deployment's, not the version's. It stays set
  and keeps its version number. It is never read back.
- `$fnruns` keeps every run from earlier versions. Each row names the
  version it ran under.
- A function the new version no longer declares answers `access_denied`
  (403), the same answer as a name that never existed. The apply does not
  refuse the removal. Pages that still call it get that refusal.
- Renaming a function is a removal and a new function. The old name
  answers `access_denied`. The new name answers once the version is
  served. Its runs start under the new name; the old runs keep the old one.
- A rollback brings the old names and the old code back, because each
  version's code stays stored by hash.

Upgrading Ordo itself changes none of this. The new binary serves the
functions, secrets and run records the old one left.
`crates/ordo-host/tests/upgrade_continuity.rs` checks both kinds of
upgrade.

## Calling a function

The page calls `POST /fn/<name>` with the parameters as JSON, the same
way it calls a write op:

```
POST /fn/suggestTitle
Authorization: Bearer <token>
x-ordo-space: <tenant>
Idempotency-Key: <optional>
Content-Type: application/json

{ "text": "milk, eggs, bread, coffee" }
```

The answer is the function's JSON under `result`:

```json
{ "result": { "title": "Groceries for the week" } }
```

From the SDK, the client makes this call and throws the usual `OrdoRefusal`
on a refusal:

```ts
const { result } = await client.callFunction<{ title: string }>('suggestTitle', {
  text: note.body,
});
```

In React, `useFunction('suggestTitle')` returns `call`, `busy` and `error`.
`call` answers the result, or `null` after a refusal. `error.message` is the
door's words. Notes v2 uses it for its "Suggest title" button and shows the
message under the title field. With `llmKey` unset the message names
`ordo secret set llmKey`.

The SDK sends no `Idempotency-Key` unless you pass `idempotencyKey`. It
checks the name and that the parameters are JSON before the wire. The
interface descriptor does not list functions yet, so the generated code has
no typed call per function. You give the name and the result type.

The door runs the op door's steps first: sign-in, the access check, quotas,
the tenant binding and parameter types. `by member` lets every role in the
tenant call it: viewer, editor, manager and owner. A guest, who holds no
role, may not. `ORDO_ACCESS_TEMPLATE` may name a function as it names an
op. An unknown function name gets the
same `access_denied` as a function the caller may not call. A paused tenant
answers `space_paused` with its pause answer, unless the function says
`nopause`.

The call runs as the signed-in person. The run record names both:
`function:suggestTitle@<version> on behalf of <person>`. A function's own
writes go through ops ([Calling ops](#calling-ops)).

With an `Idempotency-Key`, a repeated call with the same body gets the
first answer back and the function does not run again. That holds for 24 hours
(`ORDO_IDEMPOTENCY_WINDOW_SECS`). After that the key is new, and the function
runs. Within it, the same key with a different body is refused
`idempotency_mismatch`. A failed call frees the
key, so a retry runs again. Ordo stores a hash of the key to recognise the
repeat. Your function is given its text, as `ctx.runId`, so put nothing secret
in a key.

### Refusals

| Class | Status | Means |
|---|---|---|
| `function_error` | 500 | The code threw, or answered something that is not JSON or is too large. |
| `function_timeout` | 504 | It ran past its wall time or its CPU limit. |
| `function_oom` | 500 | It needed more memory than its limit. |
| `function_busy` | 429 | Too many calls are running. Retry after the `Retry-After` seconds. |
| `egress_refused` | 400 | An outbound call was refused, and the code let it end the call. The message names the reason. |
| `not_found` | 404 | A `blob` argument names a file the caller may not read, or none at all. |
| `access_guard` | 403 | An op the code called is one the caller may not call, or a delete closed to functions. The message names `ORDO_DELEGABLE_OPS` when that would open it. |
| `bound_violation` | 400 | The body is over `ORDO_FN_BODY_BYTES`. Send a file through the blob door instead. |

### What is recorded

Each call writes one row to `$fnruns` in the deployment's database: the
function, the version, the tenant, who called, the wall time, CPU, peak
memory, the number of outbound calls and their hosts, the blocked calls,
bytes sent and received, the outcome class and the log. The input, the
answer, request bodies and file bytes are never recorded. The log is
scrubbed of live secret values.

### Blocked calls

A call refused for where it goes is recorded, even when the code catches
the refusal (owner, 2026-12-24). The reasons are `host_not_allowed`,
`host_denied` and `secret_host_mismatch`.

- **On the run.** One entry per host and reason: the host, the port when it
  is not 443, the reason word, a count, and the first and last time.
  `ordo fn log <run>` shows them under `blocked`. A run keeps at most as
  many entries as its outbound-call limit (`ORDO_FN_FETCHES`, 50); attempts past that are
  counted as "more".
- **In the security log.** Each entry also goes to the deployment's
  security stream as `egress-blocked`, about the tenant, with the function
  as the op. Entries for the same tenant, function, host and reason fold
  into one as long as repeats arrive less than a quiet gap apart
  (`ORDO_SECLOG_COLLAPSE_SECS`, 60 s by default). The entry carries the
  count, the first time and the last. When no repeat arrives for the gap,
  the entry closes and the next attempt starts a new one. A steady stream
  closes an entry at `ORDO_SECLOG_COLLAPSE_MAX_SECS` (600 s by default).
  Each replica folds the runs it ran, so 2 replicas write 2 entries.
- **Never kept:** the URL's path or query (either may hold a secret), a
  header, a body, a secret's value.
- `ORDO_FN_LOG_BLOCKED=off` stops the security-log entries. The run's own
  record keeps them either way. It is on by default.
- Calls that went through are not in the security log. The run lists
  their hosts.

## Calling ops

A function reads and writes through the program's own ops. It never holds
a database connection or a service key. `uses` names the ops it may call:

```ordo
op oneNote($id: id) =
  notes(id == $id)[id, rev, title, body]

op retitleNote($id: id, $rev: int, $title: text) =
  set notes { id: $id, rev: $rev, title: $title }

function titleNote in notes {
  call($note: id) -> json by member
  code "fn/title-note.js"
  egress api.anthropic.com
  secrets llmKey
  uses oneNote, retitleNote
}
```

```js
export default {
  async call(input, ctx) {
    const [note] = await ctx.op("oneNote", { id: input.note });
    if (!note) throw new Error("no such note, or it is not yours to read");
    const title = await askTheModel(note.body, ctx);
    await ctx.op("retitleNote", { id: note.id, rev: note.rev, title });
    return { title };
  },
};
```

- `ctx.op(name, args)` answers the op's rows: a read's first page, or a
  write's summary. `args` holds the op's parameters by name.
- **It runs as the person who called the function.** A delegation lasts
  this one call. Pressing the button is the consent, so there is no
  consent screen (ruled 2026-10-08).
- **It can never do more than the person can.** Each op meets the op
  door's own steps for the caller's token: the access check, the email
  requirement, the quota gate and typed parameters. The row guards run
  with `$caller` set to the person. So the function reaches `uses`
  intersected with what the person may do.
- **A delete is closed by default**, as for every caller acting for a
  person. The app developer opens one by name:
  `ORDO_DELEGABLE_OPS=deleteNote`.
- **The chain names both.** A write lands as
  `agent:function:titleNote@<version> on behalf of user:<person>`.
- A paused tenant refuses the op unless the op is `nopause`.
- One call makes at most 50 op calls.
- A platform op (`std.*`) cannot be listed in `uses`, and a function
  cannot call another function.
- An op that requires an `Idempotency-Key` is refused; call it from the
  page.
- A function without `uses` reaches no op, and behaves as it did before
  `uses` existed.

### Sealed fields

A person's own secret, such as a Google refresh token, is a sealed field
on their own row. A function reads it through an op, as them, and never
holds the value:

```js
const [account] = await ctx.op("myGoogleAccount", {});
const r = await fetch("https://www.googleapis.com/calendar/v3/users/me/calendarList", {
  headers: { authorization: ctx.sealed(account.token).bearer() },
});
```

- Each sealed field in an op's answer arrives as a handle. Printed,
  logged or returned, it reads `[sealed]`.
- `ctx.sealed(handle)` makes a header value, like `ctx.secret`, with
  `.bearer()` and `.template("Token {}")`. The host fills the value in on
  the way out, to a host on the function's `egress` list.
- An answer that echoes the value has it replaced with `[secret]`, as for
  a secret.
- `ctx.sealed` takes only a sealed field from this call's `ctx.op`. Any
  other value is a `TypeError`.

### Op refusals

A refused op rejects with an `OpRefused` error whose `code` is the reason.
Catch it to handle it. Uncaught, it ends the call:

| Reason | Answer | Means |
|---|---|---|
| `op_not_in_uses` | 500 `function_error` | the op is not in `uses`; add it there |
| `op_access_denied` | 403 `access_guard` | the person calling may not call the op |
| `op_not_delegable` | 403 `access_guard` | the op deletes rows; the message names `ORDO_DELEGABLE_OPS=<op>` |
| `op_limit` | 500 `function_error` | more than 50 op calls in one call |
| `delegation_ended` | 500 `function_error` | the call this delegation was made for has ended |
| the op's own class | the same | `not_found`, `conflict`, `invalid_param` and the rest, as the page would get |

## Woken by a schedule or a change

A function can be woken by the trigger engine that runs routines, in place
of the page:

```ordo
function nightlyDigest in notes {
  trigger every day 07:00Z
  code "fn/digest.js"
  egress api.anthropic.com
  secrets llmKey
}

function onNote in notes {
  trigger when notes.notes.created debounce 60s
  code "fn/on-note.js"
}
```

- `trigger` takes what a routine's does: `every 5m`, `every day 07:00Z`, or
  `when <domain>.<entity>.<kind>` with `debounce` and `coalesce`.
- A function has one wake-up: `call` or `trigger`, never both.
- A schedule runs once per tenant. A change runs per batch of changes, in
  the tenant they landed in.
- The run is `function:nightlyDigest@<version>`. No person is calling, and
  no file is read.
- `ctx.trigger` is `"schedule"` or `"change"`. In a page call it is
  `"call"`.
- The input is the trigger:

```js
export default {
  async call(input, ctx) {
    // input: { trigger: "every day 07:00Z", runKey, attempt, ids, events, at }
    // ctx.runId === input.runKey on every attempt: use it as an idempotency key.
  },
};
```

- The answer is not kept. The run's `$fnruns` row says `wake` `trigger` and
  holds the outcome, the log and any blocked call, as a page call's does.
- A run that fails (it throws, times out, a call fails) is retried after 2,
  4, 8 and 16 seconds, then dead-lettered at its 5th attempt. Runs are at least once, so
  make the code safe to run twice.
- A run gets 15 minutes of wall time unless the function's `limit wall` or
  `ORDO_FN_TRIGGER_WALL_SECS` says otherwise. Its other limits are a page
  call's.
- Runs go in parallel, beside page calls. A tenant that already has as many
  function calls running on the replica as it may have leaves the run waiting.
  A run that waited loses no attempt.
- 2 executions of 1 run can overlap: a replica that is cut off may still be
  running the code when another replica takes the run over. The key covers
  that too, so send `runKey` with every call that must happen once.
- In a paused tenant the run is skipped and written to `$routineskips`.
  Write `nopause` to run it anyway.
- The page cannot call it: `POST /fn/nightlyDigest` answers as for a
  function the program lacks.

### Ops from a triggered function

List them in `uses` and call them with `ctx.op`, as from the page:

```ordo
op markSeen($id: id) = set notes { id: $id, seen: true }

function onNote in notes {
  trigger when notes.notes.created debounce 60s
  code "fn/on-note.js"
  uses markSeen
}
```

No person is calling, so the ops run by a routine's rules:

- **Who.** A write lands as `function:onNote@<version>`.
- **Guards pass.** The op reaches rows no matter whose they are. What the
  function may do is its `uses`.
- **A change run is bounded.** Its ops read and write the changed rows and
  the rows one ref away from them. Naming another row by its `id` changes
  nothing.
- **`unguarded` lifts the bound.** Write it as a clause of the function. An
  op that creates a row needs it on a change run; `ordo check` refuses it
  otherwise.
- **A schedule run has no bound.**
- An op that reads `$caller` is refused by `ordo check`.
- Its writes are changes like any other. An op that updates the entity a
  `when ... converged` or `when ... written` function listens to wakes that
  function again. `ordo check` warns about it. Give the op a condition that
  is false once it has run, such as `set notes(id == $id and seen == false)
  { seen: true }`, or listen to a narrower change. See
  [howto-routines.md](howto-routines.md), "A routine that wakes itself".
- A read answers its first page, 50 rows.
- Each op call is its own transaction. A run that fails keeps what it
  wrote, and the retry runs the code again. Write ops that are safe to
  repeat.
- A paused tenant refuses the op unless the function or the op is
  `nopause`.

## Runs and logs

Each call is one run. The deployment owner lists them and reads each one's
log through the door:

```sh
ordo fn runs --host <h> --space <s>
ordo fn runs suggestTitle --limit 20 --host <h> --space <s>
ordo fn log 412 --host <h> --space <s>
```

- `runs` lists the newest runs first: the run number, when it started, the
  function, its version, the tenant, the outcome class, the wall time in
  milliseconds, the number of log lines, and who it ran as.
- A name shows only that function's runs. `--limit` is 50 by default and
  500 at most.
- `log <run>` shows one run: when, who, the outcome and its message, wall
  time, CPU, peak memory, outbound calls and their hosts, the blocked
  calls (host, reason word, count, first and last time; see
  [Blocked calls](#blocked-calls)), then each log line with its level.

### What a log holds

- The lines the function wrote with `console.log` (`info`),
  `console.warn` (`warn`) and `console.error` (`error`).
- Every live secret value is replaced with `[secret]`.
- At most 64 KB per run. The rest is dropped, and the last line says the
  log was truncated.
- The input and the answer are in the log only when the function logs them
  itself. Ordo never writes them there.

### Who may read them

Only the deployment owner, in the deployment's own space. Both are reads,
so they need no reauth. The ops are
`std.deployment.functionRuns($function?, $tenant?, $limit?)` and
`std.deployment.functionRun($seq)`. A tenant cannot read its own runs yet.

### How long they are kept

14 days. The `functions.runs.sweep` worker deletes older runs, with their
logs, once an hour. `ORDO_FN_RUN_RETENTION_DAYS` changes it, from 1 to 3650
days. Any other value refuses the boot and names the setting.
